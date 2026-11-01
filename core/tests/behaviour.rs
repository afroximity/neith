//! M2-03 wiring, M2-05, M2-06 wiring, M2-07 (ADR 008): compose step, provider
//! usage, weather cache, episodic memory, retention, and the three behaviours
//! (daily summary, deferred owner reply, pattern notice), under a virtual clock.
use chrono::{DateTime, TimeDelta, Utc};
use neith_contracts::*;
use neith_core::{
    config::Retention, weather::WeatherWorker, Core, Registry, RuntimeConfig, VirtualClock,
    SCHEMA_VERSION,
};
use neith_providers::{ErrorKind, Fake, Usage, UsageRecord, UsageSink};
use serde_json::Value;
use std::{
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    thread,
};
use tempfile::TempDir;
use uuid::Uuid;

/// Europe/Istanbul is UTC+3 all year: local `h:m` on 2026-11-02 (a Monday) + `day`.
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
    fn at(&mut self, t: DateTime<Utc>) -> neith_core::Scheduled {
        self.clock.set(t);
        self.core.schedule(&self.registry).unwrap()
    }
    fn inject(&mut self, e: &Event) -> Value {
        assert!(self.core.inject(e, &self.registry, false).unwrap());
        self.row(&e.event_id.to_string())
    }
    fn row(&self, id: &str) -> Value {
        let status = self.core.status(&self.registry).unwrap();
        status["events"]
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
    fn drain(&mut self, provider: &Fake) {
        while self
            .core
            .compose(&self.registry, provider)
            .unwrap()
            .is_some()
        {}
        while self.core.tick(&self.registry).unwrap() {}
    }
    /// Every printed slip, oldest first, with the 32-column wrapping undone
    /// (line breaks removed) so substrings can be checked.
    fn slips(&self) -> Vec<String> {
        let Ok(dir) = std::fs::read_dir(self.dir.path().join("output")) else {
            return Vec::new();
        };
        let mut names: Vec<PathBuf> = dir.map(|e| e.unwrap().path()).collect();
        names.sort();
        names
            .iter()
            .map(|d| {
                std::fs::read_to_string(d.join("print.txt"))
                    .unwrap()
                    .replace('\n', "")
            })
            .collect()
    }
    fn events_with(&self, behaviour: &str) -> Vec<Value> {
        let status = self.core.status(&self.registry).unwrap();
        status["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|r| r["behaviour"] == behaviour)
            .cloned()
            .collect()
    }
    fn body(&self, id: &str) -> Event {
        let db = rusqlite::Connection::open(self.db()).unwrap();
        let body: String = db
            .query_row("SELECT body FROM events WHERE event_id=?1", [id], |r| {
                r.get(0)
            })
            .unwrap();
        serde_json::from_str(&body).unwrap()
    }
}

fn event(kind: &str, message: &str) -> Event {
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
        urgency: Urgency::Normal,
        delivery_state: DeliveryState::Pending,
    }
}
fn obs(message: &str) -> Event {
    event("observation.manual", message)
}
fn owner(message: &str) -> Event {
    event("owner.message", message)
}
fn no_quiet() -> RuntimeConfig {
    let mut c = RuntimeConfig::default();
    c.quiet_end = c.quiet_start;
    c.daily_summary_at = None;
    c
}
fn actions(chain: &Value) -> Vec<String> {
    chain["audit"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["action"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn daily_summary_fires_once_at_0830_also_across_restart_and_catches_up_once() {
    let mut env = Env::new(RuntimeConfig::default(), local(0, 8, 0));
    let fake = Fake::new();
    // Yesterday's activity for today's counts is today's for tomorrow's summary.
    env.inject(&obs("Kapı açıldı"));
    assert!(env.at(local(0, 8, 29)).behaviours.is_empty());
    let s = env.at(local(0, 8, 30));
    assert_eq!(s.behaviours.len(), 1);
    let (id, behaviour, decision) = s.behaviours[0].clone();
    assert_eq!(
        (behaviour, decision),
        ("daily_summary", "eligible_public_observation")
    );
    assert!(env.at(local(0, 8, 31)).behaviours.is_empty());
    env.reopen();
    assert!(env.at(local(0, 12, 0)).behaviours.is_empty());
    assert_eq!(env.row(&id)["waiting"], "compose");
    env.drain(&fake);
    assert_eq!(env.row(&id)["state"], "delivered");
    let slips = env.slips();
    assert_eq!(slips.len(), 2);
    // Weather is a tool now, not a summary fact (`summary_weather` is off).
    assert!(slips.iter().any(|s| s.contains("daily_summary:")
        && s.contains("date=2026-11-02")
        && s.contains("weekday=Pazartesi")
        && !s.contains("weather")));
    let chain = env.explain(&id);
    assert_eq!(chain["behaviour"], "daily_summary");
    assert_eq!(
        actions(&chain),
        ["behaviour_trigger", "composed"].map(String::from)
    );
    assert_eq!(chain["provider_calls"][0]["outcome"], "ok");
    assert_eq!(chain["provider_calls"][0]["connector"], "fake");
    assert_eq!(chain["episodes"][0]["kind"], "spoken");
    assert_eq!(chain["attempts"][0]["result"], "delivered");
    // Tomorrow: counts of today from episodes, which the trigger references.
    let s = env.at(local(1, 8, 30));
    let (id2, _, _) = s.behaviours[0].clone();
    let facts: Value = serde_json::from_str(&env.body(&id2).payload.message).unwrap();
    assert_eq!(facts["yesterday"]["date"], "2026-11-02");
    assert_eq!(facts["yesterday"]["spoken"], 2);
    assert_eq!(facts["weekday"], "Salı");
    let chain = env.explain(&id2);
    assert_eq!(chain["referenced_episodes"].as_array().unwrap().len(), 2);
    let trigger: Value =
        serde_json::from_str(chain["audit"][0]["detail"].as_str().unwrap()).unwrap();
    assert_eq!(trigger["catch_up"], false);
    // Down from day 1 until day 3 at 15:00: one catch-up for day 3 only.
    env.drain(&fake);
    env.reopen();
    let s = env.at(local(3, 15, 0));
    assert_eq!(s.behaviours.len(), 1);
    let chain = env.explain(&s.behaviours[0].0);
    let trigger: Value =
        serde_json::from_str(chain["audit"][0]["detail"].as_str().unwrap()).unwrap();
    assert_eq!(trigger["catch_up"], true);
    assert_eq!(trigger["day"], "2026-11-05");
    assert!(env.at(local(3, 15, 1)).behaviours.is_empty());
    assert_eq!(env.events_with("daily_summary").len(), 3);
}

#[test]
fn daily_summary_waits_for_quiet_hours_and_respects_the_budget() {
    // Scheduled inside quiet hours: it fires when they end.
    let config = RuntimeConfig {
        daily_summary_at: chrono::NaiveTime::from_hms_opt(7, 0, 0),
        ..Default::default()
    };
    let mut env = Env::new(config, local(0, 7, 0));
    assert!(env.at(local(0, 7, 30)).behaviours.is_empty());
    assert_eq!(env.at(local(0, 8, 0)).behaviours.len(), 1);
    // Budget exhausted (3 autonomous prints today): suppressed, not retried today.
    let mut env = Env::new(RuntimeConfig::default(), local(0, 8, 0));
    for i in 0..3 {
        assert_eq!(
            env.inject(&obs(&format!("o{i}")))["decision"],
            "eligible_public_observation"
        );
    }
    let s = env.at(local(0, 8, 30));
    let (id, _, decision) = s.behaviours[0].clone();
    assert_eq!(decision, "communication_budget");
    assert_eq!(env.row(&id)["state"], "suppressed");
    assert!(env
        .core
        .compose(&env.registry, &Fake::new())
        .unwrap()
        .is_none());
    assert!(env.at(local(0, 9, 0)).behaviours.is_empty());
    let chain = env.explain(&id);
    assert_eq!(chain["episodes"][0]["kind"], "suppressed");
    assert!(chain["provider_calls"].as_array().unwrap().is_empty());
}

#[test]
fn owner_message_at_night_is_composed_after_quiet_hours_and_delivered_once() {
    let config = RuntimeConfig {
        daily_summary_at: None,
        ..Default::default()
    };
    let mut env = Env::new(config, local(1, 2, 0));
    let msg = owner("REPLY-SENTINEL saat kaç?");
    let id = msg.event_id.to_string();
    let row = env.inject(&msg);
    assert_eq!(row["decision"], "deferred_quiet_hours");
    assert_eq!(row["waiting"], "quiet_hours");
    // The owner reply goes through the tool loop: structured `{"text": …}`.
    let fake = Fake::with_json(serde_json::json!({"action": "final", "text": "Saat sekiz."}));
    assert!(env.core.compose(&env.registry, &fake).unwrap().is_none());
    env.at(local(1, 7, 59));
    assert!(env.core.compose(&env.registry, &fake).unwrap().is_none());
    assert_eq!(
        env.at(local(1, 8, 0)).reevaluated,
        vec![(id.clone(), "eligible_public_observation")]
    );
    assert!(!env.core.tick(&env.registry).unwrap());
    let c = env.core.compose(&env.registry, &fake).unwrap().unwrap();
    assert_eq!(
        (
            c.event_id.as_str(),
            c.behaviour.as_str(),
            c.outcome.as_str(),
            c.stored
        ),
        (id.as_str(), "owner_reply", "ok", true)
    );
    assert!(env.core.compose(&env.registry, &fake).unwrap().is_none());
    assert!(env.core.tick(&env.registry).unwrap());
    assert!(!env.core.tick(&env.registry).unwrap());
    assert_eq!(env.row(&id)["state"], "delivered");
    let slips = env.slips();
    assert_eq!(slips.len(), 1);
    assert!(slips[0].contains("Mesajın: REPLY-SENTINEL saat kaç?"));
    assert!(slips[0].contains("Saat sekiz."));
    let chain = env.explain(&id);
    let text = chain.to_string();
    assert!(!text.contains("SENTINEL"), "{text}");
    assert_eq!(chain["provider_calls"][0]["id"], c.provider_call);
    assert_eq!(chain["provider_calls"][0]["behaviour"], "owner_reply");
    let kinds: Vec<&str> = chain["episodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["deferred", "spoken"]);
    assert_eq!(
        actions(&chain),
        ["policy_reevaluated", "composed"].map(String::from)
    );
    let memory = env.core.memory(None, 50).unwrap();
    assert!(!serde_json::to_string(&memory).unwrap().contains("SENTINEL"));
    assert_eq!(env.core.memory(Some("deferred"), 50).unwrap().len(), 1);
}

#[test]
fn provider_failure_prints_the_fallback_and_is_traced() {
    let mut env = Env::new(no_quiet(), local(0, 10, 0));
    let msg = owner("merhaba");
    env.inject(&msg);
    let c = env
        .core
        .compose(&env.registry, &Fake::failing(ErrorKind::Timeout))
        .unwrap()
        .unwrap();
    assert_eq!(c.outcome, "fallback_timeout");
    assert!(env.core.tick(&env.registry).unwrap());
    let slip = &env.slips()[0];
    assert!(slip.contains("Mesajın: merhaba"));
    assert!(slip.contains("Şu an yanıt yazamıyorum"));
    assert!(slip.contains("2026-11-02 10:00"));
    let chain = env.explain(&msg.event_id.to_string());
    assert_eq!(chain["provider_calls"][0]["outcome"], "fallback_timeout");
    let detail: Value =
        serde_json::from_str(chain["audit"][0]["detail"].as_str().unwrap()).unwrap();
    assert_eq!(detail["outcome"], "fallback_timeout");
    // Disabled provider (the Compose default): deterministic offline text.
    let summary = RuntimeConfig {
        quiet_end: RuntimeConfig::default().quiet_start,
        ..Default::default()
    };
    let mut env = Env::new(summary, local(0, 8, 30));
    let s = env.core.schedule(&env.registry).unwrap();
    let id = s.behaviours[0].0.clone();
    let c = env
        .core
        .compose(&env.registry, &neith_providers::Disabled)
        .unwrap()
        .unwrap();
    assert_eq!(c.outcome, "fallback_unavailable");
    assert!(env.core.tick(&env.registry).unwrap());
    assert!(env.slips()[0].contains("Günaydın. 2 Kasım 2026, Pazartesi."));
    assert!(env.slips()[0].contains("Dün: 0 not, 0 bastırılan, 0 mesaj."));
    assert!(!env.slips()[0].contains("Hava"));
    assert_eq!(env.row(&id)["state"], "delivered");
    let usage = env.core.provider_usage(None).unwrap();
    assert_eq!(usage[0]["connector"], "disabled");
    assert_eq!(usage[0]["outcomes"]["fallback_unavailable"], 1);
}

#[test]
fn pattern_notice_after_three_repeats_then_cooldown() {
    let mut config = no_quiet();
    config.autonomous_per_day = 10;
    let mut env = Env::new(config, local(0, 10, 0));
    let notices = |env: &Env| env.events_with("pattern_notice");
    assert_eq!(
        env.inject(&obs("Kapı açıldı"))["decision"],
        "eligible_public_observation"
    );
    for m in [5, 10] {
        env.clock.set(local(0, 10, m));
        assert_eq!(
            env.inject(&obs("kapı AÇILDI"))["decision"],
            "repeated_within_window"
        );
    }
    assert!(notices(&env).is_empty());
    env.clock.set(local(0, 10, 15));
    env.inject(&obs("Kapı  açıldı"));
    let found = notices(&env);
    assert_eq!(found.len(), 1);
    let id = found[0]["event_id"].as_str().unwrap().to_owned();
    assert_eq!(found[0]["decision"], "eligible_public_observation");
    // A fourth repeat during the cooldown adds nothing.
    env.clock.set(local(0, 10, 20));
    env.inject(&obs("kapı açıldı"));
    assert_eq!(notices(&env).len(), 1);
    env.drain(&Fake::new());
    assert!(env.slips().iter().any(|s| s.contains("pattern_notice:")
        && s.contains("count=3")
        && s.contains("observation=Kapı açıldı")));
    let chain = env.explain(&id);
    assert_eq!(chain["event"]["event_type"], "behaviour.pattern_notice");
    assert_eq!(actions(&chain)[0], "behaviour_trigger");
    assert_eq!(chain["referenced_episodes"].as_array().unwrap().len(), 3);
    assert!(chain["referenced_episodes"]
        .as_array()
        .unwrap()
        .iter()
        .all(|e| e["facts"]["decision"] == "repeated_within_window"));
    // Day 6: three more repeats, still cooling down.
    env.clock.set(local(6, 9, 0));
    env.inject(&obs("kapı açıldı"));
    for m in [1, 2, 3] {
        env.clock.set(local(6, 9, m));
        env.inject(&obs("kapı açıldı"));
    }
    assert_eq!(notices(&env).len(), 1);
    // Day 8, after the 7-day cooldown: one new notice.
    env.clock.set(local(8, 10, 30));
    env.inject(&obs("kapı açıldı"));
    env.clock.set(local(8, 10, 31));
    env.inject(&obs("kapı açıldı"));
    assert_eq!(notices(&env).len(), 2);
}

#[test]
fn retention_redacts_owner_text_and_deletes_expired_episodes_on_schedule() {
    let mut config = no_quiet();
    config.retention = Some(Retention {
        owner_text_days: 30,
        episodes_days: 40,
        events_days: 180,
        recordings_days: 0,
    });
    let mut env = Env::new(config, local(0, 10, 0));
    let msg = owner("RETENTION-SENTINEL anahtar dolapta");
    let id = msg.event_id.to_string();
    env.inject(&msg);
    env.inject(&obs("ışık yandı"));
    env.drain(&Fake::new());
    assert_eq!(env.row(&id)["state"], "delivered");
    let first = env.at(local(0, 10, 1)).retention.unwrap();
    assert_eq!(first["owner_text_redacted"], 0);
    assert!(env.at(local(0, 23, 0)).retention.is_none());
    assert_eq!(
        env.at(local(29, 10, 0)).retention.unwrap()["owner_text_redacted"],
        0
    );
    let pass = env.at(local(31, 10, 0)).retention.unwrap();
    assert_eq!(pass["owner_text_redacted"], 1);
    assert_eq!(pass["events_redacted"], 0);
    assert_eq!(pass["episodes_deleted"], 0);
    // Redacted, but ID, decision, attempts, receipt and hash stay.
    let chain = env.explain(&id);
    assert_eq!(chain["state"], "delivered");
    assert!(chain["redacted_at"].is_i64());
    assert_eq!(
        chain["fingerprints"][0]["fingerprint"]
            .as_str()
            .unwrap()
            .len(),
        64
    );
    assert_eq!(env.body(&id).payload.message, "[redacted]");
    assert!(env.core.rendered_digest(&id).unwrap().is_none());
    assert_eq!(env.core.replay(&id).unwrap(), None);
    // Re-injecting the original document deduplicates instead of failing.
    assert!(!env.core.inject(&msg, &env.registry, false).unwrap());
    let status = env.core.status(&env.registry).unwrap().to_string();
    let memory = serde_json::to_string(&env.core.memory(None, 100).unwrap()).unwrap();
    let audit = serde_json::to_string(&env.core.audit(1000).unwrap()).unwrap();
    for text in [&status, &memory, &audit, &chain.to_string()] {
        assert!(!text.contains("SENTINEL"));
    }
    // Every write is committed (rollback journal), so the file is current.
    let bytes = std::fs::read(env.dir.path().join("neith.db")).unwrap();
    assert!(
        !bytes.windows(10).any(|w| w == b"RETENTION-"),
        "owner text left in the database file"
    );
    env.reopen();
    // Day 41: every episode (all from day 0) has expired.
    let pass = env.at(local(41, 10, 0)).retention.unwrap();
    assert_eq!(pass["episodes_deleted"], 2);
    assert!(env.core.memory(None, 100).unwrap().is_empty());
    let retention: Vec<Value> = env
        .core
        .audit(1000)
        .unwrap()
        .into_iter()
        .filter(|a| a["action"] == "retention")
        .collect();
    assert_eq!(retention.len(), 4);
    assert!(retention.iter().all(|a| a["event_id"].is_null()));
    // Heartbeats older than events_days are deleted; other text is redacted.
    let pass = env.at(local(181, 10, 0)).retention.unwrap();
    assert_eq!(pass["events_redacted"], 1);
    assert!(pass["heartbeats_deleted"].as_u64().unwrap() > 0);
    let db = rusqlite::Connection::open(env.db()).unwrap();
    let hb: i64 = db
        .query_row(
            "SELECT count(*) FROM events WHERE json_extract(body,'$.event_type')='heartbeat.tick' AND recorded_at<?1",
            [local(1, 10, 0).timestamp()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(hb, 0);
}

#[test]
fn provider_usage_totals_per_local_day_and_connector() {
    let env = Env::new(no_quiet(), local(1, 12, 0));
    let usage = |connector: &str, input, output, cost, outcome: &str| Usage {
        connector: connector.into(),
        model: Some("m".into()),
        input_tokens: input,
        output_tokens: output,
        cost_usd: cost,
        duration_ms: 100,
        outcome: outcome.into(),
    };
    for (at, u) in [
        (
            local(0, 9, 0),
            usage("claude-code", 2000, 20, Some(0.02), "ok"),
        ),
        (
            local(0, 23, 59),
            usage("claude-code", 1000, 10, Some(0.01), "ok"),
        ),
        (
            local(1, 0, 1),
            usage("claude-code", 0, 0, None, "fallback_timeout"),
        ),
        (local(1, 9, 0), usage("fake", 5, 5, Some(0.0), "ok")),
    ] {
        env.core
            .record(&UsageRecord {
                at,
                behaviour: "owner_reply".into(),
                event_id: None,
                usage: u,
            })
            .unwrap();
    }
    let rows = env.core.provider_usage(None).unwrap();
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[0]["day"], "2026-11-02");
    assert_eq!(rows[0]["calls"], 2);
    assert_eq!(rows[0]["input_tokens"], 3000);
    assert!((rows[0]["cost_usd"].as_f64().unwrap() - 0.03).abs() < 1e-9);
    assert_eq!(
        (rows[1]["day"].clone(), rows[1]["connector"].clone()),
        ("2026-11-03".into(), "claude-code".into())
    );
    assert_eq!(rows[1]["outcomes"]["fallback_timeout"], 1);
    assert!(rows[1]["cost_usd"].is_null());
    assert_eq!(rows[2]["connector"], "fake");
    assert_eq!(rows[3]["action"], "provider_usage_total");
    assert_eq!(rows[3]["calls"], 4);
    let recent = env.core.provider_usage(Some(12)).unwrap();
    assert_eq!(recent.last().unwrap()["calls"], 2);
}

/// Serves the Open-Meteo fixture to every request; counts hits.
fn weather_server() -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = hits.clone();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            while reader.read_line(&mut line).is_ok_and(|n| n > 0) && line != "\r\n" {
                line.clear();
            }
            let body = include_str!("../../sources/weather/tests/fixtures/forecast.json");
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    (url, hits)
}

#[test]
fn weather_is_cached_in_sqlite_and_feeds_the_summary_fresh_stale_or_absent() {
    // The fixture is for 2026-10-31 (Istanbul).
    let day = |h: u32, m: u32| local(0, h, m) - TimeDelta::days(2);
    let config = RuntimeConfig {
        summary_weather: true,
        ..Default::default()
    };
    let mut env = Env::new(config, day(8, 0));
    assert!(env.core.weather_facts().unwrap().is_null());
    let (url, hits) = weather_server();
    let config = neith_weather::WeatherConfig::new(41.0, 29.0)
        .unwrap()
        .with_base_url(url);
    let mut worker = WeatherWorker::new(config, &env.db()).unwrap();
    assert_eq!(worker.poll(day(8, 0)), Some("fetched"));
    assert_eq!(worker.poll(day(8, 0) + TimeDelta::seconds(30)), None);
    assert_eq!(worker.poll(day(8, 2)), Some("cached"));
    assert_eq!(worker.poll(day(8, 30)), None);
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
    let s = env.at(day(8, 30));
    let facts: Value = serde_json::from_str(&env.body(&s.behaviours[0].0).payload.message).unwrap();
    assert_eq!(facts["weather"]["description"], "kapalı");
    assert_eq!(facts["weather"]["temperature_c"], 14);
    assert_eq!(facts["weather"]["stale"], false);
    assert_eq!(facts["date"], "2026-10-31");
    // A reading older than an hour is stale; older than six hours, absent.
    env.clock.set(day(10, 0));
    assert_eq!(env.core.weather_facts().unwrap()["stale"], true);
    let status = env.core.status(&env.registry).unwrap();
    assert_eq!(status["weather"]["stale"], true);
    env.clock.set(day(14, 1));
    assert!(env.core.weather_facts().unwrap().is_null());
    // A new hour refetches; the cache row is one row without coordinates.
    assert_eq!(worker.poll(day(14, 1)), Some("fetched"));
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 2);
    let db = rusqlite::Connection::open(env.db()).unwrap();
    let (rows, reading): (i64, String) = db
        .query_row(
            "SELECT count(*), max(reading) FROM weather_cache",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(rows, 1);
    assert!(!reading.contains("41.0") && !reading.contains("latitude"));
}

fn v4_database(path: &Path) -> Event {
    let e = owner("old owner text");
    let db = rusqlite::Connection::open(path).unwrap();
    db.execute_batch("PRAGMA foreign_keys=OFF;").unwrap();
    for sql in [
        include_str!("../migrations/001_initial.sql"),
        include_str!("../migrations/002_dispatch.sql"),
        include_str!("../migrations/003_gate_budget_audit.sql"),
        include_str!("../migrations/004_policy.sql"),
    ] {
        db.execute_batch(sql).unwrap();
    }
    db.execute(
        "INSERT INTO events(event_id,body,state,decision) VALUES (?1,?2,'suppressed','low_urgency')",
        rusqlite::params![e.event_id.to_string(), serde_json::to_string(&e).unwrap()],
    )
    .unwrap();
    e
}

#[test]
fn schema_four_database_migrates_to_five() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("neith.db");
    let old = v4_database(&path);
    let core = Core::open_with(&path, no_quiet()).unwrap();
    let chain = core.explain(&old.event_id.to_string()).unwrap().unwrap();
    assert_eq!(chain["recorded_at"], old.created_at.timestamp());
    assert!(chain["behaviour"].is_null() && chain["episodes"].as_array().unwrap().is_empty());
    assert!(core.provider_usage(None).unwrap()[0]["calls"] == 0);
    drop(core);
    let db = rusqlite::Connection::open(&path).unwrap();
    assert_eq!(
        db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        SCHEMA_VERSION
    );
    assert_eq!(SCHEMA_VERSION, 6);
    for table in [
        "provider_calls",
        "weather_cache",
        "episodes",
        "behaviour_state",
    ] {
        let n: i64 = db
            .query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 0, "{table}");
    }
}

#[test]
fn behaviour_event_types_from_outside_are_unsupported() {
    let mut env = Env::new(no_quiet(), local(0, 10, 0));
    let forged = event("behaviour.daily_summary", "{}");
    assert_eq!(env.inject(&forged)["decision"], "unsupported_event_type");
}
