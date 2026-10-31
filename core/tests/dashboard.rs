//! M2-04: owner dashboard served in-process on an ephemeral port.
use chrono::{DateTime, TimeDelta, Utc};
use neith_core::{dashboard::Dashboard, Core, Registry, RuntimeConfig, VirtualClock};
use serde_json::Value;
use std::{
    io::{Read, Write},
    net::TcpStream,
    path::PathBuf,
    sync::mpsc,
    thread,
};
use tempfile::TempDir;

/// Europe/Istanbul (UTC+3) local `h:00` on 2026-11-02.
fn local(h: i64) -> DateTime<Utc> {
    let base: DateTime<Utc> = "2026-11-02T00:00:00Z".parse().unwrap();
    base + TimeDelta::hours(h - 3)
}

struct Env {
    dir: TempDir,
    port: u16,
}
impl Env {
    /// Default runtime config (quiet hours 23:00–08:00) with a virtual clock.
    fn start(at: DateTime<Utc>) -> Self {
        let dir = TempDir::new().unwrap();
        let db = dir.path().join("neith.db");
        let output = dir.path().join("output");
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
            let port = server.server_addr().to_ip().unwrap().port();
            let mut core = Core::open_with(&db, RuntimeConfig::default()).unwrap();
            core.set_clock(VirtualClock::new(at));
            let registry = Registry::simulator(&output);
            tx.send(port).unwrap();
            Dashboard::new(core, registry, false, port).serve(&server);
        });
        let port = rx.recv().unwrap();
        Self { dir, port }
    }
    fn db(&self) -> PathBuf {
        self.dir.path().join("neith.db")
    }
    fn host(&self) -> String {
        format!("127.0.0.1:{}", self.port)
    }
    fn origin(&self) -> String {
        format!("http://{}", self.host())
    }
    /// Raw HTTP/1.1 exchange; `headers` replace the default Host when they name one.
    fn request(&self, method: &str, path: &str, headers: &[(&str, &str)], body: &[u8]) -> Reply {
        let mut stream = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        let mut head = format!("{method} {path} HTTP/1.1\r\nConnection: close\r\n");
        if !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("host")) {
            head += &format!("Host: {}\r\n", self.host());
        }
        for (k, v) in headers {
            head += &format!("{k}: {v}\r\n");
        }
        head += &format!("Content-Length: {}\r\n\r\n", body.len());
        stream.write_all(head.as_bytes()).unwrap();
        stream.write_all(body).unwrap();
        let mut raw = Vec::new();
        let _ = stream.read_to_end(&mut raw);
        let raw = String::from_utf8_lossy(&raw).into_owned();
        let (head, body) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
        let status = head.split(' ').nth(1).unwrap().parse().unwrap();
        Reply {
            status,
            head: head.to_lowercase(),
            body: body.to_owned(),
        }
    }
    fn get(&self, path: &str) -> Reply {
        self.request("GET", path, &[], b"")
    }
    fn post_json(&self, body: &str) -> Reply {
        let origin = self.origin();
        self.request(
            "POST",
            "/api/messages",
            &[("Origin", &origin), ("Content-Type", "application/json")],
            body.as_bytes(),
        )
    }
    fn messages(&self) -> Vec<Value> {
        let reply = self.get("/api/messages");
        assert_eq!(reply.status, 200);
        reply.json()["messages"].as_array().unwrap().clone()
    }
}

struct Reply {
    status: u16,
    head: String,
    body: String,
}
impl Reply {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap()
    }
}

#[test]
fn post_injects_owner_message_through_core() {
    let env = Env::start(local(10));
    let reply =
        env.post_json(r#"{"message":"Merhaba Neith","urgency":"normal","channel":"print"}"#);
    assert_eq!(reply.status, 201, "{}", reply.body);
    let result = reply.json();
    assert_eq!(result["result"], "recorded");
    assert_eq!(result["state"], "pending");
    let id = result["event_id"].as_str().unwrap().to_owned();

    // A second connection, as the worker process would open it.
    let core = Core::open_with(&env.db(), RuntimeConfig::default()).unwrap();
    let chain = core.explain(&id).unwrap().unwrap();
    assert_eq!(chain["event"]["event_type"], "owner.message");
    assert_eq!(chain["event"]["source"], "owner");
    assert_eq!(chain["event"]["privacy"], "public");
    assert_eq!(chain["event"]["urgency"], "normal");
    assert_eq!(chain["state"], "pending");
    assert_eq!(chain["policy"][0]["verdict"], "speak", "{chain}");
    assert_eq!(chain["policy"][0]["channel_class"], "print_public");

    let messages = env.messages();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0]["event_id"], id.as_str());
    assert_eq!(messages[0]["message"], "Merhaba Neith");
    assert_eq!(messages[0]["attempts"], 0);

    let status = env.get("/api/status");
    assert_eq!(status.status, 200);
    assert!(!status.body.contains("Merhaba"), "status is redacted");
    assert!(status.json()["events"].as_array().unwrap().len() == 1);
}

