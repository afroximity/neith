//! `openai-compatible` connector: one HTTP client for every endpoint that implements the
//! chat-completions API shape (`POST {base_url}/chat/completions`). That covers hosted APIs,
//! routers that front many models, and local servers (Ollama, llama.cpp, vLLM, ...) running an
//! open-weights model on the owner's own machine. Nothing in it is specific to one vendor.
//!
//! The persona fixture is read from `persona_dir` and sent as the system message; the user
//! message is [`crate::user_prompt`]. JSON output uses `response_format` when the endpoint
//! supports it ([`ResponseFormat`]) and is always instructed in the prompt and validated by the
//! crate. The API key, when one is needed, is read from the environment variable named by
//! `api_key_env` at call time; it is never stored in configuration or logged.

use crate::schema::{finish_json, parse_json_text, strip_reasoning};
use crate::{
    is_identifier, sanitize_text, user_prompt, ComposeRequest, Composed, ErrorKind, Provider,
    ProviderError, Usage,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::io::Read;
use std::path::PathBuf;
use std::time::{Duration, Instant};

const CONNECTOR: &str = "openai-compatible";
/// Largest response body read from the endpoint.
const MAX_BODY_BYTES: u64 = 1024 * 1024;
/// Largest persona fixture (same bound as the CLI gateway).
const MAX_PERSONA_BYTES: u64 = 16 * 1024;
/// Persona fixtures inside the runtime image (`COPY patterns /app/patterns`).
pub const DEFAULT_PERSONA_DIR: &str = "/app/patterns/persona";

/// How a JSON request asks the endpoint for structured output. Endpoints differ: most current
/// hosted APIs and local servers accept `json_schema`; some only `json_object`; a few reject
/// both. The schema is in the prompt in every mode, and the answer is always validated.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResponseFormat {
    /// `response_format: {"type": "json_schema", "json_schema": {name, schema, strict}}`.
    #[default]
    JsonSchema,
    /// `response_format: {"type": "json_object"}`.
    JsonObject,
    /// No `response_format`; instruct and validate only.
    None,
}

/// `[provider]` settings of the `openai-compatible` connector in `config/neith.toml`:
///
/// ```toml
/// [provider]
/// connector = "openai-compatible"
/// base_url = "http://host.docker.internal:11434/v1"  # or a hosted endpoint, https://…/v1
/// model = "qwen3:8b"                                 # model id as the endpoint names it
/// api_key_env = "NEITH_PROVIDER_API_KEY"             # omit for local servers without a key
/// response_format = "json_schema"                     # json_schema | json_object | none
/// strict_schema = false                               # send "strict": true with the schema
/// # max_tokens = 1024                                 # optional output-token cap
/// # persona_dir = "/app/patterns/persona"
/// timeout_s = 60
/// ```
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OpenAiCompatibleConfig {
    /// API root including the version segment, e.g. `https://example.org/api/v1`.
    pub base_url: String,
    pub model: String,
    /// Name of the environment variable holding the key (`[A-Z_][A-Z0-9_]*`); `None` sends no
    /// `Authorization` header.
    #[serde(default)]
    pub api_key_env: Option<String>,
    #[serde(default)]
    pub response_format: ResponseFormat,
    #[serde(default)]
    pub strict_schema: bool,
    #[serde(default)]
    pub max_tokens: Option<u32>,
    #[serde(default = "default_persona_dir")]
    pub persona_dir: PathBuf,
}

fn default_persona_dir() -> PathBuf {
    PathBuf::from(DEFAULT_PERSONA_DIR)
}

impl OpenAiCompatibleConfig {
    /// Settings with defaults: no key, `json_schema`, not strict, no token cap, image personas.
    pub fn new(base_url: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into(),
            model: model.into(),
            api_key_env: None,
            response_format: ResponseFormat::default(),
            strict_schema: false,
            max_tokens: None,
            persona_dir: default_persona_dir(),
        }
    }

    /// Checks the settings; the error names the field, never a value.
    pub fn validate(&self) -> Result<(), String> {
        let url = self.base_url.trim();
        if !(url.starts_with("http://") || url.starts_with("https://"))
            || url.len() > 512
            || url.chars().any(|c| c.is_whitespace() || c.is_control())
        {
            return Err("openai-compatible: base_url must be an http(s) URL".to_owned());
        }
        if self.model.trim().is_empty()
            || self.model.len() > 128
            || self.model.chars().any(char::is_control)
        {
            return Err("openai-compatible: model must be 1..=128 printable characters".to_owned());
        }
        if let Some(name) = &self.api_key_env {
            let valid = !name.is_empty()
                && name.len() <= 64
                && !name.starts_with(|c: char| c.is_ascii_digit())
                && name
                    .bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_');
            if !valid {
                return Err("openai-compatible: api_key_env must be an env variable name".into());
            }
        }
        Ok(())
    }
}

