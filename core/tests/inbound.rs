//! Phone batch 2 (ADR 014): inbound recordings from a fake telephony inbox,
//! transcription through fake STT connectors, the disposition with a canned
//! model value, the envelope (keys, quiet hours), the seeded dice, late echoes,
//! instrument roles and multi-class printers, recordings deletion, and the
//! schema 5 → 6 migration. No hardware, no model, no STT engine.
use chrono::{DateTime, TimeDelta, Utc};
use neith_contracts::*;
use neith_core::{
    inbound::{self, roll, rolled_time},
    stt::{self, SpeechToText},
    CallDefaults, Core, Registry, RuntimeConfig, VirtualClock, SCHEMA_VERSION,
};
use neith_providers::{ComposeRequest, Composed, Disabled, Fake, Provider, ProviderError};
use serde_json::{json, Value};
use std::{
    collections::HashSet,
    io::{BufRead, BufReader, Write},
    os::unix::net::UnixListener,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    thread,
};
use tempfile::TempDir;

const SENTINEL: &str = "TRANSCRIPT_SENTINEL";
const SALT: &str = "00112233445566778899aabbccddeeff";

/// A fake telephony daemon: inbox/ack with persistent acks, health, and
/// calls (always answered). Keeps every call request.
#[derive(Clone, Default)]
struct Daemon {
    items: Arc<Mutex<Vec<Value>>>,
    acked: Arc<Mutex<HashSet<String>>>,
    calls: Arc<Mutex<Vec<Value>>>,
}
impl Daemon {
    fn start(path: &Path) -> Self {
        let daemon = Self::default();
        let listener = UnixListener::bind(path).unwrap();
        let d = daemon.clone();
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
                let r: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
                let response = match r["op"].as_str() {
                    Some("inbox") => {
                        let acked = d.acked.lock().unwrap().clone();
                        let items: Vec<Value> = d
                            .items
                            .lock()
                            .unwrap()
                            .iter()
                            .filter(|i| !acked.contains(i["id"].as_str().unwrap()))
                            .cloned()
                            .collect();
                        json!({"ok": true, "items": items})
                    }
                    Some("ack") => {
                        d.acked
                            .lock()
                            .unwrap()
                            .insert(r["id"].as_str().unwrap_or("").to_owned());
                        json!({"ok": true})
                    }
                    Some(_) => json!({"ok": true, "registered": {"lab-1": true}, "engine": "fake"}),
                    None => {
                        d.calls.lock().unwrap().push(r.clone());
                        json!({"id": r["id"], "outcome": "answered", "ring_ms": 1000, "talk_ms": 3000,
                               "audio_sha256": "ab".repeat(32), "audio_ms": 2000, "error": null})
                    }
                };
                let _ = stream.write_all(format!("{response}\n").as_bytes());
            }
        });
        daemon
    }
    fn calls(&self) -> Vec<Value> {
        self.calls.lock().unwrap().clone()
    }
}

/// A provider wrapper that keeps the facts of every request.
struct Capture<P> {
    inner: P,
    facts: Mutex<Vec<Value>>,
}
impl<P: Provider> Capture<P> {
    fn new(inner: P) -> Self {
        Self {
            inner,
            facts: Mutex::new(Vec::new()),
        }
    }
    fn facts(&self) -> Vec<Value> {
        self.facts.lock().unwrap().clone()
    }
}
impl<P: Provider> Provider for Capture<P> {
    fn name(&self) -> &str {
        self.inner.name()
    }
    fn compose(&self, req: &ComposeRequest) -> Result<Composed, ProviderError> {
        self.facts.lock().unwrap().push(req.facts.clone());
        self.inner.compose(req)
    }
}

/// Istanbul (UTC+3): local `h:m` on 2026-11-02 (a Monday) + `day`.
fn local(day: i64, h: i64, m: i64) -> DateTime<Utc> {
    let base: DateTime<Utc> = "2026-11-02T00:00:00Z".parse().unwrap();
    base + TimeDelta::days(day) + TimeDelta::hours(h - 3) + TimeDelta::minutes(m)
}

fn three_instruments(dir: &Path) -> String {
    format!(
        r#"
[[instrument]]
id = "printer-public"
channel_class = "print_public"
driver = {{ kind = "text-preview" }}
transport = {{ kind = "file", path = "{out}" }}

[[instrument]]
id = "printer-private"
channel_class = "print_private"
role = "bedside slips for private things"
driver = {{ kind = "text-preview" }}
transport = {{ kind = "file", path = "{out}" }}

[[instrument]]
id = "lab-1"
channel_class = "call"
role = "the telephone in the hall"
driver = {{ kind = "speech", ring_timeout_s = 5, max_call_s = 10 }}
transport = {{ kind = "telephony", endpoint = "lab-1", socket = "{sock}" }}
"#,
        out = dir.join("output").display(),
        sock = dir.join("tel.sock").display(),
    )
}
fn single_printer(dir: &Path, classes: &str) -> String {
    format!(
        r#"
[[instrument]]
id = "printer-1"
{classes}
role = "the only printer"
driver = {{ kind = "text-preview" }}
transport = {{ kind = "file", path = "{out}" }}
"#,
        out = dir.join("output").display(),
    )
}

