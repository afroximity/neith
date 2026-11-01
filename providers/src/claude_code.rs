//! `claude-code` connector: client of the host-side CLI gateway (`deploy/provider-gateway/`).
//!
//! Protocol: one newline-delimited JSON request and one newline-delimited JSON response per
//! connection over a Unix socket. The gateway runs an unmodified model CLI under the owner's
//! own login; this side never sees credentials, only the socket. The socket protocol itself is
//! CLI-independent, so another CLI gateway can serve the same client.

use crate::schema::{finish_json, parse_json_text};
use crate::{
    is_identifier, sanitize_text, user_prompt, ComposeRequest, Composed, ErrorKind, Provider,
    ProviderError, Usage, MAX_REQUEST_BYTES, MAX_RESPONSE_BYTES,
};
use serde::{Deserialize, Serialize};
use std::io::{ErrorKind as IoKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use uuid::Uuid;

const CONNECTOR: &str = "claude-code";
/// Time left to the client after the gateway's own timeout, to receive its timeout answer.
const GATEWAY_MARGIN: Duration = Duration::from_millis(1500);
/// Smallest gateway timeout worth sending; with less time left the call is not attempted.
const MIN_GATEWAY_TIMEOUT: Duration = Duration::from_secs(1);
/// Gateway-side upper bound on `timeout_ms`.
const MAX_GATEWAY_TIMEOUT_MS: u64 = 300_000;

/// Request line sent to the gateway. `schema` is present only for JSON output (ADR 013).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GatewayRequest {
    pub id: String,
    pub persona: String,
    pub prompt: String,
    pub max_chars: usize,
    pub timeout_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<serde_json::Value>,
}

/// Usage block of a gateway response.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GatewayUsage {
    pub model: Option<String>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cost_usd: Option<f64>,
    pub duration_ms: u64,
}

/// Response line from the gateway. `error` is a short code such as `timeout`, `limit`,
/// `unavailable`, `busy`, `bad_request`, `error`. For a schema request the object is in
/// `json` (the client also accepts it as JSON text in `text`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GatewayResponse {
    pub id: String,
    pub ok: bool,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub json: Option<serde_json::Value>,
    #[serde(default)]
    pub usage: Option<GatewayUsage>,
    #[serde(default)]
    pub error: Option<String>,
}

/// `claude-code` connector: talks to the gateway socket.
#[derive(Debug, Clone)]
pub struct ClaudeCode {
    socket: PathBuf,
}

impl ClaudeCode {
    pub fn new(socket: impl AsRef<Path>) -> Self {
        Self {
            socket: socket.as_ref().to_path_buf(),
        }
    }

    /// The user prompt for a request ([`user_prompt`]); the persona is applied by the gateway
    /// as a system prompt.
    pub fn prompt(req: &ComposeRequest) -> String {
        user_prompt(req)
    }

    fn exchange(&self, line: &[u8], deadline: Instant) -> Result<Vec<u8>, ProviderError> {
        let mut stream = UnixStream::connect(&self.socket)
            .map_err(|_| ProviderError::new(ErrorKind::Unavailable, "connect"))?;
        let left = remaining(deadline)?;
        stream
            .set_write_timeout(Some(left))
            .map_err(|_| ProviderError::new(ErrorKind::Unavailable, "socket_setup"))?;
        stream.write_all(line).map_err(|e| io_error(&e, "write"))?;
        stream.flush().map_err(|e| io_error(&e, "write"))?;

        let mut buf = Vec::with_capacity(1024);
        let mut chunk = [0u8; 8192];
        loop {
            let left = remaining(deadline)?;
            stream
                .set_read_timeout(Some(left))
                .map_err(|_| ProviderError::new(ErrorKind::Unavailable, "socket_setup"))?;
            let n = match stream.read(&mut chunk) {
                Ok(n) => n,
                Err(e) if e.kind() == IoKind::Interrupted => continue,
                Err(e) => return Err(io_error(&e, "read")),
            };
            if n == 0 {
                return Err(if buf.is_empty() {
                    ProviderError::new(ErrorKind::Unavailable, "closed_without_response")
                } else {
                    ProviderError::new(ErrorKind::Protocol, "truncated_response")
                });
            }
            buf.extend_from_slice(&chunk[..n]);
            if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                if pos + 1 > MAX_RESPONSE_BYTES {
                    return Err(ProviderError::new(
                        ErrorKind::Protocol,
                        "response_too_large",
                    ));
                }
                buf.truncate(pos);
                return Ok(buf);
            }
            if buf.len() >= MAX_RESPONSE_BYTES {
                return Err(ProviderError::new(
                    ErrorKind::Protocol,
                    "response_too_large",
                ));
            }
        }
    }
}

