//! `ClaudeCode` client against a fake gateway socket (no CLI, no network).

use neith_providers::{
    disposition_schema, with_fallback, ClaudeCode, ComposeRequest, ErrorKind, GatewayRequest,
    MemorySink, Provider, UsageRecord, UsageSink, MAX_RESPONSE_BYTES,
};
use serde_json::json;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

struct Server {
    dir: PathBuf,
    socket: PathBuf,
    requests: mpsc::Receiver<GatewayRequest>,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Serves one connection: reads the request line, then lets `reply` write whatever it wants.
fn serve(reply: impl FnOnce(&GatewayRequest, &mut UnixStream) + Send + 'static) -> Server {
    let dir = std::env::temp_dir().join(format!("neith-prov-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let socket = dir.join("provider.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut line = String::new();
        BufReader::new(stream.try_clone().unwrap())
            .read_line(&mut line)
            .unwrap();
        let req: GatewayRequest = serde_json::from_str(&line).unwrap();
        reply(&req, &mut stream);
        let _ = tx.send(req);
    });
    Server {
        dir,
        socket,
        requests: rx,
    }
}

fn respond(stream: &mut UnixStream, value: serde_json::Value) {
    let mut line = serde_json::to_vec(&value).unwrap();
    line.push(b'\n');
    let _ = stream.write_all(&line);
}

fn request(timeout: Duration) -> ComposeRequest {
    ComposeRequest::new(
        "daily_summary",
        json!({"tarih": "2026-10-31", "hava": "açık"}),
        40,
        timeout,
    )
}

#[test]
fn ok_response_is_sanitized_and_traced() {
    let server = serve(|req, stream| {
        respond(
            stream,
            json!({
                "id": req.id, "ok": true,
                "text": "Bugün 31 Ekim.\u{7} Hava açık, ılık; şemsiye gereksiz, keyifli bir gün.",
                "usage": {"model": "claude-test", "input_tokens": 1200, "output_tokens": 30,
                          "cost_usd": 0.0123, "duration_ms": 2100},
                "error": null
            }),
        );
    });
    let provider = ClaudeCode::new(&server.socket);
    let out = provider.compose(&request(Duration::from_secs(10))).unwrap();
    // 40 characters end in a space, which the trim removes.
    assert_eq!(out.text, "Bugün 31 Ekim. Hava açık, ılık; şemsiye");
    assert_eq!(out.usage.connector, "claude-code");
    assert_eq!(out.usage.model.as_deref(), Some("claude-test"));
    assert_eq!(
        (out.usage.input_tokens, out.usage.output_tokens),
        (1200, 30)
    );
    assert_eq!(out.usage.cost_usd, Some(0.0123));
    assert_eq!(out.usage.outcome, "ok");

    let sent = server.requests.recv().unwrap();
    assert_eq!(sent.persona, "neith");
    assert_eq!(sent.max_chars, 40);
    assert!(sent.prompt.contains("daily_summary"));
    assert!(sent.prompt.contains("\"hava\": \"açık\""));
    assert!(sent.timeout_ms >= 1000 && sent.timeout_ms < 10_000);

    let sink = MemorySink::new();
    sink.record(&UsageRecord {
        at: chrono::Utc::now(),
        behaviour: "daily_summary".into(),
        event_id: None,
        usage: out.usage.clone(),
    })
    .unwrap();
    assert_eq!(sink.records()[0].usage, out.usage);
}

#[test]
fn gateway_error_maps_kind_and_keeps_usage() {
    let server = serve(|req, stream| {
        respond(
            stream,
            json!({"id": req.id, "ok": false, "text": null, "error": "limit",
                   "usage": {"model": "claude-test", "input_tokens": 10, "output_tokens": 0,
                             "cost_usd": 0.001, "duration_ms": 50}}),
        );
    });
    let provider = ClaudeCode::new(&server.socket);
    let err = provider
        .compose(&request(Duration::from_secs(10)))
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Limit);
    assert_eq!(err.detail, "limit");
    assert_eq!(err.usage.as_ref().unwrap().input_tokens, 10);
}

#[test]
fn gateway_error_falls_back_with_traced_cost() {
    let server = serve(|req, stream| {
        respond(
            stream,
            json!({"id": req.id, "ok": false, "error": "error",
                   "usage": {"input_tokens": 7, "cost_usd": 0.002}}),
        );
    });
    let provider = ClaudeCode::new(&server.socket);
    let out = with_fallback(&provider, &request(Duration::from_secs(10)), "Günaydın.");
    assert_eq!(out.text, "Günaydın.");
    assert_eq!(out.usage.outcome, "fallback_error");
    assert_eq!(out.usage.input_tokens, 7);
    assert_eq!(out.usage.cost_usd, Some(0.002));
}

#[test]
fn slow_gateway_times_out_by_deadline() {
    let server = serve(|req, stream| {
        thread::sleep(Duration::from_millis(3500));
        respond(stream, json!({"id": req.id, "ok": true, "text": "geç"}));
    });
    let provider = ClaudeCode::new(&server.socket);
    let start = Instant::now();
    let out = with_fallback(&provider, &request(Duration::from_millis(2600)), "Yedek.");
    let took = start.elapsed();
    assert_eq!(out.text, "Yedek.");
    assert_eq!(out.usage.outcome, "fallback_timeout");
    assert!(took < Duration::from_millis(3300), "took {took:?}");
}

