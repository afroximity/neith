//! Provider connectors: "the model" behind Neith's wording (ADR 007, ADR 013).
//!
//! A behaviour decides *when* to speak; a [`Provider`] only phrases *what* is said, from a
//! persona, a behaviour name and a small JSON object of facts, either as plain text
//! ([`Output::Text`]) or as a JSON object matching a schema ([`Output::Json`]). Every call
//! yields a [`Usage`] record, including failed calls, which [`with_fallback`] turns into
//! deterministic fallback text so the core never blocks on a provider. The core never depends
//! on which connector is configured.
//!
//! Connectors, chosen by name in configuration: [`Disabled`] (always unavailable), [`Fake`]
//! (deterministic, for tests and the simulator), [`ClaudeCode`] (`claude-code`, client of the
//! host-side CLI gateway in `deploy/provider-gateway/`) and [`OpenAiCompatible`]
//! (`openai-compatible`, any HTTP endpoint implementing the chat-completions API shape: hosted
//! APIs, routers, or a local server). Nothing here logs credentials or message text.

mod claude_code;
mod fake;
mod openai_compatible;
pub mod schema;

pub use claude_code::{ClaudeCode, GatewayRequest, GatewayResponse, GatewayUsage};
pub use fake::Fake;
pub use openai_compatible::{OpenAiCompatible, OpenAiCompatibleConfig, ResponseFormat};
pub use schema::disposition_schema;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use uuid::Uuid;

/// Upper bound on `max_chars`; a receipt is short, and the gateway enforces the same bound.
pub const MAX_CHARS_LIMIT: usize = 4000;
/// Maximum size of one request line on the gateway socket (including the newline).
pub const MAX_REQUEST_BYTES: usize = 64 * 1024;
/// Maximum size of one response line on the gateway socket (including the newline).
pub const MAX_RESPONSE_BYTES: usize = 64 * 1024;
/// Default socket path inside the container (bind-mounted from `var/run/` on the host).
pub const DEFAULT_SOCKET: &str = "/run/neith/provider.sock";
/// Default persona fixture (`patterns/persona/neith.md`).
pub const DEFAULT_PERSONA: &str = "neith";
/// Default provider timeout (vision 3.1 / M2-03: e.g. 60 s).
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);

/// What a behaviour asks the provider to phrase.
#[derive(Debug, Clone)]
pub struct ComposeRequest {
    /// Behaviour identifier, e.g. `daily_summary` (`[a-z0-9._-]`, at most 64 bytes).
    pub behaviour: String,
    /// Persona fixture identifier, e.g. `neith` (`[a-z0-9._-]`, at most 64 bytes).
    pub persona_id: String,
    /// Facts the wording may use; never secrets. Must serialize below the request limit.
    pub facts: serde_json::Value,
    /// Maximum length of the returned text in characters (`1..=MAX_CHARS_LIMIT`).
    pub max_chars: usize,
    /// Absolute deadline; a connector returns `Timeout` rather than exceed it.
    pub deadline: Instant,
    /// Plain text (default) or a JSON object matching a schema.
    pub output: Output,
}

/// What shape the provider returns.
#[derive(Debug, Clone, Default, PartialEq)]
pub enum Output {
    /// Plain printable text in [`Composed::text`].
    #[default]
    Text,
    /// A JSON object in [`Composed::json`], validated against `schema` (an object schema; see
    /// [`schema`] for the checked subset) before it is returned.
    Json { schema: serde_json::Value },
}

impl ComposeRequest {
    /// Request with the default persona and a deadline `timeout` from now.
    pub fn new(
        behaviour: impl Into<String>,
        facts: serde_json::Value,
        max_chars: usize,
        timeout: Duration,
    ) -> Self {
        Self {
            behaviour: behaviour.into(),
            persona_id: DEFAULT_PERSONA.to_owned(),
            facts,
            max_chars,
            deadline: Instant::now() + timeout,
            output: Output::Text,
        }
    }

    /// Same request, asking for a JSON object matching `schema`.
    pub fn with_json_schema(mut self, schema: serde_json::Value) -> Self {
        self.output = Output::Json { schema };
        self
    }

    /// The schema when JSON output is requested.
    pub fn json_schema(&self) -> Option<&serde_json::Value> {
        match &self.output {
            Output::Text => None,
            Output::Json { schema } => Some(schema),
        }
    }