fn remaining(deadline: Instant) -> Result<Duration, ProviderError> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        Err(ProviderError::new(ErrorKind::Timeout, "deadline"))
    } else {
        Ok(left)
    }
}

fn io_error(err: &std::io::Error, stage: &str) -> ProviderError {
    match err.kind() {
        IoKind::WouldBlock | IoKind::TimedOut => ProviderError::new(ErrorKind::Timeout, stage),
        _ => ProviderError::new(ErrorKind::Unavailable, stage),
    }
}

fn error_kind(code: &str) -> ErrorKind {
    match code {
        "timeout" => ErrorKind::Timeout,
        "unavailable" | "busy" => ErrorKind::Unavailable,
        "limit" => ErrorKind::Limit,
        "bad_request" | "protocol" => ErrorKind::Protocol,
        _ => ErrorKind::Error,
    }
}

impl Provider for ClaudeCode {
    fn name(&self) -> &str {
        CONNECTOR
    }

    fn compose(&self, req: &ComposeRequest) -> Result<Composed, ProviderError> {
        let start = Instant::now();
        req.validate()?;
        let left = remaining(req.deadline)?;
        let gateway_timeout = left.saturating_sub(GATEWAY_MARGIN);
        if gateway_timeout < MIN_GATEWAY_TIMEOUT {
            return Err(ProviderError::new(ErrorKind::Timeout, "deadline_too_close"));
        }
        let id = Uuid::new_v4().to_string();
        let request = GatewayRequest {
            id: id.clone(),
            persona: req.persona_id.clone(),
            prompt: Self::prompt(req),
            max_chars: req.max_chars,
            timeout_ms: (gateway_timeout.as_millis() as u64).min(MAX_GATEWAY_TIMEOUT_MS),
            schema: req.json_schema().cloned(),
        };
        let mut line = serde_json::to_vec(&request)
            .map_err(|_| ProviderError::new(ErrorKind::Protocol, "encode"))?;
        line.push(b'\n');
        if line.len() > MAX_REQUEST_BYTES {
            return Err(ProviderError::new(ErrorKind::Protocol, "request_too_large"));
        }

        let elapsed_usage = |outcome: &str| Usage::empty(CONNECTOR, start.elapsed(), outcome);
        let raw = self.exchange(&line, req.deadline).map_err(|e| {
            let usage = elapsed_usage(e.kind.as_str());
            e.with_usage(usage)
        })?;
        let response: GatewayResponse = serde_json::from_slice(&raw).map_err(|_| {
            ProviderError::new(ErrorKind::Protocol, "malformed_response")
                .with_usage(elapsed_usage("protocol"))
        })?;
        if response.id != id {
            return Err(ProviderError::new(ErrorKind::Protocol, "id_mismatch")
                .with_usage(elapsed_usage("protocol")));
        }

        let reported = response.usage.unwrap_or_default();
        let mut usage = Usage {
            connector: CONNECTOR.to_owned(),
            model: reported.model.filter(|m| m.len() <= 128),
            input_tokens: reported.input_tokens,
            output_tokens: reported.output_tokens,
            cost_usd: reported.cost_usd.filter(|c| c.is_finite() && *c >= 0.0),
            duration_ms: start.elapsed().as_millis() as u64,
            outcome: "ok".to_owned(),
        };
        if !response.ok {
            let code = response.error.unwrap_or_default();
            let code = if is_identifier(&code) {
                code
            } else {
                "error".to_owned()
            };
            let kind = error_kind(&code);
            usage.outcome = kind.as_str().to_owned();
            return Err(ProviderError::new(kind, code).with_usage(usage));
        }
        if let Some(schema) = req.json_schema() {
            let value = match response.json {
                Some(value) if value.is_object() => Some(value),
                _ => response.text.as_deref().and_then(parse_json_text),
            };
            let Some(value) = value else {
                usage.outcome = "protocol".to_owned();
                return Err(ProviderError::new(ErrorKind::Protocol, "no_json").with_usage(usage));
            };
            return finish_json(req, schema, value, usage);
        }
        let text = sanitize_text(response.text.as_deref().unwrap_or(""), req.max_chars);
        if text.is_empty() {
            usage.outcome = "protocol".to_owned();
            return Err(ProviderError::new(ErrorKind::Protocol, "empty_text").with_usage(usage));
        }
        Ok(Composed {
            text,
            json: None,
            usage,
        })
    }
}
