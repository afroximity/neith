//! Owner-facing demo and scenario files (M1-09).
//!
//! A scenario is a small YAML list of events in the Event contract shape with fixed
//! IDs, so running it twice deduplicates. `preview` runs the intake policy, routing
//! and driver render for an event without opening the database or touching a
//! transport; its bytes equal what `Core::claim` renders later.
use crate::{
    delivery_request, eligible_reason, policy, unavailable_reason, Core, Registry, RuntimeConfig,
    Verdict,
};
use anyhow::{anyhow, bail, ensure, Result};
use chrono::{DateTime, Utc};
use neith_contracts::*;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    io::Read,
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};
use uuid::Uuid;

pub const MAX_SCENARIO_BYTES: usize = 64 * 1024;
pub const MAX_SCENARIO_EVENTS: usize = 20;
/// Upper bound for `demo printer --wait`.
pub const MAX_WAIT_SECS: u64 = 600;

pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Scenario names are file stems under `$NEITH_SCENARIOS`: `[a-z0-9_-]{1,64}`.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_' || c == b'-')
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Scenario {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    pub events: Vec<Event>,
}
impl Scenario {
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        ensure!(bytes.len() <= MAX_SCENARIO_BYTES, "scenario file too large");
        // Parse errors can quote submitted values. Never echo them (as `inject`).
        let scenario: Scenario =
            serde_yaml::from_slice(bytes).map_err(|_| anyhow!("invalid scenario YAML"))?;
        ensure!(valid_name(&scenario.name), "invalid scenario name");
        ensure!(
            (1..=MAX_SCENARIO_EVENTS).contains(&scenario.events.len()),
            "a scenario needs 1..={MAX_SCENARIO_EVENTS} events"
        );
        let mut seen = HashSet::new();
        for (i, event) in scenario.events.iter().enumerate() {
            // Validation messages name the rule, never the value.
            event
                .validate()
                .map_err(|e| anyhow!("scenario event {}: {e}", i + 1))?;
            ensure!(
                seen.insert(event.event_id),
                "duplicate event ID in scenario"
            );
        }
        Ok(scenario)
    }
    pub fn load(path: &Path) -> Result<Self> {
        let mut bytes = Vec::new();
        std::fs::File::open(path)
            .map_err(|_| anyhow!("cannot open scenario file"))?
            .take(MAX_SCENARIO_BYTES as u64 + 1)
            .read_to_end(&mut bytes)?;
        Self::parse(&bytes)
    }
    /// `<dir>/<name>.yaml`; the file must declare the same name.
    pub fn load_named(dir: &Path, name: &str) -> Result<Self> {
        ensure!(valid_name(name), "invalid scenario name");
        let scenario = Self::load(&dir.join(format!("{name}.yaml")))?;
        ensure!(scenario.name == name, "scenario file declares another name");
        Ok(scenario)
    }
}

/// What intake would decide and the instrument would render, with nothing stored.
#[derive(Debug, Clone, PartialEq)]
pub struct PreviewOutcome {
    pub event_id: Uuid,
    /// The decision `inject` records: an eligible reason or a suppression reason.
    pub decision: &'static str,
    pub instrument: Option<String>,
    pub payload: Option<RenderedPayload>,
}
impl PreviewOutcome {
    pub fn sha256(&self) -> Option<String> {
        self.payload.as_ref().map(|p| sha256_hex(&p.body))
    }
    /// Includes the preview text: only for owner commands run on demand.
    pub fn to_json(&self) -> Value {
        match &self.payload {
            None => json!({"event_id": self.event_id, "decision": self.decision}),
            Some(p) => json!({
                "event_id": self.event_id, "decision": self.decision,
                "instrument": self.instrument, "media_type": p.media_type,
                "bytes": p.body.len(), "sha256": sha256_hex(&p.body), "preview": p.preview,
            }),
        }
    }
}

/// `preview_with` under `RuntimeConfig::unrestricted()` (the policy of `Core::open`).
pub fn preview(registry: &Registry, event: &Event, fake_provider: bool) -> Result<PreviewOutcome> {
    preview_with(
        registry,
        event,
        fake_provider,
        &RuntimeConfig::unrestricted(),
        Utc::now(),
    )
}

