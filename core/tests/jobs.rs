//! Capabilities batch 1, agent R (ADR 016): jobs and reminders (interface 2),
//! missed/late handling, cron with DST, `machinectl jobs`, and the proactive
//! heartbeat check, under a virtual clock with a fake weather cache.
use chrono::{DateTime, NaiveDateTime, TimeDelta, Utc};
use neith_core::{
    jobs::{self, Cron, Lead},
    proactive, Core, CreatedBy, JobFilter, JobSpec, JobState, Registry, RuntimeConfig,
    VirtualClock,
};
use neith_providers::Fake;
use neith_weather::{Cache, HourlyForecast, WeatherReading};
use serde_json::{json, Value};
use std::path::PathBuf;
use tempfile::TempDir;

/// Europe/Istanbul is UTC+3 all year: local `h:m` on 2026-11-02 (a Monday) + `day`.
fn local(day: i64, h: i64, m: i64) -> DateTime<Utc> {
    let base: DateTime<Utc> = "2026-11-02T00:00:00Z".parse().unwrap();
    base + TimeDelta::days(day) + TimeDelta::hours(h - 3) + TimeDelta::minutes(m)
}
fn iso(day: i64, h: i64, m: i64) -> String {
    (local(day, h, m) + TimeDelta::hours(3))
        .format("%Y-%m-%dT%H:%M")
        .to_string()
}
fn utc(s: &str) -> DateTime<Utc> {
    s.parse().unwrap()
}

/// Owner defaults without the daily summary or the proactive check.
fn quiet_config() -> RuntimeConfig {
    let mut c = RuntimeConfig {
        daily_summary_at: None,
        pattern_notice: false,
        ..RuntimeConfig::default()
    };
    c.proactive.enabled = false;
    c
}
fn no_quiet() -> RuntimeConfig {
    let mut c = quiet_config();
    c.quiet_end = c.quiet_start;
    c
}