fn config(dir: &Path) -> RuntimeConfig {
    let mut c = RuntimeConfig::default();
    c.telephony.socket = dir.join("tel.sock");
    c.disposition.silence_p = 0.0;
    c.disposition.echo_p = 0.0;
    c
}

struct Env {
    dir: TempDir,
    core: Core,
    registry: Registry,
    clock: VirtualClock,
    daemon: Daemon,
    config: RuntimeConfig,
}
impl Env {
    fn new(instruments: impl Fn(&Path) -> String, tweak: impl Fn(&mut RuntimeConfig)) -> Self {
        let dir = TempDir::new().unwrap();
        let mut config = config(dir.path());
        tweak(&mut config);
        let defaults = CallDefaults {
            atmosphere: config.telephony.atmosphere.clone(),
            engine: None,
        };
        let registry =
            Registry::from_toml_with(&instruments(dir.path()), dir.path(), &defaults).unwrap();
        let clock = VirtualClock::new(local(0, 12, 0));
        let mut core = Core::open_with(&dir.path().join("neith.db"), config.clone()).unwrap();
        core.set_clock(clock.clone());
        core.set_recordings_dir(dir.path().join("recordings"));
        core.set_dice_salt(SALT).unwrap();
        for i in registry.iter() {
            core.set_delivery(&registry, &i.id, true).unwrap();
        }
        let daemon = Daemon::start(&dir.path().join("tel.sock"));
        Self {
            dir,
            core,
            registry,
            clock,
            daemon,
            config,
        }
    }
    fn recordings(&self) -> PathBuf {
        self.dir.path().join("recordings")
    }
    fn output(&self) -> PathBuf {
        self.dir.path().join("output")
    }
    /// The owner leaves a message: WAV + meta files and an inbox item.
    fn leave(&self, id: &str, keys: &str, said_at: DateTime<Utc>, empty: bool) {
        let month = self.recordings().join(said_at.format("%Y-%m").to_string());
        std::fs::create_dir_all(&month).unwrap();
        std::fs::write(month.join(format!("{id}.wav")), b"RIFF....WAVEfake").unwrap();
        let meta = json!({"id": id, "endpoint": "lab-1", "started_at": said_at.to_rfc3339(),
            "ended_at": (said_at + TimeDelta::seconds(9)).to_rfc3339(), "duration_ms": 9000,
            "keys": keys, "hangup_by": "caller", "audio_sha256": "cd".repeat(32), "empty": empty});
        std::fs::write(month.join(format!("{id}.json")), meta.to_string()).unwrap();
        self.daemon.items.lock().unwrap().push(meta);
    }
    /// Poll + transcribe: the event ID of the new phone message.
    fn intake(&mut self, stt: &dyn SpeechToText) -> String {
        let p = self.core.poll_inbox().unwrap();
        assert_eq!((p.received, p.acked, p.error), (1, 1, None));
        let s = self.core.transcribe(stt).unwrap().unwrap();
        assert_no_text(&s);
        s["event_id"].as_str().unwrap().to_owned()
    }
    fn row(&self, id: &str) -> Value {
        self.core.status(&self.registry).unwrap()["events"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["event_id"] == id)
            .cloned()
            .unwrap()
    }
    fn explain(&self, id: &str) -> Value {
        self.core.explain(id).unwrap().unwrap()
    }
    fn dice(&self, id: &str) -> Value {
        let a = self.explain(id)["audit"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["action"] == "dice")
            .cloned()
            .unwrap();
        serde_json::from_str(a["detail"].as_str().unwrap()).unwrap()
    }
    fn prints(&self) -> Vec<String> {
        let Ok(dirs) = std::fs::read_dir(self.output()) else {
            return Vec::new();
        };
        let mut out: Vec<String> = dirs
            .flatten()
            .filter_map(|d| std::fs::read_to_string(d.path().join("print.txt")).ok())
            .collect();
        out.sort();
        out
    }
    fn db(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(self.dir.path().join("neith.db")).unwrap()
    }
    /// Nothing anywhere a person or a log sees carries the owner's words.
    fn assert_private(&self, ids: &[&str]) {
        assert_no_text(&self.core.status(&self.registry).unwrap());
        assert_no_text(&json!(self.core.audit(1000).unwrap()));
        assert_no_text(&json!(self.core.recordings(100).unwrap()));
        assert_no_text(&json!(self.core.memory(None, 100).unwrap()));
        for id in ids {
            assert_no_text(&self.explain(id));
        }
    }
}

