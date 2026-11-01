//! Structured output (ADR 013): a small, connector-independent subset of JSON Schema.
//!
//! Every connector returns its JSON through [`finish_json`], so the same checks apply whatever
//! model produced the value: `type` (one name or a list), `enum`, `const`, `required`,
//! `properties`, `additionalProperties: false`, `items`, `minLength`/`maxLength`, `anyOf`/`oneOf`
//! (any branch). Other keywords are accepted and ignored. The schema itself must describe an
//! object, so that every connector can ask for it (`response_format`, CLI schema options).

use crate::{sanitize_text, ComposeRequest, Composed, ErrorKind, ProviderError, Usage};
use serde_json::{json, Map, Value};

/// Maximum serialized size of a schema (it travels inside the request).
pub const MAX_SCHEMA_BYTES: usize = 16 * 1024;
/// Maximum nesting depth checked by the validator; deeper schemas are rejected.
const MAX_DEPTH: usize = 16;

/// Checks that `schema` can be used as a request schema: an object schema, bounded in size.
pub fn check_schema(schema: &Value) -> Result<(), ProviderError> {
    let is_object = schema
        .get("type")
        .is_some_and(|t| t == "object" || t.as_array().is_some_and(|a| a == &[json!("object")]));
    let size = serde_json::to_vec(schema)
        .map(|v| v.len())
        .unwrap_or(usize::MAX);
    if !schema.is_object() || !is_object || size > MAX_SCHEMA_BYTES {
        return Err(ProviderError::new(ErrorKind::Protocol, "invalid_schema"));
    }
    Ok(())
}

/// Validates `value` against `schema`. The error is a JSON pointer-like path plus a short code
/// (`/channel: enum`), naming schema keys only, never values.
pub fn validate(value: &Value, schema: &Value) -> Result<(), String> {
    check(value, schema, "", 0)
}

fn check(value: &Value, schema: &Value, path: &str, depth: usize) -> Result<(), String> {
    let fail = |code: &str| {
        Err(format!(
            "{}: {code}",
            if path.is_empty() { "/" } else { path }
        ))
    };
    if depth > MAX_DEPTH {
        return fail("depth");
    }
    let Some(schema) = schema.as_object() else {
        // `true` or a non-object schema accepts anything; `false` accepts nothing.
        return if schema == &Value::Bool(false) {
            fail("false")
        } else {
            Ok(())
        };
    };
    for key in ["anyOf", "oneOf"] {
        if let Some(branches) = schema.get(key).and_then(Value::as_array) {
            if !branches
                .iter()
                .any(|b| check(value, b, path, depth + 1).is_ok())
            {
                return fail(key);
            }
        }
    }
    if let Some(expected) = schema.get("const") {
        if value != expected {
            return fail("const");
        }
    }
    if let Some(options) = schema.get("enum").and_then(Value::as_array) {
        if !options.contains(value) {
            return fail("enum");
        }
    }
    if let Some(types) = schema.get("type") {
        let ok = match types {
            Value::String(t) => type_matches(value, t),
            Value::Array(list) => list
                .iter()
                .filter_map(Value::as_str)
                .any(|t| type_matches(value, t)),
            _ => true,
        };
        if !ok {
            return fail("type");
        }
    }
    match value {
        Value::Object(map) => {
            if let Some(required) = schema.get("required").and_then(Value::as_array) {
                for key in required.iter().filter_map(Value::as_str) {
                    if !map.contains_key(key) {
                        return Err(format!("{path}/{key}: required"));
                    }
                }
            }
            let properties = schema.get("properties").and_then(Value::as_object);
            for (key, item) in map {
                match properties.and_then(|p| p.get(key)) {
                    Some(sub) => check(item, sub, &format!("{path}/{key}"), depth + 1)?,
                    None if schema.get("additionalProperties") == Some(&Value::Bool(false)) => {
                        return Err(format!("{path}/{key}: additional"));
                    }
                    None => {}
                }
            }
        }
        Value::Array(items) => {
            if let Some(sub) = schema.get("items") {
                for (i, item) in items.iter().enumerate() {
                    check(item, sub, &format!("{path}/{i}"), depth + 1)?;
                }
            }
        }
        Value::String(s) => {
            let chars = s.chars().count() as u64;
            if schema
                .get("minLength")
                .and_then(Value::as_u64)
                .is_some_and(|min| chars < min)
                || schema
                    .get("maxLength")
                    .and_then(Value::as_u64)
                    .is_some_and(|max| chars > max)
            {
                return fail("length");
            }
        }
        _ => {}
    }
    Ok(())
}