/// The `openai-compatible` connector.
#[derive(Debug, Clone)]
pub struct OpenAiCompatible {
    config: OpenAiCompatibleConfig,
    url: String,
    agent: ureq::Agent,
}

impl OpenAiCompatible {
    pub fn new(config: OpenAiCompatibleConfig) -> Result<Self, String> {
        config.validate()?;
        let url = format!(
            "{}/chat/completions",
            config.base_url.trim().trim_end_matches('/')
        );
        let agent = ureq::AgentBuilder::new().redirects(0).build();
        Ok(Self { config, url, agent })
    }

    pub fn config(&self) -> &OpenAiCompatibleConfig {
        &self.config
    }

    fn persona(&self, id: &str) -> Result<String, ProviderError> {
        if !is_identifier(id) {
            return Err(ProviderError::new(
                ErrorKind::Protocol,
                "invalid_identifier",
            ));
        }
        let path = self.config.persona_dir.join(format!("{id}.md"));
        let file = std::fs::File::open(path)
            .map_err(|_| ProviderError::new(ErrorKind::Protocol, "unknown_persona"))?;
        let mut text = String::new();
        file.take(MAX_PERSONA_BYTES + 1)
            .read_to_string(&mut text)
            .map_err(|_| ProviderError::new(ErrorKind::Protocol, "unknown_persona"))?;
        if text.len() as u64 > MAX_PERSONA_BYTES {
            return Err(ProviderError::new(ErrorKind::Protocol, "persona_too_large"));
        }
        Ok(text)
    }

    fn api_key(&self) -> Result<Option<String>, ProviderError> {
        match &self.config.api_key_env {
            None => Ok(None),
            Some(name) => match std::env::var(name) {
                Ok(key) if !key.trim().is_empty() => Ok(Some(key.trim().to_owned())),
                _ => Err(ProviderError::new(
                    ErrorKind::Unavailable,
                    "missing_api_key",
                )),
            },
        }
    }

    /// The request body for `req` (persona as system message).
    pub fn body(&self, req: &ComposeRequest, persona: &str) -> Value {
        let mut body = json!({
            "model": self.config.model,
            "messages": [
                {"role": "system", "content": persona},
                {"role": "user", "content": user_prompt(req)},
            ],
            "stream": false,
        });
        if let Some(max) = self.config.max_tokens {
            body["max_tokens"] = json!(max);
        }
        if let Some(schema) = req.json_schema() {
            match self.config.response_format {
                ResponseFormat::JsonSchema => {
                    let name: String = req
                        .behaviour
                        .chars()
                        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
                        .collect();
                    body["response_format"] = json!({
                        "type": "json_schema",
                        "json_schema": {"name": name, "schema": schema,
                                        "strict": self.config.strict_schema},
                    });
                }
                ResponseFormat::JsonObject => {
                    body["response_format"] = json!({"type": "json_object"});
                }
                ResponseFormat::None => {}
            }
        }
        body
    }
}

fn status_kind(code: u16) -> ErrorKind {
    match code {
        401 | 403 => ErrorKind::Unavailable,
        402 | 429 => ErrorKind::Limit,
        408 | 504 => ErrorKind::Timeout,
        502 | 503 => ErrorKind::Unavailable,
        _ => ErrorKind::Error,
    }
}

fn read_body(response: ureq::Response) -> Result<Vec<u8>, ProviderError> {
    let mut buf = Vec::new();
    response
        .into_reader()
        .take(MAX_BODY_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|_| ProviderError::new(ErrorKind::Timeout, "read"))?;
    if buf.len() as u64 > MAX_BODY_BYTES {
        return Err(ProviderError::new(
            ErrorKind::Protocol,
            "response_too_large",
        ));
    }
    Ok(buf)
}

fn tokens(usage: &Value, key: &str) -> u64 {
    usage.get(key).and_then(Value::as_u64).unwrap_or(0)
}

impl Provider for OpenAiCompatible {
    fn name(&self) -> &str {
        CONNECTOR
    }