fn assert_no_text(v: &Value) {
    let s = v.to_string();
    assert!(
        !s.contains(SENTINEL) && !s.contains("REASON_SENTINEL"),
        "{s}"
    );
}

fn reply(channel: &str, delay: &str, text: &str) -> Value {
    json!({"channel": channel, "delay": delay, "register": "cryptic", "text": text,
           "hook": null, "reason": "REASON_SENTINEL because"})
}

#[test]
fn phone_message_becomes_a_deferred_reply_on_the_chosen_instrument() {
    let mut env = Env::new(three_instruments, |_| {});
    env.leave("rec-1", "", local(0, 11, 14), false);
    let id = env.intake(&stt::Fake::new(&format!("{SENTINEL} kapı açık mı")));
    // Idempotent intake: the acked item does not come back.
    assert_eq!(env.core.poll_inbox().unwrap().received, 0);
    assert!(env.core.transcribe(&stt::Fake::new("x")).unwrap().is_none());
    let row = env.row(&id);
    assert_eq!(
        (&row["state"], &row["decision"], &row["waiting"]),
        (
            &json!("pending"),
            &json!("awaiting_disposition"),
            &json!("disposition")
        )
    );
    let provider = Capture::new(Fake::with_json(reply(
        "printer-private",
        "hours",
        "Kapı hep açıktı.",
    )));
    let d = env.core.dispose(&env.registry, &provider).unwrap().unwrap();
    assert_no_text(&d);
    assert_eq!(
        (&d["decision"], &d["instrument"], &d["delay"]),
        (
            &json!("phone_reply_scheduled"),
            &json!("printer-private"),
            &json!("hours")
        )
    );
    // The model saw the words, the keys and the offered instruments with roles:
    // the private printer and the call on the line the message came from.
    let facts = &provider.facts()[0];
    assert!(facts["transcript"].as_str().unwrap().starts_with(SENTINEL));
    assert_eq!(facts["said_at"], "2026-11-02 11:14");
    assert_eq!(facts["quiet_hours"]["now"], false);
    let offered: Vec<&str> = facts["offered_instruments"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["id"].as_str().unwrap())
        .collect();
    assert_eq!(offered, ["printer-private", "lab-1"]);
    assert_eq!(
        facts["offered_instruments"][0]["role"],
        "bedside slips for private things"
    );
    assert_eq!(facts["offered_instruments"][1]["kind"], "call");
    // The rolled time lies in the `hours` range and is honoured.
    let at = d["deliver_at"].as_i64().unwrap();
    let now = local(0, 12, 0).timestamp();
    assert!((now + 40 * 60..=now + 300 * 60).contains(&at), "{at}");
    assert_eq!(env.row(&id)["waiting"], "scheduled");
    assert!(!env.core.tick(&env.registry).unwrap());
    env.clock.set(DateTime::from_timestamp(at - 1, 0).unwrap());
    assert!(!env.core.tick(&env.registry).unwrap());
    env.clock.set(DateTime::from_timestamp(at, 0).unwrap());
    assert!(env.core.tick(&env.registry).unwrap());
    assert_eq!(env.row(&id)["state"], "delivered");
    let prints = env.prints();
    assert_eq!(prints.len(), 1);
    assert!(
        prints[0].contains("KAYIT 11:14\n\nKapı hep açıktı."),
        "{}",
        prints[0]
    );
    assert!(!prints[0].contains(SENTINEL) && !prints[0].contains("Merhaba"));
    let chain = env.explain(&id);
    assert_eq!(chain["event"]["source"], "phone");
    assert_eq!(chain["event"]["privacy"], "private");
    assert_eq!(chain["instrument"], "printer-private");
    assert_eq!(chain["recording"]["id"], "rec-1");
    assert_eq!(chain["recording"]["stt"], "done");
    let stages: Vec<&str> = chain["policy"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["stage"].as_str().unwrap())
        .collect();
    assert_eq!(stages, ["intake", "disposition"]);
    let actions: Vec<&str> = chain["audit"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["action"].as_str().unwrap())
        .collect();
    assert_eq!(actions, ["phone_message", "disposition", "dice"]);
    assert_eq!(chain["provider_calls"][0]["behaviour"], "phone_disposition");
    assert_eq!([&chain["episodes"][0]["kind"]], [&json!("spoken")]);
    assert!(env.daemon.calls().is_empty());
    // The private reason stays in the recordings table only.
    let reason: String = env
        .db()
        .query_row("SELECT reason FROM recordings", [], |r| r.get(0))
        .unwrap();
    assert!(reason.starts_with("REASON_SENTINEL"));
    env.assert_private(&[&id]);
}