    /// Checks identifiers and bounds before any connector work.
    pub fn validate(&self) -> Result<(), ProviderError> {
        if !is_identifier(&self.behaviour) || !is_identifier(&self.persona_id) {
            return Err(ProviderError::new(
                ErrorKind::Protocol,
                "invalid_identifier",
            ));
        }
        if self.max_chars == 0 || self.max_chars > MAX_CHARS_LIMIT {
            return Err(ProviderError::new(ErrorKind::Protocol, "invalid_max_chars"));
        }
        if let Some(schema) = self.json_schema() {
            schema::check_schema(schema)?;
        }
        Ok(())
    }
}

/// Text produced by a provider (or by the fallback) plus its trace.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Composed {
    /// For [`Output::Text`] the text; for [`Output::Json`] the object's top-level `text` string
    /// (sanitized and bounded like any text), or empty when the schema has none.
    pub text: String,
    /// For [`Output::Json`] the validated object; `None` for text output and for every
    /// fallback, so a caller asking for JSON detects the fallback by `json.is_none()`.
    #[serde(default)]
    pub json: Option<serde_json::Value>,
    pub usage: Usage,
}

/// One provider call as traced in `provider_calls` (vision 3.10). Holds no message content.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Usage {
    /// `disabled`, `fake`, `claude-code`, `openai-compatible`, ...
    pub connector: String,
    /// Model reported by the connector, if any.
    pub model: Option<String>,
    /// Input tokens including cache reads and cache writes.
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// Cost reported by the connector, if it reports one. Subscription connectors report an
    /// API-price equivalent that is not billed per call; local servers report none.
    pub cost_usd: Option<f64>,
    pub duration_ms: u64,
    /// `ok` or `fallback_<reason>` (`unavailable`, `timeout`, `limit`, `error`, `protocol`).
    pub outcome: String,
}

impl Usage {
    /// Trace for a call that produced no usage information.
    pub fn empty(connector: &str, duration: Duration, outcome: impl Into<String>) -> Self {
        Self {
            connector: connector.to_owned(),
            model: None,
            input_tokens: 0,
            output_tokens: 0,
            cost_usd: None,
            duration_ms: duration.as_millis().min(u64::MAX as u128) as u64,
            outcome: outcome.into(),
        }
    }
}

/// Failure class; the fallback outcome is `fallback_<as_str()>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    /// Connector disabled, gateway or endpoint not reachable, not logged in, missing key.
    Unavailable,
    /// Deadline reached (client side or gateway side).
    Timeout,
    /// Plan or rate limit reported by the provider.
    Limit,
    /// Provider reported an error.
    Error,
    /// Malformed, oversized or otherwise invalid exchange.
    Protocol,
}

impl ErrorKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unavailable => "unavailable",
            Self::Timeout => "timeout",
            Self::Limit => "limit",
            Self::Error => "error",
            Self::Protocol => "protocol",
        }
    }
}

/// Connector error. `detail` is a short machine code, never message content.
#[derive(Debug, Clone, PartialEq)]
pub struct ProviderError {
    pub kind: ErrorKind,
    pub detail: String,
    /// Usage reported for the failed call (a provider error may still have cost tokens).
    pub usage: Option<Box<Usage>>,
}

impl ProviderError {
    pub fn new(kind: ErrorKind, detail: impl Into<String>) -> Self {
        Self {
            kind,
            detail: detail.into(),
            usage: None,
        }
    }

    pub fn with_usage(mut self, usage: Usage) -> Self {
        self.usage = Some(Box::new(usage));
        self
    }
}

impl fmt::Display for ProviderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "provider {}: {}", self.kind.as_str(), self.detail)
    }
}

impl std::error::Error for ProviderError {}

/// A connector. Implementations must be safe to call from the core's worker thread and must
/// return by `req.deadline` (plus a small scheduling margin).
pub trait Provider: Send + Sync {
    /// Connector name used in [`Usage::connector`].
    fn name(&self) -> &str;
    fn compose(&self, req: &ComposeRequest) -> Result<Composed, ProviderError>;
}

/// Connector that is always unavailable: the deterministic offline mode.
#[derive(Debug, Clone, Copy, Default)]
pub struct Disabled;

impl Provider for Disabled {
    fn name(&self) -> &str {
        "disabled"
    }

    fn compose(&self, _req: &ComposeRequest) -> Result<Composed, ProviderError> {
        Err(ProviderError::new(ErrorKind::Unavailable, "disabled"))
    }
}

/// Builds a connector from its configured name (`NEITH_PROVIDER`). Connectors that need more
/// configuration than a socket (`openai-compatible`) are built with [`build_connector`].
pub fn build(name: &str, socket: &Path) -> Result<Box<dyn Provider>, String> {
    build_connector(name, socket, None)
}

