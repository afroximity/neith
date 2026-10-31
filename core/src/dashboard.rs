//! M2-04 owner dashboard: one local page where the owner writes a message that
//! becomes an `owner.message` event, injected through `Core` like `machinectl
//! inject`, and sees the state of recent owner messages.
//!
//! Network position is the only authentication (Compose publishes the port on
//! 127.0.0.1 only). Guards: the `Host` header must name the published local
//! address (DNS-rebinding), a POST must carry the same-origin `Origin`, request
//! bodies are at most 4 KiB, and every response sets a CSP that forbids external
//! and inline assets. There are no cookies, so no CSRF token is needed.
//!
//! The owner's own text appears only on this owner-facing page and its JSON API;
//! log lines carry IDs, states and codes, never content. The dashboard never
//! claims or dispatches jobs; the `run` worker does that.
use crate::{policy, Core, Registry};
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use neith_contracts::{DeliveryState, Event, Observation, Privacy, Urgency};
use rusqlite::params;
use serde_json::{json, Value};
use std::{collections::HashMap, io::Read};
use tiny_http::{Header, Method, Request, Response, Server};
use uuid::Uuid;

/// Container listen address; Compose publishes it as `127.0.0.1:8080:8080`.
pub const LISTEN: &str = "0.0.0.0:8080";
/// The port the browser uses; the `Host` guard accepts `localhost` and `127.0.0.1` on it.
pub const PORT: u16 = 8080;
/// Maximum request body in bytes; larger requests get 413.
pub const BODY_LIMIT: usize = 4096;
/// Owner messages listed on the page and by `GET /api/messages`.
pub const LIST_LIMIT: u32 = 20;
const CSP: &str = "default-src 'self'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'";
const STYLE: &str = "\
:root { color-scheme: light dark; --fg: #1d1d1b; --bg: #f7f5f0; --muted: #6b6860; --line: #d9d5cc; --accent: #2f5d50; --bad: #9b2c2c; }
@media (prefers-color-scheme: dark) { :root { --fg: #ebe8e1; --bg: #1b1a18; --muted: #a29e94; --line: #3a3833; --accent: #7fb8a6; --bad: #e08080; } }
* { box-sizing: border-box; }
body { margin: 0; background: var(--bg); color: var(--fg); font: 16px/1.5 system-ui, sans-serif; }
main { max-width: 60rem; margin: 0 auto; padding: 1rem; }
h1 a { color: inherit; text-decoration: none; letter-spacing: .2em; }
a { color: var(--accent); }
label { display: block; font-weight: 600; margin: .5rem 0 .25rem; }
fieldset label { display: inline; font-weight: normal; margin-right: 1rem; }
textarea, select { width: 100%; font: inherit; padding: .5rem; color: inherit; background: transparent; border: 1px solid var(--line); border-radius: 4px; }
fieldset { border: 1px solid var(--line); border-radius: 4px; flex: 1; min-width: 12rem; }
.row { display: flex; gap: 1rem; flex-wrap: wrap; margin: .5rem 0; }
button { font: inherit; padding: .5rem 1.5rem; background: var(--accent); color: var(--bg); border: 0; border-radius: 4px; cursor: pointer; }
table { width: 100%; border-collapse: collapse; margin: .5rem 0 1rem; display: block; overflow-x: auto; }
th, td { text-align: left; vertical-align: top; padding: .35rem .5rem; border-bottom: 1px solid var(--line); }
td.msg { white-space: pre-wrap; word-break: break-word; min-width: 12rem; }
.nowrap { white-space: nowrap; }
.muted { color: var(--muted); }
.tag { font-size: .8em; color: var(--bad); border: 1px solid; border-radius: 3px; padding: 0 .3em; }
.notice { color: var(--accent); font-weight: 600; }
.error, .state-failed { color: var(--bad); }
.info { border-left: 3px solid var(--accent); padding-left: .5rem; }
pre { overflow-x: auto; font-size: .85em; border: 1px solid var(--line); padding: .5rem; }
";

/// Binds [`LISTEN`] and serves forever. The caller opened `core` with the loaded
/// runtime config; `fake_provider` is passed to `Core::inject` as for `inject`.
pub fn run(core: Core, registry: Registry, fake_provider: bool) -> Result<()> {
    let server = Server::http(LISTEN).map_err(|e| anyhow::anyhow!("dashboard bind: {e}"))?;
    println!(
        "{}",
        json!({"action":"dashboard_started","listen":LISTEN,"url":format!("http://localhost:{PORT}/")})
    );
    Dashboard::new(core, registry, fake_provider, PORT).serve(&server);
    Ok(())
}

pub struct Dashboard {
    core: Core,
    registry: Registry,
    fake_provider: bool,
    hosts: [String; 2],
}

/// One response before it becomes a `tiny_http::Response`.
struct Reply {
    status: u16,
    content_type: &'static str,
    body: Vec<u8>,
    location: Option<&'static str>,
}
impl Reply {
    fn new(status: u16, content_type: &'static str, body: impl Into<Vec<u8>>) -> Self {
        Self {
            status,
            content_type,
            body: body.into(),
            location: None,
        }
    }
    fn html(status: u16, body: String) -> Self {
        Self::new(status, "text/html; charset=utf-8", body)
    }
    fn json(status: u16, value: &Value) -> Self {
        Self::new(status, "application/json", value.to_string())
    }
    fn error(status: u16, message: &str) -> Self {
        Self::json(status, &json!({"error": message}))
    }
    fn redirect(location: &'static str) -> Self {
        Self {
            location: Some(location),
            ..Self::new(303, "text/plain; charset=utf-8", "")
        }
    }
    fn into_response(self) -> Response<std::io::Cursor<Vec<u8>>> {
        let mut response = Response::from_data(self.body).with_status_code(self.status);
        let mut headers = vec![
            ("Content-Type", self.content_type),
            ("Content-Security-Policy", CSP),
            ("X-Content-Type-Options", "nosniff"),
            ("X-Frame-Options", "DENY"),
            ("Referrer-Policy", "no-referrer"),
            ("Cache-Control", "no-store"),
        ];
        if let Some(location) = self.location {
            headers.push(("Location", location));
        }
        for (name, value) in headers {
            if let Ok(header) = Header::from_bytes(name.as_bytes(), value.as_bytes()) {
                response.add_header(header);
            }
        }
        response
    }
}

/// A submission from the form or `POST /api/messages`.
struct Submission {
    message: String,
    urgency: String,
    channel: String,
}

impl Dashboard {
    /// `port` is the port the browser connects to; tests pass an ephemeral one.
    pub fn new(core: Core, registry: Registry, fake_provider: bool, port: u16) -> Self {
        Self {
            core,
            registry,
            fake_provider,
            hosts: [format!("localhost:{port}"), format!("127.0.0.1:{port}")],
        }
    }
    /// Handles requests one at a time until the server shuts down.
    pub fn serve(&mut self, server: &Server) {
        for request in server.incoming_requests() {
            self.handle(request);
        }
    }
    pub fn handle(&mut self, mut request: Request) {
        let reply = self.route(&mut request).unwrap_or_else(|error| {
            // Errors carry codes and SQLite messages, never submitted text.
            eprintln!(
                "{}",
                json!({"level":"error","action":"dashboard","message":error.to_string()})
            );
            Reply::error(500, "iç hata")
        });
        let _ = request.respond(reply.into_response());
    }

    fn route(&mut self, request: &mut Request) -> Result<Reply> {
        let Some(host) = header(request, "Host").filter(|h| {
            self.hosts
                .iter()
                .any(|allowed| allowed.eq_ignore_ascii_case(h))
        }) else {
            return Ok(Reply::error(403, "Host reddedildi"));
        };
        let url = request.url().to_owned();
        let (path, query) = url.split_once('?').unwrap_or((&url, ""));
        let method = request.method().clone();
        if method == Method::Post {
            let origin = format!("http://{host}");
            if !header(request, "Origin").is_some_and(|o| o.eq_ignore_ascii_case(&origin)) {
                return Ok(Reply::error(403, "Origin reddedildi"));
            }
            let Some(body) = read_body(request)? else {
                return Ok(Reply::error(413, "istek gövdesi en fazla 4 KiB"));
            };
            return match path {
                "/" => self.post_form(&body),
                "/api/messages" => self.post_json(&body),
                _ => Ok(Reply::error(404, "bulunamadı")),
            };
        }
        if method != Method::Get && method != Method::Head {
            return Ok(Reply::error(405, "yöntem desteklenmiyor"));
        }
        match path {
            "/" => Ok(Reply::html(
                200,
                self.page(query.contains("sent=1").then_some("Mesaj alındı."), None)?,
            )),
            "/style.css" => Ok(Reply::new(200, "text/css; charset=utf-8", STYLE)),
            "/api/messages" => Ok(Reply::json(
                200,
                &json!({"messages": self.messages(LIST_LIMIT)?}),
            )),
            "/api/status" => Ok(Reply::json(200, &self.core.status(&self.registry)?)),
            _ => {
                if let Some(id) = path.strip_prefix("/api/explain/") {
                    return Ok(match self.explain(id)? {
                        Some(chain) => Reply::json(200, &chain),
                        None => Reply::error(404, "olay bulunamadı"),
                    });
                }
                if let Some(id) = path.strip_prefix("/explain/") {
                    return Ok(match self.explain(id)? {
                        Some(chain) => Reply::html(200, explain_page(&chain)),
                        None => Reply::html(404, layout("Bulunamadı", "<p>Olay bulunamadı.</p>")),
                    });
                }
                Ok(Reply::error(404, "bulunamadı"))
            }
        }
    }

    fn explain(&self, id: &str) -> Result<Option<Value>> {
        match Uuid::parse_str(id) {
            Ok(id) => self.core.explain(&id.to_string()),
            Err(_) => Ok(None),
        }
    }

    fn post_form(&mut self, body: &[u8]) -> Result<Reply> {
        let Some(fields) = parse_form(body) else {
            return Ok(Reply::html(400, self.page(None, Some("Geçersiz form."))?));
        };
        let get = |name: &str| fields.get(name).cloned().unwrap_or_default();
        let submission = Submission {
            message: get("message"),
            urgency: get("urgency"),
            channel: get("channel"),
        };
        match self.submit(submission)? {
            Ok(_) => Ok(Reply::redirect("/?sent=1")),
            Err((status, message)) => Ok(Reply::html(status, self.page(None, Some(message))?)),
        }
    }

    fn post_json(&mut self, body: &[u8]) -> Result<Reply> {
        // Parse errors can contain submitted values: never echo them.
        let Ok(value) = serde_json::from_slice::<Value>(body) else {
            return Ok(Reply::error(400, "geçersiz JSON"));
        };
        let field = |name: &str, default: &str| -> Option<String> {
            match value.get(name) {
                None | Some(Value::Null) => Some(default.into()),
                Some(Value::String(s)) => Some(s.clone()),
                Some(_) => None,
            }
        };
        let (Some(message), Some(urgency), Some(channel)) = (
            field("message", ""),
            field("urgency", "normal"),
            field("channel", "print"),
        ) else {
            return Ok(Reply::error(400, "alanlar metin olmalı"));
        };
        Ok(
            match self.submit(Submission {
                message,
                urgency,
                channel,
            })? {
                Ok(result) => Reply::json(201, &result),
                Err((status, message)) => Reply::error(status, message),
            },
        )
    }

    /// Builds and injects one `owner.message`. The inner `Err` is a client error
    /// (status, Turkish message without the submitted text).
    #[allow(clippy::type_complexity)]
    fn submit(
        &mut self,
        submission: Submission,
    ) -> Result<std::result::Result<Value, (u16, &'static str)>> {
        match submission.channel.as_str() {
            "print" => {}
            "call" => return Ok(Err((400, "Telefon kanalı M5 ile gelecek."))),
            _ => return Ok(Err((400, "Geçersiz kanal."))),
        }
        let urgency = match submission.urgency.as_str() {
            "" | "normal" => Urgency::Normal,
            "urgent" => Urgency::Urgent,
            _ => return Ok(Err((400, "Geçersiz aciliyet."))),
        };
        // Browsers send CRLF line breaks; the contract allows only `\n`.
        let message = submission
            .message
            .replace("\r\n", "\n")
            .replace(['\r'], "\n")
            .replace('\t', " ");
        if message.trim().is_empty() {
            return Ok(Err((400, "Mesaj boş olamaz.")));
        }
        if message.len() > 2048 {
            return Ok(Err((400, "Mesaj en fazla 2048 bayt olabilir.")));
        }
        let event = Event {
            event_id: Uuid::new_v4(),
            schema_version: 1,
            event_type: policy::OWNER_MESSAGE.into(),
            created_at: self.core.now(),
            source: "owner".into(),
            payload: Observation { message },
            thread_id: None,
            privacy: Privacy::Public,
            urgency,
            delivery_state: DeliveryState::Pending,
        };
        if event.validate().is_err() {
            return Ok(Err((400, "Mesaj geçersiz karakter içeriyor.")));
        }
        let recorded = self
            .core
            .inject(&event, &self.registry, self.fake_provider)?;
        let id = event.event_id.to_string();
        let row = self
            .messages(LIST_LIMIT)?
            .into_iter()
            .find(|m| m["event_id"] == id.as_str())
            .unwrap_or(Value::Null);
        let result = json!({"event_id":id,"result":if recorded {"recorded"} else {"deduplicated"},
            "state":row["state"],"decision":row["decision"],"waiting":row["waiting"]});
        println!(
            "{}",
            json!({"action":"dashboard_message","event_id":id,"urgency":event.urgency,
                   "result":result["result"],"state":row["state"],"decision":row["decision"]})
        );
        Ok(Ok(result))
    }

    /// The last `n` owner messages, newest first, with the `waiting` reason from
    /// the redacted status and the owner's own text (owner-facing only).
    fn messages(&self, n: u32) -> Result<Vec<Value>> {
        let status = self.core.status(&self.registry)?;
        let waiting: HashMap<&str, &Value> = status["events"]
            .as_array()
            .map(|rows| {
                rows.iter()
                    .filter_map(|r| Some((r["event_id"].as_str()?, &r["waiting"])))
                    .collect()
            })
            .unwrap_or_default();
        let mut rows = self.core.owner_messages(n)?;
        for row in &mut rows {
            let id = row["event_id"].as_str().unwrap_or_default().to_owned();
            row["waiting"] = waiting
                .get(id.as_str())
                .cloned()
                .cloned()
                .unwrap_or(Value::Null);
        }
        Ok(rows)
    }

    fn page(&self, notice: Option<&str>, error: Option<&str>) -> Result<String> {
        let config = self.core.config();
        let now = self.core.now();
        let status = self.core.status(&self.registry)?;
        let mut html = String::new();
        if let Some(notice) = notice {
            html += &format!("<p class=\"notice\">{}</p>", escape(notice));
        }
        if let Some(error) = error {
            html += &format!("<p class=\"error\" role=\"alert\">{}</p>", escape(error));
        }
        let mut state = Vec::new();
        if status["paused"] == true {
            state.push("Sistem duraklatıldı: mesajlar sırada bekler.".to_owned());
        }
        if config.is_quiet(now) {
            let until = config
                .quiet_ends_after(now)
                .with_timezone(&config.timezone)
                .format("%H:%M");
            state.push(format!(
                "Sessiz saatler: normal mesajlar {until} sonrasına ertelenir, acil olanlar hemen basılır."
            ));
        }
        for line in state {
            html += &format!("<p class=\"info\">{}</p>", escape(&line));
        }
        html += r#"<form method="post" action="/">
<label for="message">Mesaj</label>
<textarea id="message" name="message" rows="4" maxlength="2048" required></textarea>
<div class="row">
<fieldset><legend>Aciliyet</legend>
<label><input type="radio" name="urgency" value="normal" checked> Normal</label>
<label><input type="radio" name="urgency" value="urgent"> Acil</label>
</fieldset>
<fieldset><legend>Kanal</legend>
<select name="channel" aria-label="Kanal">
<option value="print" selected>Yazdır</option>
<option value="call" disabled>Telefon (M5)</option>
</select>
</fieldset>
</div>
<button type="submit">Gönder</button>
</form>
<h2>Son mesajlar</h2>
"#;
        let rows = self.messages(LIST_LIMIT)?;
        if rows.is_empty() {
            html += "<p class=\"muted\">Henüz mesaj yok.</p>";
        } else {
            html += "<table><thead><tr><th>Zaman</th><th>Mesaj</th><th>Durum</th><th>Karar / bekleme</th><th>Deneme</th><th></th></tr></thead><tbody>";
            for row in &rows {
                let at = row["created_at"]
                    .as_str()
                    .and_then(|s| s.parse::<DateTime<Utc>>().ok())
                    .map(|t| {
                        t.with_timezone(&config.timezone)
                            .format("%d.%m.%Y %H:%M")
                            .to_string()
                    })
                    .unwrap_or_default();
                let text = match row["message"].as_str() {
                    Some(text) => escape(text),
                    None => "<span class=\"muted\">(metin silindi)</span>".into(),
                };
                let urgent = if row["urgency"] == "urgent" {
                    " <span class=\"tag\">acil</span>"
                } else {
                    ""
                };
                let state = row["state"].as_str().unwrap_or_default();
                let mut reason = escape(row["decision"].as_str().unwrap_or_default());
                if let Some(w) = row["waiting"].as_str() {
                    reason += &format!(
                        "<br><span class=\"muted\">{}</span>",
                        escape(waiting_label(w))
                    );
                }
                if let Some(e) = row["last_error"].as_str() {
                    reason += &format!("<br><span class=\"muted\">hata: {}</span>", escape(e));
                }
                let id = escape(row["event_id"].as_str().unwrap_or_default());
                html += &format!(
                    "<tr><td class=\"nowrap\">{at}</td><td class=\"msg\">{text}{urgent}</td><td class=\"state-{}\">{}</td><td>{reason}</td><td>{}</td><td><a href=\"/explain/{id}\">neden?</a></td></tr>",
                    escape(state),
                    escape(state_label(state)),
                    row["attempts"].as_i64().unwrap_or(0),
                );
            }
            html += "</tbody></table>";
        }
        html += "<p class=\"muted\">Yanıtın metni yazıcıdan çıkar; bu sayfa yalnızca durumu gösterir.</p>";
        Ok(layout("Neith", &html))
    }
}

/// Read-only queries for the dashboard (a child module may read `Core`'s fields).
impl Core {
    /// Owner messages, newest first. Includes the owner's text: only for the
    /// owner-facing dashboard, never for logs or `status`.
    fn owner_messages(&self, n: u32) -> Result<Vec<Value>> {
        let mut stmt = self.conn.prepare(
            "SELECT event_id,body,state,decision,instrument,next_attempt_at,
                    (SELECT count(*) FROM attempts a WHERE a.event_id=e.event_id),
                    (SELECT json_extract(body,'$.error_code') FROM attempts a WHERE a.event_id=e.event_id ORDER BY id DESC LIMIT 1)
             FROM events e WHERE json_extract(body,'$.event_type')=?1 ORDER BY rowid DESC LIMIT ?2",
        )?;
        let rows = stmt
            .query_map(params![policy::OWNER_MESSAGE, n], |r| {
                let body: String = r.get(1)?;
                let body: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                Ok(json!({
                    "event_id": r.get::<_, String>(0)?,
                    "created_at": body["created_at"],
                    "urgency": body["urgency"],
                    "message": body["payload"]["message"],
                    "state": r.get::<_, String>(2)?,
                    "decision": r.get::<_, String>(3)?,
                    "instrument": r.get::<_, Option<String>>(4)?,
                    "next_attempt_at": r.get::<_, Option<i64>>(5)?,
                    "attempts": r.get::<_, i64>(6)?,
                    "last_error": r.get::<_, Option<String>>(7)?,
                }))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()
            .context("owner messages")?;
        Ok(rows)
    }
}

fn header(request: &Request, name: &'static str) -> Option<String> {
    request
        .headers()
        .iter()
        .find(|h| h.field.equiv(name))
        .map(|h| h.value.as_str().trim().to_owned())
}

/// The body, or `None` when it exceeds [`BODY_LIMIT`].
fn read_body(request: &mut Request) -> Result<Option<Vec<u8>>> {
    if request.body_length().is_some_and(|n| n > BODY_LIMIT) {
        return Ok(None);
    }
    let mut body = Vec::new();
    request
        .as_reader()
        .take(BODY_LIMIT as u64 + 1)
        .read_to_end(&mut body)?;
    Ok((body.len() <= BODY_LIMIT).then_some(body))
}

/// `application/x-www-form-urlencoded`; `None` on invalid percent-encoding or UTF-8.
fn parse_form(body: &[u8]) -> Option<HashMap<String, String>> {
    let decode = |s: &[u8]| -> Option<String> {
        let mut out = Vec::with_capacity(s.len());
        let mut i = 0;
        while i < s.len() {
            match s[i] {
                b'+' => out.push(b' '),
                b'%' => {
                    let hex = std::str::from_utf8(s.get(i + 1..i + 3)?).ok()?;
                    out.push(u8::from_str_radix(hex, 16).ok()?);
                    i += 2;
                }
                c => out.push(c),
            }
            i += 1;
        }
        String::from_utf8(out).ok()
    };
    body.split(|&b| b == b'&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let mut parts = pair.splitn(2, |&b| b == b'=');
            let key = decode(parts.next()?)?;
            let value = decode(parts.next().unwrap_or_default())?;
            Some((key, value))
        })
        .collect()
}

pub fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

fn state_label(state: &str) -> &str {
    match state {
        "pending" => "bekliyor",
        "delivered" => "teslim edildi",
        "suppressed" => "susturuldu",
        "failed" => "başarısız",
        other => other,
    }
}

fn waiting_label(waiting: &str) -> &str {
    match waiting {
        "paused" => "duraklatıldı",
        "quiet_hours" => "sessiz saatlerin bitmesini bekliyor",
        "delivery_disabled" => "teslimat kapalı",
        "retry_backoff" => "yeniden deneme bekliyor",
        "budget_hour" => "saatlik kâğıt bütçesi dolu",
        "budget_day" => "günlük kâğıt bütçesi dolu",
        other => other,
    }
}

fn layout(title: &str, body: &str) -> String {
    format!(
        "<!doctype html>\n<html lang=\"tr\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
<title>{}</title><link rel=\"stylesheet\" href=\"/style.css\"></head><body><main><h1><a href=\"/\">Neith</a></h1>{body}</main></body></html>\n",
        escape(title)
    )
}

/// `Core::explain` as HTML: metadata, the policy chain with its checks, audit
/// rows and attempts, then the full JSON. The chain holds no message text.
fn explain_page(chain: &Value) -> String {
    let cell = |v: &Value| match v {
        Value::Null => "<span class=\"muted\">—</span>".to_owned(),
        Value::String(s) => escape(s),
        other => escape(&other.to_string()),
    };
    let event = &chain["event"];
    let mut html = String::from("<h2>Olay</h2><table>");
    for (label, value) in [
        ("Olay", &event["event_id"]),
        ("Tür", &event["event_type"]),
        ("Kaynak", &event["source"]),
        ("Oluşturuldu", &event["created_at"]),
        ("Aciliyet", &event["urgency"]),
        ("Gizlilik", &event["privacy"]),
        ("Durum", &chain["state"]),
        ("Karar", &chain["decision"]),
        ("Cihaz", &chain["instrument"]),
        ("Sonraki deneme", &chain["next_attempt_at"]),
    ] {
        html += &format!("<tr><th>{label}</th><td>{}</td></tr>", cell(value));
    }
    html += "</table><h2>Karar zinciri</h2>";
    let empty = Vec::new();
    for decision in chain["policy"].as_array().unwrap_or(&empty) {
        let detail = ["channel_class", "reason", "until"]
            .iter()
            .find(|k| !decision[**k].is_null())
            .map(|k| format!(" ({})", cell(&decision[*k])))
            .unwrap_or_default();
        html += &format!(
            "<h3>{} — {}{detail}</h3><table><thead><tr><th>Kontrol</th><th>Geçti</th><th>Ayrıntı</th></tr></thead><tbody>",
            cell(&decision["at"]),
            cell(&decision["verdict"])
        );
        for check in decision["checks"].as_array().unwrap_or(&empty) {
            let passed = if check["passed"] == true {
                "evet"
            } else {
                "hayır"
            };
            html += &format!(
                "<tr><td>{}</td><td>{passed}</td><td>{}</td></tr>",
                cell(&check["name"]),
                cell(&check["detail"])
            );
        }
        html += "</tbody></table>";
    }
    html += "<h2>Denetim kaydı</h2><table><thead><tr><th>Zaman</th><th>Eylem</th><th>Cihaz</th><th>Ayrıntı</th></tr></thead><tbody>";
    for row in chain["audit"].as_array().unwrap_or(&empty) {
        html += &format!(
            "<tr><td class=\"nowrap\">{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
            cell(&row["at"]),
            cell(&row["action"]),
            cell(&row["instrument"]),
            cell(&row["detail"])
        );
    }
    html += "</tbody></table><h2>Denemeler</h2><table><thead><tr><th>Başladı</th><th>Sonuç</th><th>Hata</th></tr></thead><tbody>";
    for row in chain["attempts"].as_array().unwrap_or(&empty) {
        html += &format!(
            "<tr><td class=\"nowrap\">{}</td><td>{}</td><td>{}</td></tr>",
            cell(&row["started_at"]),
            cell(&row["result"]),
            cell(&row["error_code"])
        );
    }
    let pretty = serde_json::to_string_pretty(chain).unwrap_or_default();
    html += &format!(
        "</tbody></table><h2>Ham zincir</h2><pre>{}</pre><p><a href=\"/\">← geri</a></p>",
        escape(&pretty)
    );
    layout("Neden?", &html)
}