fn type_matches(value: &Value, name: &str) -> bool {
    match name {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "number" => value.is_number(),
        "integer" => value.is_i64() || value.is_u64(),
        "boolean" => value.is_boolean(),
        "null" => value.is_null(),
        _ => false,
    }
}

/// The deterministic example value of a schema, used by the `fake` connector: `const`, else the
/// first `enum` value, else the first `anyOf`/`oneOf` branch, else by the first listed type:
/// every declared property for objects, the shortest allowed string (`minLength` times `x`),
/// `minimum` or 0 for numbers, `false`, `[]` (or `minItems` examples), `null`.
pub fn example(schema: &Value) -> Value {
    example_at(schema, 0)
}

fn example_at(schema: &Value, depth: usize) -> Value {
    let Some(schema) = schema.as_object() else {
        return Value::Null;
    };
    if depth > MAX_DEPTH {
        return Value::Null;
    }
    if let Some(value) = schema.get("const") {
        return value.clone();
    }
    if let Some(first) = schema
        .get("enum")
        .and_then(Value::as_array)
        .and_then(|e| e.first())
    {
        return first.clone();
    }
    for key in ["anyOf", "oneOf"] {
        if let Some(first) = schema
            .get(key)
            .and_then(Value::as_array)
            .and_then(|b| b.first())
        {
            return example_at(first, depth + 1);
        }
    }
    let ty = match schema.get("type") {
        Some(Value::String(t)) => t.as_str(),
        Some(Value::Array(list)) => list.first().and_then(Value::as_str).unwrap_or("null"),
        _ if schema.contains_key("properties") => "object",
        _ => "null",
    };
    match ty {
        "object" => {
            let mut map = Map::new();
            if let Some(props) = schema.get("properties").and_then(Value::as_object) {
                for (key, sub) in props {
                    map.insert(key.clone(), example_at(sub, depth + 1));
                }
            }
            Value::Object(map)
        }
        "string" => {
            let min = schema.get("minLength").and_then(Value::as_u64).unwrap_or(0);
            Value::String("x".repeat(min.min(4000) as usize))
        }
        "integer" | "number" => schema.get("minimum").cloned().unwrap_or(json!(0)),
        "boolean" => Value::Bool(false),
        "array" => {
            let n = schema.get("minItems").and_then(Value::as_u64).unwrap_or(0);
            let item = schema.get("items").cloned().unwrap_or(Value::Null);
            Value::Array(
                (0..n.min(16))
                    .map(|_| example_at(&item, depth + 1))
                    .collect(),
            )
        }
        _ => Value::Null,
    }
}

/// Extracts one JSON object from model text: the whole text, else the content of a fenced code
/// block, else the span from the first `{` to the last `}`. A leading reasoning block
/// (`<think>…</think>`, emitted by some local models) is skipped.
pub fn parse_json_text(text: &str) -> Option<Value> {
    let text = strip_reasoning(text).trim();
    let candidates = [
        Some(text),
        fenced(text),
        text.find('{')
            .zip(text.rfind('}'))
            .filter(|(a, b)| a < b)
            .map(|(a, b)| &text[a..=b]),
    ];
    candidates.into_iter().flatten().find_map(|c| {
        serde_json::from_str::<Value>(c.trim())
            .ok()
            .filter(Value::is_object)
    })
}

fn fenced(text: &str) -> Option<&str> {
    let start = text.find("```")?;
    let rest = &text[start + 3..];
    let body_start = rest.find('\n')? + 1;
    let body = &rest[body_start..];
    Some(&body[..body.find("```")?])
}

/// Drops a leading `<think>…</think>` block (reasoning output of some local models).
pub fn strip_reasoning(text: &str) -> &str {
    let trimmed = text.trim_start();
    if let Some(rest) = trimmed.strip_prefix("<think>") {
        if let Some(end) = rest.find("</think>") {
            return &rest[end + "</think>".len()..];
        }
    }
    text
}

/// Turns a connector's JSON value into a [`Composed`] for a JSON request: a top-level string
/// `text` is sanitized and cut to `max_chars` (and becomes [`Composed::text`]); the result is
/// then validated against the schema. A violation is `ErrorKind::Protocol` (`schema_violation`)
/// with `usage` kept, so the fallback trace still shows what the call cost.
pub fn finish_json(
    req: &ComposeRequest,
    schema: &Value,
    mut value: Value,
    mut usage: Usage,
) -> Result<Composed, ProviderError> {
    let mut text = String::new();
    if let Some(Value::String(raw)) = value.get_mut("text") {
        text = sanitize_text(raw, req.max_chars);
        raw.clone_from(&text);
    }
    if validate(&value, schema).is_err() {
        usage.outcome = ErrorKind::Protocol.as_str().to_owned();
        return Err(ProviderError::new(ErrorKind::Protocol, "schema_violation").with_usage(usage));
    }
    Ok(Composed {
        text,
        json: Some(value),
        usage,
    })
}