#[test]
fn key_zero_only_remembers() {
    let mut env = Env::new(three_instruments, |_| {});
    env.leave("rec-0", "0#", local(0, 11, 0), false);
    let id = env.intake(&stt::Fake::new(SENTINEL));
    let row = env.row(&id);
    assert_eq!(
        (&row["state"], &row["decision"]),
        (&json!("suppressed"), &json!("remember_only"))
    );
    let provider = Capture::new(Fake::with_json(reply("printer-private", "soon", "x")));
    assert!(env
        .core
        .dispose(&env.registry, &provider)
        .unwrap()
        .is_none());
    assert!(provider.facts().is_empty());
    assert!(env.explain(&id)["provider_calls"]
        .as_array()
        .unwrap()
        .is_empty());
    assert_eq!(env.explain(&id)["episodes"][0]["kind"], "suppressed");
    assert_eq!(env.core.status(&env.registry).unwrap()["memory_records"], 1);
    env.clock.set(local(5, 12, 0));
    assert!(!env.core.tick(&env.registry).unwrap());
    assert!(env.prints().is_empty());
    env.assert_private(&[&id]);
}

#[test]
fn key_nine_gets_a_reply_even_when_the_model_says_none() {
    // Even a certain silence roll cannot drop a key-9 reply.
    let mut env = Env::new(three_instruments, |c| c.disposition.silence_p = 1.0);
    env.leave("rec-9", "9", local(0, 11, 50), false);
    let id = env.intake(&stt::Fake::new(SENTINEL));
    let provider = Capture::new(Fake::with_json(reply("none", "tomorrow", "")));
    let d = env.core.dispose(&env.registry, &provider).unwrap().unwrap();
    assert_eq!(
        (
            &d["decision"],
            &d["instrument"],
            &d["fallback"],
            &d["silenced"]
        ),
        (
            &json!("phone_reply_scheduled"),
            &json!("printer-private"),
            &json!(true),
            &json!(false)
        )
    );
    // Asked twice: the second time without `none` on offer.
    let facts = provider.facts();
    assert_eq!(facts.len(), 2);
    assert_eq!(facts[1]["none_not_allowed"], true);
    let chain = env.explain(&id);
    assert_eq!(chain["provider_calls"].as_array().unwrap().len(), 2);
    let checks = &chain["policy"][1]["checks"];
    assert!(checks
        .as_array()
        .unwrap()
        .iter()
        .any(|c| c["name"] == "key9_reask" && c["passed"] == false));
    // The fallback delay (`hours`) stays before tonight's quiet hours.
    let at = d["deliver_at"].as_i64().unwrap();
    assert!(at <= local(0, 22, 59).timestamp());
    env.clock.set(DateTime::from_timestamp(at, 0).unwrap());
    assert!(env.core.tick(&env.registry).unwrap());
    let prints = env.prints();
    assert_eq!(prints.len(), 1);
    assert!(
        prints[0].contains("KAYIT 11:50\n\nDuydum. Not ettim."),
        "{}",
        prints[0]
    );
    env.assert_private(&[&id]);
}

