//! Capabilities batch 1, agent K (ADR 015): the tool loop through structured
//! output (rounds, limits, fallback), every tool against fake backends (search,
//! fetch and media sockets, the weather cache, private memory, the job store
//! stub), reminders created from model JSON and restated, a clip played in an
//! interactive call whose collected digit becomes a taste episode, and no
//! private text in logs, audit, status or explain. No network, no devices, no
//! model.
use chrono::{DateTime, NaiveTime, TimeDelta, Utc};
use neith_contracts::*;
use neith_core::{
    stt, weather::SqliteCache, CallDefaults, Core, Registry, RuntimeConfig, VirtualClock,
};
use neith_providers::{
    schema::finish_json, ComposeRequest, Composed, Provider, ProviderError, Usage,
};
use neith_weather::{Cache, WeatherReading};
use serde_json::{json, Value};
use std::{
    collections::VecDeque,
    io::{BufRead, BufReader, Write},
    os::unix::net::UnixListener,
    path::Path,
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};
use tempfile::TempDir;

const SENTINEL: &str = "TRANSCRIPT_SENTINEL";
const QUERY: &str = "QUERY_SENTINEL hava";
const RESULT: &str = "RESULT_SENTINEL";
const SALT: &str = "00112233445566778899aabbccddeeff";

/// A model connector that answers from a script and keeps every request's
/// facts and schema. Answers are validated like any connector's.
struct Script {
    answers: Mutex<VecDeque<Value>>,
    seen: Mutex<Vec<(Value, Value)>>,
}
impl Script {
    fn new(answers: Vec<Value>) -> Self {
        Self {
            answers: Mutex::new(answers.into()),
            seen: Mutex::new(Vec::new()),
        }
    }
    fn seen(&self) -> Vec<(Value, Value)> {
        self.seen.lock().unwrap().clone()
    }
}
impl Provider for Script {
    fn name(&self) -> &str {
        "script"
    }
    fn compose(&self, req: &ComposeRequest) -> Result<Composed, ProviderError> {
        req.validate()?;
        let schema = req.json_schema().cloned().expect("tool loop asks for JSON");
        self.seen
            .lock()
            .unwrap()
            .push((req.facts.clone(), schema.clone()));
        let answer = self
            .answers
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(json!({}));
        finish_json(
            req,
            &schema,
            answer,
            Usage::empty("script", Duration::ZERO, "ok"),
        )
    }
}

/// A fake NDJSON service: `reply` maps each request to its response line.
#[derive(Clone, Default)]
struct Service {
    requests: Arc<Mutex<Vec<Value>>>,
}
impl Service {
    fn start(path: &Path, reply: impl Fn(&Value) -> Value + Send + 'static) -> Self {
        let service = Self::default();
        let listener = UnixListener::bind(path).unwrap();
        let s = service.clone();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut line = String::new();
                if BufReader::new(stream.try_clone().unwrap())
                    .read_line(&mut line)
                    .is_err()
                {
                    continue;
                }
                let request: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
                s.requests.lock().unwrap().push(request.clone());
                let response = reply(&request);
                let _ = stream.write_all(format!("{response}\n").as_bytes());
            }
        });
        service
    }
    fn requests(&self) -> Vec<Value> {
        self.requests.lock().unwrap().clone()
    }
}

fn search_reply(r: &Value) -> Value {
    match r["op"].as_str() {
        Some("search") => {
            json!({"ok": true, "backend": "fake", "results": (0..10).map(|i| json!({
            "title": format!("{RESULT} {i}"), "url": format!("https://example.org/{i}"),
            "snippet": "yağmur ".repeat(100), "engine": "fake"})).collect::<Vec<_>>()})
        }
        Some("fetch") => json!({"ok": true, "url": r["url"], "title": "Sayfa",
                                "text": "uzun metin ".repeat(1000), "fetched_at": "2026-11-02T09:00:00Z"}),
        _ => json!({"ok": true}),
    }
}
fn media_reply(r: &Value) -> Value {
    match r["op"].as_str() {
        Some("clip") => json!({"ok": true, "clip_id": "clip-1", "path": "ab/clip-1.wav",
            "title": "Kuzu Kuzu", "artist": "Tarkan", "source": "local",
            "duration_ms": 30000, "start_ms": 41000}),
        _ => json!({"ok": true}),
    }
}
/// The telephony daemon: inbox (empty), health, calls answered; a call with
/// segments reports `collected = "1"`.
fn telephony_reply(r: &Value) -> Value {
    match r["op"].as_str() {
        Some("inbox") => json!({"ok": true, "items": []}),
        Some("ack") => json!({"ok": true}),
        Some(_) => json!({"ok": true, "registered": {"lab-1": true}}),
        None => {
            let mut out = json!({"id": r["id"], "outcome": "answered", "ring_ms": 1000, "talk_ms": 40000,
                                 "audio_sha256": "ab".repeat(32), "audio_ms": 39000, "error": null});
            if r.get("segments").is_some() {
                out["collected"] = json!("1");
                out["segments"] =
                    json!([{"kind": "tts", "ms": 2000}, {"kind": "audio", "ms": 30000}]);
            }
            out
        }
    }
}

