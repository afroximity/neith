//! M2-08: the accelerated week (`scenarios/week_basic.yaml`) passes the four M2
//! exit criteria, and the checker detects violating histories.
use chrono::{NaiveTime, TimeDelta};
use neith_contracts::Urgency;
use neith_core::simulate::{check, run_week, Simulation, WeekScenario};
use serde_json::{json, Value};
use std::path::Path;
use tempfile::TempDir;

fn week() -> (TempDir, Simulation) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../scenarios/week_basic.yaml");
    let scenario = WeekScenario::load(&path).unwrap();
    let dir = TempDir::new().unwrap();
    let sim = run_week(&scenario, &dir.path().join("run")).unwrap();
    (dir, sim)
}

#[test]
fn basic_week_passes_all_exit_criteria() {
    let started = std::time::Instant::now();
    let (_dir, sim) = week();
    let r = &sim.report;
    assert_eq!(
        r["criteria"],
        json!({"daily_limit":true,"no_spam":true,"quiet_hours":true,"traceable":true}),
        "{:#}",
        r["failures"]
    );
    assert_eq!(r["passed"], true);
    assert!(started.elapsed().as_secs() < 120);
    let days = r["per_day"].as_array().unwrap();
    assert_eq!(days.len(), 7);
    for day in days {
        let autonomous: u64 = day["autonomous_delivered"]
            .as_object()
            .unwrap()
            .values()
            .map(|v| v.as_u64().unwrap())
            .sum();
        assert!(autonomous <= 3, "{day}");
        assert_eq!(day["delivered_in_quiet_hours"], day["urgent_delivered"]);
        // A daily summary each day.
        assert_eq!(day["behaviours_delivered"]["daily_summary"], 1, "{day}");
    }
    // Monday: summary, the first leak report and its pattern notice use the budget.
    assert_eq!(days[0]["autonomous_delivered"]["print_public"], 3);
    assert_eq!(days[0]["behaviours_delivered"]["pattern_notice"], 1);
    assert_eq!(days[0]["decisions"]["communication_budget"], 3);
    assert_eq!(days[0]["decisions"]["repeated_within_window"], 11);
    let x = &r["exercised"];
    for key in [
        "repeated_within_window",
        "quiet_hours",
        "communication_budget",
        "deferred_quiet_hours",
        "low_urgency",
        "private_channel_unavailable",
        "provider_fallback_unavailable",
        "provider_ok",
        "delivered_urgent_in_quiet_hours",
        "delivered_after_deferral",
        "delivered_pattern_notice",
        "delivered_fallback_text",
    ] {
        assert!(x[key].as_u64().unwrap_or(0) >= 1, "{key}: {x}");
    }
    assert_eq!(x["delivered_owner_reply"], 7);
    assert_eq!(x["delivered_daily_summary"], 7);
    assert_eq!(x["delivered_pattern_notice"], 2);
    // ADR 016: the Thursday reminder (lead + occurrence) and Friday's cron job;
    // one rain alert for a five-hour rainy afternoon, not five.
    assert_eq!(x["delivered_job_fire"], 3);
    assert_eq!(x["delivered_proactive_alert"], 1);
    assert_eq!(days[3]["behaviours_delivered"]["proactive_alert"], 1);
    assert_eq!(days[3]["behaviours_delivered"]["job_fire"], 2);
    assert_eq!(days[4]["behaviours_delivered"]["job_fire"], 1);
    assert_eq!(r["jobs_created"], 2);
    // Tuesday 02:10 (water) and Saturday 01:00 (smoke).
    assert_eq!(x["delivered_urgent_in_quiet_hours"], 2);
    // Deferred owner messages: Monday 23:30, Thursday 23:50 and Friday 07:59.
    assert_eq!(x["delivered_after_deferral"], 3);
    // The report carries no message text.
    let text = r.to_string();
    for word in [
        "Mutfak",
        "musluğu",
        "toplantı",
        "Kahve",
        "Duman",
        "hekimi",
        "Çöpleri",
    ] {
        assert!(!text.contains(word), "{word}");
    }
}

#[test]
fn checker_detects_violating_histories() {
    let (_dir, sim) = week();
    assert!(check(&sim.history).failures.is_empty());
    let failed = |h: &neith_core::simulate::History| -> Vec<&'static str> {
        let mut c: Vec<_> = check(h).failures.iter().map(|f| f.criterion).collect();
        c.dedup();
        c
    };
    // 1. A lower budget than the one the week ran with.
    let mut h = sim.history.clone();
    h.config.autonomous_per_day = 1;
    assert_eq!(failed(&h), ["daily_limit"]);
    // A physical per-day limit on the simulator.
    let mut h = sim.history.clone();
    h.physical_per_day = vec![("simulated-printer-1".into(), 2)];
    assert_eq!(failed(&h), ["daily_limit"]);
    // 2. An autonomous print delivered again an hour later.
    let mut h = sim.history.clone();
    let mut again = h
        .deliveries
        .iter()
        .find(|d| d.behaviour.is_none() && d.event_type == "observation.manual")
        .unwrap()
        .clone();
    again.event_id = "fabricated".into();
    again.delivered_at += TimeDelta::hours(1);
    h.deliveries.push(again.clone());
    assert!(failed(&h).contains(&"no_spam"));
    // ...but not for owner replies, which bypass novelty.
    let mut h = sim.history.clone();
    let mut reply = h.deliveries.iter().find(|d| d.owner()).unwrap().clone();
    reply.delivered_at += TimeDelta::minutes(5);
    h.deliveries.push(reply);
    assert!(failed(&h).is_empty());
    // 3. Quiet hours over the whole day: every non-urgent delivery violates.
    let mut h = sim.history.clone();
    h.config.quiet_start = NaiveTime::from_hms_opt(0, 0, 0).unwrap();
    h.config.quiet_end = NaiveTime::from_hms_opt(23, 59, 0).unwrap();
    assert!(failed(&h).contains(&"quiet_hours"));
    // A normal delivery at 03:00 local, and a deferred reply printed early.
    let mut h = sim.history.clone();
    let mut night = again.clone();
    night.fingerprint = Some("other".into());
    night.urgency = Urgency::Normal;
    night.delivered_at = "2026-11-07T00:30:00Z".parse().unwrap();
    h.deliveries.push(night);
    assert_eq!(failed(&h), ["quiet_hours"]);
    let mut h = sim.history.clone();
    let deferred = h
        .deliveries
        .iter_mut()
        .find(|d| d.deferred_until.is_some())
        .unwrap();
    deferred.deferred_until = Some(deferred.delivered_at + TimeDelta::minutes(1));
    assert_eq!(failed(&h), ["quiet_hours"]);
    // 4. Explain chains with a missing link.
    for (pick, strip) in [
        ("observation", "episodes"),
        ("observation", "fingerprints"),
        ("observation", "attempts"),
        ("owner_reply", "provider_calls"),
        ("daily_summary", "audit"),
        ("pattern_notice", "referenced_episodes"),
    ] {
        let mut h = sim.history.clone();
        let d = h
            .deliveries
            .iter_mut()
            .find(|d| match pick {
                "observation" => d.behaviour.is_none(),
                b => d.behaviour.as_deref() == Some(b),
            })
            .unwrap();
        d.explain[strip] = Value::Array(Vec::new());
        assert!(failed(&h).contains(&"traceable"), "{pick} {strip}");
    }
    let mut h = sim.history.clone();
    let d = h.deliveries.iter_mut().find(|d| d.owner()).unwrap();
    d.explain["policy"][0]["checks"][3]["passed"] = json!(false);
    assert_eq!(failed(&h), ["traceable"]);
}