/// The intake decision and routing of `Core::inject` plus the render of
/// `Core::claim`, for the request `inject` would store. No database, no transport:
/// the stateless checks run; novelty and the communication budget, which need
/// history, are reported as `not_evaluated_preview` and assumed to pass.
pub fn preview_with(
    registry: &Registry,
    event: &Event,
    fake_provider: bool,
    config: &RuntimeConfig,
    now: DateTime<Utc>,
) -> Result<PreviewOutcome> {
    event.validate()?;
    let (decision, instrument) = match policy::evaluate(event, config, now, None)?.verdict {
        Verdict::Suppress { reason } => (reason, None),
        Verdict::Defer { .. } => (policy::DEFERRED, None),
        Verdict::Speak {
            channel_class: class,
        } => match registry.route(class) {
            None => (unavailable_reason(class), None),
            Some(instrument) => (eligible_reason(class), Some(instrument)),
        },
    };
    let payload = instrument
        .map(|i| i.render(&delivery_request(event, fake_provider)))
        .transpose()?;
    Ok(PreviewOutcome {
        event_id: event.event_id,
        decision,
        instrument: instrument.map(|i| i.id.clone()),
        payload,
    })
}

pub fn scenario_preview(
    scenario: &Scenario,
    registry: &Registry,
    fake_provider: bool,
) -> Result<Vec<PreviewOutcome>> {
    scenario_preview_with(
        scenario,
        registry,
        fake_provider,
        &RuntimeConfig::unrestricted(),
    )
}

pub fn scenario_preview_with(
    scenario: &Scenario,
    registry: &Registry,
    fake_provider: bool,
    config: &RuntimeConfig,
) -> Result<Vec<PreviewOutcome>> {
    let now = Utc::now();
    scenario
        .events
        .iter()
        .map(|e| preview_with(registry, e, fake_provider, config, now))
        .collect()
}

/// Injects every event in order; `true` = recorded, `false` = deduplicated.
pub fn scenario_inject(
    core: &mut Core,
    scenario: &Scenario,
    registry: &Registry,
    fake_provider: bool,
) -> Result<Vec<(Uuid, bool)>> {
    scenario
        .events
        .iter()
        .map(|e| Ok((e.event_id, core.inject(e, registry, fake_provider)?)))
        .collect()
}

/// Fits 32 columns, so the demo slip does not wrap on 58 mm paper either.
pub const DEMO_SAMPLE_LINE: &str = "Türkçe: ğüşıöç ĞÜŞİÖÇ";

/// The `demo printer` message: a fresh event ID each call, so each demo prints.
pub fn demo_event(now: DateTime<Utc>) -> Event {
    Event {
        event_id: Uuid::new_v4(),
        schema_version: 1,
        event_type: "observation.manual".into(),
        created_at: now,
        source: "machinectl.demo".into(),
        payload: Observation {
            message: format!(
                "Neith self-test\n{}\nPolicy, route, render, send.\n{DEMO_SAMPLE_LINE}",
                now.format("%Y-%m-%d %H:%M UTC")
            ),
        },
        thread_id: None,
        privacy: Privacy::Public,
        urgency: Urgency::Normal,
        delivery_state: DeliveryState::Pending,
    }
}

fn print(value: Value) {
    println!("{value}");
}

fn scenario_run(
    scenario: &Scenario,
    action: &str,
    registry: &Registry,
    fake_provider: bool,
    db: &Path,
    config: &RuntimeConfig,
) -> Result<()> {
    let mut core = Core::open_with(db, config.clone())?;
    let results = scenario_inject(&mut core, scenario, registry, fake_provider)?;
    for (id, recorded) in &results {
        print(
            json!({"action":"scenario_event","name":scenario.name,"event_id":id,
                   "result":if *recorded {"recorded"} else {"deduplicated"}}),
        );
    }
    let recorded = results.iter().filter(|(_, r)| *r).count();
    print(
        json!({"action":action,"name":scenario.name,"recorded":recorded,
                 "deduplicated":results.len() - recorded}),
    );
    Ok(())
}

fn with_action(action: &str, mut value: Value) -> Value {
    value["action"] = json!(action);
    value
}