/// Istanbul (UTC+3): local `h:m` on 2026-11-02 (a Monday) + `day`.
fn local(day: i64, h: i64, m: i64) -> DateTime<Utc> {
    let base: DateTime<Utc> = "2026-11-02T00:00:00Z".parse().unwrap();
    base + TimeDelta::days(day) + TimeDelta::hours(h - 3) + TimeDelta::minutes(m)
}

fn instruments(dir: &Path) -> String {
    format!(
        r#"
[[instrument]]
id = "printer-private"
channel_classes = ["print_public", "print_private"]
role = "the only printer"
driver = {{ kind = "text-preview" }}
transport = {{ kind = "file", path = "{out}" }}

[[instrument]]
id = "lab-1"
channel_class = "call"
role = "the telephone in the hall"
driver = {{ kind = "speech", ring_timeout_s = 5, max_call_s = 90 }}
transport = {{ kind = "telephony", endpoint = "lab-1", socket = "{sock}" }}
"#,
        out = dir.join("output").display(),
        sock = dir.join("tel.sock").display(),
    )
}

struct Env {
    dir: TempDir,
    core: Core,
    registry: Registry,
    clock: VirtualClock,
    search: Service,
    media: Service,
    telephony: Service,
}
impl Env {
    fn new(tweak: impl Fn(&mut RuntimeConfig)) -> Self {
        Self::with_search(tweak, search_reply)
    }
    fn with_search(
        tweak: impl Fn(&mut RuntimeConfig),
        search: impl Fn(&Value) -> Value + Send + 'static,
    ) -> Self {
        let dir = TempDir::new().unwrap();
        let mut config = RuntimeConfig::default();
        config.telephony.socket = dir.path().join("tel.sock");
        config.disposition.silence_p = 0.0;
        config.disposition.echo_p = 0.0;
        config.tools.search_socket = dir.path().join("search.sock");
        config.tools.media_socket = dir.path().join("media.sock");
        tweak(&mut config);
        let registry = Registry::from_toml_with(
            &instruments(dir.path()),
            dir.path(),
            &CallDefaults::default(),
        )
        .unwrap();
        let clock = VirtualClock::new(local(0, 12, 0));
        let mut core = Core::open_with(&dir.path().join("neith.db"), config).unwrap();
        core.set_clock(clock.clone());
        core.set_recordings_dir(dir.path().join("recordings"));
        core.set_dice_salt(SALT).unwrap();
        for i in registry.iter() {
            core.set_delivery(&registry, &i.id, true).unwrap();
        }
        let search = Service::start(&dir.path().join("search.sock"), search);
        let media = Service::start(&dir.path().join("media.sock"), media_reply);
        let telephony = Service::start(&dir.path().join("tel.sock"), telephony_reply);
        Self {
            dir,
            core,
            registry,
            clock,
            search,
            media,
            telephony,
        }
    }
    /// The owner leaves a phone message (keys `9`: an answer is owed) and it is
    /// transcribed: the event ID.
    fn phone_message(&mut self, words: &str) -> String {
        let said = local(0, 11, 50);
        let month = self
            .dir
            .path()
            .join("recordings")
            .join(said.format("%Y-%m").to_string());
        std::fs::create_dir_all(&month).unwrap();
        std::fs::write(month.join("rec-1.wav"), b"RIFF....WAVEfake").unwrap();
        // Feed the inbox through a one-off daemon answer: insert directly.
        let db = rusqlite::Connection::open(self.dir.path().join("neith.db")).unwrap();
        db.execute(
            "INSERT INTO recordings(id,path,endpoint,audio_sha256,duration_ms,keys,started_at,ended_at,hangup_by,empty,received_at) \
             VALUES ('rec-1',?1,'lab-1',?2,9000,'9',?3,?3,'caller',0,?4)",
            rusqlite::params![format!("{}/rec-1.wav", said.format("%Y-%m")), "cd".repeat(32),
                              said.to_rfc3339(), said.timestamp()],
        )
        .unwrap();
        let s = self
            .core
            .transcribe(&stt::Fake::new(words))
            .unwrap()
            .unwrap();
        s["event_id"].as_str().unwrap().to_owned()
    }
    fn explain(&self, id: &str) -> Value {
        self.core.explain(id).unwrap().unwrap()
    }
    fn actions(&self, id: &str) -> Vec<String> {
        self.explain(id)["audit"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["action"].as_str().unwrap().to_owned())
            .collect()
    }
    fn tool_calls(&self, id: &str) -> Vec<Value> {
        self.explain(id)["audit"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|a| a["action"] == "tool_call")
            .map(|a| serde_json::from_str(a["detail"].as_str().unwrap()).unwrap())
            .collect()
    }
    fn prints(&self) -> Vec<String> {
        let Ok(dirs) = std::fs::read_dir(self.dir.path().join("output")) else {
            return Vec::new();
        };
        let mut out: Vec<String> = dirs
            .flatten()
            .filter_map(|d| std::fs::read_to_string(d.path().join("print.txt")).ok())
            .collect();
        out.sort();
        out
    }
    /// Delivers every due job (moving the clock to each reply's time).
    fn deliver(&mut self, id: &str) {
        let row = self.core.status(&self.registry).unwrap()["events"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["event_id"] == id)
            .cloned()
            .unwrap();
        if let Some(at) = row["next_attempt_at"].as_i64() {
            self.clock.set(DateTime::from_timestamp(at, 0).unwrap());
        }
        while self.core.tick(&self.registry).unwrap() {}
    }
    fn db(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(self.dir.path().join("neith.db")).unwrap()
    }
    /// Nothing a person or a log sees carries private words.
    fn assert_private(&self, ids: &[&str]) {
        let mut all = vec![
            self.core.status(&self.registry).unwrap(),
            json!(self.core.audit(1000).unwrap()),
            json!(self.core.memory(None, 100).unwrap()),
            json!(self.core.recordings(100).unwrap()),
            json!(self.core.provider_usage(None).unwrap()),
        ];
        all.extend(ids.iter().map(|id| self.explain(id)));
        for v in all {
            let s = v.to_string();
            for secret in [
                SENTINEL,
                "QUERY_SENTINEL",
                RESULT,
                "FACT_SENTINEL",
                "WHY_SENTINEL",
            ] {
                assert!(!s.contains(secret), "{secret} in {s}");
            }
        }
    }
}

