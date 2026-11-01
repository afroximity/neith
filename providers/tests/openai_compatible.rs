//! `openai-compatible` connector against a fake HTTP server on 127.0.0.1 (no network, no key,
//! no real endpoint). The same tests stand for hosted APIs, routers and local servers: they
//! differ only in `base_url`, `model` and whether a key is sent.

use neith_providers::{
    disposition_schema, with_fallback, ComposeRequest, ErrorKind, OpenAiCompatible,
    OpenAiCompatibleConfig, Provider, ResponseFormat,
};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

/// One captured HTTP request.
struct Captured {
    request_line: String,
    headers: Vec<(String, String)>,
    body: Value,
}

impl Captured {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

struct Server {
    base_url: String,
    requests: mpsc::Receiver<Captured>,
}

/// Serves one request with `status` and `body` after `delay`.
fn serve(status: u16, body: Value, delay: Duration) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut request_line = String::new();
        reader.read_line(&mut request_line).unwrap();
        let mut headers = Vec::new();
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            if line == "\r\n" || line.is_empty() {
                break;
            }
            if let Some((k, v)) = line.trim_end().split_once(':') {
                headers.push((k.trim().to_owned(), v.trim().to_owned()));
            }
        }
        let length: usize = headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
            .map(|(_, v)| v.parse().unwrap())
            .unwrap_or(0);
        let mut raw = vec![0; length];
        reader.read_exact(&mut raw).unwrap();
        let _ = tx.send(Captured {
            request_line: request_line.trim_end().to_owned(),
            headers,
            body: serde_json::from_slice(&raw).unwrap_or(Value::Null),
        });
        thread::sleep(delay);
        let payload = body.to_string();
        let response = format!(
            "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
            payload.len()
        );
        let _ = stream.write_all(response.as_bytes());
    });
    Server {
        base_url,
        requests: rx,
    }
}

fn persona_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../patterns/persona")
}

fn connector(
    server: &Server,
    configure: impl FnOnce(&mut OpenAiCompatibleConfig),
) -> OpenAiCompatible {
    let mut config = OpenAiCompatibleConfig::new(&server.base_url, "local-model");
    config.persona_dir = persona_dir();
    configure(&mut config);
    OpenAiCompatible::new(config).unwrap()
}

fn completion(content: &str) -> Value {
    json!({
        "id": "cmpl-1", "object": "chat.completion", "model": "served-model",
        "choices": [{"index": 0, "finish_reason": "stop",
                     "message": {"role": "assistant", "content": content}}],
        "usage": {"prompt_tokens": 812, "completion_tokens": 21, "total_tokens": 833,
                  "cost": 0.00042}
    })
}

fn text_request() -> ComposeRequest {
    ComposeRequest::new(
        "daily_summary",
        json!({"tarih": "2026-11-01", "hava": "sisli"}),
        40,
        Duration::from_secs(10),
    )
}

fn phone_request() -> ComposeRequest {
    ComposeRequest::new(
        "phone_reply",
        json!({"transcript": "kapıyı kilitledim mi", "keys": "9"}),
        60,
        Duration::from_secs(10),
    )
    .with_json_schema(disposition_schema(&["receipt-1", "ht802-1"]))
}

fn disposition() -> Value {
    json!({"channel": "receipt-1", "delay": "hours", "register": "cryptic",
           "text": "Kilit döndü. Sen dönmedin.", "hook": null, "reason": "soru, acil değil"})
}

#[test]
fn text_completion_is_sanitized_and_traced() {
    let server = serve(
        200,
        completion("<think>plan</think>\nSisli bir pazar.\u{7} Dışarıda kimse yok, sokak lambaları hâlâ yanık."),
        Duration::ZERO,
    );
    let out = connector(&server, |_| {}).compose(&text_request()).unwrap();
    assert_eq!(out.text, "Sisli bir pazar. Dışarıda kimse yok, sok");
    assert_eq!(out.json, None);
    assert_eq!(out.usage.connector, "openai-compatible");
    assert_eq!(out.usage.model.as_deref(), Some("served-model"));
    assert_eq!((out.usage.input_tokens, out.usage.output_tokens), (812, 21));
    assert_eq!(out.usage.cost_usd, Some(0.00042));
    assert_eq!(out.usage.outcome, "ok");

    let sent = server.requests.recv().unwrap();
    assert_eq!(sent.request_line, "POST /v1/chat/completions HTTP/1.1");
    assert_eq!(sent.header("authorization"), None);
    assert_eq!(sent.body["model"], "local-model");
    assert_eq!(sent.body["stream"], false);
    assert!(sent.body.get("response_format").is_none());
    let messages = sent.body["messages"].as_array().unwrap();
    assert_eq!(messages[0]["role"], "system");
    assert!(messages[0]["content"].as_str().unwrap().contains("Neith"));
    assert_eq!(messages[1]["role"], "user");
    assert!(messages[1]["content"]
        .as_str()
        .unwrap()
        .contains("daily_summary"));
}

#[test]
fn json_schema_request_returns_validated_disposition() {
    let server = serve(200, completion(&disposition().to_string()), Duration::ZERO);
    let provider = connector(&server, |c| c.max_tokens = Some(512));
    let out = provider.compose(&phone_request()).unwrap();
    assert_eq!(out.json, Some(disposition()));
    assert_eq!(out.text, "Kilit döndü. Sen dönmedin.");

    let sent = server.requests.recv().unwrap();
    let format = &sent.body["response_format"];
    assert_eq!(format["type"], "json_schema");
    assert_eq!(format["json_schema"]["name"], "phone_reply");
    assert_eq!(format["json_schema"]["strict"], false);
    assert_eq!(
        format["json_schema"]["schema"],
        disposition_schema(&["receipt-1", "ht802-1"])
    );
    assert_eq!(sent.body["max_tokens"], 512);
    // The schema is also instructed, for endpoints that ignore `response_format`.
    assert!(sent.body["messages"][1]["content"]
        .as_str()
        .unwrap()
        .contains("\"when_relevant\""));
}

