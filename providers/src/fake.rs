use crate::schema::{example, finish_json};
use crate::{sanitize_text, ComposeRequest, Composed, ErrorKind, Provider, ProviderError, Usage};
use std::time::Duration;

/// Deterministic connector for tests and the accelerated simulation: the text is a pure
/// function of the behaviour and the facts, and usage is derived from sizes. For JSON requests
/// it returns [`crate::schema::example`] of the schema, or the canned value of
/// [`Fake::with_json`]; either is validated like any connector's answer. It can also be built
/// to fail with a fixed [`ErrorKind`], to exercise fallback paths (provider outages).
#[derive(Debug, Clone, Default)]
pub struct Fake {
    fail: Option<ErrorKind>,
    json: Option<serde_json::Value>,
}

impl Fake {
    pub fn new() -> Self {
        Self::default()
    }

    /// A fake that always fails with `kind` (and reports a zero-token usage for it).
    pub fn failing(kind: ErrorKind) -> Self {
        Self {
            fail: Some(kind),
            json: None,
        }
    }

    /// A fake that answers every JSON request with `value` (validated against the request's
    /// schema, so an invalid canned value exercises the `schema_violation` path). Text requests
    /// are answered as by [`Fake::new`].
    pub fn with_json(value: serde_json::Value) -> Self {
        Self {
            fail: None,
            json: Some(value),
        }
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

fn usage(input_bytes: usize, output_bytes: usize) -> Usage {
    Usage {
        connector: "fake".into(),
        model: Some("fake".into()),
        input_tokens: (input_bytes as u64).div_ceil(4),
        output_tokens: (output_bytes as u64).div_ceil(4),
        cost_usd: Some(0.0),
        duration_ms: 0,
        outcome: "ok".into(),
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
        let input = req.facts.to_string().len();
        if let Some(schema) = req.json_schema() {
            let value = self.json.clone().unwrap_or_else(|| example(schema));
            let usage = usage(input, value.to_string().len());
            return finish_json(req, schema, value, usage);
        }
        let text = sanitize_text(&Self::render(req), req.max_chars);
        Ok(Composed {
            usage: usage(input, text.len()),
            text,
            json: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{disposition_schema, with_fallback, DEFAULT_TIMEOUT};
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
        assert_eq!(a.json, None);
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

    fn phone_request(max_chars: usize) -> ComposeRequest {
        ComposeRequest::new(
            "phone_reply",
            json!({"keys": "9"}),
            max_chars,
            DEFAULT_TIMEOUT,
        )
        .with_json_schema(disposition_schema(&["receipt-1", "ht802-1"]))
    }

    #[test]
    fn plain_fake_derives_json_from_schema() {
        let out = Fake::new().compose(&phone_request(80)).unwrap();
        assert_eq!(
            out.json,
            Some(
                json!({"channel": "receipt-1", "delay": "soon", "register": "plain",
                        "text": "", "hook": null, "reason": ""})
            )
        );
        assert_eq!(out.text, "");
        assert_eq!(out, Fake::new().compose(&phone_request(80)).unwrap());
    }

    #[test]
    fn canned_json_is_bounded_and_validated() {
        let value = json!({"channel": "ht802-1", "delay": "tomorrow", "register": "cryptic",
                           "text": "  Kapı hâlâ\u{7} açık mı?  ", "hook": {"kind": "mention_later"},
                           "reason": "soru"});
        let out = Fake::with_json(value).compose(&phone_request(9)).unwrap();
        assert_eq!(out.text, "Kapı hâlâ");
        let json = out.json.unwrap();
        assert_eq!(json["text"], "Kapı hâlâ");
        assert_eq!(json["channel"], "ht802-1");

        let invalid = json!({"channel": "fax-1", "delay": "soon", "register": "plain",
                             "text": "x", "hook": null, "reason": ""});
        let err = Fake::with_json(invalid.clone())
            .compose(&phone_request(80))
            .unwrap_err();
        assert_eq!(
            (err.kind, err.detail.as_str()),
            (ErrorKind::Protocol, "schema_violation")
        );
        let out = with_fallback(&Fake::with_json(invalid), &phone_request(80), "Duydum.");
        assert_eq!((out.text.as_str(), out.json), ("Duydum.", None));
        assert_eq!(out.usage.outcome, "fallback_protocol");
    }

    #[test]
    fn with_json_answers_text_requests_as_text() {
        let req = ComposeRequest::new("x", json!({}), 50, DEFAULT_TIMEOUT);
        let out = Fake::with_json(json!({"a": 1})).compose(&req).unwrap();
        assert_eq!((out.text.as_str(), out.json), ("x", None));
    }
}