/// Builds a connector from its configured name. `http` carries the `[provider]` settings of
/// the `openai-compatible` connector (`base_url`, `model`, `api_key_env`, ...); it is ignored
/// by the other connectors and required by that one.
pub fn build_connector(
    name: &str,
    socket: &Path,
    http: Option<&OpenAiCompatibleConfig>,
) -> Result<Box<dyn Provider>, String> {
    match name {
        "disabled" => Ok(Box::new(Disabled)),
        "fake" => Ok(Box::new(Fake::new())),
        "claude-code" => Ok(Box::new(ClaudeCode::new(socket))),
        "openai-compatible" => match http {
            Some(config) => Ok(Box::new(OpenAiCompatible::new(config.clone())?)),
            None => Err("openai-compatible needs [provider] base_url and model".to_owned()),
        },
        _ => Err(format!("unknown provider connector: {name}")),
    }
}

/// The user prompt for a request, shared by the model connectors (the persona is the system
/// prompt). For JSON output it embeds the schema, so connectors that cannot enforce a schema
/// still instruct it; the crate validates the answer either way.
pub fn user_prompt(req: &ComposeRequest) -> String {
    let facts = serde_json::to_string_pretty(&req.facts).unwrap_or_else(|_| "null".to_owned());
    match req.json_schema() {
        None => format!(
            "Davranış: {}\nSınır: en fazla {} karakter, düz metin, markdown yok.\nBilgiler (JSON):\n{facts}\n",
            req.behaviour, req.max_chars
        ),
        Some(schema) => {
            let schema = serde_json::to_string(schema).unwrap_or_else(|_| "{}".to_owned());
            format!(
                "Davranış: {}\nÇıktı: yalnızca aşağıdaki JSON şemasına uyan tek bir JSON nesnesi; markdown, kod bloğu veya açıklama yok. \"text\" alanı en fazla {} karakter, düz metin.\nŞema:\n{schema}\nBilgiler (JSON):\n{facts}\n",
                req.behaviour, req.max_chars
            )
        }
    }
}

/// Calls `provider`; on any error returns `fallback_text` (sanitized and bounded) with outcome
/// `fallback_<reason>` and `json: None`. Never fails, so a behaviour always has something
/// deterministic to say; a JSON caller builds its own deterministic object when `json` is
/// `None`.
pub fn with_fallback(
    provider: &dyn Provider,
    req: &ComposeRequest,
    fallback_text: &str,
) -> Composed {
    let start = Instant::now();
    let result = req.validate().and_then(|()| provider.compose(req));
    match result {
        Ok(composed) => composed,
        Err(err) => {
            let outcome = format!("fallback_{}", err.kind.as_str());
            let usage = match err.usage {
                Some(mut usage) => {
                    usage.outcome = outcome;
                    *usage
                }
                None => Usage::empty(provider.name(), start.elapsed(), outcome),
            };
            let max_chars = req.max_chars.clamp(1, MAX_CHARS_LIMIT);
            Composed {
                text: sanitize_text(fallback_text, max_chars),
                json: None,
                usage,
            }
        }
    }
}

/// One traced call, ready for storage (the core's `provider_calls` table at integration).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageRecord {
    pub at: DateTime<Utc>,
    pub behaviour: String,
    pub event_id: Option<Uuid>,
    pub usage: Usage,
}

/// Destination of usage traces. The core implements it over SQLite; tests use [`MemorySink`].
pub trait UsageSink {
    fn record(&self, record: &UsageRecord) -> Result<(), Box<dyn std::error::Error + Send + Sync>>;
}

/// In-memory sink for tests and the simulator.
#[derive(Debug, Default)]
pub struct MemorySink {
    records: Mutex<Vec<UsageRecord>>,
}

impl MemorySink {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn records(&self) -> Vec<UsageRecord> {
        self.records.lock().map(|r| r.clone()).unwrap_or_default()
    }
}

impl UsageSink for MemorySink {
    fn record(&self, record: &UsageRecord) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.records
            .lock()
            .map_err(|_| "memory sink poisoned")?
            .push(record.clone());
        Ok(())
    }
}