#[test]
fn key_nine_caps_a_late_delay_at_the_next_allowed_window() {
    let mut env = Env::new(three_instruments, |_| {});
    env.leave("rec-9b", "9", local(0, 12, 0), false);
    let id = env.intake(&stt::Fake::new(SENTINEL));
    let d = env
        .core
        .dispose(
            &env.registry,
            &Fake::with_json(reply("printer-private", "tomorrow", "Yarın değil.")),
        )
        .unwrap()
        .unwrap();
    assert_eq!(d["deliver_at"], local(0, 22, 59).timestamp());
    let detail = env.explain(&id)["policy"][1]["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "key9_cap")
        .unwrap()["detail"]
        .clone();
    assert!(detail.as_str().unwrap().starts_with("capped"), "{detail}");
}

#[test]
fn quiet_hours_hold_a_call_reply_until_they_end() {
    let mut env = Env::new(three_instruments, |_| {});
    env.clock.set(local(0, 23, 30));
    env.leave("rec-q", "", local(0, 23, 20), false);
    let id = env.intake(&stt::Fake::new(SENTINEL));
    let d = env
        .core
        .dispose(
            &env.registry,
            &Fake::with_json(reply("lab-1", "soon", "Uyumadın.")),
        )
        .unwrap()
        .unwrap();
    assert_eq!(d["instrument"], "lab-1");
    // `soon` would ring at night: the envelope moves it to quiet_end.
    assert_eq!(d["deliver_at"], local(1, 8, 0).timestamp());
    let checks = env.explain(&id)["policy"][1]["checks"].clone();
    let quiet = checks
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "quiet_hours")
        .unwrap();
    assert_eq!(quiet["passed"], false);
    assert!(quiet["detail"].as_str().unwrap().starts_with("call_waits"));
    // Even a row made due at night (a retry, a budget wait) does not ring.
    env.db()
        .execute(
            "UPDATE events SET next_attempt_at=?1 WHERE event_id=?2",
            rusqlite::params![local(0, 23, 40).timestamp(), id],
        )
        .unwrap();
    env.clock.set(local(1, 3, 0));
    assert!(!env.core.tick(&env.registry).unwrap());
    assert!(env.daemon.calls().is_empty());
    env.clock.set(local(1, 8, 0));
    assert!(env.core.tick(&env.registry).unwrap());
    let calls = env.daemon.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["text"], "Uyumadın.");
    assert_eq!(calls[0]["atmosphere"], "line");
    assert_eq!(calls[0]["endpoint"], "lab-1");
    assert_eq!(env.row(&id)["ack"], "answered");
    assert!(env.prints().is_empty());
    env.assert_private(&[&id]);
}

#[test]
fn dice_are_deterministic_per_seed_and_explained() {
    let mut env = Env::new(three_instruments, |_| {});
    env.leave("rec-d", "", local(0, 11, 0), false);
    let id = env.intake(&stt::Fake::new(SENTINEL));
    let model = Fake::with_json(reply("printer-private", "soon", "Bir."));
    let d = env.core.dispose(&env.registry, &model).unwrap().unwrap();
    let dice = env.dice(&id);
    let r = roll(SALT.as_bytes(), &id);
    assert_eq!(dice["seed"], r.seed.as_str());
    let close = |v: &Value, x: f64| (v.as_f64().unwrap() - x).abs() < 1e-12;
    assert!(close(&dice["rolls"]["delay"], r.delay));
    assert!(close(&dice["rolls"]["silence"], r.silence));
    let expected = rolled_time(&env.config, local(0, 12, 0), "soon", r.delay);
    assert_eq!(d["deliver_at"], expected.timestamp());
    // Disposing the same event again rolls the same numbers.
    env.db().execute("UPDATE events SET state='pending',decision='awaiting_disposition',instrument=NULL,request=NULL,next_attempt_at=NULL WHERE event_id=?1", [&id]).unwrap();
    let again = env.core.dispose(&env.registry, &model).unwrap().unwrap();
    assert_eq!(again["deliver_at"], d["deliver_at"]);
    // Another salt, another seed.
    assert_ne!(roll(b"another salt", &id).seed, r.seed);
    env.assert_private(&[&id]);
}

#[test]
fn silence_dice_and_late_echo() {
    let mut env = Env::new(three_instruments, |c| {
        c.disposition.silence_p = 1.0;
        c.disposition.echo_p = 1.0;
    });
    env.leave("rec-s", "", local(0, 21, 7), false);
    let id = env.intake(&stt::Fake::new(SENTINEL));
    let d = env
        .core
        .dispose(
            &env.registry,
            &Fake::with_json(reply("printer-private", "soon", "x")),
        )
        .unwrap()
        .unwrap();
    assert_eq!(
        (&d["decision"], &d["silenced"], &d["echo"]),
        (&json!("dice_silence"), &json!(true), &json!(true))
    );
    assert_eq!(env.row(&id)["state"], "suppressed");
    let due = env.dice(&id)["echo_due"].as_i64().unwrap();
    let now = local(0, 12, 0).timestamp();
    assert!((now + 2 * 86_400..now + 6 * 86_400).contains(&due));
    // The first daily summary after the echo is due mentions when, never what.
    let day = (due - local(0, 0, 0).timestamp()) / 86_400 + 1;
    env.clock.set(local(day, 8, 30));
    let s = env.core.schedule(&env.registry).unwrap();
    let (summary, _, _) = &s.behaviours[0];
    let facts: Value = {
        let db = env.db();
        let b: String = db
            .query_row(
                "SELECT body FROM events WHERE event_id=?1",
                [summary],
                |r| r.get(0),
            )
            .unwrap();
        serde_json::from_str(
            serde_json::from_str::<Event>(&b)
                .unwrap()
                .payload
                .message
                .as_str(),
        )
        .unwrap()
    };
    assert_eq!(facts["echo"]["weekday"], "Pazartesi");
    assert_eq!(facts["echo"]["time"], "21:07");
    assert!(env.explain(&id)["audit"]
        .as_array()
        .unwrap()
        .iter()
        .any(|a| a["action"] == "late_echo"));
    assert!(!facts.to_string().contains(SENTINEL));
    env.assert_private(&[&id, summary]);
}