fn final_reply(channel: &str, text: &str) -> Value {
    json!({"action": "final", "channel": channel, "delay": "soon", "register": "plain",
           "text": text, "hook": null, "reason": "r"})
}
fn tool(name: &str, args: Value) -> Value {
    json!({"action": "tool", "tool": name, "args": args, "why": "WHY_SENTINEL"})
}

#[test]
fn search_round_then_final_answer_is_printed_and_audited_without_text() {
    let mut env = Env::new(|_| {});
    let id = env.phone_message(&format!("{SENTINEL} yarın yağmur var mı"));
    let model = Script::new(vec![
        tool("web_search", json!({"q": QUERY, "n": 3})),
        final_reply("printer-private", "Yağmur yok."),
    ]);
    let d = env.core.dispose(&env.registry, &model).unwrap().unwrap();
    assert_eq!(d["instrument"], "printer-private");
    let seen = model.seen();
    assert_eq!(seen.len(), 2);
    // First round: the tools are offered (weather is not a default fact).
    let (facts, schema) = &seen[0];
    assert!(facts.get("weather").is_none());
    let offered: Vec<&str> = facts["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(offered.contains(&"web_search") && offered.contains(&"play_clip"));
    assert!(schema.get("anyOf").is_none());
    assert!(
        schema["properties"]["tool"]["enum"]
            .as_array()
            .unwrap()
            .len()
            > 5
    );
    // Second round: the result is in `tool_results`, cut to 3 results.
    let results = &seen[1].0["tool_results"];
    assert_eq!(results[0]["tool"], "web_search");
    assert_eq!(results[0]["round"], 1);
    assert_eq!(results[0]["result"]["results"].as_array().unwrap().len(), 3);
    assert!(results[0]["result"].to_string().contains(RESULT));
    let req = &env.search.requests()[0];
    assert_eq!(
        (&req["op"], &req["q"], &req["n"], &req["lang"]),
        (&json!("search"), &json!(QUERY), &json!(3), &json!("tr"))
    );
    // Audit: one tool_call (codes and a hash only), the disposition summary.
    let calls = env.tool_calls(&id);
    assert_eq!(calls.len(), 1);
    assert_eq!(
        (&calls[0]["tool"], &calls[0]["round"], &calls[0]["outcome"]),
        (&json!("web_search"), &json!(1), &json!("ok"))
    );
    assert_eq!(calls[0]["args_sha256"].as_str().unwrap().len(), 16);
    assert_eq!(
        env.actions(&id),
        ["phone_message", "tool_call", "disposition", "dice"]
    );
    let disposition = env.explain(&id)["audit"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["action"] == "disposition")
        .cloned()
        .unwrap();
    let detail: Value = serde_json::from_str(disposition["detail"].as_str().unwrap()).unwrap();
    assert_eq!(detail["model"]["tools"]["rounds"], 1);
    assert_eq!(detail["model"]["tools"]["tools"], json!(["web_search"]));
    assert_eq!(
        env.explain(&id)["provider_calls"].as_array().unwrap().len(),
        2
    );
    env.deliver(&id);
    let prints = env.prints();
    assert_eq!(prints.len(), 1);
    assert!(prints[0].contains("Yağmur yok."));
    env.assert_private(&[&id]);
}

#[test]
fn rounds_are_limited_then_one_final_ask_without_tools_else_fallback() {
    let mut env = Env::new(|c| c.tools.max_rounds = 2);
    let id = env.phone_message(SENTINEL);
    let weather = || tool("weather", json!({"when": "now"}));
    // The model keeps asking for tools: after two rounds it is asked once for
    // a final answer with no tools offered; a tool answer there is invalid.
    let model = Script::new(vec![weather(), weather(), weather()]);
    let d = env.core.dispose(&env.registry, &model).unwrap().unwrap();
    let seen = model.seen();
    assert_eq!(seen.len(), 3);
    assert!(seen[2].0.get("tools").is_none());
    assert_eq!(seen[2].0["tools_exhausted"], true);
    assert!(seen[2].1.get("anyOf").is_none());
    assert_eq!(seen[2].0["tool_results"].as_array().unwrap().len(), 2);
    // Weather without a cached reading: the tool says so.
    assert_eq!(
        seen[2].0["tool_results"][0]["result"]["error"],
        "weather_unavailable"
    );
    // Key 9: the deterministic fallback on the printer.
    assert_eq!(
        (&d["fallback"], &d["instrument"]),
        (&json!(true), &json!("printer-private"))
    );
    let calls = env.explain(&id)["provider_calls"].clone();
    assert_eq!(calls[2]["outcome"], "fallback_protocol");
    env.deliver(&id);
    assert!(env.prints()[0].contains("Duydum. Not ettim."));
    env.assert_private(&[&id]);

    // The same, answered: the final ask after the limit is accepted.
    let mut env = Env::new(|c| c.tools.max_rounds = 1);
    let id = env.phone_message(SENTINEL);
    let model = Script::new(vec![weather(), final_reply("printer-private", "Tamam.")]);
    let d = env.core.dispose(&env.registry, &model).unwrap().unwrap();
    assert_eq!(d["fallback"], false);
    assert_eq!(model.seen()[1].0["tools_exhausted"], true);
    let disposition: Value = serde_json::from_str(
        env.explain(&id)["audit"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["action"] == "disposition")
            .unwrap()["detail"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(disposition["model"]["tools"]["limit"], "max_rounds");

    // Tools off: one plain final ask (no `anyOf`, no `tools` facts).
    let mut env = Env::new(|c| c.tools.enabled = false);
    env.phone_message(SENTINEL);
    let model = Script::new(vec![final_reply("printer-private", "Tamam.")]);
    env.core.dispose(&env.registry, &model).unwrap().unwrap();
    let seen = model.seen();
    assert_eq!(seen.len(), 1);
    assert!(seen[0].0.get("tools").is_none() && seen[0].1.get("anyOf").is_none());
}

#[test]
fn unknown_or_invalid_tool_calls_and_unreachable_services_are_results_not_failures() {
    let mut env = Env::new(|c| {
        c.tools.offer = vec!["web_search".into(), "fetch_page".into()];
        c.tools.max_result_bytes = 512;
    });
    env.phone_message(SENTINEL);
    let model = Script::new(vec![
        // Only http(s) URLs reach the service.
        tool("fetch_page", json!({"url": "file:///etc/passwd"})),
        tool("fetch_page", json!({"url": "https://example.org/a"})),
        final_reply("printer-private", "x"),
    ]);
    env.core.dispose(&env.registry, &model).unwrap().unwrap();
    let seen = model.seen();
    let results = &seen[2].0["tool_results"];
    assert_eq!(results[0]["result"]["error"], "invalid_url");
    // The page text is cut to `max_result_bytes`.
    assert_eq!(results[1]["result"]["truncated"], true);
    assert!(results[1]["result"].to_string().len() <= 600);
    assert_eq!(env.search.requests().len(), 1);
    // A dead service is a result code, not an error.
    std::fs::remove_file(env.dir.path().join("search.sock")).unwrap();
    let r = env
        .core
        .call_tool("web_search", &json!({"q": "x"}))
        .unwrap();
    assert_eq!(r["outcome"], "search_unavailable");
    assert_eq!(r["result"]["ok"], false);
    let r = env.core.call_tool("web_search", &json!({"q": 1})).unwrap();
    assert_eq!(r["outcome"], "invalid_args");
    let r = env
        .core
        .call_tool("play_clip", &json!({"query": "x"}))
        .unwrap();
    assert_eq!(r["outcome"], "not_offered");
}

#[test]
fn wall_time_ends_the_tool_rounds() {
    let mut env = Env::with_search(
        |c| {
            c.tools.wall_s = 10;
            c.tools.search_timeout_s = 20;
        },
        |r| {
            thread::sleep(Duration::from_millis(5_500));
            search_reply(r)
        },
    );
    env.phone_message(SENTINEL);
    let model = Script::new(vec![
        tool("web_search", json!({"q": "a"})),
        tool("web_search", json!({"q": "b"})),
        final_reply("printer-private", "x"),
    ]);
    env.core.dispose(&env.registry, &model).unwrap().unwrap();
    let seen = model.seen();
    // After one slow search less than 5 s are left: the next ask is final-only.
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[1].0["tools_exhausted"], true);
    assert_eq!(env.search.requests().len(), 1);
}

#[test]
fn reminder_from_model_json_is_created_listed_restated_and_cancellable() {
    let mut env = Env::new(|_| {});
    let id = env.phone_message(&format!("{SENTINEL} yarın dokuz buçukta dişçi"));
    let model = Script::new(vec![
        tool(
            "create_reminder",
            json!({"title": "Dişçi", "at": "2026-11-03T09:30", "lead": ["PT1H"], "channel_hint": "call"}),
        ),
        // The model forgets to restate the time; core appends it.
        json!({"action": "final", "channel": "printer-private", "delay": "soon", "register": "plain",
               "text": "Tamam.", "hook": null, "reason": "r",
               "jobs": [{"kind": "recurring", "title": "Çöp", "cron": "0 21 * * 2"},
                        {"title": "Geçmiş", "at": "2026-11-01T10:00"}]}),
    ]);
    env.core.dispose(&env.registry, &model).unwrap().unwrap();
    let result = &model.seen()[1].0["tool_results"][0]["result"];
    assert_eq!(result["ok"], true);
    assert_eq!(result["when"], "3 Kasım 09:30");
    let calls = env.tool_calls(&id);
    let outcomes: Vec<(&str, &str)> = calls
        .iter()
        .map(|c| (c["tool"].as_str().unwrap(), c["outcome"].as_str().unwrap()))
        .collect();
    assert_eq!(
        outcomes,
        [
            ("create_reminder", "ok"),
            ("final_jobs", "ok"),
            ("final_jobs", "at_in_past")
        ]
    );
    let jobs = env.core.call_tool("list_jobs", &json!({})).unwrap();
    let list = jobs["result"]["jobs"].as_array().unwrap();
    assert_eq!(list.len(), 2);
    let reminder = list.iter().find(|j| j["kind"] == "reminder").unwrap();
    assert_eq!(reminder["at"], "2026-11-03T09:30");
    // Owner reminders count as owner traffic in the store.
    use neith_core::tools::JobStore;
    let stored = env.core.job_list(true).unwrap();
    assert!(stored
        .iter()
        .all(|j| j["created_by"] == "owner" && j["spec"]["lead"].is_array()));
    env.deliver(&id);
    let prints = env.prints();
    assert!(
        prints[0].contains("Tamam.\nNot: 3 Kasım 09:30."),
        "{}",
        prints[0]
    );
    let cancel = env
        .core
        .call_tool("cancel_job", &json!({"id": reminder["id"]}))
        .unwrap();
    assert_eq!(cancel["result"]["cancelled"], true);
    let again = env
        .core
        .call_tool("cancel_job", &json!({"id": reminder["id"]}))
        .unwrap();
    assert_eq!(again["outcome"], "not_found");
    assert_eq!(
        env.core.call_tool("list_jobs", &json!({})).unwrap()["result"]["jobs"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    // A model check is autonomous.
    let check = env
        .core
        .call_tool(
            "create_job",
            &json!({"kind": "check", "title": "Camlar", "at": "2026-11-02T18:00"}),
        )
        .unwrap();
    assert_eq!(check["outcome"], "ok");
    assert!(env
        .core
        .job_list(true)
        .unwrap()
        .iter()
        .any(|j| j["kind"] == "check" && j["created_by"] == "model"));
    env.assert_private(&[&id]);
}

#[test]
fn clip_in_a_call_reply_becomes_segments_and_the_digit_a_taste() {
    let mut env = Env::new(|_| {});
    let id = env.phone_message(&format!("{SENTINEL} bana bir şarkı çal"));
    let model = Script::new(vec![
        tool(
            "play_clip",
            json!({"query": "tarkan kuzu kuzu", "seconds": 30}),
        ),
        json!({"action": "final", "channel": "lab-1", "delay": "soon", "register": "plain",
               "text": "Bunu dinle.", "hook": null, "reason": "r", "media": {"clip_id": "clip-1"}}),
    ]);
    let d = env.core.dispose(&env.registry, &model).unwrap().unwrap();
    assert_eq!(d["instrument"], "lab-1");
    let clip_req = &env.media.requests()[0];
    assert_eq!(
        (
            &clip_req["op"],
            &clip_req["seconds"],
            &clip_req["start"],
            &clip_req["source"]
        ),
        (&json!("clip"), &json!(30), &json!("auto"), &json!("any"))
    );
    let result = &model.seen()[1].0["tool_results"][0]["result"];
    assert_eq!(
        (&result["clip_id"], &result["title"]),
        (&json!("clip-1"), &json!("Kuzu Kuzu"))
    );
    env.deliver(&id);
    let calls: Vec<Value> = env
        .telephony
        .requests()
        .into_iter()
        .filter(|r| r.get("op").is_none())
        .collect();
    assert_eq!(calls.len(), 1);
    let segments = calls[0]["segments"].as_array().unwrap();
    assert_eq!(segments[0], json!({"tts": "Bunu dinle."}));
    assert!(segments.contains(&json!({"audio": "clips/ab/clip-1.wav"})));
    assert!(segments.contains(&json!({"tts": "Beğendin mi? Evet için 1, hayır için 2."})));
    assert_eq!(
        segments.last().unwrap(),
        &json!({"collect": {"max_digits": 1, "timeout_s": 8, "valid": "12"}})
    );
    assert_eq!(
        calls[0]["text"],
        "Bunu dinle. Beğendin mi? Evet için 1, hayır için 2."
    );
    // The collected digit is in the receipt and became a private taste episode.
    let chain = env.explain(&id);
    assert_eq!(chain["state"], "delivered");
    assert_eq!(chain["receipt"]["detail"]["collected"], "1");
    assert!(env.actions(&id).contains(&"taste".to_owned()));
    let taste = chain["episodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["kind"] == "taste")
        .cloned()
        .unwrap();
    assert_eq!(taste["facts"], "redacted_private");
    let facts: String = env
        .db()
        .query_row("SELECT facts FROM episodes WHERE kind='taste'", [], |r| {
            r.get(0)
        })
        .unwrap();
    let facts: Value = serde_json::from_str(&facts).unwrap();
    assert_eq!(
        (&facts["title"], &facts["artist"], &facts["answer"]),
        (&json!("Kuzu Kuzu"), &json!("Tarkan"), &json!("liked"))
    );
    // Later picks can find it.
    let found = env
        .core
        .call_tool("memory_search", &json!({"query": "kuzu", "kind": "tastes"}))
        .unwrap();
    assert_eq!(found["result"]["memories"][0]["facts"]["answer"], "liked");
    env.assert_private(&[&id]);
}

#[test]
fn media_is_ignored_on_a_printer_and_unknown_clips_are_dropped() {
    let mut env = Env::new(|_| {});
    let id = env.phone_message(SENTINEL);
    let model = Script::new(vec![
        json!({"action": "final", "channel": "printer-private", "delay": "soon",
        "register": "plain", "text": "Kâğıt.", "hook": null, "reason": "r",
        "media": {"clip_id": "never-prepared"}}),
    ]);
    env.core.dispose(&env.registry, &model).unwrap().unwrap();
    env.deliver(&id);
    assert!(env.prints()[0].contains("Kâğıt."));
    assert!(env.media.requests().is_empty());
}

#[test]
fn owner_reply_composes_through_the_loop_with_memory_tools() {
    let mut env = Env::new(|c| {
        c.quiet_end = c.quiet_start;
        c.daily_summary_at = None;
    });
    // An earlier message the search can find, then today's.
    for (m, text) in [(0, "MESSAGE_ONE kırmızı şemsiye"), (5, "şemsiye nerede")] {
        env.clock.set(local(0, 12, m));
        let event = Event {
            event_id: uuid::Uuid::new_v4(),
            schema_version: 1,
            event_type: "owner.message".into(),
            created_at: env.clock.now(),
            source: "dashboard".into(),
            payload: Observation {
                message: text.into(),
            },
            thread_id: None,
            privacy: Privacy::Private,
            urgency: Urgency::Normal,
            delivery_state: DeliveryState::Pending,
        };
        assert!(env.core.inject(&event, &env.registry, false).unwrap());
    }
    let first = Script::new(vec![json!({"text": "Not."})]);
    let c = env.core.compose(&env.registry, &first).unwrap().unwrap();
    assert_eq!(
        (c.behaviour.as_str(), c.outcome.as_str()),
        ("owner_reply", "ok")
    );
    let model = Script::new(vec![
        tool("memory_search", json!({"query": "şemsiye"})),
        tool(
            "remember",
            json!({"fact": "FACT_SENTINEL şemsiye kırmızı", "kind": "fact"}),
        ),
        json!({"action": "final", "text": "Kapının arkasında."}),
    ]);
    let c = env.core.compose(&env.registry, &model).unwrap().unwrap();
    assert_eq!(c.outcome, "ok");
    let seen = model.seen();
    // Owner context: private memory tools; weather only on request.
    assert!(seen[0].0.get("weather").is_none());
    let found = &seen[1].0["tool_results"][0]["result"]["messages"];
    assert_eq!(found.as_array().unwrap().len(), 1);
    assert!(found[0]["text"]
        .as_str()
        .unwrap()
        .starts_with("MESSAGE_ONE"));
    assert_eq!(seen[2].0["tool_results"][1]["result"]["ok"], true);
    while env.core.tick(&env.registry).unwrap() {}
    assert!(env
        .prints()
        .iter()
        .any(|p| p.contains("Kapının arkasında.")));
    let chain = env.explain(&c.event_id);
    assert_eq!(chain["provider_calls"].as_array().unwrap().len(), 3);
    assert_eq!(chain["provider_calls"][2]["id"], c.provider_call);
    let composed = chain["audit"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["action"] == "composed")
        .cloned()
        .unwrap();
    let detail: Value = serde_json::from_str(composed["detail"].as_str().unwrap()).unwrap();
    assert_eq!(
        detail["tools"]["tools"],
        json!(["memory_search", "remember"])
    );
    let found = env
        .core
        .call_tool(
            "memory_search",
            &json!({"query": "kırmızı", "kind": "facts"}),
        )
        .unwrap();
    assert_eq!(found["result"]["memories"][0]["kind"], "remembered");
    env.assert_private(&[&c.event_id]);
    // An empty text from the model is the deterministic fallback.
    env.clock.set(local(0, 12, 30));
    let event = Event {
        event_id: uuid::Uuid::new_v4(),
        schema_version: 1,
        event_type: "owner.message".into(),
        created_at: env.clock.now(),
        source: "dashboard".into(),
        payload: Observation {
            message: "boş".into(),
        },
        thread_id: None,
        privacy: Privacy::Private,
        urgency: Urgency::Normal,
        delivery_state: DeliveryState::Pending,
    };
    env.core.inject(&event, &env.registry, false).unwrap();
    let c = env
        .core
        .compose(&env.registry, &neith_providers::Fake::new())
        .unwrap()
        .unwrap();
    assert_eq!(c.outcome, "fallback_empty");
}

#[test]
fn behaviour_context_has_no_private_tools_and_weather_is_a_tool() {
    let mut env = Env::new(|_| {});
    let status = env.core.tools_status();
    let names = |k: &str| -> Vec<String> {
        status[k]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n.as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(names("owner").len(), 10);
    assert_eq!(
        names("behaviour"),
        ["web_search", "fetch_page", "weather", "play_clip"]
    );
    assert_eq!(
        env.core
            .call_tool("weather", &json!({"when": "now"}))
            .unwrap()["outcome"],
        "weather_unavailable"
    );
    let now = env.clock.now();
    let date = local(0, 12, 0).date_naive();
    let at = |h, m| date.and_time(NaiveTime::from_hms_opt(h, m, 0).unwrap());
    SqliteCache::open(&env.dir.path().join("neith.db"))
        .unwrap()
        .store(&WeatherReading {
            fetched_at: now,
            valid_for: date,
            observed_at: at(12, 0),
            timezone: "Europe/Istanbul".into(),
            temperature_c: 14.4,
            apparent_temperature_c: 13.0,
            weather_code: 61,
            description: "hafif yağmur".into(),
            precipitation_probability: Some(70),
            precipitation_probability_max: Some(80),
            temperature_min_c: 9.0,
            temperature_max_c: 17.0,
            sunrise: at(7, 0),
            sunset: at(17, 0),
            wind_speed_kmh: None,
            wind_gusts_kmh: None,
            hourly: Vec::new(),
            stale: false,
        });
    let now_w = env
        .core
        .call_tool("weather", &json!({"when": "now"}))
        .unwrap();
    assert_eq!(
        (
            &now_w["result"]["description"],
            &now_w["result"]["temperature_c"]
        ),
        (&json!("hafif yağmur"), &json!(14))
    );
    assert!(now_w["result"].get("max_c").is_none());
    let today = env
        .core
        .call_tool("weather", &json!({"when": "today"}))
        .unwrap();
    assert_eq!(today["result"]["precipitation_probability_max"], 80);
    let tomorrow = env
        .core
        .call_tool("weather", &json!({"when": "tomorrow"}))
        .unwrap();
    assert_eq!(tomorrow["result"]["ok"], false);
    // Each direct call is audited without an event.
    let audit = env.core.audit(100).unwrap();
    assert_eq!(
        audit.iter().filter(|a| a["action"] == "tool_call").count(),
        4
    );
    env.clock.set(local(0, 13, 0));
}

#[test]
fn config_keys_parse_and_reject_mistakes() {
    let c = RuntimeConfig::from_toml(
        "[tools]\nmax_rounds = 2\noffer = [\"weather\"]\nsearch_socket = \"/run/neith/s.sock\"\n\
         media_source = \"local\"\n[behaviours]\nsummary_weather = true\n",
    )
    .unwrap();
    assert_eq!(c.tools.max_rounds, 2);
    assert_eq!(c.tools.offer, ["weather"]);
    assert_eq!(c.tools.media_source, "local");
    assert!(c.summary_weather);
    assert!(!RuntimeConfig::default().summary_weather);
    assert_eq!(RuntimeConfig::default().tools.max_rounds, 4);
    for bad in [
        "[tools]\nmax_rounds = 9",
        "[tools]\noffer = [\"shell\"]",
        "[tools]\nsearch_socket = \"relative.sock\"",
        "[tools]\nmedia_source = \"torrent\"",
        "[tools]\nwall_s = 1",
        "[tools]\nmax_result_bytes = 10",
        "[tools]\nunknown = 1",
    ] {
        assert!(RuntimeConfig::from_toml(bad).is_err(), "{bad}");
    }
    let example = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../config/neith.example.toml"),
    )
    .unwrap();
    let parsed = RuntimeConfig::from_toml(&example).unwrap();
    assert_eq!(parsed.tools, RuntimeConfig::default().tools);
    assert!(!parsed.summary_weather);
}
