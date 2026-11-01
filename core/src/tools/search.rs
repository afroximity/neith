//! `web_search` and `fetch_page` (spec interface 3): clients of the search
//! service on `[tools] search_socket`. The service owns backends, SSRF guards
//! and robots; core only bounds what goes in and what comes back.
use super::sock::{self, cut, Service};
use crate::config::ToolSettings;
use serde_json::{json, Value};
use std::time::Duration;

/// Most search results handed to the model.
const MAX_RESULTS: u64 = 8;
/// Longest page text requested from the service.
const MAX_PAGE_CHARS: u64 = 3500;

pub fn search_args() -> Value {
    json!({"type": "object", "additionalProperties": false, "required": ["q"],
           "properties": {"q": {"type": "string", "minLength": 1, "maxLength": 200},
                          "n": {"type": "integer"}}})
}
pub fn fetch_args() -> Value {
    json!({"type": "object", "additionalProperties": false, "required": ["url"],
           "properties": {"url": {"type": "string", "minLength": 8, "maxLength": 2000},
                          "max_chars": {"type": "integer"}}})
}

/// `(result, outcome code)`.
pub fn web_search(settings: &ToolSettings, args: &Value, timeout: Duration) -> (Value, String) {
    let q = args["q"].as_str().unwrap_or("").trim();
    if q.is_empty() {
        return (
            json!({"ok": false, "error": "invalid_args"}),
            "invalid_args".into(),
        );
    }
    let n = args["n"].as_u64().unwrap_or(5).clamp(1, MAX_RESULTS);
    let request = json!({"op": "search", "q": q, "n": n, "lang": settings.search_lang});
    match sock::exchange(&settings.search_socket, Service::Search, &request, timeout) {
        Err(code) => (json!({"ok": false, "error": code}), code.into()),
        Ok(r) if r["ok"] != true => {
            let code = sock::error_code(&r);
            (json!({"ok": false, "error": code}), code)
        }
        Ok(r) => {
            let results: Vec<Value> = r["results"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default()
                .iter()
                .take(n as usize)
                .map(|i| {
                    json!({"title": cut(i["title"].as_str().unwrap_or(""), 200),
                           "url": cut(i["url"].as_str().unwrap_or(""), 500),
                           "snippet": cut(i["snippet"].as_str().unwrap_or(""), 400)})
                })
                .collect();
            (json!({"ok": true, "results": results}), "ok".into())
        }
    }
}

/// Whether `url` is an http(s) URL without whitespace (the service applies
/// the real guard: resolution, private and LAN ranges, robots).
fn plausible_url(url: &str) -> bool {
    (url.starts_with("http://") || url.starts_with("https://"))
        && url.len() <= 2000
        && !url.chars().any(|c| c.is_whitespace() || c.is_control())
}

pub fn fetch_page(settings: &ToolSettings, args: &Value, timeout: Duration) -> (Value, String) {
    let url = args["url"].as_str().unwrap_or("");
    if !plausible_url(url) {
        return (
            json!({"ok": false, "error": "invalid_url"}),
            "invalid_url".into(),
        );
    }
    let max = args["max_chars"]
        .as_u64()
        .unwrap_or(3000)
        .clamp(200, MAX_PAGE_CHARS);
    let request = json!({"op": "fetch", "url": url, "max_chars": max});
    match sock::exchange(&settings.search_socket, Service::Search, &request, timeout) {
        Err(code) => (json!({"ok": false, "error": code}), code.into()),
        Ok(r) if r["ok"] != true => {
            let code = sock::error_code(&r);
            (json!({"ok": false, "error": code}), code)
        }
        Ok(r) => (
            json!({"ok": true, "url": cut(r["url"].as_str().unwrap_or(url), 500),
                   "title": cut(r["title"].as_str().unwrap_or(""), 200),
                   "text": cut(r["text"].as_str().unwrap_or(""), max as usize),
                   "fetched_at": r["fetched_at"].as_str().map(|s| cut(s, 40))}),
            "ok".into(),
        ),
    }
}