fn demo(
    registry: &Registry,
    fake_provider: bool,
    db: &Path,
    config: &RuntimeConfig,
    preview_only: bool,
    wait: Option<u64>,
) -> Result<()> {
    let now = Utc::now();
    let event = demo_event(now);
    let outcome = preview_with(registry, &event, fake_provider, config, now)?;
    if preview_only {
        print(with_action("demo_preview", outcome.to_json()));
        return Ok(());
    }
    let mut core = Core::open_with(db, config.clone())?;
    let recorded = core.inject(&event, registry, fake_provider)?;
    ensure!(recorded, "demo event ID collided");
    // History checks (novelty, budget) may suppress what the preview allowed; the
    // stored decision is the one reported.
    let stored = core
        .explain(&event.event_id.to_string())?
        .ok_or_else(|| anyhow!("demo event missing"))?;
    let outcome = if stored["decision"] == outcome.decision {
        outcome
    } else {
        PreviewOutcome {
            instrument: None,
            payload: None,
            ..outcome
        }
    };
    print(
        json!({"action":"demo","event_id":event.event_id,"decision":stored["decision"],
                 "instrument":outcome.instrument,
                 "preview":outcome.payload.as_ref().map(|p| &p.preview),
                 "sha256":outcome.sha256()}),
    );
    let Some(secs) = wait else { return Ok(()) };
    let id = event.event_id.to_string();
    let deadline = Instant::now() + Duration::from_secs(secs);
    let row = loop {
        let status = core.status(registry)?;
        let row = status["events"]
            .as_array()
            .and_then(|rows| rows.iter().find(|r| r["event_id"] == id.as_str()))
            .cloned()
            .ok_or_else(|| anyhow!("demo event missing from status"))?;
        let waiting = matches!(row["state"].as_str(), Some("pending" | "dispatching"));
        if !waiting || Instant::now() >= deadline {
            break row;
        }
        thread::sleep(Duration::from_millis(250));
    };
    let mut out = json!({"action":"demo_result","event_id":id,"state":row["state"],
                         "decision":row["decision"],"attempts":row["attempts"],
                         "last_error":row["last_error"],
                         "waiting":row["waiting"]});
    if row["state"] == "delivered" {
        let stored = core.rendered_digest(&id)?;
        let previewed = outcome
            .payload
            .as_ref()
            .map(|p| (sha256_hex(&p.body), p.body.len()));
        out["same_content"] = json!(stored.is_some() && stored == previewed);
        out["rendered_sha256"] = json!(stored.map(|(hash, _)| hash));
    }
    print(out);
    Ok(())
}

/// `machinectl scenario …` and `machinectl demo …`. `args` starts with the command.
/// Preview paths never open the database.
pub fn command(
    args: &[String],
    registry: &Registry,
    fake_provider: bool,
    db: &Path,
    config: &RuntimeConfig,
) -> Result<()> {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["scenario", "run", file] => scenario_run(
            &Scenario::load(Path::new(file))?,
            "scenario_run",
            registry,
            fake_provider,
            db,
            config,
        ),
        ["scenario", "run", file, "--preview"] => {
            let scenario = Scenario::load(Path::new(file))?;
            for outcome in scenario_preview_with(&scenario, registry, fake_provider, config)? {
                let mut line = with_action("scenario_preview", outcome.to_json());
                line["name"] = json!(scenario.name);
                print(line);
            }
            Ok(())
        }
        ["scenario", "replay", name] => {
            let dir = PathBuf::from(
                std::env::var("NEITH_SCENARIOS").unwrap_or_else(|_| "scenarios".into()),
            );
            let scenario = Scenario::load_named(&dir, name)?;
            scenario_run(
                &scenario,
                "scenario_replay",
                registry,
                fake_provider,
                db,
                config,
            )
        }
        ["demo", "printer", flags @ ..] => {
            let (mut preview_only, mut wait) = (false, None);
            let mut flags = flags.iter();
            while let Some(flag) = flags.next() {
                match *flag {
                    "--preview" if !preview_only => preview_only = true,
                    "--wait" if wait.is_none() => {
                        let secs: u64 = flags
                            .next()
                            .and_then(|s| s.parse().ok())
                            .filter(|s| (1..=MAX_WAIT_SECS).contains(s))
                            .ok_or_else(|| anyhow!("--wait needs 1..={MAX_WAIT_SECS} seconds"))?;
                        wait = Some(secs);
                    }
                    _ => bail!("invalid command arguments"),
                }
            }
            ensure!(!(preview_only && wait.is_some()), "--preview does not wait");
            demo(registry, fake_provider, db, config, preview_only, wait)
        }
        _ => bail!("invalid command arguments"),
    }
}