/// The disposition schema (spec m4-batch2, interface 5) for owner phone messages: `channel` is
/// one of `channels` (the offered instrument ids) or `none`. Written in the strict subset that
/// schema-enforcing APIs accept (every property required, no additional properties); the
/// `text` bound is enforced by `max_chars`, not by `maxLength`.
pub fn disposition_schema(channels: &[&str]) -> Value {
    let mut channel_enum: Vec<Value> = channels.iter().map(|c| json!(c)).collect();
    channel_enum.push(json!("none"));
    json!({
        "type": "object",
        "properties": {
            "channel": {"type": "string", "enum": channel_enum},
            "delay": {"type": "string", "enum": ["soon", "hours", "tomorrow", "when_relevant"]},
            "register": {"type": "string", "enum": ["plain", "cryptic", "single_line"]},
            "text": {"type": "string"},
            "hook": {"anyOf": [
                {"type": "null"},
                {"type": "object",
                 "properties": {"kind": {"type": "string", "enum": ["mention_later"]}},
                 "required": ["kind"],
                 "additionalProperties": false}
            ]},
            "reason": {"type": "string"}
        },
        "required": ["channel", "delay", "register", "text", "hook", "reason"],
        "additionalProperties": false
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn disposition() -> Value {
        json!({"channel": "receipt-1", "delay": "hours", "register": "cryptic",
               "text": "Duydum.", "hook": null, "reason": "kısa"})
    }

    #[test]
    fn disposition_validates() {
        let schema = disposition_schema(&["receipt-1", "ht802-1"]);
        assert!(validate(&disposition(), &schema).is_ok());
        let mut v = disposition();
        v["hook"] = json!({"kind": "mention_later"});
        assert!(validate(&v, &schema).is_ok());
        v["channel"] = json!("none");
        assert!(validate(&v, &schema).is_ok());
    }

    #[test]
    fn violations_are_reported_by_path() {
        let schema = disposition_schema(&["receipt-1"]);
        let mut v = disposition();
        v["channel"] = json!("printer-9");
        assert_eq!(validate(&v, &schema).unwrap_err(), "/channel: enum");
        let mut v = disposition();
        v.as_object_mut().unwrap().remove("delay");
        assert_eq!(validate(&v, &schema).unwrap_err(), "/delay: required");
        let mut v = disposition();
        v["hook"] = json!({"kind": "later"});
        assert_eq!(validate(&v, &schema).unwrap_err(), "/hook: anyOf");
        let mut v = disposition();
        v["extra"] = json!(1);
        assert_eq!(validate(&v, &schema).unwrap_err(), "/extra: additional");
        assert_eq!(validate(&json!([]), &schema).unwrap_err(), "/: type");
    }

    #[test]
    fn example_follows_schema() {
        let schema = disposition_schema(&["receipt-1"]);
        let v = example(&schema);
        assert_eq!(
            v,
            json!({"channel": "receipt-1", "delay": "soon", "register": "plain", "text": "",
                   "hook": null, "reason": ""})
        );
        assert!(validate(&v, &schema).is_ok());
        let s = json!({"type": "object", "properties": {
            "n": {"type": "integer", "minimum": 3}, "s": {"type": "string", "minLength": 2},
            "a": {"type": "array", "items": {"type": "boolean"}, "minItems": 1}},
            "required": ["n", "s", "a"]});
        assert_eq!(example(&s), json!({"n": 3, "s": "xx", "a": [false]}));
    }

    #[test]
    fn schema_must_describe_an_object() {
        assert!(check_schema(&disposition_schema(&[])).is_ok());
        assert!(check_schema(&json!({"type": "string"})).is_err());
        assert!(check_schema(&json!("object")).is_err());
        let huge = json!({"type": "object", "description": "x".repeat(MAX_SCHEMA_BYTES)});
        assert!(check_schema(&huge).is_err());
    }

    #[test]
    fn json_is_found_in_model_text() {
        let want = json!({"a": 1});
        assert_eq!(parse_json_text("{\"a\": 1}"), Some(want.clone()));
        assert_eq!(
            parse_json_text("```json\n{\"a\": 1}\n```"),
            Some(want.clone())
        );
        assert_eq!(
            parse_json_text("<think>hmm {x}</think>\nİşte: {\"a\": 1} tamam"),
            Some(want)
        );
        assert_eq!(parse_json_text("[1, 2]"), None);
        assert_eq!(parse_json_text("yok"), None);
    }
}
