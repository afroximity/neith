//! M4/M5 (ADR 010): the call channel against a fake telephony daemon socket.
//! Outcomes, instrument retry backoff, the voicemail event, budgets, the gate,
//! quiet hours, printer independence and `machinectl call` arguments.
use chrono::{DateTime, TimeDelta, Utc};
use neith_contracts::*;
use neith_core::{call, Core, Lane, Registry, RuntimeConfig, VirtualClock};
use serde_json::{json, Value};
use std::{
    io::{BufRead, BufReader, Write},
    os::unix::net::UnixListener,
    path::{Path, PathBuf},
    process::Command,
    sync::{mpsc, Arc, Mutex},
    thread,
    time::{Duration, Instant},
};
use tempfile::TempDir;
use uuid::Uuid;

/// What the fake daemon does with the next call request.
enum Reply {
    Outcome(&'static str),
    /// Holds the connection open until the sender is dropped or signals, then closes it.
    Hang(mpsc::Receiver<()>),
}

/// A fake `neith-telephony` socket: answers each connection from a script
/// (the last entry repeats) and keeps every request line.
struct FakeDaemon {
    requests: Arc<Mutex<Vec<Value>>>,
}
impl FakeDaemon {
    fn start(path: &Path, script: Vec<Reply>) -> Self {
        let listener = UnixListener::bind(path).unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&requests);
        thread::spawn(move || {
            let mut script = script.into_iter();
            let mut last = "answered";
            for stream in listener.incoming() {
                let Ok(stream) = stream else { return };
                let mut line = String::new();
                if BufReader::new(stream.try_clone().unwrap())
                    .read_line(&mut line)
                    .is_err()
                {
                    continue;
                }
                let request: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
                seen.lock().unwrap().push(request.clone());
                let outcome = match script.next() {
                    Some(Reply::Outcome(o)) => {
                        last = o;
                        o
                    }
                    Some(Reply::Hang(release)) => {
                        let _ = release.recv();
                        continue;
                    }
                    None => last,
                };
                let response = json!({"id": request["id"], "outcome": outcome, "ring_ms": 2000,
                    "talk_ms": 6000, "audio_sha256": "cd".repeat(32), "audio_ms": 4500, "error": null});
                let mut stream = stream;
                let _ = stream.write_all(format!("{response}\n").as_bytes());
            }
        });
        Self { requests }
    }
    fn requests(&self) -> Vec<Value> {
        self.requests.lock().unwrap().clone()
    }
}

const TEXT: &str = "CALL_SENTINEL kapı açıldı";

fn instruments(dir: &Path, retry: &str) -> String {
    format!(
        r#"
[[instrument]]
id = "printer-sim"
channel_class = "print_public"
driver = {{ kind = "text-preview" }}
transport = {{ kind = "file", path = "{out}" }}

[[instrument]]
id = "lab-1"
channel_class = "call"
driver = {{ kind = "speech", preset = "robot-1", pre_silence_ms = 1200, ring_timeout_s = 5, max_call_s = 10 }}
transport = {{ kind = "telephony", endpoint = "lab-1", socket = "{sock}" }}
{retry}
"#,
        out = dir.join("output").display(),
        sock = dir.join("tel.sock").display(),
    )
}

/// Istanbul is UTC+3: local `h:m` on 2026-11-02.
fn local(h: u32, m: u32) -> DateTime<Utc> {
    let base: DateTime<Utc> = "2026-11-02T00:00:00Z".parse().unwrap();
    base + TimeDelta::hours(i64::from(h) - 3) + TimeDelta::minutes(i64::from(m))
}
fn no_quiet() -> RuntimeConfig {
    let mut c = RuntimeConfig::default();
    c.quiet_end = c.quiet_start;
    c
}

