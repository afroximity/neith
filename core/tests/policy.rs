//! M2-01/M2-02: virtual clock, scheduler heartbeat, quiet hours, novelty,
//! communication budget, deferred owner messages and the `explain` chain.
use chrono::{DateTime, TimeDelta, Utc};
use neith_contracts::*;
use neith_core::{Core, Registry, RuntimeConfig, VirtualClock, SCHEMA_VERSION};
use serde_json::Value;
use std::path::{Path, PathBuf};
use tempfile::TempDir;
use uuid::Uuid;

/// Europe/Istanbul is UTC+3 all year: local `h:m` on 2026-11-02 (a Monday).
fn local(day: u32, h: u32, m: u32) -> DateTime<Utc> {
    let base: DateTime<Utc> = "2026-11-02T00:00:00Z".parse().unwrap();
    base + TimeDelta::days(i64::from(day))
        + TimeDelta::hours(i64::from(h) - 3)
        + TimeDelta::minutes(i64::from(m))
}

struct Env {
    dir: TempDir,
    core: Core,
    registry: Registry,
    clock: VirtualClock,
    config: RuntimeConfig,
}
impl Env {
    fn new(config: RuntimeConfig, at: DateTime<Utc>) -> Self {
        let dir = TempDir::new().unwrap();
        let registry = Registry::simulator(&dir.path().join("output"));
        let clock = VirtualClock::new(at);
        let mut core = Core::open_with(&dir.path().join("neith.db"), config.clone()).unwrap();
        core.set_clock(clock.clone());
        Self {
            dir,
            core,
            registry,
            clock,
            config,
        }
    }
    fn db(&self) -> PathBuf {
        self.dir.path().join("neith.db")
    }
    fn reopen(&mut self) {
        self.core = Core::open_with(&self.db(), self.config.clone()).unwrap();
        self.core.set_clock(self.clock.clone());
    }
    fn inject(&mut self, e: &Event) -> Value {
        assert!(self.core.inject(e, &self.registry, false).unwrap());
        self.row(e)
    }
    fn row(&self, e: &Event) -> Value {
        let status = self.core.status(&self.registry).unwrap();
        status["events"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["event_id"] == e.event_id.to_string().as_str())
            .cloned()
            .unwrap()
    }
    fn explain(&self, e: &Event) -> Value {
        self.core.explain(&e.event_id.to_string()).unwrap().unwrap()
    }
    fn artifacts(&self) -> usize {
        std::fs::read_dir(self.dir.path().join("output"))
            .map(|d| d.count())
            .unwrap_or(0)
    }
}

fn event(kind: &str, message: &str, urgency: Urgency) -> Event {
    Event {
        event_id: Uuid::new_v4(),
        schema_version: 1,
        event_type: kind.into(),
        created_at: Utc::now(),
        source: "test".into(),
        payload: Observation {
            message: message.into(),
        },
        thread_id: None,
        privacy: Privacy::Public,
        urgency,
        delivery_state: DeliveryState::Pending,
    }
}
fn obs(message: &str) -> Event {
    event("observation.manual", message, Urgency::Normal)
}
fn no_quiet() -> RuntimeConfig {
    let mut c = RuntimeConfig::default();
    c.quiet_end = c.quiet_start;
    c
}
fn check<'a>(explained: &'a Value, name: &str) -> &'a Value {
    explained["policy"].as_array().unwrap().last().unwrap()["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == name)
        .unwrap()
}

#[test]
fn quiet_hours_pass_only_urgent_events_and_wrap_midnight() {
    let mut env = Env::new(RuntimeConfig::default(), local(0, 22, 59));
    assert_eq!(
        env.inject(&obs("a"))["decision"],
        "eligible_public_observation"
    );
    for (h, m) in [(23, 0), (23, 59)] {
        env.clock.set(local(0, h, m));
        assert_eq!(
            env.inject(&obs(&format!("q{h}{m}")))["decision"],
            "quiet_hours"
        );
    }
    for (h, m) in [(0, 0), (2, 0), (7, 59)] {
        env.clock.set(local(1, h, m));
        let row = env.inject(&obs(&format!("n{h}{m}")));
        assert_eq!(row["state"], "suppressed");
        assert_eq!(row["decision"], "quiet_hours");
    }
    env.clock.set(local(1, 2, 0));
    let urgent = event("observation.manual", "fire", Urgency::Urgent);
    assert_eq!(
        env.inject(&urgent)["decision"],
        "eligible_public_observation"
    );
    assert_eq!(
        check(&env.explain(&urgent), "quiet_hours")["detail"],
        "urgent_passes local=02:00"
    );
    while env.core.tick(&env.registry).unwrap() {}
    assert_eq!(env.row(&urgent)["state"], "delivered");
    env.clock.set(local(1, 8, 0));
    assert_eq!(
        env.inject(&obs("morning"))["decision"],
        "eligible_public_observation"
    );
    // quiet_start = quiet_end disables quiet hours.
    let mut env = Env::new(no_quiet(), local(0, 3, 0));
    assert_eq!(
        env.inject(&obs("night"))["decision"],
        "eligible_public_observation"
    );
    assert_eq!(
        env.core.status(&env.registry).unwrap()["schedule"]["quiet_hours"],
        Value::Null
    );
}