#[test]
fn deadline_too_close_is_timeout_without_connecting() {
    let provider = ClaudeCode::new("/nonexistent/provider.sock");
    let err = provider
        .compose(&request(Duration::from_millis(500)))
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Timeout);
}

#[test]
fn oversized_response_is_rejected() {
    let server = serve(|_req, stream| {
        let _ = stream.write_all(&vec![b'a'; MAX_RESPONSE_BYTES + 10]);
    });
    let provider = ClaudeCode::new(&server.socket);
    let err = provider
        .compose(&request(Duration::from_secs(10)))
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Protocol);
    assert_eq!(err.detail, "response_too_large");
}

#[test]
fn malformed_response_is_protocol_error() {
    let server = serve(|_req, stream| {
        let _ = stream.write_all(b"{not json\n");
    });
    let provider = ClaudeCode::new(&server.socket);
    let out = with_fallback(&provider, &request(Duration::from_secs(10)), "Yedek.");
    assert_eq!(out.usage.outcome, "fallback_protocol");
    assert_eq!(out.text, "Yedek.");
}

#[test]
fn mismatched_id_is_protocol_error() {
    let server = serve(|_req, stream| {
        respond(stream, json!({"id": "other", "ok": true, "text": "x"}));
    });
    let err = ClaudeCode::new(&server.socket)
        .compose(&request(Duration::from_secs(10)))
        .unwrap_err();
    assert_eq!(err.detail, "id_mismatch");
}

#[test]
fn closed_without_response_is_unavailable() {
    let server = serve(|_req, stream| {
        let _ = stream.shutdown(std::net::Shutdown::Both);
    });
    let err = ClaudeCode::new(&server.socket)
        .compose(&request(Duration::from_secs(10)))
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Unavailable);
}

#[test]
fn missing_socket_falls_back_unavailable() {
    let provider = ClaudeCode::new("/nonexistent/provider.sock");
    let out = with_fallback(&provider, &request(Duration::from_secs(10)), "Çevrimdışı.");
    assert_eq!(out.text, "Çevrimdışı.");
    assert_eq!(out.usage.outcome, "fallback_unavailable");
    assert_eq!(out.usage.connector, "claude-code");
}

#[test]
fn empty_text_is_protocol_error() {
    let server = serve(|req, stream| {
        respond(stream, json!({"id": req.id, "ok": true, "text": " \u{7} "}));
    });
    let err = ClaudeCode::new(&server.socket)
        .compose(&request(Duration::from_secs(10)))
        .unwrap_err();
    assert_eq!(err.detail, "empty_text");
}

fn json_request() -> ComposeRequest {
    request(Duration::from_secs(10)).with_json_schema(disposition_schema(&["receipt-1"]))
}

fn disposition() -> serde_json::Value {
    json!({"channel": "receipt-1", "delay": "soon", "register": "single_line",
           "text": "Not alındı.", "hook": {"kind": "mention_later"}, "reason": "kısa not"})
}

#[test]
fn schema_is_sent_and_json_answer_is_validated() {
    let server = serve(|req, stream| {
        respond(
            stream,
            json!({"id": req.id, "ok": true, "text": null, "json": disposition(),
                   "usage": {"input_tokens": 5, "output_tokens": 9}, "error": null}),
        );
    });
    let out = ClaudeCode::new(&server.socket)
        .compose(&json_request())
        .unwrap();
    assert_eq!(out.json, Some(disposition()));
    assert_eq!(out.text, "Not alındı.");
    let sent = server.requests.recv().unwrap();
    assert_eq!(sent.schema, Some(disposition_schema(&["receipt-1"])));
    assert!(sent.prompt.contains("JSON şemasına"));
}

#[test]
fn text_requests_send_no_schema_key() {
    let req = request(Duration::from_secs(10));
    let line = serde_json::to_string(&GatewayRequest {
        id: "a".into(),
        persona: "neith".into(),
        prompt: ClaudeCode::prompt(&req),
        max_chars: 40,
        timeout_ms: 1000,
        schema: None,
    })
    .unwrap();
    assert!(!line.contains("schema"));
}

#[test]
fn json_in_text_field_is_accepted() {
    let server = serve(|req, stream| {
        let text = format!("```json\n{}\n```", disposition());
        respond(stream, json!({"id": req.id, "ok": true, "text": text}));
    });
    let out = ClaudeCode::new(&server.socket)
        .compose(&json_request())
        .unwrap();
    assert_eq!(out.json, Some(disposition()));
}

#[test]
fn invalid_json_answer_falls_back() {
    let server = serve(|req, stream| {
        let mut bad = disposition();
        bad["delay"] = json!("never");
        respond(
            stream,
            json!({"id": req.id, "ok": true, "json": bad, "usage": {"input_tokens": 5}}),
        );
    });
    let out = with_fallback(&ClaudeCode::new(&server.socket), &json_request(), "Duydum.");
    assert_eq!((out.text.as_str(), out.json), ("Duydum.", None));
    assert_eq!(out.usage.outcome, "fallback_protocol");
    assert_eq!(out.usage.input_tokens, 5);

    let server = serve(|req, stream| {
        respond(
            stream,
            json!({"id": req.id, "ok": true, "text": "düz metin"}),
        );
    });
    let err = ClaudeCode::new(&server.socket)
        .compose(&json_request())
        .unwrap_err();
    assert_eq!(err.detail, "no_json");
}