    fn compose(&self, req: &ComposeRequest) -> Result<Composed, ProviderError> {
        let start = Instant::now();
        req.validate()?;
        let persona = self.persona(&req.persona_id)?;
        let key = self.api_key()?;
        let left = req.deadline.saturating_duration_since(Instant::now());
        if left < Duration::from_millis(100) {
            return Err(ProviderError::new(ErrorKind::Timeout, "deadline"));
        }
        let body = serde_json::to_string(&self.body(req, &persona))
            .map_err(|_| ProviderError::new(ErrorKind::Protocol, "encode"))?;

        let traced = |e: ProviderError| {
            let usage = Usage::empty(CONNECTOR, start.elapsed(), e.kind.as_str());
            e.with_usage(usage)
        };
        let mut call = self
            .agent
            .post(&self.url)
            .timeout(left)
            .set("Content-Type", "application/json")
            .set("Accept", "application/json");
        if let Some(key) = &key {
            call = call.set("Authorization", &format!("Bearer {key}"));
        }
        let response = match call.send_string(&body) {
            Ok(response) => response,
            Err(ureq::Error::Status(code, _)) => {
                let kind = status_kind(code);
                return Err(traced(ProviderError::new(kind, format!("http_{code}"))));
            }
            Err(ureq::Error::Transport(_)) => {
                let kind = if Instant::now() + Duration::from_millis(50) >= req.deadline {
                    ErrorKind::Timeout
                } else {
                    ErrorKind::Unavailable
                };
                return Err(traced(ProviderError::new(kind, "transport")));
            }
        };
        let raw = read_body(response).map_err(traced)?;
        let data: Value = serde_json::from_slice(&raw).map_err(|_| {
            traced(ProviderError::new(
                ErrorKind::Protocol,
                "malformed_response",
            ))
        })?;

        let reported = data.get("usage").cloned().unwrap_or(Value::Null);
        let model = data
            .get("model")
            .and_then(Value::as_str)
            .filter(|m| !m.is_empty() && m.len() <= 128)
            .unwrap_or(&self.config.model)
            .to_owned();
        let mut usage = Usage {
            connector: CONNECTOR.to_owned(),
            model: Some(model),
            input_tokens: tokens(&reported, "prompt_tokens"),
            output_tokens: tokens(&reported, "completion_tokens"),
            cost_usd: reported
                .get("cost")
                .and_then(Value::as_f64)
                .filter(|c| c.is_finite() && *c >= 0.0),
            duration_ms: start.elapsed().as_millis() as u64,
            outcome: "ok".to_owned(),
        };
        if let Some(error) = data.get("error").filter(|e| !e.is_null()) {
            let code = error.get("code").and_then(Value::as_u64).unwrap_or(0);
            let kind = u16::try_from(code)
                .map(status_kind)
                .unwrap_or(ErrorKind::Error);
            usage.outcome = kind.as_str().to_owned();
            return Err(ProviderError::new(kind, "provider_error").with_usage(usage));
        }
        let content = data
            .pointer("/choices/0/message/content")
            .and_then(Value::as_str)
            .unwrap_or("");

        if let Some(schema) = req.json_schema() {
            let Some(value) = parse_json_text(content) else {
                usage.outcome = "protocol".to_owned();
                return Err(ProviderError::new(ErrorKind::Protocol, "no_json").with_usage(usage));
            };
            return finish_json(req, schema, value, usage);
        }
        let text = sanitize_text(strip_reasoning(content), req.max_chars);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_validation() {
        assert!(OpenAiCompatibleConfig::new("https://example.org/v1", "m")
            .validate()
            .is_ok());
        assert!(OpenAiCompatibleConfig::new("ftp://x", "m")
            .validate()
            .is_err());
        assert!(OpenAiCompatibleConfig::new("http://x", " ")
            .validate()
            .is_err());
        let mut c = OpenAiCompatibleConfig::new("http://x", "m");
        c.api_key_env = Some("lower".into());
        assert!(c.validate().is_err());
        c.api_key_env = Some("NEITH_PROVIDER_API_KEY".into());
        assert!(c.validate().is_ok());
    }

    #[test]
    fn config_parses_with_defaults() {
        let c: OpenAiCompatibleConfig = serde_json::from_value(json!({
            "base_url": "http://localhost:8080/v1", "model": "local"}))
        .unwrap();
        assert_eq!(
            c,
            OpenAiCompatibleConfig::new("http://localhost:8080/v1", "local")
        );
        let c: OpenAiCompatibleConfig = serde_json::from_value(json!({
            "base_url": "http://x/v1", "model": "m", "response_format": "json_object"}))
        .unwrap();
        assert_eq!(c.response_format, ResponseFormat::JsonObject);
    }

    #[test]
    fn status_codes_map_to_kinds() {
        assert_eq!(status_kind(401), ErrorKind::Unavailable);
        assert_eq!(status_kind(402), ErrorKind::Limit);
        assert_eq!(status_kind(429), ErrorKind::Limit);
        assert_eq!(status_kind(504), ErrorKind::Timeout);
        assert_eq!(status_kind(503), ErrorKind::Unavailable);
        assert_eq!(status_kind(400), ErrorKind::Error);
    }
}