#[test]
fn owner_message_at_night_is_deferred_until_quiet_hours_end() {
    let mut env = Env::new(RuntimeConfig::default(), local(1, 2, 0));
    let msg = event("owner.message", "OWNER-SENTINEL günaydın", Urgency::Normal);
    let row = env.inject(&msg);
    assert_eq!(row["state"], "pending");
    assert_eq!(row["decision"], "deferred_quiet_hours");
    assert_eq!(row["waiting"], "quiet_hours");
    assert_eq!(row["next_attempt_at"], local(1, 8, 0).timestamp());
    assert!(!env.core.tick(&env.registry).unwrap());
    env.clock.set(local(1, 7, 59));
    assert!(env
        .core
        .schedule(&env.registry)
        .unwrap()
        .reevaluated
        .is_empty());
    assert!(!env.core.tick(&env.registry).unwrap());
    assert_eq!(env.artifacts(), 0);
    // A restart in between keeps the deferral.
    env.reopen();
    env.clock.set(local(1, 8, 0));
    let s = env.core.schedule(&env.registry).unwrap();
    assert_eq!(
        s.reevaluated,
        vec![(msg.event_id.to_string(), "eligible_public_observation")]
    );
    // Since M2-07 the reply is worded first (ADR 008); then it is claimed.
    assert_eq!(env.row(&msg)["waiting"], "compose");
    assert!(!env.core.tick(&env.registry).unwrap());
    let fake = neith_providers::Fake::new();
    assert!(env.core.compose(&env.registry, &fake).unwrap().is_some());
    assert!(env.core.tick(&env.registry).unwrap());
    assert_eq!(env.row(&msg)["state"], "delivered");
    assert_eq!(env.artifacts(), 1);
    assert!(env
        .core
        .schedule(&env.registry)
        .unwrap()
        .reevaluated
        .is_empty());
    let chain = env.explain(&msg);
    let policy = chain["policy"].as_array().unwrap();
    assert_eq!(policy.len(), 2);
    assert_eq!(policy[0]["verdict"], "defer");
    assert_eq!(policy[1]["verdict"], "speak");
    assert_eq!(check(&chain, "novelty")["detail"], "owner_bypass");
    assert_eq!(
        check(&chain, "communication_budget")["detail"],
        "owner_bypass"
    );
    assert!(chain["audit"]
        .as_array()
        .unwrap()
        .iter()
        .any(|a| a["action"] == "policy_reevaluated"));
    assert!(!chain.to_string().contains("SENTINEL"));
}

#[test]
fn repeated_observation_is_suppressed_within_the_window_then_allowed() {
    let mut env = Env::new(no_quiet(), local(0, 10, 0));
    let first = obs("Kapı açıldı");
    assert_eq!(
        env.inject(&first)["decision"],
        "eligible_public_observation"
    );
    env.clock.set(local(0, 20, 0));
    let again = obs("  kapı   AÇILDI ");
    assert_eq!(env.inject(&again)["decision"], "repeated_within_window");
    let detail = check(&env.explain(&again), "novelty")["detail"].clone();
    assert!(detail.as_str().unwrap().starts_with("last_spoken_at="));
    assert_eq!(
        env.inject(&obs("Pencere açıldı"))["decision"],
        "eligible_public_observation"
    );
    // Suppressed repeats do not extend the window: 24 h after the first speech.
    env.clock.set(local(1, 10, 0) - TimeDelta::seconds(1));
    assert_eq!(
        env.inject(&obs("kapı açıldı"))["decision"],
        "repeated_within_window"
    );
    env.clock.set(local(1, 10, 0));
    assert_eq!(
        env.inject(&obs("kapı açıldı"))["decision"],
        "eligible_public_observation"
    );
    // An owner message with the same text is not a repeat.
    assert_eq!(
        env.inject(&event("owner.message", "kapı açıldı", Urgency::Normal))["decision"],
        "eligible_public_observation"
    );
}