struct Env {
    dir: TempDir,
    core: Core,
    registry: Registry,
    clock: VirtualClock,
    config: RuntimeConfig,
}
impl Env {
    fn new(config: RuntimeConfig, retry: &str, enable: bool) -> Self {
        let dir = TempDir::new().unwrap();
        let registry = Registry::from_toml(&instruments(dir.path(), retry), dir.path()).unwrap();
        let clock = VirtualClock::new(local(12, 0));
        let mut core = Core::open_with(&dir.path().join("neith.db"), config.clone()).unwrap();
        core.set_clock(clock.clone());
        if enable {
            core.set_delivery(&registry, "lab-1", true).unwrap();
        }
        Self {
            dir,
            core,
            registry,
            clock,
            config,
        }
    }
    fn socket(&self) -> PathBuf {
        self.dir.path().join("tel.sock")
    }
    fn call(&mut self, text: &str, urgent: bool) -> String {
        let e = call::call_event(text, urgent, self.core.now()).unwrap();
        assert!(self
            .core
            .inject_to(&e, &self.registry, false, Some("lab-1"))
            .unwrap());
        e.event_id.to_string()
    }
    fn outcome(&self, id: &str) -> Value {
        self.core.call_outcome(id).unwrap().unwrap()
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
    fn lab(&self) -> Value {
        self.core.status(&self.registry).unwrap()["instruments"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["id"] == "lab-1")
            .cloned()
            .unwrap()
    }
    fn explain(&self, id: &str) -> Value {
        self.core.explain(id).unwrap().unwrap()
    }
}

fn assert_no_text(v: &Value) {
    assert!(!v.to_string().contains("CALL_SENTINEL"), "{v}");
}

#[test]
fn answered_call_is_delivered_with_an_answered_ack() {
    let mut env = Env::new(no_quiet(), "", true);
    let daemon = FakeDaemon::start(&env.socket(), vec![Reply::Outcome("answered")]);
    let id = env.call(TEXT, false);
    assert_eq!(env.row(&id)["decision"], "eligible_owner_call");
    assert!(env.core.tick(&env.registry).unwrap());
    let out = env.outcome(&id);
    assert_eq!(out["state"], "delivered");
    assert_eq!(out["ack"], "answered");
    assert_eq!(out["call"]["talk_ms"], 6000);
    assert_eq!(out["settled"], true);
    assert!(out["voicemail_event"].is_null());
    assert_eq!(env.row(&id)["ack"], "answered");
    let requests = daemon.requests();
    assert_eq!(requests.len(), 1);
    let r = &requests[0];
    assert_eq!(r["endpoint"], "lab-1");
    assert_eq!(r["caller_id"], "NEITH");
    assert_eq!(r["text"], TEXT);
    assert_eq!(r["delivery_id"], id.as_str());
    assert_eq!(
        (&r["preset"], &r["ring_timeout_s"], &r["max_call_s"]),
        (&json!("robot-1"), &json!(5), &json!(10))
    );
    let chain = env.explain(&id);
    assert_eq!(chain["receipt"]["result"], "answered");
    assert_eq!(chain["event"]["event_type"], "owner.call");
    assert_no_text(&chain);
    assert_no_text(&out);
    assert_no_text(&env.core.status(&env.registry).unwrap());
    // Answered calls count toward the call budget.
    assert_eq!(env.lab()["budget"]["used_hour"], 1);
}

#[test]
fn unanswered_call_retries_with_instrument_backoff_then_records_a_voicemail_event() {
    let mut env = Env::new(no_quiet(), "retry = { backoff_s = [300] }", true);
    let daemon = FakeDaemon::start(&env.socket(), vec![Reply::Outcome("no_answer")]);
    let id = env.call(TEXT, false);
    assert!(env.core.tick(&env.registry).unwrap());
    let row = env.row(&id);
    assert_eq!(
        (&row["state"], &row["last_error"], &row["waiting"]),
        (
            &json!("pending"),
            &json!("call_no_answer"),
            &json!("retry_backoff")
        )
    );
    assert_eq!(row["next_attempt_at"], env.clock.now().timestamp() + 300);
    env.clock.advance(TimeDelta::seconds(299));
    assert!(!env.core.tick(&env.registry).unwrap());
    env.clock.advance(TimeDelta::seconds(1));
    assert!(env.core.tick(&env.registry).unwrap());
    let out = env.outcome(&id);
    assert_eq!(
        (&out["state"], &out["attempts"], &out["last_error"]),
        (&json!("failed"), &json!(2), &json!("call_no_answer"))
    );
    assert_eq!(daemon.requests().len(), 2);
    // Nothing was heard: no-answer attempts cost no call budget.
    assert_eq!(env.lab()["budget"]["used_hour"], 0);
    let vm = out["voicemail_event"].as_str().unwrap().to_owned();
    let chain = env.explain(&vm);
    assert_eq!(chain["event"]["event_type"], "telephone.unanswered");
    assert_eq!(chain["event"]["source"], "neith.telephony");
    assert_eq!(chain["event"]["thread_id"], id.as_str());
    assert_eq!(
        (&chain["state"], &chain["decision"]),
        (&json!("suppressed"), &json!("telephone_unanswered"))
    );
    assert!(chain["attempts"].as_array().unwrap().is_empty());
    assert_eq!(chain["episodes"][0]["kind"], "suppressed");
    assert_eq!(chain["audit"][0]["action"], "telephone_unanswered");
    let call_audit = env.explain(&id)["audit"].clone();
    assert!(call_audit
        .as_array()
        .unwrap()
        .iter()
        .any(|a| a["action"] == "telephone_unanswered"
            && a["detail"].as_str().unwrap().contains(&vm)));
    // The voicemail event never routes or speaks.
    assert!(!env.core.tick(&env.registry).unwrap());
    assert_no_text(&chain);
}

#[test]
fn busy_records_voicemail_but_rejected_and_failed_do_not() {
    let mut env = Env::new(no_quiet(), "retry = { backoff_s = [] }", true);
    let _daemon = FakeDaemon::start(
        &env.socket(),
        vec![
            Reply::Outcome("busy"),
            Reply::Outcome("rejected"),
            Reply::Outcome("failed"),
            Reply::Outcome("invalid"),
        ],
    );
    let mut results = Vec::new();
    for _ in 0..4 {
        let id = env.call(TEXT, false);
        assert!(env.core.tick(&env.registry).unwrap());
        let out = env.outcome(&id);
        assert_eq!(out["state"], "failed");
        results.push((
            out["last_error"].as_str().unwrap().to_owned(),
            out["voicemail_event"].is_string(),
        ));
    }
    assert_eq!(
        results,
        [
            ("call_busy".into(), true),
            ("call_rejected".into(), false),
            ("call_failed".into(), false),
            ("call_invalid".into(), false)
        ]
    );
    // Busy and rejected are pre-message; failed and invalid count (conservative).
    assert_eq!(env.lab()["budget"]["used_hour"], 2);
}

#[test]
fn telephony_outage_is_retried_and_not_budget_counted() {
    let mut env = Env::new(no_quiet(), "", true);
    let id = env.call(TEXT, true);
    assert!(env.core.tick(&env.registry).unwrap());
    let row = env.row(&id);
    assert_eq!(
        (&row["state"], &row["last_error"]),
        (&json!("pending"), &json!("telephony_unavailable"))
    );
    // Call instruments default to 300 s then 900 s, not Core's 15/60 s.
    assert_eq!(row["next_attempt_at"], env.clock.now().timestamp() + 300);
    assert_eq!(env.lab()["budget"]["used_hour"], 0);
    let _daemon = FakeDaemon::start(&env.socket(), vec![Reply::Outcome("answered")]);
    env.clock.advance(TimeDelta::seconds(300));
    assert!(env.core.tick(&env.registry).unwrap());
    assert_eq!(env.outcome(&id)["state"], "delivered");
    assert_eq!(env.lab()["budget"]["used_hour"], 1);
}

#[test]
fn calls_in_quiet_hours_need_urgent_and_carry_public_content_only() {
    let mut env = Env::new(RuntimeConfig::default(), "", true);
    env.clock.set(local(2, 0));
    let normal = env.call(TEXT, false);
    let row = env.row(&normal);
    assert_eq!(
        (&row["state"], &row["decision"]),
        (&json!("suppressed"), &json!("quiet_hours_call"))
    );
    let urgent = env.call(TEXT, true);
    assert_eq!(env.row(&urgent)["decision"], "eligible_owner_call");
    // Owner calls bypass novelty: the same words again still route.
    let again = env.call(TEXT, true);
    assert_eq!(env.row(&again)["decision"], "eligible_owner_call");
    let mut private = call::call_event(TEXT, true, env.core.now()).unwrap();
    private.privacy = Privacy::Private;
    env.core.inject(&private, &env.registry, false).unwrap();
    assert_eq!(
        env.row(&private.event_id.to_string())["decision"],
        "private_call_unsupported"
    );
    // An observation never takes the call channel.
    let mut obs = call::call_event("kapı", true, env.core.now()).unwrap();
    obs.event_type = "observation.manual".into();
    env.core.inject(&obs, &env.registry, false).unwrap();
    assert_eq!(
        env.row(&obs.event_id.to_string())["instrument"],
        "printer-sim"
    );
}

#[test]
fn call_instruments_start_disabled_and_have_a_call_budget() {
    let mut env = Env::new(no_quiet(), "", false);
    let _daemon = FakeDaemon::start(&env.socket(), vec![Reply::Outcome("answered")]);
    let lab = env.lab();
    assert_eq!(lab["delivery_enabled"], false);
    assert_eq!(
        (&lab["budget"]["per_hour"], &lab["budget"]["per_day"]),
        (&json!(3), &json!(10))
    );
    let first = env.call(TEXT, false);
    assert!(!env.core.tick(&env.registry).unwrap());
    assert_eq!(env.row(&first)["waiting"], "delivery_disabled");
    env.core.set_delivery(&env.registry, "lab-1", true).unwrap();
    let mut ids = vec![first];
    for _ in 0..3 {
        ids.push(env.call(TEXT, false));
    }
    while env.core.tick(&env.registry).unwrap() {}
    // Owner calls are explicit requests: the budget never holds them, but they
    // count, so the instrument is over budget for everything else.
    let states: Vec<Value> = ids.iter().map(|id| env.row(id)["state"].clone()).collect();
    assert_eq!(states, ["delivered"; 4]);
    assert_eq!(env.lab()["budget"]["used_hour"], 4);
    assert!(env.lab()["budget"]["next_slot_at"].is_i64());
    let fifth = env.call(TEXT, false);
    assert_eq!(env.row(&fifth)["waiting"], Value::Null);
    // `delivery disable` is the phone-only emergency stop, owner calls included.
    env.core
        .set_delivery(&env.registry, "lab-1", false)
        .unwrap();
    assert!(!env.core.tick(&env.registry).unwrap());
    assert_eq!(env.row(&fifth)["waiting"], "delivery_disabled");
}

#[test]
fn hung_telephony_does_not_delay_printer_jobs() {
    let mut env = Env::new(no_quiet(), "", true);
    let (release, hold) = mpsc::channel();
    let _daemon = FakeDaemon::start(&env.socket(), vec![Reply::Hang(hold)]);
    let call_id = env.call(TEXT, false);
    // The print lane never claims a call job.
    assert!(!env.core.tick_lane(&env.registry, Lane::Print).unwrap());
    let mut call_core =
        Core::open_with(&env.dir.path().join("neith.db"), env.config.clone()).unwrap();
    call_core.set_clock(env.clock.clone());
    thread::scope(|s| {
        let registry = &env.registry;
        let worker = s.spawn(move || call_core.tick_lane(registry, Lane::Call).unwrap());
        let deadline = Instant::now() + Duration::from_secs(5);
        while env.row(&call_id)["state"] != "dispatching" {
            assert!(Instant::now() < deadline, "call never dispatched");
            thread::sleep(Duration::from_millis(20));
        }
        let mut printed = call::call_event("kapı açıldı", false, env.core.now()).unwrap();
        printed.event_type = "observation.manual".into();
        env.core.inject(&printed, registry, false).unwrap();
        let started = Instant::now();
        assert!(env.core.tick_lane(registry, Lane::Print).unwrap());
        assert!(started.elapsed() < Duration::from_secs(3));
        assert_eq!(env.row(&printed.event_id.to_string())["state"], "delivered");
        assert_eq!(env.row(&call_id)["state"], "dispatching");
        // The daemon dies mid-call: in doubt, terminal, never resent.
        release.send(()).unwrap();
        assert!(worker.join().unwrap());
    });
    let out = env.outcome(&call_id);
    assert_eq!(
        (&out["state"], &out["last_error"]),
        (&json!("failed"), &json!("telephony_protocol"))
    );
    assert_eq!(env.lab()["budget"]["used_hour"], 1);
}

#[test]
fn recover_dead_letters_an_in_flight_call() {
    let mut env = Env::new(no_quiet(), "", true);
    let id = env.call(TEXT, false);
    let claim = env.core.claim(&env.registry).unwrap().unwrap();
    assert_eq!(claim.instrument_id, "lab-1");
    assert_eq!(
        claim.retry_backoff,
        [Duration::from_secs(300), Duration::from_secs(900)]
    );
    assert_eq!(claim.payload.media_type, CallIntent::MEDIA_TYPE);
    assert_eq!(env.core.recover().unwrap(), 1);
    assert_eq!(env.outcome(&id)["state"], "dead_letter");
}

#[test]
fn call_instrument_config_is_validated() {
    let dir = TempDir::new().unwrap();
    let ok = instruments(dir.path(), "");
    let two = format!(
        "{ok}\n[[instrument]]\nid = \"phone-1\"\nchannel_class = \"call\"\ndriver = {{ kind = \"speech\" }}\ntransport = {{ kind = \"telephony\", endpoint = \"ht802-1\" }}\n"
    );
    let registry = Registry::from_toml(&two, dir.path()).unwrap();
    // Policy routes to the first call instrument; `machinectl call` names one.
    assert_eq!(registry.route(ChannelClass::Call).unwrap().id, "lab-1");
    let described = registry.describe();
    assert_eq!(described[2]["transport"], "telephony");
    assert_eq!(described[2]["limits"]["per_hour"], 3);
    assert_eq!(described[2]["retry_backoff_s"], json!([300, 900]));
    for bad in [
        ok.replace("kind = \"speech\"", "kind = \"text-preview\""),
        ok.replace(
            "channel_class = \"call\"",
            "channel_class = \"print_private\"",
        ),
        ok.replace("ring_timeout_s = 5", "ring_timeout_s = 500"),
        ok.replace("preset = \"robot-1\"", "preset = \"Robot 1\""),
        ok.replace("endpoint = \"lab-1\"", "endpoint = \"lab 1\""),
        ok.replace("endpoint = \"lab-1\", ", ""),
        format!("{ok}retry = {{ backoff_s = [0] }}\n"),
        format!("{ok}retry = {{ backoff_s = [1, 2, 3, 4, 5, 6] }}\n"),
    ] {
        assert!(Registry::from_toml(&bad, dir.path()).is_err(), "{bad}");
    }
}

fn machinectl(dir: &Path, args: &[&str]) -> (bool, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_machinectl"))
        .args(args)
        .env("NEITH_DB", dir.join("neith.db"))
        .env("NEITH_OUTPUT", dir.join("output"))
        .env("NEITH_INSTRUMENTS", dir.join("instruments.toml"))
        .env("NEITH_CONFIG", dir.join("neith.toml"))
        .env("NEITH_PROVIDER", "fake")
        .output()
        .unwrap();
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn machinectl_call_validates_arguments_and_never_prints_the_text() {
    let dir = TempDir::new().unwrap();
    std::fs::write(
        dir.path().join("instruments.toml"),
        instruments(dir.path(), ""),
    )
    .unwrap();
    std::fs::write(
        dir.path().join("neith.toml"),
        "[schedule]\nquiet_start = \"00:00\"\nquiet_end = \"00:00\"\n",
    )
    .unwrap();
    let long = format!("CALL_SENTINEL {}", "a".repeat(1000));
    for args in [
        &["call", "lab-1"][..],
        &["call", "nope", "CALL_SENTINEL"],
        &["call", "printer-sim", "CALL_SENTINEL"],
        &["call", "lab-1", "CALL_SENTINEL", "--wait", "0"],
        &["call", "lab-1", "CALL_SENTINEL", "--wait", "x"],
        &["call", "lab-1", "CALL_SENTINEL", "--loud"],
        &["call", "lab-1", &long],
        &["call", "lab-1", " "],
    ] {
        let (ok, stdout, stderr) = machinectl(dir.path(), args);
        assert!(!ok, "{args:?}");
        assert!(!(stdout + &stderr).contains("CALL_SENTINEL"), "{args:?}");
    }
    let (ok, stdout, stderr) = machinectl(dir.path(), &["call", "lab-1", TEXT, "--wait", "1"]);
    assert!(ok, "{stderr}");
    assert!(!stdout.contains("CALL_SENTINEL"));
    let lines: Vec<Value> = stdout
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines[0]["action"], "call");
    assert_eq!(lines[0]["decision"], "eligible_owner_call");
    assert_eq!(lines[0]["state"], "pending");
    // No worker here, and the gate of a new call instrument is off.
    assert_eq!(lines[1]["action"], "call_result");
    assert_eq!(lines[1]["settled"], false);
    assert_eq!(lines[1]["waiting"], "delivery_disabled");
    assert!(Uuid::parse_str(lines[1]["event_id"].as_str().unwrap()).is_ok());
}