#[test]
fn json_object_and_instruct_only_modes() {
    let fenced = format!("Tamam:\n```json\n{}\n```", disposition());
    let server = serve(200, completion(&fenced), Duration::ZERO);
    let out = connector(&server, |c| c.response_format = ResponseFormat::JsonObject)
        .compose(&phone_request())
        .unwrap();
    assert_eq!(out.json, Some(disposition()));
    let sent = server.requests.recv().unwrap();
    assert_eq!(sent.body["response_format"], json!({"type": "json_object"}));

    let server = serve(200, completion(&disposition().to_string()), Duration::ZERO);
    connector(&server, |c| c.response_format = ResponseFormat::None)
        .compose(&phone_request())
        .unwrap();
    let sent = server.requests.recv().unwrap();
    assert!(sent.body.get("response_format").is_none());
}

#[test]
fn schema_violation_is_protocol_and_falls_back() {
    let mut bad = disposition();
    bad["channel"] = json!("printer-9");
    let server = serve(200, completion(&bad.to_string()), Duration::ZERO);
    let provider = connector(&server, |_| {});
    let out = with_fallback(&provider, &phone_request(), "Duydum.");
    assert_eq!(out.text, "Duydum.");
    assert_eq!(out.json, None);
    assert_eq!(out.usage.outcome, "fallback_protocol");
    // The call's tokens stay in the trace.
    assert_eq!(out.usage.input_tokens, 812);

    let server = serve(200, completion("Bunu JSON olarak veremem."), Duration::ZERO);
    let err = connector(&server, |_| {})
        .compose(&phone_request())
        .unwrap_err();
    assert_eq!(
        (err.kind, err.detail.as_str()),
        (ErrorKind::Protocol, "no_json")
    );
}

#[test]
fn api_key_comes_from_the_named_env_variable() {
    let var = "NEITH_TEST_OPENAI_COMPATIBLE_KEY";
    std::env::set_var(var, "sk-test-123");
    let server = serve(200, completion("Tamam."), Duration::ZERO);
    connector(&server, |c| c.api_key_env = Some(var.into()))
        .compose(&text_request())
        .unwrap();
    let sent = server.requests.recv().unwrap();
    assert_eq!(sent.header("authorization"), Some("Bearer sk-test-123"));

    let missing = connector(&server, |c| {
        c.api_key_env = Some("NEITH_TEST_UNSET_KEY_VAR".into())
    });
    let err = missing.compose(&text_request()).unwrap_err();
    assert_eq!(
        (err.kind, err.detail.as_str()),
        (ErrorKind::Unavailable, "missing_api_key")
    );
    assert!(!format!("{err} {missing:?}").contains("sk-test-123"));
}

#[test]
fn http_errors_map_to_kinds() {
    for (status, kind) in [
        (401, ErrorKind::Unavailable),
        (429, ErrorKind::Limit),
        (500, ErrorKind::Error),
        (503, ErrorKind::Unavailable),
    ] {
        let server = serve(status, json!({"error": {"message": "x"}}), Duration::ZERO);
        let out = with_fallback(&connector(&server, |_| {}), &text_request(), "Yedek.");
        assert_eq!(out.text, "Yedek.");
        assert_eq!(out.usage.outcome, format!("fallback_{}", kind.as_str()));
        assert_eq!(out.usage.connector, "openai-compatible");
    }
    // Some routers answer 200 with an error object.
    let server = serve(
        200,
        json!({"error": {"code": 429, "message": "x"}}),
        Duration::ZERO,
    );
    let err = connector(&server, |_| {})
        .compose(&text_request())
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Limit);
}

#[test]
fn slow_endpoint_times_out_by_deadline() {
    let server = serve(200, completion("geç"), Duration::from_secs(3));
    let req = ComposeRequest::new("x", json!({}), 20, Duration::from_millis(800));
    let start = Instant::now();
    let out = with_fallback(&connector(&server, |_| {}), &req, "Yedek.");
    assert_eq!(out.usage.outcome, "fallback_timeout");
    assert!(start.elapsed() < Duration::from_millis(2000));
}

#[test]
fn unreachable_endpoint_is_unavailable() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    drop(listener);
    let mut config = OpenAiCompatibleConfig::new(base_url, "m");
    config.persona_dir = persona_dir();
    let out = with_fallback(
        &OpenAiCompatible::new(config).unwrap(),
        &text_request(),
        "Yedek.",
    );
    assert_eq!(out.usage.outcome, "fallback_unavailable");
}

#[test]
fn malformed_and_empty_answers_are_protocol_errors() {
    let server = serve(200, json!("not an object"), Duration::ZERO);
    let provider = connector(&server, |_| {});
    let out = with_fallback(&provider, &text_request(), "Yedek.");
    assert_eq!(out.usage.outcome, "fallback_protocol");

    let server = serve(200, completion(" \u{7} "), Duration::ZERO);
    let err = connector(&server, |_| {})
        .compose(&text_request())
        .unwrap_err();
    assert_eq!(err.detail, "empty_text");
}

#[test]
fn unknown_persona_never_calls_the_endpoint() {
    let server = serve(200, completion("x"), Duration::ZERO);
    let mut req = text_request();
    req.persona_id = "missing-persona".into();
    let err = connector(&server, |_| {}).compose(&req).unwrap_err();
    assert_eq!(err.detail, "unknown_persona");
    assert!(server.requests.try_recv().is_err());
}
