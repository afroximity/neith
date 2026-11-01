//! Structured model output for the phone disposition (spec interface 4).
//!
//! INTEGRATION SHIM (agent C2, phone batch 2). Agent P adds `Output::Json {
//! schema }` to `ComposeRequest`, `Composed.json` (validated against the
//! schema's required keys and enums) and `Fake::with_json` to `neith-providers`
//! in parallel. Until that lands this module emulates the interface on top of
//! the text-only API: the connector's text is parsed as a JSON object and
//! validated here; the plain `fake` connector (whose text is not JSON) gets the
//! deterministic schema value P specifies (first enum value, shortest strings).
//!
//! The integrator swaps it as follows and then deletes the rest of this file:
//! - `compose_json`: set `req.output = Output::Json { schema: schema.clone() }`,
//!   call `provider.compose(&req)`, return `(composed.json, composed.usage)`
//!   (missing `json` → `ErrorKind::Protocol`).
//! - `FakeJson::new(value)` → `neith_providers::Fake::with_json(value)` in
//!   `core/tests/inbound.rs` and in `machinectl` (none there today).
//!
//! Core still re-checks every field it uses (the channel against the offered
//! list, the text length), so the swap changes no behaviour.
use neith_providers::{ComposeRequest, ErrorKind, Provider, ProviderError, Usage};
use serde_json::{json, Map, Value};
use std::time::Duration;

/// Asks `provider` for a JSON object matching `schema` (SHIM, see module docs).
pub fn compose_json(
    provider: &dyn Provider,
    req: &ComposeRequest,
    schema: &Value,
) -> Result<(Value, Usage), ProviderError> {
    req.validate()?;
    let composed = provider.compose(req)?;
    let value = match serde_json::from_str::<Value>(composed.text.trim()) {
        Ok(v) if v.is_object() => v,
        _ if provider.name() == "fake" => schema_default(schema),
        _ => {
            return Err(
                ProviderError::new(ErrorKind::Protocol, "invalid_json").with_usage(composed.usage)
            )
        }
    };
    if let Err(e) = validate(schema, &value) {
        return Err(e.with_usage(composed.usage));
    }
    Ok((value, composed.usage))
}

/// Required keys present, enum values respected, `string` types (SHIM).
pub fn validate(schema: &Value, value: &Value) -> Result<(), ProviderError> {
    let bad = |detail: &str| Err(ProviderError::new(ErrorKind::Protocol, detail));
    let Some(object) = value.as_object() else {
        return bad("schema_not_object");
    };
    for key in schema["required"].as_array().into_iter().flatten() {
        if !key.as_str().is_some_and(|k| object.contains_key(k)) {
            return bad("schema_missing_key");
        }
    }
    let Some(properties) = schema["properties"].as_object() else {
        return Ok(());
    };
    for (key, rule) in properties {
        let Some(v) = object.get(key) else { continue };
        if let Some(allowed) = rule["enum"].as_array() {
            if !allowed.contains(v) {
                return bad("schema_enum");
            }
        }
        if rule["type"] == "string" && !v.is_string() {
            return bad("schema_type");
        }
    }
    Ok(())
}

/// The deterministic value plain `Fake` returns for a schema: first enum
/// value, empty strings, `null` where allowed, otherwise empty objects.
pub fn schema_default(schema: &Value) -> Value {
    let mut out = Map::new();
    for (key, rule) in schema["properties"].as_object().into_iter().flatten() {
        let types: Vec<&str> = match &rule["type"] {
            Value::String(t) => vec![t.as_str()],
            Value::Array(ts) => ts.iter().filter_map(Value::as_str).collect(),
            _ => Vec::new(),
        };
        let v = if let Some(first) = rule["enum"].as_array().and_then(|e| e.first()) {
            first.clone()
        } else if types.contains(&"null") {
            Value::Null
        } else if types.contains(&"string") {
            json!("")
        } else {
            json!({})
        };
        out.insert(key.clone(), v);
    }
    Value::Object(out)
}

/// Test connector returning a canned JSON value (SHIM for `Fake::with_json`).
/// Reports itself as `fake`.
#[derive(Debug, Clone)]
pub struct FakeJson {
    value: Value,
}
impl FakeJson {
    pub fn new(value: Value) -> Self {
        Self { value }
    }
}
impl Provider for FakeJson {
    fn name(&self) -> &str {
        "fake"
    }
    fn compose(&self, req: &ComposeRequest) -> Result<neith_providers::Composed, ProviderError> {
        req.validate()?;
        let text = self.value.to_string();
        Ok(neith_providers::Composed {
            usage: Usage {
                connector: "fake".into(),
                model: Some("fake".into()),
                input_tokens: (req.facts.to_string().len() as u64).div_ceil(4),
                output_tokens: (text.len() as u64).div_ceil(4),
                cost_usd: Some(0.0),
                duration_ms: Duration::ZERO.as_millis() as u64,
                outcome: "ok".into(),
            },
            text,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use neith_providers::{Disabled, Fake};
    fn schema() -> Value {
        json!({"type":"object","required":["channel","delay","hook","text"],
               "properties":{"channel":{"type":"string","enum":["printer-1","none"]},
                             "delay":{"type":"string","enum":["soon","hours"]},
                             "hook":{"type":["object","null"]},
                             "text":{"type":"string"}}})
    }
    fn req() -> ComposeRequest {
        ComposeRequest::new("phone_disposition", json!({}), 100, Duration::from_secs(5))
    }
    #[test]
    fn fake_defaults_canned_values_and_validation() {
        let (v, usage) = compose_json(&Fake::new(), &req(), &schema()).unwrap();
        assert_eq!(
            v,
            json!({"channel":"printer-1","delay":"soon","hook":null,"text":""})
        );
        assert_eq!(usage.outcome, "ok");
        let canned = json!({"channel":"none","delay":"hours","hook":null,"text":"x"});
        let (v, _) = compose_json(&FakeJson::new(canned.clone()), &req(), &schema()).unwrap();
        assert_eq!(v, canned);
        for bad in [
            json!({"channel":"phone-9","delay":"soon","hook":null,"text":""}),
            json!({"channel":"none","delay":"soon","hook":null}),
            json!({"channel":"none","delay":"soon","hook":null,"text":5}),
        ] {
            let e = compose_json(&FakeJson::new(bad), &req(), &schema()).unwrap_err();
            assert_eq!(e.kind, ErrorKind::Protocol);
            assert!(e.usage.is_some());
        }
        assert_eq!(
            compose_json(&Disabled, &req(), &schema()).unwrap_err().kind,
            ErrorKind::Unavailable
        );
    }
}