/// Plain printable text: CRLF folded to LF, other control characters dropped, at most two
/// consecutive newlines, trimmed, and cut to `max_chars` characters.
pub fn sanitize_text(text: &str, max_chars: usize) -> String {
    let mut out = String::with_capacity(text.len().min(max_chars * 4));
    let mut newlines = 0;
    for c in text.trim().chars() {
        if c == '\n' {
            newlines += 1;
            if newlines > 2 {
                continue;
            }
        } else if c.is_control() {
            continue;
        } else {
            newlines = 0;
        }
        out.push(c);
    }
    let cut: String = out.chars().take(max_chars).collect();
    cut.trim_end().to_owned()
}

/// `[a-z0-9._-]`, 1..=64 bytes.
pub fn is_identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"._-".contains(&c))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn sanitize_bounds_and_strips_controls() {
        assert_eq!(sanitize_text("  a\r\n\u{7}b\n\n\n\nc  ", 100), "a\nb\n\nc");
        assert_eq!(sanitize_text("ğşıİĞŞabc", 4), "ğşıİ");
        assert_eq!(sanitize_text("ab   cd", 3), "ab");
    }

    #[test]
    fn identifiers() {
        assert!(is_identifier("daily_summary"));
        assert!(!is_identifier("Daily"));
        assert!(!is_identifier("../x"));
        assert!(!is_identifier(""));
    }

    #[test]
    fn disabled_falls_back() {
        let req = ComposeRequest::new("daily_summary", json!({}), 10, DEFAULT_TIMEOUT);
        let out = with_fallback(&Disabled, &req, "Günaydın. Sistem çevrimdışı.");
        assert_eq!(out.text, "Günaydın.");
        assert_eq!(out.usage.connector, "disabled");
        assert_eq!(out.usage.outcome, "fallback_unavailable");
        assert_eq!(out.usage.input_tokens, 0);
    }

    #[test]
    fn invalid_request_falls_back_without_calling() {
        let mut req = ComposeRequest::new("x", json!({}), 10, DEFAULT_TIMEOUT);
        req.persona_id = "../etc".into();
        let out = with_fallback(&Fake::new(), &req, "fb");
        assert_eq!(out.text, "fb");
        assert_eq!(out.usage.outcome, "fallback_protocol");
    }

    #[test]
    fn build_by_name() {
        let socket = Path::new(DEFAULT_SOCKET);
        assert_eq!(build("disabled", socket).unwrap().name(), "disabled");
        assert_eq!(build("fake", socket).unwrap().name(), "fake");
        assert_eq!(build("claude-code", socket).unwrap().name(), "claude-code");
        assert!(build("openai", socket).is_err());
        assert!(build("openai-compatible", socket).is_err());
        let http = OpenAiCompatibleConfig::new("http://127.0.0.1:11434/v1", "qwen3:8b");
        let built = build_connector("openai-compatible", socket, Some(&http)).unwrap();
        assert_eq!(built.name(), "openai-compatible");
    }

    #[test]
    fn json_request_validates_schema_and_prompt_embeds_it() {
        let req = ComposeRequest::new("phone_reply", json!({"k": 1}), 120, DEFAULT_TIMEOUT)
            .with_json_schema(disposition_schema(&["receipt-1"]));
        assert!(req.validate().is_ok());
        let prompt = user_prompt(&req);
        assert!(prompt.contains("\"receipt-1\""));
        assert!(prompt.contains("120 karakter"));
        let bad = ComposeRequest::new("x", json!({}), 10, DEFAULT_TIMEOUT)
            .with_json_schema(json!({"type": "string"}));
        assert_eq!(bad.validate().unwrap_err().detail, "invalid_schema");
        let out = with_fallback(&Fake::new(), &bad, "fb");
        assert_eq!((out.text.as_str(), out.json), ("fb", None));
    }

    #[test]
    fn json_fallback_has_no_object() {
        let req = ComposeRequest::new("phone_reply", json!({}), 50, DEFAULT_TIMEOUT)
            .with_json_schema(disposition_schema(&["receipt-1"]));
        let out = with_fallback(&Disabled, &req, "Duydum.");
        assert_eq!(out.text, "Duydum.");
        assert_eq!(out.json, None);
        assert_eq!(out.usage.outcome, "fallback_unavailable");
    }

    #[test]
    fn memory_sink_records() {
        let sink = MemorySink::new();
        let usage = Usage::empty("fake", Duration::from_millis(5), "ok");
        let record = UsageRecord {
            at: Utc::now(),
            behaviour: "daily_summary".into(),
            event_id: Some(Uuid::new_v4()),
            usage,
        };
        sink.record(&record).unwrap();
        assert_eq!(sink.records(), vec![record]);
    }
}