#[test]
fn model_unavailable_falls_back_to_a_plain_print() {
    let mut env = Env::new(three_instruments, |_| {});
    env.leave("rec-f", "", local(0, 11, 0), false);
    let id = env.intake(&stt::Fake::new(SENTINEL));
    let d = env.core.dispose(&env.registry, &Disabled).unwrap().unwrap();
    assert_eq!(
        (&d["instrument"], &d["delay"], &d["fallback"]),
        (&json!("printer-private"), &json!("hours"), &json!(true))
    );
    let calls = env.explain(&id)["provider_calls"].clone();
    assert_eq!(calls[0]["outcome"], "fallback_unavailable");
    env.clock
        .set(DateTime::from_timestamp(d["deliver_at"].as_i64().unwrap(), 0).unwrap());
    assert!(env.core.tick(&env.registry).unwrap());
    assert_eq!(env.prints().len(), 1);
    assert!(env.prints()[0].contains("KAYIT 11:00\n\nDuydum. Not ettim."));
    // A model value with an instrument that was not offered is not trusted either.
    env.leave("rec-g", "", local(0, 11, 5), false);
    let id = env.intake(&stt::Fake::new(SENTINEL));
    let d = env
        .core
        .dispose(
            &env.registry,
            &Fake::with_json(reply("printer-public", "soon", "x")),
        )
        .unwrap()
        .unwrap();
    assert_eq!(
        (&d["instrument"], &d["fallback"]),
        (&json!("printer-private"), &json!(true))
    );
    env.assert_private(&[&id]);
}