#[test]
fn quiet_hours_defer_and_page_shows_waiting_reason() {
    let env = Env::start(local(2));
    let result = env.post_json(r#"{"message":"gece mesajı"}"#).json();
    assert_eq!(result["state"], "pending");
    assert_eq!(result["decision"], "deferred_quiet_hours");
    assert_eq!(result["waiting"], "quiet_hours");
    let page = env.get("/");
    assert_eq!(page.status, 200);
    assert!(page.body.contains("gece mesajı"));
    assert!(page.body.contains("sessiz saatlerin bitmesini bekliyor"));
    assert!(page.body.contains("Sessiz saatler"));

    let urgent = env
        .post_json(r#"{"message":"acil gece mesajı","urgency":"urgent"}"#)
        .json();
    assert_ne!(urgent["decision"], "deferred_quiet_hours");
}

#[test]
fn form_post_redirects_and_page_escapes_html() {
    let env = Env::start(local(10));
    let origin = env.origin();
    let reply = env.request(
        "POST",
        "/",
        &[
            ("Origin", &origin),
            ("Content-Type", "application/x-www-form-urlencoded"),
        ],
        b"message=%3Cscript%3Ealert(1)%3C%2Fscript%3E+sat%C4%B1r%0D%0Aiki&urgency=normal&channel=print",
    );
    assert_eq!(reply.status, 303, "{}", reply.body);
    assert!(reply.head.contains("location: /?sent=1"));
    let messages = env.messages();
    assert_eq!(
        messages[0]["message"],
        "<script>alert(1)</script> satır\niki"
    );

    let page = env.get("/?sent=1");
    assert_eq!(page.status, 200);
    assert!(!page.body.contains("<script>"), "{}", page.body);
    assert!(page
        .body
        .contains("&lt;script&gt;alert(1)&lt;/script&gt; satır"));
    assert!(page.body.contains("Mesaj alındı."));
    assert!(page
        .head
        .contains("content-security-policy: default-src 'self'"));
    assert!(page.head.contains("text/html"));
    let css = env.get("/style.css");
    assert_eq!(css.status, 200);
    assert!(css.head.contains("text/css"));
}

#[test]
fn host_guard_rejects_foreign_hosts() {
    let env = Env::start(local(10));
    for host in ["evil.example", "evil.example:8080", "192.168.1.5:8080"] {
        let reply = env.request("GET", "/", &[("Host", host)], b"");
        assert_eq!(reply.status, 403, "{host}");
        let reply = env.request("GET", "/api/messages", &[("Host", host)], b"");
        assert_eq!(reply.status, 403, "{host}");
    }
    let localhost = format!("localhost:{}", env.port);
    assert_eq!(
        env.request("GET", "/", &[("Host", &localhost)], b"").status,
        200
    );
    assert_eq!(env.get("/").status, 200);
    // Valid Host but a foreign-origin POST from that host.
    let reply = env.request(
        "POST",
        "/api/messages",
        &[("Host", "evil.example"), ("Origin", "http://evil.example")],
        br#"{"message":"x"}"#,
    );
    assert_eq!(reply.status, 403);
    assert!(env.messages().is_empty());
}

#[test]
fn origin_guard_requires_same_origin_post() {
    let env = Env::start(local(10));
    let body = br#"{"message":"origin test"}"#;
    assert_eq!(env.request("POST", "/api/messages", &[], body).status, 403);
    let other = format!("http://localhost:{}", env.port);
    for origin in ["http://evil.example", "null", other.as_str()] {
        let reply = env.request("POST", "/api/messages", &[("Origin", origin)], body);
        assert_eq!(reply.status, 403, "{origin}");
    }
    assert!(env.messages().is_empty());
    let origin = env.origin();
    assert_eq!(
        env.request("POST", "/api/messages", &[("Origin", &origin)], body)
            .status,
        201
    );
}

#[test]
fn oversize_body_is_413_and_invalid_input_400() {
    let env = Env::start(local(10));
    let big = format!(r#"{{"message":"{}"}}"#, "a".repeat(5000));
    assert_eq!(env.post_json(&big).status, 413);
    assert!(env.messages().is_empty());

    for (body, status) in [
        (r#"{"message":"   "}"#, 400),
        (r#"{"message":"x","channel":"call"}"#, 400),
        (r#"{"message":"x","channel":"fax"}"#, 400),
        (r#"{"message":"x","urgency":"low"}"#, 400),
        (r#"{"message":42}"#, 400),
        ("not json", 400),
        ("{\"message\":\"bell\\u0007\"}", 400),
    ] {
        let reply = env.post_json(body);
        assert_eq!(reply.status, status, "{body}");
        assert!(!reply.body.contains("bell"));
    }
    assert!(env.messages().is_empty());
    assert_eq!(env.request("DELETE", "/api/messages", &[], b"").status, 405);
    assert_eq!(env.get("/nope").status, 404);
}

#[test]
fn explain_view_shows_chain_without_message_text() {
    let env = Env::start(local(10));
    let a = env.post_json(r#"{"message":"SENTINEL-ALPHA"}"#).json();
    let b = env.post_json(r#"{"message":"SENTINEL-BRAVO"}"#).json();
    let id = a["event_id"].as_str().unwrap();
    let page = env.get(&format!("/explain/{id}"));
    assert_eq!(page.status, 200);
    assert!(page.body.contains(id));
    assert!(page.body.contains("owner.message"));
    assert!(
        page.body.contains("quiet_hours"),
        "policy checks are listed"
    );
    assert!(!page.body.contains("SENTINEL"), "{}", page.body);
    assert!(!page.body.contains(b["event_id"].as_str().unwrap()));
    let json = env.get(&format!("/api/explain/{id}"));
    assert_eq!(json.status, 200);
    assert!(!json.body.contains("SENTINEL"));

    assert_eq!(env.get("/explain/not-a-uuid").status, 404);
    assert_eq!(
        env.get("/explain/00000000-0000-4000-8000-000000000001")
            .status,
        404
    );
    // The list page links to the explain view.
    assert!(env.get("/").body.contains(&format!("/explain/{id}")));
}
