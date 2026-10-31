use crate::{sanitize_text, ComposeRequest, Composed, ErrorKind, Provider, ProviderError, Usage};
use std::time::Duration;

/// Deterministic connector for tests and the accelerated simulation: the text is a pure
/// function of the behaviour and the facts, and usage is derived from sizes. It can also be
/// built to fail with a fixed [`ErrorKind`], to exercise fallback paths (provider outages).
#[derive(Debug, Clone, Default)]
pub struct Fake {
    fail: Option<ErrorKind>,
}

impl Fake {
    pub fn new() -> Self {
        Self { fail: None }
    }

    /// A fake that always fails with `kind` (and reports a zero-token usage for it).
    pub fn failing(kind: ErrorKind) -> Self {
        Self { fail: Some(kind) }
    }

    /// The deterministic text for `req` (before the length bound).
    pub fn render(req: &ComposeRequest) -> String {
        let facts = match &req.facts {
            serde_json::Value::Object(map) => map
                .iter()
                .map(|(k, v)| format!("{k}={}", scalar(v)))
                .collect::<Vec<_>>()
                .join(", "),
            serde_json::Value::Null => String::new(),
            other => scalar(other),
        };
        if facts.is_empty() {
            req.behaviour.clone()
        } else {
            format!("{}: {facts}", req.behaviour)
        }
    }
}

fn scalar(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

impl Provider for Fake {
    fn name(&self) -> &str {
        "fake"
    }

    fn compose(&self, req: &ComposeRequest) -> Result<Composed, ProviderError> {
        req.validate()?;
        if let Some(kind) = self.fail {
            let usage = Usage::empty("fake", Duration::ZERO, kind.as_str());
            return Err(ProviderError::new(kind, "fake_failure").with_usage(usage));
        }
        let text = sanitize_text(&Self::render(req), req.max_chars);
        let input = req.facts.to_string().len() as u64;
        Ok(Composed {
            usage: Usage {
                connector: "fake".into(),
                model: Some("fake".into()),
                input_tokens: input.div_ceil(4),
                output_tokens: (text.len() as u64).div_ceil(4),
                cost_usd: Some(0.0),
                duration_ms: 0,
                outcome: "ok".into(),
            },
            text,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{with_fallback, DEFAULT_TIMEOUT};
    use serde_json::json;

    #[test]
    fn deterministic_text_from_facts() {
        let req = ComposeRequest::new(
            "daily_summary",
            json!({"tarih": "2026-10-31", "hava": "açık", "sicaklik": 14}),
            200,
            DEFAULT_TIMEOUT,
        );
        let a = Fake::new().compose(&req).unwrap();
        let b = Fake::new().compose(&req).unwrap();
        assert_eq!(a, b);
        assert_eq!(
            a.text,
            "daily_summary: hava=açık, sicaklik=14, tarih=2026-10-31"
        );
        assert_eq!(a.usage.outcome, "ok");
        assert_eq!(a.usage.connector, "fake");
    }

    #[test]
    fn bounded_by_max_chars() {
        let req = ComposeRequest::new("x", json!({"a": "b".repeat(50)}), 8, DEFAULT_TIMEOUT);
        assert_eq!(Fake::new().compose(&req).unwrap().text.chars().count(), 8);
    }

    #[test]
    fn failing_fake_falls_back_with_reason() {
        let req = ComposeRequest::new("x", json!({}), 50, DEFAULT_TIMEOUT);
        for kind in [ErrorKind::Timeout, ErrorKind::Limit, ErrorKind::Unavailable] {
            let out = with_fallback(&Fake::failing(kind), &req, "Yedek metin.");
            assert_eq!(out.text, "Yedek metin.");
            assert_eq!(out.usage.outcome, format!("fallback_{}", kind.as_str()));
            assert_eq!(out.usage.connector, "fake");
        }
    }
}