#[test]
fn communication_budget_allows_three_per_local_day_and_owner_bypasses() {
    let mut env = Env::new(no_quiet(), local(0, 9, 0));
    for i in 0..3 {
        assert_eq!(
            env.inject(&obs(&format!("o{i}")))["decision"],
            "eligible_public_observation"
        );
    }
    env.clock.set(local(0, 23, 59));
    let over = obs("o3");
    assert_eq!(env.inject(&over)["decision"], "communication_budget");
    assert_eq!(
        check(&env.explain(&over), "communication_budget")["detail"],
        "print_public used=3/3 day=2026-11-02"
    );
    // Owner messages neither count nor are refused.
    assert_eq!(
        env.inject(&event("owner.message", "o4", Urgency::Normal))["decision"],
        "eligible_public_observation"
    );
    // Urgent observations still count against the budget.
    assert_eq!(
        env.inject(&event("observation.manual", "o5", Urgency::Urgent))["decision"],
        "communication_budget"
    );
    // The window is the local day: 00:00 Istanbul is 21:00 UTC.
    env.clock.set(local(1, 0, 0));
    assert_eq!(env.clock.now().format("%H:%M").to_string(), "21:00");
    assert_eq!(
        env.inject(&obs("o6"))["decision"],
        "eligible_public_observation"
    );
    let fake = neith_providers::Fake::new();
    assert!(env.core.compose(&env.registry, &fake).unwrap().is_some());
    while env.core.tick(&env.registry).unwrap() {}
    assert_eq!(env.artifacts(), 5);
}

#[test]
fn heartbeat_fires_once_per_period_across_restarts_and_never_prints() {
    // The daily summary (a behaviour, not a heartbeat) is covered in behaviour.rs.
    let no_summary = RuntimeConfig {
        daily_summary_at: None,
        ..Default::default()
    };
    let mut env = Env::new(no_summary, local(0, 10, 0) + TimeDelta::seconds(10));
    let registry = Registry::simulator(&env.dir.path().join("output"));
    // First call only schedules the next boundary.
    assert_eq!(env.core.schedule(&registry).unwrap().heartbeat, None);
    let next = env.core.status(&registry).unwrap()["schedule"]["heartbeat_next_due"].clone();
    assert_eq!(next, local(0, 10, 15).timestamp());
    env.clock.set(local(0, 10, 14));
    assert_eq!(env.core.schedule(&registry).unwrap().heartbeat, None);
    env.clock.set(local(0, 10, 15));
    let tick = env.core.schedule(&registry).unwrap();
    let id = tick.heartbeat.unwrap();
    assert_eq!(tick.missed, 0);
    assert_eq!(env.core.schedule(&registry).unwrap().heartbeat, None);
    env.reopen();
    assert_eq!(env.core.schedule(&registry).unwrap().heartbeat, None);
    // Down for 45 minutes: one catch-up tick that reports the missed periods.
    env.clock.set(local(0, 11, 0) + TimeDelta::seconds(5));
    env.reopen();
    let tick = env.core.schedule(&registry).unwrap();
    assert!(tick.heartbeat.is_some());
    assert_eq!(tick.missed, 2);
    assert_eq!(env.core.schedule(&registry).unwrap().heartbeat, None);
    assert!(!env.core.tick(&registry).unwrap());
    assert_eq!(env.artifacts(), 0);
    // Heartbeats stay out of the status event list but carry a full chain.
    let status = env.core.status(&registry).unwrap();
    assert!(status["events"].as_array().unwrap().is_empty());
    assert_eq!(status["memory_records"], 0);
    let chain = env.core.explain(&id.to_string()).unwrap().unwrap();
    assert_eq!(chain["event"]["event_type"], "heartbeat.tick");
    assert_eq!(chain["state"], "suppressed");
    assert_eq!(chain["decision"], "heartbeat");
    assert_eq!(
        chain["policy"][0]["checks"][0]["detail"],
        "heartbeat_never_speaks"
    );
    assert_eq!(chain["audit"][0]["action"], "heartbeat");
    let detail: Value =
        serde_json::from_str(chain["audit"][0]["detail"].as_str().unwrap()).unwrap();
    assert_eq!(detail["part_of_day"], "morning");
    assert_eq!(detail["quiet"], false);
    let heartbeats = env
        .core
        .audit(50)
        .unwrap()
        .iter()
        .filter(|a| a["action"] == "heartbeat")
        .count();
    assert_eq!(heartbeats, 2);
    let db = rusqlite::Connection::open(env.db()).unwrap();
    let body: String = db
        .query_row(
            "SELECT body FROM events WHERE event_id=?1",
            [id.to_string()],
            |r| r.get(0),
        )
        .unwrap();
    let facts: Value = serde_json::from_str(
        &serde_json::from_str::<Event>(&body)
            .unwrap()
            .payload
            .message,
    )
    .unwrap();
    assert_eq!(facts["date"], "2026-11-02");
    assert_eq!(facts["weekday"], "monday");
    assert_eq!(facts["local_time"], "10:15");
    // heartbeat_minutes = 0 disables the heartbeat.
    let off = RuntimeConfig {
        heartbeat_minutes: 0,
        daily_summary_at: None,
        retention: None,
        ..Default::default()
    };
    let mut env = Env::new(off, local(0, 10, 0));
    for m in [0, 20, 40] {
        env.clock.set(local(0, 10, m));
        assert_eq!(env.core.schedule(&registry).unwrap(), Default::default());
    }
}