struct Env {
    dir: TempDir,
    core: Core,
    registry: Registry,
    clock: VirtualClock,
}
impl Env {
    fn new(config: RuntimeConfig, at: DateTime<Utc>) -> Self {
        let dir = TempDir::new().unwrap();
        let registry = Registry::simulator(&dir.path().join("output"));
        Self::with(dir, registry, config, at)
    }
    fn with(dir: TempDir, registry: Registry, config: RuntimeConfig, at: DateTime<Utc>) -> Self {
        let clock = VirtualClock::new(at);
        let mut core = Core::open_with(&dir.path().join("neith.db"), config).unwrap();
        core.set_clock(clock.clone());
        Self {
            dir,
            core,
            registry,
            clock,
        }
    }
    fn db(&self) -> PathBuf {
        self.dir.path().join("neith.db")
    }
    fn at(&mut self, t: DateTime<Utc>) -> neith_core::Scheduled {
        self.clock.set(t);
        self.core.schedule(&self.registry).unwrap()
    }
    fn fired(&mut self, t: DateTime<Utc>) -> Vec<Value> {
        self.at(t)
            .jobs
            .into_iter()
            .filter(|j| j["outcome"] == "fired")
            .collect()
    }
    fn drain(&mut self) {
        let fake = Fake::new();
        while self.core.compose(&self.registry, &fake).unwrap().is_some() {}
        while self.core.tick(&self.registry).unwrap() {}
    }
    fn explain(&self, id: &str) -> Value {
        self.core.explain(id).unwrap().unwrap()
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
    fn job(&self, id: &str) -> neith_core::Job {
        self.core.job(id).unwrap().unwrap()
    }
    fn facts(&self, event_id: &str) -> Value {
        let db = rusqlite::Connection::open(self.db()).unwrap();
        let body: String = db
            .query_row(
                "SELECT body FROM events WHERE event_id=?1",
                [event_id],
                |r| r.get(0),
            )
            .unwrap();
        let event: Value = serde_json::from_str(&body).unwrap();
        serde_json::from_str(event["payload"]["message"].as_str().unwrap()).unwrap()
    }
    fn count(&self, sql: &str) -> i64 {
        let db = rusqlite::Connection::open(self.db()).unwrap();
        db.query_row(sql, [], |r| r.get(0)).unwrap()
    }
    fn store_weather(&self, reading: &WeatherReading) {
        neith_core::weather::SqliteCache::open(&self.db())
            .unwrap()
            .store(reading);
    }
}

#[test]
fn reminder_with_leads_fires_each_instant_once_then_is_done() {
    let mut env = Env::new(no_quiet(), local(0, 8, 0));
    let mut spec = JobSpec::at("RAPOR_SENTINEL teslim", iso(1, 10, 0));
    spec.lead = vec!["P1D".into(), "pt1h".into()];
    spec.note = Some("NOTE_SENTINEL".into());
    let id = env.core.create_job(&spec, CreatedBy::Owner).unwrap();
    let job = env.job(&id);
    assert_eq!(job.kind, neith_core::JobKind::Reminder);
    assert_eq!(job.state, JobState::Active);
    assert_eq!(job.next_run, Some(local(0, 10, 0)));
    assert_eq!(job.spec.lead, ["P1D", "PT1H"]);
    assert!(env.fired(local(0, 9, 59)).is_empty());
    // The one-day lead.
    let first = env.fired(local(0, 10, 0));
    assert_eq!(first.len(), 1);
    assert_eq!(first[0]["late"], false);
    assert_eq!(first[0]["lead"], true);
    assert!(env.fired(local(0, 10, 0)).is_empty());
    let event = first[0]["event_id"].as_str().unwrap().to_owned();
    let facts = env.facts(&event);
    assert_eq!(facts["lead"], "P1D");
    assert_eq!(facts["lead_tr"], "1 gün");
    assert_eq!(facts["at_local"], format!("{} 10:00", &iso(1, 10, 0)[..10]));
    assert_eq!(facts["created_by"], "owner");
    // Owner reminder: owner traffic, worded by the model, then printed.
    let chain = env.explain(&event);
    assert_eq!(chain["behaviour"], "job_fire");
    assert_eq!(chain["event"]["event_type"], "job.fire");
    assert_eq!(chain["event"]["thread_id"], id.as_str());
    let checks = &chain["policy"][0]["checks"];
    assert_eq!(checks[3]["detail"], "owner_bypass");
    assert_eq!(checks[4]["detail"], "owner_bypass");
    assert_eq!(chain["fingerprints"][0]["autonomous"], false);
    assert_eq!(chain["job"]["job_id"], id.as_str());
    assert_eq!(chain["job"]["leads"], 2);
    env.drain();
    let chain = env.explain(&event);
    assert_eq!(chain["state"], "delivered");
    assert_eq!(chain["provider_calls"][0]["behaviour"], "job_fire");
    // explain and the audit never carry the title or the note.
    let text = chain.to_string() + &json!(env.core.audit(100).unwrap()).to_string();
    assert!(!text.contains("SENTINEL"), "{text}");
    // The one-hour lead, then the occurrence; then the job is done.
    assert_eq!(env.job(&id).next_run, Some(local(1, 9, 0)));
    assert_eq!(env.fired(local(1, 9, 0)).len(), 1);
    let last = env.fired(local(1, 10, 0));
    assert_eq!(last.len(), 1);
    assert_eq!(last[0]["lead"], false);
    assert_eq!(last[0]["state"], "done");
    let job = env.job(&id);
    assert_eq!(
        (job.state, job.next_run, job.fired),
        (JobState::Done, None, 3)
    );
    assert_eq!(job.event_id.as_deref(), last[0]["event_id"].as_str());
    assert!(env.fired(local(5, 10, 0)).is_empty());
    assert!(env.core.jobs(JobFilter::Active).unwrap().is_empty());
    assert_eq!(env.core.jobs(JobFilter::All).unwrap().len(), 1);
    // A lead already past at creation is skipped, never fired at once.
    let mut soon = JobSpec::at("x", iso(5, 12, 0));
    soon.lead = vec!["P1D".into()];
    let soon = env.core.create_job(&soon, CreatedBy::Owner).unwrap();
    assert_eq!(env.job(&soon).next_run, Some(local(5, 12, 0)));
}

#[test]
fn missed_while_down_fires_once_late_within_12_hours_else_missed() {
    let mut env = Env::new(no_quiet(), local(0, 8, 0));
    let mut spec = JobSpec::at("late", iso(0, 10, 0));
    spec.lead = vec!["PT30M".into()];
    let late = env.core.create_job(&spec, CreatedBy::Owner).unwrap();
    let lost = env
        .core
        .create_job(&JobSpec::at("lost", iso(0, 9, 0)), CreatedBy::Owner)
        .unwrap();
    // Down from 08:00 to 21:30: the lead (09:30) and occurrence (10:00) of the
    // first job fold into one late firing; the second job's 09:00 is 12.5 h old.
    let out = env.at(local(0, 21, 30)).jobs;
    assert_eq!(out.len(), 2, "{out:?}");
    let fired = out.iter().find(|j| j["job_id"] == late.as_str()).unwrap();
    assert_eq!(fired["outcome"], "fired");
    assert_eq!(fired["late"], true);
    assert_eq!(fired["lead"], false);
    let missed = out.iter().find(|j| j["job_id"] == lost.as_str()).unwrap();
    assert_eq!(missed["outcome"], "missed");
    assert_eq!(env.job(&late).state, JobState::Done);
    assert_eq!(env.job(&lost).state, JobState::Missed);
    let event = fired["event_id"].as_str().unwrap();
    assert_eq!(env.facts(event)["late"], true);
    let trigger = env.explain(event)["audit"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["action"] == "behaviour_trigger")
        .map(|a| serde_json::from_str::<Value>(a["detail"].as_str().unwrap()).unwrap())
        .unwrap();
    assert_eq!(trigger["folded"], 1);
    assert_eq!(trigger["late"], true);
    let audit = env.core.audit(50).unwrap();
    assert!(audit
        .iter()
        .any(|a| a["action"] == "job_missed" && a["detail"].as_str().unwrap().contains(&lost)));
    // A short delay (scheduler tick) is not late.
    let ontime = env
        .core
        .create_job(&JobSpec::at("ok", iso(1, 9, 0)), CreatedBy::Owner)
        .unwrap();
    let out = env.fired(local(1, 9, 4));
    assert_eq!(out[0]["job_id"], ontime.as_str());
    assert_eq!(out[0]["late"], false);
}

#[test]
fn recurring_cron_reschedules_catches_up_once_and_cancels() {
    let mut env = Env::new(no_quiet(), local(0, 8, 0));
    let id = env
        .core
        .create_job(&JobSpec::cron("su iç", "0 9 * * *"), CreatedBy::Owner)
        .unwrap();
    let job = env.job(&id);
    assert_eq!(job.kind, neith_core::JobKind::Recurring);
    assert_eq!(job.next_run, Some(local(0, 9, 0)));
    assert_eq!(env.fired(local(0, 9, 0)).len(), 1);
    assert_eq!(env.job(&id).next_run, Some(local(1, 9, 0)));
    // Down for three days: only the newest occurrence within 12 h fires, late.
    let out = env.fired(local(3, 12, 0));
    assert_eq!(out.len(), 1);
    assert_eq!(out[0]["late"], true);
    assert_eq!(out[0]["state"], "active");
    let trigger = env.explain(out[0]["event_id"].as_str().unwrap())["audit"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["action"] == "behaviour_trigger")
        .map(|a| serde_json::from_str::<Value>(a["detail"].as_str().unwrap()).unwrap())
        .unwrap();
    assert_eq!(trigger["dropped_older_than_12h"], true);
    assert_eq!(trigger["due"], local(3, 9, 0).timestamp());
    let job = env.job(&id);
    assert_eq!((job.next_run, job.fired), (Some(local(4, 9, 0)), 2));
    // Down past the 12 h window: nothing fires, the job stays active.
    let out = env.at(local(5, 22, 0)).jobs;
    assert_eq!(out[0]["outcome"], "missed");
    assert_eq!(out[0]["state"], "active");
    assert_eq!(env.job(&id).next_run, Some(local(6, 9, 0)));
    assert!(env.core.cancel_job(&id).unwrap());
    assert!(!env.core.cancel_job(&id).unwrap());
    assert!(!env
        .core
        .cancel_job("00000000-0000-4000-8000-000000000000")
        .unwrap());
    assert_eq!(env.job(&id).state, JobState::Cancelled);
    assert!(env.at(local(9, 9, 0)).jobs.is_empty());
    assert_eq!(
        env.core
            .jobs(JobFilter::State(JobState::Cancelled))
            .unwrap()
            .len(),
        1
    );
    let audit = env.core.audit(100).unwrap();
    for action in ["job_created", "job_cancelled", "job_missed"] {
        assert!(audit.iter().any(|a| a["action"] == action), "{action}");
    }
}

#[test]
fn cron_and_leads_follow_dst_in_berlin_and_none_in_istanbul() {
    let berlin = chrono_tz::Europe::Berlin;
    // Spring forward 2026-03-29 02:00 -> 03:00: 02:30 does not exist and fires
    // at 03:30 local (01:30Z); daily 09:00 is 23 h after the day before.
    let c = Cron::parse("30 2 * * *").unwrap();
    assert_eq!(
        c.next_after(berlin, utc("2026-03-28T12:00:00Z")),
        Some(utc("2026-03-29T01:30:00Z"))
    );
    assert_eq!(
        c.next_after(berlin, utc("2026-03-29T01:30:00Z")),
        Some(utc("2026-03-30T00:30:00Z"))
    );
    // Fall back 2026-10-25 03:00 -> 02:00: 02:30 happens twice, fires once.
    assert_eq!(
        c.next_after(berlin, utc("2026-10-24T12:00:00Z")),
        Some(utc("2026-10-25T00:30:00Z"))
    );
    assert_eq!(
        c.next_after(berlin, utc("2026-10-25T00:30:00Z")),
        Some(utc("2026-10-26T01:30:00Z"))
    );
    let nine = Cron::parse("0 9 * * *").unwrap();
    assert_eq!(
        nine.next_after(berlin, utc("2026-03-28T09:00:00Z")),
        Some(utc("2026-03-29T07:00:00Z"))
    );
    // A one-day lead keeps the local time across the change.
    let lead = Lead::parse("P1D").unwrap();
    assert_eq!(
        lead.before(berlin, utc("2026-03-29T07:00:00Z")),
        utc("2026-03-28T08:00:00Z")
    );
    assert_eq!(
        Lead::parse("PT24H")
            .unwrap()
            .before(berlin, utc("2026-03-29T07:00:00Z")),
        utc("2026-03-28T07:00:00Z")
    );
    // Istanbul has no DST: 09:00 is always 06:00Z.
    let ist = chrono_tz::Europe::Istanbul;
    assert_eq!(
        nine.next_after(ist, utc("2026-03-28T07:00:00Z")),
        Some(utc("2026-03-29T06:00:00Z"))
    );
    assert_eq!(
        nine.next_after(ist, utc("2026-10-25T07:00:00Z")),
        Some(utc("2026-10-26T06:00:00Z"))
    );
    // Through Core, on a virtual clock in 15-minute steps: one firing per day
    // on both change days.
    for (from, days, expected) in [
        (
            "2026-03-28T00:00:00Z",
            3,
            vec![
                "2026-03-28T01:30:00Z",
                "2026-03-29T01:30:00Z",
                "2026-03-30T00:30:00Z",
            ],
        ),
        (
            "2026-10-24T00:00:00Z",
            3,
            vec![
                "2026-10-24T00:30:00Z",
                "2026-10-25T00:30:00Z",
                "2026-10-26T01:30:00Z",
            ],
        ),
    ] {
        let mut config = no_quiet();
        config.timezone = berlin;
        let mut env = Env::new(config, utc(from));
        let id = env
            .core
            .create_job(&JobSpec::cron("dst", "30 2 * * *"), CreatedBy::Config)
            .unwrap();
        let mut fires = Vec::new();
        let mut t = utc(from);
        while t < utc(from) + TimeDelta::days(days) {
            t += TimeDelta::minutes(15);
            for _ in env.fired(t) {
                fires.push(t.to_rfc3339().replace("+00:00", "Z"));
            }
        }
        assert_eq!(fires, expected, "{from}");
        assert_eq!(env.job(&id).fired, 3);
    }
}

#[test]
fn owner_jobs_bypass_the_budget_and_model_jobs_do_not() {
    let mut config = no_quiet();
    config.autonomous_per_day = 0;
    let mut env = Env::new(config, local(0, 9, 0));
    let owner = env
        .core
        .create_job(&JobSpec::at("owner", iso(0, 10, 0)), CreatedBy::Owner)
        .unwrap();
    let model = env
        .core
        .create_job(&JobSpec::at("model", iso(0, 10, 0)), CreatedBy::Model)
        .unwrap();
    let out = env.fired(local(0, 10, 0));
    assert_eq!(out.len(), 2);
    let decision = |id: &str| {
        out.iter().find(|j| j["job_id"] == id).unwrap()["decision"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    assert_eq!(decision(&owner), "eligible_public_observation");
    assert_eq!(decision(&model), "communication_budget");
    // The model may hold at most 50 active jobs.
    let mut config = no_quiet();
    config.autonomous_per_day = 3;
    let mut env = Env::new(config, local(0, 9, 0));
    for i in 0..jobs::MAX_ACTIVE_MODEL {
        env.core
            .create_job(
                &JobSpec::at(format!("m{i}"), iso(1, 10, 0)),
                CreatedBy::Model,
            )
            .unwrap();
    }
    let err = env
        .core
        .create_job(&JobSpec::at("one more", iso(1, 10, 0)), CreatedBy::Model)
        .unwrap_err();
    assert!(err.to_string().contains("model jobs"));
    env.core
        .create_job(&JobSpec::at("owner", iso(1, 10, 0)), CreatedBy::Owner)
        .unwrap();
}

#[test]
fn quiet_hours_defer_a_reminder_and_urgent_passes() {
    let mut env = Env::new(quiet_config(), local(0, 20, 0));
    let normal = env
        .core
        .create_job(&JobSpec::at("gece", iso(0, 23, 30)), CreatedBy::Owner)
        .unwrap();
    let mut urgent = JobSpec::at("acil", iso(0, 23, 45));
    urgent.urgency = jobs::JobUrgency::Urgent;
    let urgent = env.core.create_job(&urgent, CreatedBy::Owner).unwrap();
    let n = env.fired(local(0, 23, 30));
    assert_eq!(n[0]["job_id"], normal.as_str());
    assert_eq!(n[0]["decision"], "deferred_quiet_hours");
    let deferred = n[0]["event_id"].as_str().unwrap().to_owned();
    let u = env.fired(local(0, 23, 45));
    assert_eq!(u[0]["job_id"], urgent.as_str());
    assert_eq!(u[0]["decision"], "eligible_public_observation");
    env.drain();
    assert_eq!(
        env.row(u[0]["event_id"].as_str().unwrap())["state"],
        "delivered"
    );
    assert_eq!(env.row(&deferred)["waiting"], "quiet_hours");
    let s = env.at(local(1, 8, 0));
    assert_eq!(
        s.reevaluated,
        vec![(deferred.clone(), "eligible_public_observation")]
    );
    env.drain();
    assert_eq!(env.row(&deferred)["state"], "delivered");
}

#[test]
fn channel_hints_resolve_against_configured_instruments() {
    let dir = TempDir::new().unwrap();
    let toml = format!(
        r#"
[[instrument]]
id = "printer-sim"
channel_classes = ["print_public", "print_private"]
driver = {{ kind = "text-preview" }}
transport = {{ kind = "file", path = "{out}" }}

[[instrument]]
id = "lab-1"
channel_class = "call"
driver = {{ kind = "speech", preset = "robot-1" }}
transport = {{ kind = "telephony", endpoint = "lab-1", socket = "{sock}" }}
"#,
        out = dir.path().join("output").display(),
        sock = dir.path().join("tel.sock").display(),
    );
    let registry = Registry::from_toml(&toml, dir.path()).unwrap();
    let mut env = Env::with(dir, registry, no_quiet(), local(0, 9, 0));
    let mut call = JobSpec::at("ara", iso(0, 10, 0));
    call.channel_hint = jobs::ChannelHint::Call;
    call.note = Some("NOTE".into());
    env.core.create_job(&call, CreatedBy::Owner).unwrap();
    let mut print = JobSpec::at("yaz", iso(0, 10, 0));
    print.channel_hint = jobs::ChannelHint::Print;
    print.note = Some("NOTE".into());
    env.core.create_job(&print, CreatedBy::Owner).unwrap();
    let out = env.fired(local(0, 10, 0));
    let by_title = |t: &str| {
        out.iter()
            .map(|j| j["event_id"].as_str().unwrap().to_owned())
            .find(|id| env.facts(id)["title"] == t)
            .unwrap()
    };
    let call = by_title("ara");
    let chain = env.explain(&call);
    assert_eq!(chain["instrument"], "lab-1");
    assert_eq!(chain["decision"], "eligible_owner_call");
    assert_eq!(chain["event"]["privacy"], "public");
    assert_eq!(env.facts(&call)["channel"], "call");
    assert_eq!(env.facts(&call)["note"], "NOTE");
    let print = by_title("yaz");
    let chain = env.explain(&print);
    assert_eq!(chain["instrument"], "printer-sim");
    assert_eq!(chain["event"]["privacy"], "private");
    assert_eq!(chain["decision"], "eligible_private_observation");
    // `any` prints when a printer exists; a print-only registry turns `call` into print.
    let mut env = Env::new(no_quiet(), local(0, 9, 0));
    let mut call = JobSpec::at("ara", iso(0, 10, 0));
    call.channel_hint = jobs::ChannelHint::Call;
    call.note = Some("NOTE".into());
    env.core.create_job(&call, CreatedBy::Owner).unwrap();
    let out = env.fired(local(0, 10, 0));
    let id = out[0]["event_id"].as_str().unwrap();
    assert_eq!(env.facts(id)["channel"], "print");
    // A public printer gets no note.
    assert!(env.facts(id)["note"].is_null());
    assert_eq!(env.explain(id)["event"]["privacy"], "public");
}

#[test]
fn invalid_specs_are_refused_without_echoing_values() {
    let mut env = Env::new(no_quiet(), local(0, 9, 0));
    let mut both = JobSpec::at("SECRET", iso(0, 10, 0));
    both.cron = Some("* * * * *".into());
    let long = "SECRET".repeat(40);
    let mut bad_lead = JobSpec::at("SECRET", iso(0, 10, 0));
    bad_lead.lead = vec!["SECRET".into()];
    let mut kind = JobSpec::cron("SECRET", "0 9 * * *");
    kind.kind = Some(neith_core::JobKind::Reminder);
    for (spec, why) in [
        (JobSpec::at("SECRET", iso(0, 8, 0)), "future"),
        (JobSpec::at("SECRET", "SECRET"), "YYYY"),
        (both, "exactly one"),
        (JobSpec::at(long.as_str(), iso(0, 10, 0)), "title"),
        (JobSpec::at("  ", iso(0, 10, 0)), "title"),
        (bad_lead, "lead"),
        (JobSpec::cron("SECRET", "SECRET * * * *"), "cron"),
        (JobSpec::cron("SECRET", "0 0 31 2 *"), "never"),
        (kind, "reminder"),
    ] {
        let err = env
            .core
            .create_job(&spec, CreatedBy::Owner)
            .unwrap_err()
            .to_string();
        assert!(err.contains(why), "{why}: {err}");
        assert!(!err.contains("SECRET"), "{err}");
    }
    assert!(env.core.jobs(JobFilter::All).unwrap().is_empty());
    // CLI: invalid JSON is not echoed; unknown fields are refused.
    let args = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let err = jobs::command(
        &mut env.core,
        &args(&["jobs", "add", "{\"title\":\"SECRET\""]),
    )
    .unwrap_err()
    .to_string();
    assert_eq!(err, "invalid job spec JSON");
    let err = jobs::command(
        &mut env.core,
        &args(&[
            "jobs",
            "add",
            "{\"title\":\"x\",\"at\":\"2026-11-03T10:00\",\"colour\":\"SECRET\"}",
        ]),
    )
    .unwrap_err()
    .to_string();
    assert_eq!(err, "invalid job spec JSON");
    assert!(jobs::command(&mut env.core, &args(&["jobs", "cancel", "SECRET"])).is_err());
    assert!(jobs::command(&mut env.core, &args(&["jobs", "list", "SECRET"])).is_err());
    jobs::command(
        &mut env.core,
        &args(&[
            "jobs",
            "add",
            "{\"title\":\"cli\",\"at\":\"2026-11-03T10:00\",\"lead\":[\"PT1H\"]}",
        ]),
    )
    .unwrap();
    let all = env.core.jobs(JobFilter::Active).unwrap();
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].created_by, CreatedBy::Owner);
    let line = all[0].describe(chrono_tz::Europe::Istanbul);
    assert_eq!(line["next_run_local"], "2026-11-03 09:00");
    assert_eq!(line["has_note"], false);
}

#[test]
fn finished_jobs_are_deleted_by_retention() {
    let mut config = no_quiet();
    config.retention = Some(neith_core::config::Retention {
        owner_text_days: 2,
        ..Default::default()
    });
    let mut env = Env::new(config, local(0, 9, 0));
    let id = env
        .core
        .create_job(&JobSpec::at("x", iso(0, 10, 0)), CreatedBy::Owner)
        .unwrap();
    let keep = env
        .core
        .create_job(&JobSpec::cron("y", "0 9 * * *"), CreatedBy::Owner)
        .unwrap();
    env.at(local(0, 10, 0));
    assert_eq!(env.job(&id).state, JobState::Done);
    let mut deleted = None;
    for day in 1..=4 {
        if let Some(c) = env.at(local(day, 9, 30)).retention {
            if c["jobs_deleted"] == 1 {
                deleted = Some(day);
            }
        }
    }
    assert_eq!(deleted, Some(3));
    assert!(env.core.job(&id).unwrap().is_none());
    assert!(env.core.job(&keep).unwrap().is_some());
}

/// A reading fetched at `now` with six hourly steps from the current hour.
fn reading(
    now: DateTime<Utc>,
    probability: u8,
    code: u8,
    temperature: f64,
    wind: f64,
) -> WeatherReading {
    let local = now + TimeDelta::hours(3);
    let naive = local.naive_utc();
    let hour = NaiveDateTime::new(
        naive.date(),
        chrono::NaiveTime::from_hms_opt(chrono::Timelike::hour(&naive), 0, 0).unwrap(),
    );
    WeatherReading {
        fetched_at: now,
        valid_for: naive.date(),
        observed_at: naive,
        timezone: "Europe/Istanbul".into(),
        temperature_c: temperature,
        apparent_temperature_c: temperature,
        weather_code: code,
        description: neith_weather::describe_wmo(code).into(),
        precipitation_probability: Some(probability),
        precipitation_probability_max: Some(probability),
        temperature_min_c: temperature,
        temperature_max_c: temperature,
        sunrise: hour,
        sunset: hour,
        stale: false,
        wind_speed_kmh: Some(wind),
        wind_gusts_kmh: Some(wind + 10.0),
        hourly: (0..6)
            .map(|k| HourlyForecast {
                time: hour + TimeDelta::hours(k),
                temperature_c: Some(temperature),
                weather_code: Some(code),
                precipitation_probability: Some(probability),
                wind_speed_kmh: Some(wind),
                wind_gusts_kmh: Some(wind + 10.0),
            })
            .collect(),
    }
}

fn proactive_config() -> RuntimeConfig {
    let mut c = quiet_config();
    c.proactive.enabled = true;
    c
}

#[test]
fn proactive_rain_alert_once_per_cooldown_and_no_model_call_without_trigger() {
    let mut env = Env::new(proactive_config(), local(0, 7, 0));
    env.store_weather(&reading(local(0, 7, 0), 90, 63, 14.0, 10.0));
    // Quiet hours: no check at all.
    assert!(env.at(local(0, 7, 30)).behaviours.is_empty());
    // Clear at 08:00: a check without a trigger creates nothing.
    env.store_weather(&reading(local(0, 8, 0), 10, 1, 14.0, 10.0));
    assert!(env.at(local(0, 8, 0)).behaviours.is_empty());
    env.drain();
    assert_eq!(env.count("SELECT count(*) FROM provider_calls"), 0);
    // Rain from 13:00: one alert, then the cooldown holds for 6 h.
    let mut alerts = Vec::new();
    let mut t = local(0, 8, 5);
    while t < local(0, 23, 0) {
        let rainy = t >= local(0, 13, 0);
        if t.timestamp() % 3600 == 0 {
            if rainy {
                env.store_weather(&reading(t, 85, 63, 14.0, 10.0));
            } else {
                env.store_weather(&reading(t, 10, 1, 14.0, 10.0));
            }
        }
        for (id, behaviour, decision) in env.at(t).behaviours {
            assert_eq!(behaviour, "proactive_alert");
            alerts.push((t, id, decision));
        }
        t += TimeDelta::minutes(5);
    }
    // Checks run hourly from 08:00; 13:00 alerts, 19:00 (cooldown over) again.
    assert_eq!(
        alerts.iter().map(|a| a.0).collect::<Vec<_>>(),
        vec![local(0, 13, 0), local(0, 19, 0)]
    );
    let (_, id, decision) = &alerts[0];
    assert_eq!(*decision, "eligible_public_observation");
    let facts = env.facts(id);
    assert_eq!(facts["alerts"][0]["trigger"], "rain");
    assert_eq!(facts["alerts"][0]["kind"], "rain");
    assert_eq!(facts["alerts"][0]["probability"], 85);
    env.drain();
    let chain = env.explain(id);
    assert_eq!(chain["behaviour"], "proactive_alert");
    assert_eq!(chain["state"], "delivered");
    assert_eq!(chain["provider_calls"].as_array().unwrap().len(), 1);
    assert_eq!(chain["fingerprints"][0]["autonomous"], true);
    let trigger = chain["audit"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["action"] == "behaviour_trigger")
        .unwrap();
    assert!(trigger["detail"].as_str().unwrap().contains("\"rain\""));
    // Exactly the two alerts were worded.
    assert_eq!(env.count("SELECT count(*) FROM provider_calls"), 2);
}

#[test]
fn weather_triggers_cover_wind_heat_frost_storm_and_stale_readings() {
    let tz = chrono_tz::Europe::Istanbul;
    let now = local(0, 12, 30);
    let as_json = |r: &WeatherReading| serde_json::to_value(r).unwrap();
    let keys = |r: &WeatherReading, fetched: DateTime<Utc>| {
        proactive::weather_candidates(&as_json(r), fetched.timestamp(), now, tz)
            .into_iter()
            .map(|c| c.key)
            .collect::<Vec<_>>()
    };
    assert!(keys(&reading(now, 10, 1, 20.0, 10.0), now).is_empty());
    assert_eq!(
        keys(&reading(now, 59, 61, 20.0, 49.9), now),
        Vec::<String>::new()
    );
    assert_eq!(
        keys(&reading(now, 60, 95, 20.0, 55.0), now),
        ["rain", "wind"]
    );
    assert_eq!(keys(&reading(now, 0, 0, 35.2, 0.0), now), ["heat"]);
    assert_eq!(keys(&reading(now, 0, 0, -0.5, 0.0), now), ["frost"]);
    let storm = proactive::weather_candidates(
        &as_json(&reading(now, 70, 95, 20.0, 0.0)),
        now.timestamp(),
        now,
        tz,
    );
    assert_eq!(storm[0].facts["kind"], "storm");
    // Rain only in the third hour ahead counts; in the fourth it does not.
    for (k, expect) in [(3, true), (4, false)] {
        let mut r = reading(now, 10, 1, 20.0, 0.0);
        r.hourly[k].precipitation_probability = Some(80);
        r.hourly[k].weather_code = Some(61);
        assert_eq!(keys(&r, now) == ["rain"], expect, "hour +{k}");
    }
    // Readings older than six hours are ignored.
    let old = now - TimeDelta::hours(7);
    assert!(keys(&reading(old, 90, 63, 40.0, 80.0), old).is_empty());
    // A reading cached before schema 7 (no hourly, no wind) still works.
    let mut legacy = as_json(&reading(now, 90, 63, 20.0, 0.0));
    let o = legacy.as_object_mut().unwrap();
    o.remove("hourly");
    o.remove("wind_speed_kmh");
    o.remove("wind_gusts_kmh");
    let c = proactive::weather_candidates(&legacy, now.timestamp(), now, tz);
    assert_eq!(c.len(), 1);
    assert_eq!(c[0].facts["from"], "now");
    assert!(serde_json::from_value::<WeatherReading>(legacy).is_ok());
}

#[test]
fn a_job_due_tomorrow_without_lead_is_announced_once() {
    let mut env = Env::new(proactive_config(), local(0, 6, 0));
    let id = env
        .core
        .create_job(
            &JobSpec::at("TITLE_SENTINEL", iso(1, 15, 0)),
            CreatedBy::Owner,
        )
        .unwrap();
    let mut with_lead = JobSpec::at("lead", iso(1, 15, 0));
    with_lead.lead = vec!["PT1H".into()];
    env.core.create_job(&with_lead, CreatedBy::Owner).unwrap();
    // Created just now: no notice at 08:00 (fresh); 09:00 is three hours later.
    assert!(env.at(local(0, 8, 0)).behaviours.is_empty());
    let alert = env.at(local(0, 9, 0)).behaviours;
    assert_eq!(alert.len(), 1);
    let facts = env.facts(&alert[0].0);
    assert_eq!(facts["alerts"].as_array().unwrap().len(), 1);
    assert_eq!(facts["alerts"][0]["trigger"], "job_tomorrow");
    assert_eq!(facts["alerts"][0]["job_id"], id.as_str());
    assert_eq!(facts["alerts"][0]["title"], "TITLE_SENTINEL");
    for h in 10..23 {
        assert!(env.at(local(0, h, 0)).behaviours.is_empty(), "{h}");
    }
    let chain = env.explain(&alert[0].0);
    assert!(!chain.to_string().contains("SENTINEL"));
    env.drain();
    assert_eq!(env.row(&alert[0].0)["state"], "delivered");
}