#[test]
fn single_printer_with_channel_classes_receives_private_phone_replies() {
    let mut env = Env::new(
        |d| single_printer(d, r#"channel_classes = ["print_public", "print_private"]"#),
        |_| {},
    );
    let described = env.registry.describe();
    assert_eq!(
        described[0]["channel_classes"],
        json!(["print_public", "print_private"])
    );
    assert_eq!(described[0]["role"], "the only printer");
    let status = env.core.status(&env.registry).unwrap();
    assert_eq!(status["instruments"][0]["role"], "the only printer");
    env.leave("rec-1", "", local(0, 11, 0), false);
    let id = env.intake(&stt::Fake::new(SENTINEL));
    let d = env
        .core
        .dispose(
            &env.registry,
            &Fake::with_json(reply("printer-1", "soon", "Tek kâğıt.")),
        )
        .unwrap()
        .unwrap();
    assert_eq!(d["instrument"], "printer-1");
    env.clock
        .set(DateTime::from_timestamp(d["deliver_at"].as_i64().unwrap(), 0).unwrap());
    assert!(env.core.tick(&env.registry).unwrap());
    assert_eq!(env.row(&id)["state"], "delivered");
    // The same printer also takes public observations and private ones.
    for privacy in [Privacy::Public, Privacy::Private] {
        let e = Event {
            event_id: uuid::Uuid::new_v4(),
            schema_version: 1,
            event_type: "observation.manual".into(),
            created_at: env.core.now(),
            source: "test".into(),
            payload: Observation {
                message: format!("gözlem {privacy:?}"),
            },
            thread_id: None,
            privacy,
            urgency: Urgency::Normal,
            delivery_state: DeliveryState::Pending,
        };
        assert!(env.core.inject(&e, &env.registry, false).unwrap());
        assert!(env.core.tick(&env.registry).unwrap());
        assert_eq!(env.row(&e.event_id.to_string())["instrument"], "printer-1");
    }
    assert_eq!(env.prints().len(), 3);
    env.assert_private(&[&id]);
}

#[test]
fn without_a_private_class_nothing_is_offered() {
    let mut env = Env::new(
        |d| single_printer(d, r#"channel_class = "print_public""#),
        |_| {},
    );
    env.leave("rec-1", "9", local(0, 11, 0), false);
    let id = env.intake(&stt::Fake::new(SENTINEL));
    let provider = Capture::new(Fake::with_json(reply("printer-1", "soon", "x")));
    let d = env.core.dispose(&env.registry, &provider).unwrap().unwrap();
    assert_eq!(d["decision"], "no_offered_instrument");
    assert!(provider.facts().is_empty());
    assert_eq!(env.row(&id)["state"], "suppressed");
}

#[test]
fn recordings_list_and_delete() {
    let mut env = Env::new(three_instruments, |_| {});
    env.leave("rec-a", "", local(0, 11, 0), false);
    let a = env.intake(&stt::Fake::new(SENTINEL));
    env.core
        .dispose(&env.registry, &Fake::with_json(reply("none", "soon", "")))
        .unwrap();
    env.leave("rec-b", "", local(0, 11, 30), true);
    let b = env.intake(&stt::Fake::new(SENTINEL));
    let list = env.core.recordings(10).unwrap();
    assert_eq!(list.len(), 2);
    assert_eq!(
        (
            &list[0]["id"],
            &list[0]["stt"],
            &list[0]["audio"],
            &list[0]["transcript"]
        ),
        (&json!("rec-a"), &json!("done"), &json!(true), &json!(true))
    );
    // An empty recording needs no transcription; its message has no words.
    assert_eq!(
        (&list[1]["stt"], &list[1]["empty"]),
        (&json!("not_needed"), &json!(true))
    );
    let wav = env.recordings().join("2026-11/rec-a.wav");
    assert!(wav.exists());
    assert!(env.core.delete_recording("rec-a").unwrap());
    assert!(!wav.exists() && !wav.with_extension("json").exists());
    assert!(!env.core.delete_recording("rec-a").unwrap());
    let (transcript, deleted): (String, Option<i64>) = env
        .db()
        .query_row(
            "SELECT transcript,deleted_at FROM recordings WHERE id='rec-a'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(transcript, "[redacted]");
    assert!(deleted.is_some());
    let body: String = env
        .db()
        .query_row("SELECT body FROM events WHERE event_id=?1", [&a], |r| {
            r.get(0)
        })
        .unwrap();
    assert!(!body.contains(SENTINEL));
    assert!(env.explain(&a)["audit"]
        .as_array()
        .unwrap()
        .iter()
        .any(|x| x["action"] == "recording_deleted"));
    let list = env.core.recordings(10).unwrap();
    assert_eq!(
        (&list[0]["audio"], &list[0]["transcript"]),
        (&json!(false), &json!(false))
    );
    assert_eq!(env.core.delete_all_recordings().unwrap(), 1);
    assert!(!env.recordings().join("2026-11/rec-b.wav").exists());
    // A pending reply keeps its own text while the owner's words go.
    let pending = env
        .db()
        .query_row("SELECT body FROM events WHERE event_id=?1", [&b], |r| {
            r.get::<_, String>(0)
        })
        .unwrap();
    assert!(!pending.contains(SENTINEL));
    env.assert_private(&[&a, &b]);
}

#[test]
fn recordings_retention_deletes_old_audio_when_configured() {
    let mut env = Env::new(three_instruments, |c| {
        let mut r = c.retention.unwrap();
        r.recordings_days = 7;
        c.retention = Some(r);
    });
    env.leave("rec-old", "0", local(0, 11, 0), false);
    env.intake(&stt::Fake::new(SENTINEL));
    env.clock.set(local(8, 12, 0));
    let s = env.core.schedule(&env.registry).unwrap();
    assert_eq!(s.retention.unwrap()["recordings_deleted"], 1);
    assert!(!env.recordings().join("2026-11/rec-old.wav").exists());
}

#[test]
fn stt_retries_then_gives_up_and_disabled_skips() {
    let mut env = Env::new(three_instruments, |_| {});
    env.leave("rec-r", "9", local(0, 11, 0), false);
    assert_eq!(env.core.poll_inbox().unwrap().received, 1);
    let service = stt::Service {
        socket: env.dir.path().join("missing-stt.sock"),
    };
    let mut t = local(0, 12, 0);
    for attempt in 1..=3 {
        let s = env.core.transcribe(&service).unwrap().unwrap();
        assert_eq!(
            (&s["result"], &s["code"]),
            (&json!("retry"), &json!("stt_unavailable")),
            "{attempt}"
        );
        assert!(env.core.transcribe(&service).unwrap().is_none());
        t += TimeDelta::seconds(900);
        env.clock.set(t);
    }
    let s = env.core.transcribe(&service).unwrap().unwrap();
    assert_eq!(s["result"], "failed");
    let id = s["event_id"].as_str().unwrap().to_owned();
    let body: String = env
        .db()
        .query_row("SELECT body FROM events WHERE event_id=?1", [&id], |r| {
            r.get(0)
        })
        .unwrap();
    assert!(body.contains(inbound::NO_WORDS));
    // Keys still count: key 9 is answered without words.
    let provider = Capture::new(Fake::with_json(reply(
        "printer-private",
        "soon",
        "Sesin gelmedi.",
    )));
    assert_eq!(
        env.core.dispose(&env.registry, &provider).unwrap().unwrap()["decision"],
        "phone_reply_scheduled"
    );
    assert!(provider.facts()[0]["transcript"].is_null());
    env.leave("rec-x", "", local(0, 13, 0), false);
    assert_eq!(env.core.poll_inbox().unwrap().received, 1);
    assert_eq!(
        env.core.transcribe(&stt::Disabled).unwrap().unwrap()["result"],
        "skipped"
    );
    let audit = env.core.audit(100).unwrap();
    assert_eq!(
        audit.iter().filter(|a| a["action"] == "stt_retry").count(),
        3
    );
    // Without a telephony daemon, a poll reports the code and stores nothing.
    let gone = env
        .core
        .poll_inbox_at(&env.dir.path().join("none.sock"))
        .unwrap();
    assert_eq!(
        (gone.received, gone.error),
        (0, Some(call_codes::UNAVAILABLE))
    );
}

#[test]
fn paused_core_does_not_dispose() {
    let mut env = Env::new(three_instruments, |_| {});
    env.leave("rec-p", "", local(0, 11, 0), false);
    let id = env.intake(&stt::Fake::new(SENTINEL));
    env.core.pause(true).unwrap();
    assert!(env
        .core
        .dispose(&env.registry, &Disabled)
        .unwrap()
        .is_none());
    assert_eq!(env.row(&id)["waiting"], "paused");
    env.core.pause(false).unwrap();
    assert!(env
        .core
        .dispose(&env.registry, &Disabled)
        .unwrap()
        .is_some());
}

#[test]
fn roles_and_channel_classes_are_validated() {
    let dir = TempDir::new().unwrap();
    let out = dir.path().join("o");
    let p = |extra: &str| {
        format!("[[instrument]]\nid = \"p\"\n{extra}\ndriver = {{ kind = \"text-preview\" }}\ntransport = {{ kind = \"file\", path = \"{}\" }}\n", out.display())
    };
    for bad in [
        p(""),
        p("channel_class = \"print_public\"\nchannel_classes = [\"print_private\"]"),
        p("channel_classes = []"),
        p("channel_classes = [\"print_public\", \"print_public\"]"),
        p("channel_classes = [\"print_public\", \"call\"]"),
        p(&format!(
            "channel_class = \"print_public\"\nrole = \"{}\"",
            "x".repeat(201)
        )),
        p("channel_class = \"print_public\"\nrole = \" \""),
        format!(
            "{}{}",
            p("channel_classes = [\"print_public\", \"print_private\"]"),
            p("channel_class = \"print_private\"").replace("id = \"p\"", "id = \"q\"")
        ),
    ] {
        assert!(Registry::from_toml(&bad, &out).is_err(), "{bad}");
    }
    let ok = Registry::from_toml(
        &p("channel_classes = [\"print_private\", \"print_public\"]\nrole = \"kitchen\""),
        &out,
    )
    .unwrap();
    let i = ok.get("p").unwrap();
    assert_eq!(i.channel_class, ChannelClass::PrintPrivate);
    assert!(i.serves(ChannelClass::PrintPublic) && i.accepts(Privacy::Private));
    assert_eq!(ok.route(ChannelClass::PrintPublic).unwrap().id, "p");
}

fn v5_database(path: &Path) {
    let db = rusqlite::Connection::open(path).unwrap();
    db.execute_batch("PRAGMA foreign_keys=OFF;").unwrap();
    for sql in [
        include_str!("../migrations/001_initial.sql"),
        include_str!("../migrations/002_dispatch.sql"),
        include_str!("../migrations/003_gate_budget_audit.sql"),
        include_str!("../migrations/004_policy.sql"),
        include_str!("../migrations/005_behaviour.sql"),
    ] {
        db.execute_batch(sql).unwrap();
    }
}

#[test]
fn schema_five_database_migrates_to_six() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("neith.db");
    v5_database(&path);
    let core = Core::open(&path).unwrap();
    assert!(core.recordings(10).unwrap().is_empty());
    drop(core);
    let db = rusqlite::Connection::open(&path).unwrap();
    assert_eq!(
        db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        SCHEMA_VERSION
    );
    assert_eq!(SCHEMA_VERSION, 6);
    let cols: Vec<String> = db
        .prepare("SELECT name FROM pragma_table_info('recordings')")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    for c in [
        "id",
        "path",
        "audio_sha256",
        "duration_ms",
        "keys",
        "started_at",
        "empty",
        "transcript",
        "stt_engine",
        "stt_model",
        "transcribed_at",
        "event_id",
        "deleted_at",
    ] {
        assert!(cols.iter().any(|x| x == c), "{c}");
    }
}