#[test]
fn explain_shows_the_chain_without_message_text() {
    let mut env = Env::new(no_quiet(), local(0, 12, 0));
    let e = obs("EXPLAIN-SENTINEL message");
    env.inject(&e);
    assert!(env.core.tick(&env.registry).unwrap());
    let chain = env.explain(&e);
    let text = chain.to_string();
    assert!(!text.contains("SENTINEL"), "{text}");
    assert_eq!(chain["state"], "delivered");
    assert_eq!(chain["event"]["event_type"], "observation.manual");
    let names: Vec<&str> = chain["policy"][0]["checks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "event_type",
            "urgency",
            "quiet_hours",
            "novelty",
            "communication_budget",
            "route"
        ]
    );
    assert_eq!(
        chain["fingerprints"][0]["fingerprint"]
            .as_str()
            .unwrap()
            .len(),
        64
    );
    assert_eq!(chain["attempts"][0]["result"], "delivered");
    assert_eq!(chain["memory"]["kind"], "witness_recorded");
    assert!(env
        .core
        .explain(&Uuid::new_v4().to_string())
        .unwrap()
        .is_none());
}

#[test]
fn runtime_config_file_is_optional_and_validated() {
    let dir = TempDir::new().unwrap();
    let (c, source) = RuntimeConfig::load(&dir.path().join("missing.toml")).unwrap();
    assert_eq!((c, source), (RuntimeConfig::default(), "default"));
    let path = dir.path().join("neith.toml");
    std::fs::write(&path, include_str!("../../config/neith.example.toml")).unwrap();
    let (c, source) = RuntimeConfig::load(&path).unwrap();
    assert_eq!((c, source), (RuntimeConfig::default(), "file"));
    std::fs::write(&path, "[schedule]\nquiet = 1\n").unwrap();
    assert!(RuntimeConfig::load(&path).is_err());
}

fn v3_database(path: &Path) -> Event {
    let e = obs("migrated");
    let db = rusqlite::Connection::open(path).unwrap();
    db.execute_batch("PRAGMA foreign_keys=OFF;").unwrap();
    for sql in [
        include_str!("../migrations/001_initial.sql"),
        include_str!("../migrations/002_dispatch.sql"),
        include_str!("../migrations/003_gate_budget_audit.sql"),
    ] {
        db.execute_batch(sql).unwrap();
    }
    db.execute(
        "INSERT INTO events(event_id,body,state,decision) VALUES (?1,?2,'suppressed','low_urgency')",
        rusqlite::params![e.event_id.to_string(), serde_json::to_string(&e).unwrap()],
    )
    .unwrap();
    db.execute(
        "INSERT INTO memory VALUES (?1,'{}')",
        [e.event_id.to_string()],
    )
    .unwrap();
    db.execute(
        "INSERT INTO audit(at,action) VALUES ('2026-10-31T00:00:00Z','pause')",
        [],
    )
    .unwrap();
    e
}

#[test]
fn schema_three_database_migrates_to_current_and_keeps_rows() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("neith.db");
    let old = v3_database(&path);
    let mut core = Core::open_with(&path, no_quiet()).unwrap();
    let registry = Registry::simulator(&dir.path().join("output"));
    let status = core.status(&registry).unwrap();
    assert_eq!(
        status["events"][0]["event_id"],
        old.event_id.to_string().as_str()
    );
    assert_eq!(status["events"][0]["decision"], "low_urgency");
    assert_eq!(status["memory_records"], 1);
    assert_eq!(core.audit(10).unwrap().len(), 1);
    let chain = core.explain(&old.event_id.to_string()).unwrap().unwrap();
    assert!(chain["policy"].is_null());
    let mut new = obs("after migration");
    new.event_id = Uuid::new_v4();
    assert!(core.inject(&new, &registry, false).unwrap());
    assert!(core.tick(&registry).unwrap());
    drop(core);
    let db = rusqlite::Connection::open(&path).unwrap();
    assert_eq!(
        db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        SCHEMA_VERSION
    );
    assert_eq!(SCHEMA_VERSION, 6);
    assert_eq!(
        db.query_row("SELECT count(*) FROM fingerprints", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        1
    );
}
