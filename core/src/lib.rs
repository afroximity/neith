use anyhow::{ensure, Result};
use chrono::{DateTime, Utc};
use neith_contracts::*;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    time::Duration,
};
use uuid::Uuid;

pub mod behaviour;
pub mod call;
pub mod clock;
pub mod config;
pub mod dashboard;
pub mod demo;
pub mod inbound;
pub mod instruments;
pub mod jobs;
pub mod memory;
pub mod model;
pub mod policy;
pub mod proactive;
pub mod simulate;
pub mod stt;
pub mod tools;
pub mod weather;
pub use behaviour::Composition;
pub use clock::{Clock, VirtualClock};
pub use config::RuntimeConfig;
pub use demo::{preview, PreviewOutcome, Scenario};
pub use instruments::{CallDefaults, Instrument, Limits, Registry};
pub use jobs::{CreatedBy, Job, JobFilter, JobKind, JobSpec, JobState};
pub use policy::{Check, PolicyDecision, Verdict};
fn unavailable_reason(class: ChannelClass) -> &'static str {
    match class {
        ChannelClass::PrintPublic => "no_eligible_instrument",
        ChannelClass::PrintPrivate => "private_channel_unavailable",
        ChannelClass::Call => "no_call_instrument",
    }
}
fn eligible_reason(class: ChannelClass) -> &'static str {
    match class {
        ChannelClass::PrintPublic => "eligible_public_observation",
        ChannelClass::PrintPrivate => "eligible_private_observation",
        ChannelClass::Call => "eligible_owner_call",
    }
}
/// Where a policy decision leaves an event row.
struct Routed {
    state: &'static str,
    decision: &'static str,
    instrument: Option<String>,
    request: Option<String>,
    next_attempt_at: Option<i64>,
    /// The channel class when routed: a speech the novelty and budget checks count.
    spoken: Option<ChannelClass>,
    policy: PolicyDecision,
    /// The behaviour that words the event; routed rows then wait for `compose`.
    behaviour: Option<&'static str>,
}
impl Routed {
    /// Episode kind of this decision (M2-05).
    fn episode_kind(&self) -> &'static str {
        if self.decision == policy::DEFERRED {
            "deferred"
        } else if self.spoken.is_some() {
            "spoken"
        } else {
            "suppressed"
        }
    }
    /// Records the fingerprint of a routed speech; call after the event row exists.
    fn remember(&self, conn: &Connection, event: &Event) -> Result<()> {
        if let Some(class) = self.spoken {
            conn.execute(
                "INSERT INTO fingerprints(fingerprint,event_id,channel_class,autonomous,spoken_at) VALUES (?1,?2,?3,?4,?5)",
                params![
                    policy::fingerprint(event),
                    event.event_id.to_string(),
                    class.as_str(),
                    !policy::is_owner(event),
                    self.policy.at.timestamp()
                ],
            )?;
        }
        Ok(())
    }
}
/// Routes a `Speak` verdict to an instrument and appends the `route` check.
/// `target` names the instrument of an explicit call (`machinectl call`); it
/// must serve the verdict's channel class.
fn routed(
    event: &Event,
    mut policy: PolicyDecision,
    registry: &Registry,
    fake_provider: bool,
    target: Option<&str>,
) -> Result<Routed> {
    let (mut state, mut instrument, mut request, mut next_attempt_at, mut spoken) =
        ("suppressed", None, None, None, None);
    let behaviour = policy::behaviour_of(event);
    let decision = match policy.verdict {
        Verdict::Suppress { reason } => reason,
        Verdict::Defer { until } => {
            state = "pending";
            next_attempt_at = Some(until.timestamp());
            policy::DEFERRED
        }
        Verdict::Speak { channel_class } => {
            let target = match target {
                Some(id) => registry.get(id).filter(|i| i.serves(channel_class)),
                None => registry.route(channel_class),
            };
            let detail = target.map_or(unavailable_reason(channel_class), |i| i.id.as_str());
            policy.checks.push(Check {
                name: "route",
                passed: target.is_some(),
                detail: detail.into(),
            });
            match target {
                None => {
                    let reason = unavailable_reason(channel_class);
                    policy.verdict = Verdict::Suppress { reason };
                    reason
                }
                Some(target) => {
                    state = "pending";
                    instrument = Some(target.id.clone());
                    // Behaviour rows get their request from `Core::compose`.
                    if behaviour.is_none() {
                        request = Some(serde_json::to_string(&delivery_request(
                            event,
                            fake_provider,
                        ))?);
                    }
                    spoken = Some(channel_class);
                    eligible_reason(channel_class)
                }
            }
        }
    };
    Ok(Routed {
        state,
        decision,
        instrument,
        request,
        next_attempt_at,
        spoken,
        policy,
        behaviour,
    })
}
/// Intake of a new event inside an open write transaction: policy, routing, the
/// event row, the fingerprint of a routed speech and the decision's episode.
fn record_event(
    conn: &Connection,
    config: &RuntimeConfig,
    now: DateTime<Utc>,
    event: &Event,
    registry: &Registry,
    fake_provider: bool,
    target: Option<&str>,
) -> Result<Routed> {
    let decision = policy::evaluate(event, config, now, Some(conn))?;
    let outcome = routed(event, decision, registry, fake_provider, target)?;
    conn.execute(
        "INSERT INTO events(event_id,body,state,decision,instrument,request,next_attempt_at,policy,behaviour,recorded_at) \
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
        params![event.event_id.to_string(), serde_json::to_string(event)?, outcome.state, outcome.decision,
                outcome.instrument, outcome.request, outcome.next_attempt_at,
                serde_json::to_string(&[&outcome.policy])?, outcome.behaviour, now.timestamp()],
    )?;
    outcome.remember(conn, event)?;
    memory::record_episode(conn, config, now, event, &outcome)?;
    Ok(outcome)
}
/// A local test double, with no network client or model dependency.
pub struct FakeProvider;
impl FakeProvider {
    pub fn intent(&self, observation: &Observation, privacy: Privacy) -> MessageIntent {
        MessageIntent {
            text: observation.message.clone(),
            privacy,
            segments: None,
        }
    }
}
/// The request `Core::inject` stores (`delivery_id = event_id`); `demo::preview`
/// renders the same one, so a preview is byte-identical to the later claim.
pub fn delivery_request(event: &Event, fake_provider: bool) -> DeliveryRequest {
    let intent = if fake_provider {
        FakeProvider.intent(&event.payload, event.privacy)
    } else {
        MessageIntent {
            text: event.payload.message.clone(),
            privacy: event.privacy,
            segments: None,
        }
    };
    DeliveryRequest {
        delivery_id: event.event_id,
        event_id: event.event_id,
        created_at: event.created_at,
        intent,
    }
}
/// `DeviceError` codes known to occur before any payload byte reaches the device.
/// Only these are retried automatically (ADR 004). `write_failed`, `write_timeout`,
/// `write_timeout_partial`, `short_write`, `device_disconnected`,
/// `instrument_unavailable` and `render_or_delivery_failed` never are.
pub const PRE_BYTE_CODES: &[&str] = &[
    // usb-lp: open stage and `LPGETSTATUS` before the write
    "device_missing",
    "device_open_failed",
    "device_permission_denied",
    "paper_out",
    "printer_error",
    // tcp-raw: connect stage
    "host_unresolved",
    "connection_refused",
    "connect_timeout",
    "device_unreachable",
    // tcp-raw: `DLE EOT` pre-flight
    "printer_offline",
    "cover_open",
    "status_timeout",
    "status_invalid",
    // telephony: nothing was heard (ADR 010)
    call_codes::NO_ANSWER,
    call_codes::BUSY,
    call_codes::REJECTED,
    call_codes::UNAVAILABLE,
];

/// Which jobs one worker step may claim. `run` dispatches call jobs on their own
/// thread and connection so a ringing phone never delays a printer (ADR 010).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lane {
    /// Every job (tests, simulation, a single worker).
    All,
    /// Jobs of non-call instruments, and of instruments no longer configured.
    Print,
    /// Jobs of call instruments.
    Call,
}
impl Lane {
    fn admits(self, registry: &Registry, instrument: &str) -> bool {
        let call = registry.get(instrument).is_some_and(Instrument::is_call);
        match self {
            Lane::All => true,
            Lane::Print => !call,
            Lane::Call => call,
        }
    }
}

/// A job committed as `dispatching`, to be sent with no transaction open.
#[derive(Debug)]
pub struct Claim {
    pub event_id: String,
    pub instrument_id: String,
    pub request: DeliveryRequest,
    pub payload: RenderedPayload,
    pub started_at: DateTime<Utc>,
    /// Count of earlier attempts + 1.
    pub attempt: u32,
    /// Delays before automatic attempts 2, 3, … (the instrument's or Core's).
    pub retry_backoff: Vec<Duration>,
}

enum Claimed {
    Idle,
    /// Failed inside the claim transaction (unknown instrument, render error).
    Failed(String),
    Ready(Box<Claim>),
}

/// Database schema written and accepted by this binary (`PRAGMA user_version`).
pub const SCHEMA_VERSION: i64 = 7;
const HOUR: i64 = 3_600;
const DAY: i64 = 86_400;

/// Appends one audit row. `detail` is a machine code or small JSON, never content.
fn audit(
    conn: &Connection,
    at: DateTime<Utc>,
    action: &str,
    event_id: Option<&str>,
    instrument: Option<&str>,
    detail: Option<&str>,
) -> Result<()> {
    conn.execute(
        "INSERT INTO audit(at,action,event_id,instrument,detail) VALUES (?1,?2,?3,?4,?5)",
        params![at.to_rfc3339(), action, event_id, instrument, detail],
    )?;
    Ok(())
}

/// `(enabled, stored)`. A stored setting wins; otherwise simulators are enabled and
/// physical instruments are disabled until the owner enables them (ADR 005).
fn delivery_setting(conn: &Connection, instrument: &Instrument) -> Result<(bool, bool)> {
    let stored: Option<bool> = conn
        .query_row(
            "SELECT delivery_enabled FROM instrument_settings WHERE instrument_id=?1",
            [&instrument.id],
            |r| r.get(0),
        )
        .optional()?;
    Ok((stored.unwrap_or(!instrument.physical()), stored.is_some()))
}

struct Budget {
    used_hour: u32,
    used_day: u32,
    /// The binding window (`"hour"` or `"day"`) and the epoch second it frees up.
    blocked: Option<(&'static str, i64)>,
}

/// Rolling-window usage of one instrument. An attempt counts when it may have put
/// bytes on the device: delivered, dead letter (in doubt), or a failure whose code
/// is not a known pre-byte or no-device-I/O code (ADR 005).
fn budget(conn: &Connection, instrument: &Instrument, now: DateTime<Utc>) -> Result<Budget> {
    let now_s = now.timestamp();
    // Coarse text bound for the index range; the epoch comparison below is exact.
    let floor = DateTime::from_timestamp(now_s - DAY - 1, 0)
        .unwrap_or_default()
        .format("%Y-%m-%dT%H:%M:%S")
        .to_string();
    // Pre-byte codes plus failures raised before any device I/O (render, privacy
    // and size refusals, a removed instrument): none of them can have printed.
    let pre_byte = PRE_BYTE_CODES
        .iter()
        .chain(&["render_or_delivery_failed", "instrument_unavailable"])
        .map(|c| format!("'{c}'"))
        .collect::<Vec<_>>()
        .join(",");
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT t FROM (SELECT CAST(strftime('%s',json_extract(body,'$.started_at')) AS INTEGER) AS t, \
         json_extract(body,'$.result') AS res, json_extract(body,'$.error_code') AS code FROM attempts \
         WHERE json_extract(body,'$.adapter_id')=?1 AND json_extract(body,'$.started_at')>=?2) \
         WHERE t>?3 AND (res IN ('delivered','dead_letter') OR (res='failed' AND (code IS NULL OR code NOT IN ({pre_byte})))) \
         ORDER BY t"
    ))?;
    let day: Vec<i64> = stmt
        .query_map(params![instrument.id, floor, now_s - DAY], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let hour = &day[day.partition_point(|&t| t <= now_s - HOUR)..];
    // The slot frees when the attempt that keeps the count at the limit ages out.
    let slot = |times: &[i64], limit: u32, window: i64| {
        let limit = limit as usize;
        (times.len() >= limit).then(|| times[times.len() - limit] + window)
    };
    let blocked = instrument.limits().and_then(|l| {
        let hour_slot = slot(hour, l.per_hour, HOUR);
        match slot(&day, l.per_day, DAY) {
            Some(d) => Some(("day", d.max(hour_slot.unwrap_or(d)))),
            None => hour_slot.map(|h| ("hour", h)),
        }
    });
    Ok(Budget {
        used_hour: u32::try_from(hour.len())?,
        used_day: u32::try_from(day.len())?,
        blocked,
    })
}

fn error_code(e: anyhow::Error) -> &'static str {
    e.downcast_ref::<DeviceError>()
        .map_or("render_or_delivery_failed", |d| d.0)
}

/// What one `Core::schedule` call did.
#[derive(Debug, Default, PartialEq)]
pub struct Scheduled {
    /// The `heartbeat.tick` event recorded by this call.
    pub heartbeat: Option<Uuid>,
    /// Missed heartbeat periods folded into that one catch-up tick.
    pub missed: i64,
    /// Deferred events re-evaluated, with their new `events.decision`.
    pub reevaluated: Vec<(String, &'static str)>,
    /// Counts of the daily retention pass, when it ran in this call.
    pub retention: Option<Value>,
    /// Behaviour events created by this call: `(event_id, behaviour, decision)`.
    pub behaviours: Vec<(String, &'static str, &'static str)>,
    /// Jobs handled by this call (ADR 016): one summary each, no text.
    pub jobs: Vec<Value>,
}
/// `body, state, decision, instrument, next_attempt_at, policy, receipt`.
type ExplainRow = (
    String,
    String,
    String,
    Option<String>,
    Option<i64>,
    Option<String>,
    Option<String>,
);
/// `settings` key: epoch second of the next heartbeat tick.
const HEARTBEAT_DUE: &str = "heartbeat_due";

pub struct Core {
    conn: Connection,
    retry_backoff: Vec<Duration>,
    /// System clock in production; virtual in tests and simulation (ADR 006).
    clock: Clock,
    config: RuntimeConfig,
    /// Instruments holding a due job back on budget, with the binding window; the
    /// `budget_wait` line is logged only when an instrument enters this map.
    budget_waits: HashMap<String, &'static str>,
    /// Root of the phone recordings (ADR 014); `var/recordings` by default.
    recordings: PathBuf,
}
impl Core {
    /// Opens with `RuntimeConfig::unrestricted()` (M0/M1 intake: no quiet hours,
    /// novelty or communication budget). `machinectl` uses `open_with`.
    pub fn open(path: &Path) -> Result<Self> {
        Self::open_with(path, RuntimeConfig::unrestricted())
    }
    pub fn open_with(path: &Path, config: RuntimeConfig) -> Result<Self> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        let mut conn = Connection::open(path)?;
        conn.busy_timeout(Duration::from_secs(10))?;
        // foreign_keys is a no-op inside a transaction, so the table rebuild in
        // migration 002 turns it off here and back on after the commit.
        // secure_delete zeroes freed content, so text the retention pass redacts
        // does not linger in free pages (ADR 008).
        conn.execute_batch(
            "PRAGMA foreign_keys=OFF; PRAGMA journal_mode=DELETE; PRAGMA synchronous=FULL; PRAGMA secure_delete=ON;",
        )?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let version: i64 = tx.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        ensure!(
            (0..=SCHEMA_VERSION).contains(&version),
            "unsupported database schema"
        );
        if version < 1 {
            tx.execute_batch(include_str!("../migrations/001_initial.sql"))?;
        }
        if version < 2 {
            tx.execute_batch(include_str!("../migrations/002_dispatch.sql"))?;
            let violations: i64 =
                tx.query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |r| {
                    r.get(0)
                })?;
            ensure!(violations == 0, "foreign key check failed during migration");
        }
        if version < 3 {
            tx.execute_batch(include_str!("../migrations/003_gate_budget_audit.sql"))?;
        }
        if version < 4 {
            tx.execute_batch(include_str!("../migrations/004_policy.sql"))?;
        }
        if version < 5 {
            tx.execute_batch(include_str!("../migrations/005_behaviour.sql"))?;
        }
        if version < 6 {
            tx.execute_batch(include_str!("../migrations/006_recordings.sql"))?;
        }
        if version < 7 {
            tx.execute_batch(include_str!("../migrations/007_jobs.sql"))?;
        }
        tx.commit()?;
        conn.execute_batch("PRAGMA foreign_keys=ON;")?;
        Ok(Self {
            conn,
            retry_backoff: vec![Duration::from_secs(15), Duration::from_secs(60)],
            clock: Clock::default(),
            config,
            budget_waits: HashMap::new(),
            recordings: PathBuf::from("var/recordings"),
        })
    }
    pub fn now(&self) -> DateTime<Utc> {
        self.clock.now()
    }
    pub fn set_clock(&mut self, clock: impl Into<Clock>) {
        self.clock = clock.into();
    }
    /// System clock shifted by `offset` (budgets, schedules, heartbeat, audit); for tests.
    pub fn set_clock_offset(&mut self, offset: chrono::TimeDelta) {
        self.clock = Clock::System(offset);
    }
    pub fn config(&self) -> &RuntimeConfig {
        &self.config
    }
    /// Delays before automatic attempts 2, 3, …; empty disables automatic retry.
    pub fn set_retry_backoff(&mut self, backoff: Vec<Duration>) {
        self.retry_backoff = backoff;
    }
    pub fn inject(
        &mut self,
        event: &Event,
        registry: &Registry,
        fake_provider: bool,
    ) -> Result<bool> {
        self.inject_to(event, registry, fake_provider, None)
    }
    /// `inject` with an explicit target instrument for a call (`machinectl call`).
    /// `None` routes by channel class.
    pub fn inject_to(
        &mut self,
        event: &Event,
        registry: &Registry,
        fake_provider: bool,
        target: Option<&str>,
    ) -> Result<bool> {
        event.validate()?;
        let body = serde_json::to_string(event)?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let old: Option<(String, Option<i64>)> = tx
            .query_row(
                "SELECT body,redacted_at FROM events WHERE event_id=?1",
                [event.event_id.to_string()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if let Some((old, redacted)) = old {
            // A redacted row cannot be compared; its ID still deduplicates.
            ensure!(
                redacted.is_some() || old == body,
                "event ID already exists with different content"
            );
            let id = event.event_id.to_string();
            audit(
                &tx,
                self.clock.now(),
                "suppressed_duplicate",
                Some(&id),
                None,
                None,
            )?;
            tx.commit()?;
            return Ok(false);
        }
        let now = self.clock.now();
        let outcome = record_event(
            &tx,
            &self.config,
            now,
            event,
            registry,
            fake_provider,
            target,
        )?;
        if outcome.decision == "repeated_within_window" && self.config.pattern_notice {
            behaviour::pattern_notice(&tx, &self.config, now, event, registry)?;
        }
        let memory = MemoryRecord {
            event_id: event.event_id,
            observed_at: now,
            kind: "witness_recorded".into(),
        };
        tx.execute(
            "INSERT INTO memory VALUES (?1,?2)",
            params![event.event_id.to_string(), serde_json::to_string(&memory)?],
        )?;
        tx.commit()?;
        Ok(true)
    }
    /// One worker step: claim (transaction A), device I/O with no transaction open,
    /// complete (transaction B). `Ok(true)` when it did work.
    pub fn tick(&mut self, registry: &Registry) -> Result<bool> {
        self.tick_lane(registry, Lane::All)
    }
    /// `tick` restricted to the jobs of one lane.
    pub fn tick_lane(&mut self, registry: &Registry, lane: Lane) -> Result<bool> {
        let claim = match self.claim_inner(registry, lane)? {
            Claimed::Idle => return Ok(false),
            Claimed::Failed(id) => {
                println!(
                    "{}",
                    json!({"action":"delivery", "event_id":id, "result":"failed"})
                );
                return Ok(true);
            }
            Claimed::Ready(claim) => *claim,
        };
        let outcome = match registry.get(&claim.instrument_id) {
            None => Err("instrument_unavailable"),
            Some(instrument) => instrument
                .deliver(&claim.request, &claim.payload)
                .map_err(error_code),
        };
        let id = claim.event_id.clone();
        if let Some(result) = self.complete_inner(claim, outcome)? {
            println!(
                "{}",
                json!({"action":"delivery", "event_id":id, "result":result})
            );
        }
        Ok(true)
    }
    /// Transaction A: commits the oldest due `pending` row as `dispatching` with its
    /// rendered payload. `None` when paused, idle, or when the row failed at once
    /// (its instrument is gone or rendering failed; no `dispatching` state then).
    pub fn claim(&mut self, registry: &Registry) -> Result<Option<Claim>> {
        Ok(match self.claim_inner(registry, Lane::All)? {
            Claimed::Ready(claim) => Some(*claim),
            Claimed::Idle | Claimed::Failed(_) => None,
        })
    }
    fn claim_inner(&mut self, registry: &Registry, lane: Lane) -> Result<Claimed> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = self.clock.now();
        tx.execute(
            "UPDATE settings SET value=?1 WHERE key='heartbeat'",
            [now.timestamp().to_string()],
        )?;
        let paused: String =
            tx.query_row("SELECT value FROM settings WHERE key='paused'", [], |r| {
                r.get(0)
            })?;
        if paused == "true" {
            tx.commit()?;
            return Ok(Claimed::Idle);
        }
        // Deferred rows (no request yet) wait for `schedule` to re-evaluate them.
        const DUE: &str = "state='pending' AND request IS NOT NULL AND (next_attempt_at IS NULL OR next_attempt_at<=?1)";
        // Instruments with due work that the gate or the budget holds back. Their
        // jobs stay `pending` with no attempt; unknown instruments are not held and
        // fail below as `instrument_unavailable`.
        let waiting_for: Vec<String> = tx
            .prepare(&format!(
                "SELECT DISTINCT instrument FROM events WHERE {DUE}"
            ))?
            .query_map([now.timestamp()], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        // `held`: the gate stops everything; `budget_held`: the budget stops all but
        // owner calls, which the owner asked for explicitly (they still count).
        let mut held = HashSet::new();
        let mut budget_held = HashSet::new();
        let mut waits = HashMap::new();
        for instrument in waiting_for
            .iter()
            .filter(|id| lane.admits(registry, id))
            .filter_map(|id| registry.get(id))
        {
            if !delivery_setting(&tx, instrument)?.0 {
                held.insert(instrument.id.clone());
            } else if let Some((window, slot)) = budget(&tx, instrument, now)?.blocked {
                budget_held.insert(instrument.id.clone());
                if self.budget_waits.get(&instrument.id) != Some(&window) {
                    println!(
                        "{}",
                        json!({"action":"budget_wait","instrument":instrument.id,"window":window,"next_slot_at":slot})
                    );
                }
                waits.insert(instrument.id.clone(), window);
            }
        }
        self.budget_waits = waits;
        // A phone reply by call never rings in quiet hours, even when a budget
        // wait or a retry pushed it there (ADR 014); it waits for quiet_end.
        let quiet = self.config.is_quiet(now);
        let row: Option<(String, String, String, u32)> = {
            let mut stmt = tx.prepare(&format!(
                "SELECT event_id,request,instrument,(SELECT count(*) FROM attempts a WHERE a.event_id=e.event_id),behaviour,\
                 json_extract(body,'$.urgency'),json_extract(body,'$.event_type') FROM events e WHERE {DUE} ORDER BY rowid"
            ))?;
            let mut rows = stmt.query([now.timestamp()])?;
            let mut found = None;
            while let Some(r) = rows.next()? {
                let instrument: String = r.get(2)?;
                // Job and alert calls likewise wait unless urgent (ADR 016).
                let behaviour = r.get::<_, Option<String>>(4)?;
                let urgent = r.get::<_, Option<String>>(5)?.as_deref() == Some("urgent");
                let waits = match behaviour.as_deref() {
                    Some(inbound::PHONE_REPLY) => true,
                    Some("job_fire" | "proactive_alert") => !urgent,
                    _ => false,
                };
                let quiet_call =
                    quiet && waits && registry.get(&instrument).is_some_and(Instrument::is_call);
                let owner_call =
                    r.get::<_, Option<String>>(6)?.as_deref() == Some(policy::OWNER_CALL);
                let over_budget = budget_held.contains(&instrument) && !owner_call;
                if !quiet_call
                    && !held.contains(&instrument)
                    && !over_budget
                    && lane.admits(registry, &instrument)
                {
                    found = Some((r.get(0)?, r.get(1)?, instrument, r.get(3)?));
                    break;
                }
            }
            found
        };
        let Some((id, request, instrument_id, attempts)) = row else {
            tx.commit()?;
            return Ok(Claimed::Idle);
        };
        let request: DeliveryRequest = serde_json::from_str(&request)?;
        // The decision recorded at intake names the instrument; a config change that
        // removes it fails the delivery rather than silently rerouting.
        let rendered = match registry.get(&instrument_id) {
            None => Err("instrument_unavailable"),
            Some(instrument) => instrument.render(&request).map_err(error_code),
        };
        let payload = match rendered {
            Ok(payload) => payload,
            Err(code) => {
                let attempt = DeliveryAttempt {
                    event_id: request.event_id,
                    delivery_id: request.delivery_id,
                    adapter_id: instrument_id,
                    started_at: now,
                    completed_at: self.clock.now(),
                    result: "failed".into(),
                    error_code: Some(code.into()),
                };
                tx.execute(
                    "INSERT INTO attempts(event_id,body) VALUES (?1,?2)",
                    params![id, serde_json::to_string(&attempt)?],
                )?;
                tx.execute(
                    "UPDATE events SET state='failed',next_attempt_at=NULL WHERE event_id=?1",
                    [&id],
                )?;
                tx.commit()?;
                return Ok(Claimed::Failed(id));
            }
        };
        tx.execute(
            "UPDATE events SET rendered=?1,state='dispatching',dispatch_started=?2,next_attempt_at=NULL WHERE event_id=?3",
            params![serde_json::to_string(&payload)?, now.to_rfc3339(), id],
        )?;
        tx.commit()?;
        let retry_backoff = registry
            .get(&instrument_id)
            .and_then(Instrument::retry_backoff)
            .unwrap_or_else(|| self.retry_backoff.clone());
        Ok(Claimed::Ready(Box::new(Claim {
            event_id: id,
            instrument_id,
            request,
            payload,
            started_at: now,
            attempt: attempts + 1,
            retry_backoff,
        })))
    }
    /// Transaction B: records the attempt and the outcome of a claimed job. A no-op
    /// when the row is no longer `dispatching` (recovery dead-lettered it meanwhile).
    pub fn complete(
        &mut self,
        claim: Claim,
        outcome: Result<DeliveryReceipt, &'static str>,
    ) -> Result<()> {
        self.complete_inner(claim, outcome).map(|_| ())
    }
    fn complete_inner(
        &mut self,
        claim: Claim,
        outcome: Result<DeliveryReceipt, &'static str>,
    ) -> Result<Option<&'static str>> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let state: Option<String> = tx
            .query_row(
                "SELECT state FROM events WHERE event_id=?1",
                [&claim.event_id],
                |r| r.get(0),
            )
            .optional()?;
        if state.as_deref() != Some("dispatching") {
            return Ok(None);
        }
        let now = self.clock.now();
        let (attempt_result, error_code) = match &outcome {
            Ok(_) => ("delivered", None),
            Err(code) => ("failed", Some(code.to_string())),
        };
        let attempt = DeliveryAttempt {
            event_id: claim.request.event_id,
            delivery_id: claim.request.delivery_id,
            adapter_id: claim.instrument_id.clone(),
            started_at: claim.started_at,
            completed_at: now,
            result: attempt_result.into(),
            error_code,
        };
        tx.execute(
            "INSERT INTO attempts(event_id,body) VALUES (?1,?2)",
            params![claim.event_id, serde_json::to_string(&attempt)?],
        )?;
        let backoff = (claim.attempt as usize)
            .checked_sub(1)
            .and_then(|i| claim.retry_backoff.get(i));
        let mut unanswered = None;
        let result = match (outcome, backoff) {
            (Ok(receipt), _) => {
                tx.execute(
                    "UPDATE events SET state='delivered',receipt=?1,dispatch_started=NULL WHERE event_id=?2 AND state='dispatching'",
                    params![serde_json::to_string(&receipt)?, claim.event_id],
                )?;
                // A call that played a clip: the owner's digit is a taste (ADR 015).
                tools::media::record_feedback(&tx, &self.config, now, &claim.event_id, &receipt)?;
                "delivered"
            }
            (Err(code), Some(delay)) if PRE_BYTE_CODES.contains(&code) => {
                let due = now.timestamp() + i64::try_from(delay.as_secs())?;
                tx.execute(
                    "UPDATE events SET state='pending',next_attempt_at=?1,dispatch_started=NULL WHERE event_id=?2 AND state='dispatching'",
                    params![due, claim.event_id],
                )?;
                "retry_scheduled"
            }
            (Err(code), _) => {
                tx.execute(
                    "UPDATE events SET state='failed',dispatch_started=NULL WHERE event_id=?1 AND state='dispatching'",
                    [&claim.event_id],
                )?;
                if call_codes::UNANSWERED.contains(&code) {
                    unanswered = Some(call::record_unanswered(
                        &tx,
                        &self.config,
                        now,
                        &claim,
                        code,
                    )?);
                }
                "failed"
            }
        };
        tx.commit()?;
        if let Some(id) = unanswered {
            println!(
                "{}",
                json!({"action":"telephone_unanswered","event_id":id,"call_event_id":claim.event_id})
            );
        }
        Ok(Some(result))
    }
    /// Moves every `dispatching` row to `dead_letter`: the worker died mid-send, so
    /// the bytes may or may not have reached the device. Only `machinectl run` calls
    /// this, once at startup; a single worker per database is assumed.
    pub fn recover(&mut self) -> Result<usize> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let rows = {
            let mut stmt = tx.prepare(
                "SELECT event_id,request,instrument,dispatch_started FROM events WHERE state='dispatching' ORDER BY rowid",
            )?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, Option<String>>(3)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            rows
        };
        let now = self.clock.now();
        for (id, request, instrument, started) in &rows {
            let request: DeliveryRequest = serde_json::from_str(request)?;
            let started_at = started
                .as_deref()
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                .map_or(now, |t| t.with_timezone(&Utc));
            let attempt = DeliveryAttempt {
                event_id: request.event_id,
                delivery_id: request.delivery_id,
                adapter_id: instrument.clone(),
                started_at,
                completed_at: now,
                result: "dead_letter".into(),
                error_code: Some("in_doubt".into()),
            };
            tx.execute(
                "INSERT INTO attempts(event_id,body) VALUES (?1,?2)",
                params![id, serde_json::to_string(&attempt)?],
            )?;
            tx.execute(
                "UPDATE events SET state='dead_letter',dispatch_started=NULL WHERE event_id=?1",
                [id],
            )?;
            audit(
                &tx,
                now,
                "dead_letter",
                Some(id),
                Some(instrument),
                Some("in_doubt"),
            )?;
        }
        tx.commit()?;
        if !rows.is_empty() {
            println!("{}", json!({"action":"recover","dead_letter":rows.len()}));
        }
        Ok(rows.len())
    }
    /// One scheduler step (ADR 006), called by the `run` loop each tick: records a
    /// due `heartbeat.tick` (at most one, also after downtime) and re-evaluates
    /// deferred events whose time has come. Opens a write transaction only when
    /// something is due.
    pub fn schedule(&mut self, registry: &Registry) -> Result<Scheduled> {
        let now = self.clock.now();
        let now_s = now.timestamp();
        let period = i64::from(self.config.heartbeat_minutes) * 60;
        let read_due = |conn: &Connection| -> Result<Option<i64>> {
            Ok(conn
                .query_row(
                    "SELECT value FROM settings WHERE key=?1",
                    [HEARTBEAT_DUE],
                    |r| r.get::<_, String>(0),
                )
                .optional()?
                .and_then(|v| v.parse().ok()))
        };
        // A due time further away than one period (config change) is recomputed.
        let heartbeat_work =
            |due: Option<i64>| period > 0 && due.is_none_or(|d| now_s >= d || d - now_s > period);
        let deferred_due = |conn: &Connection| -> Result<bool> {
            Ok(conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM events WHERE state='pending' AND request IS NULL AND next_attempt_at<=?1)",
                [now_s],
                |r| r.get(0),
            )?)
        };
        if !heartbeat_work(read_due(&self.conn)?)
            && !deferred_due(&self.conn)?
            && !memory::retention_due(&self.conn, &self.config, now)?
            && behaviour::summary_due(&self.conn, &self.config, now)?.is_none()
            && !jobs::due(&self.conn, now)?
            && !proactive::due(&self.conn, &self.config, now)?
        {
            return Ok(Scheduled::default());
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut out = Scheduled::default();
        let due = read_due(&tx)?;
        if heartbeat_work(due) {
            let next = (now_s.div_euclid(period) + 1) * period;
            if let Some(due) = due.filter(|&d| now_s >= d) {
                out.missed = (now_s - due) / period;
                let facts = self.config.heartbeat_facts(now);
                let event = Event {
                    event_id: Uuid::new_v4(),
                    schema_version: 1,
                    event_type: policy::HEARTBEAT.into(),
                    created_at: now,
                    source: "neith.scheduler".into(),
                    payload: Observation {
                        message: facts.to_string(),
                    },
                    thread_id: None,
                    privacy: Privacy::Public,
                    urgency: Urgency::Low,
                    delivery_state: DeliveryState::Pending,
                };
                let decision = policy::evaluate(&event, &self.config, now, None)?;
                let id = event.event_id.to_string();
                tx.execute(
                    "INSERT INTO events(event_id,body,state,decision,policy) VALUES (?1,?2,'suppressed',?3,?4)",
                    params![id, serde_json::to_string(&event)?, decision.code().unwrap_or("heartbeat"),
                            serde_json::to_string(&[&decision])?],
                )?;
                let detail = json!({"due":due,"missed":out.missed,"quiet":facts["quiet"],"part_of_day":facts["part_of_day"]});
                audit(
                    &tx,
                    now,
                    "heartbeat",
                    Some(&id),
                    None,
                    Some(&detail.to_string()),
                )?;
                out.heartbeat = Some(event.event_id);
            }
            tx.execute(
                "INSERT INTO settings(key,value) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                params![HEARTBEAT_DUE, next.to_string()],
            )?;
        }
        if memory::retention_due(&tx, &self.config, now)? {
            let mut counts = memory::retention_pass(&tx, &self.config, now)?;
            let deleted = inbound::retention(&tx, &self.recordings, &self.config, now)?;
            let jobs_deleted = jobs::retention(&tx, &self.config, now)?;
            if counts.is_object() {
                counts["recordings_deleted"] = json!(deleted);
                counts["jobs_deleted"] = json!(jobs_deleted);
            }
            out.retention = Some(counts);
        }
        let rows: Vec<(String, String)> = tx
            .prepare(
                "SELECT event_id,body FROM events WHERE state='pending' AND request IS NULL AND next_attempt_at<=?1 ORDER BY rowid",
            )?
            .query_map([now_s], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        for (id, body) in rows {
            let event: Event = serde_json::from_str(&body)?;
            let decision = policy::evaluate(&event, &self.config, now, Some(&tx))?;
            let r = routed(&event, decision, registry, false, None)?;
            tx.execute(
                "UPDATE events SET state=?1,decision=?2,instrument=?3,request=?4,next_attempt_at=?5,\
                 policy=json_insert(coalesce(policy,'[]'),'$[#]',json(?6)) WHERE event_id=?7",
                params![r.state, r.decision, r.instrument, r.request, r.next_attempt_at,
                        serde_json::to_string(&r.policy)?, id],
            )?;
            r.remember(&tx, &event)?;
            memory::record_episode(&tx, &self.config, now, &event, &r)?;
            audit(
                &tx,
                now,
                "policy_reevaluated",
                Some(&id),
                r.instrument.as_deref(),
                Some(r.decision),
            )?;
            out.reevaluated.push((id, r.decision));
        }
        if let Some(day) = behaviour::summary_due(&tx, &self.config, now)? {
            let (id, decision) = behaviour::daily_summary(&tx, &self.config, now, day, registry)?;
            out.behaviours.push((id, "daily_summary", decision));
        }
        out.jobs = jobs::run_due(&tx, &self.config, now, registry)?;
        if proactive::due(&tx, &self.config, now)? {
            if let Some((id, decision)) = proactive::check(&tx, &self.config, now, registry)? {
                out.behaviours.push((id, "proactive_alert", decision));
            }
        }
        tx.commit()?;
        Ok(out)
    }
    /// The redacted "why" chain of one event (exit criterion 4): metadata without
    /// the message, every policy decision with its checks, the novelty fingerprint,
    /// audit rows, attempts and the receipt. `None` for an unknown event.
    pub fn explain(&self, event_id: &str) -> Result<Option<Value>> {
        let row: Option<ExplainRow> = self
            .conn
            .query_row(
                "SELECT body,state,decision,instrument,next_attempt_at,policy,receipt FROM events WHERE event_id=?1",
                [event_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)),
            )
            .optional()?;
        let Some((body, state, decision, instrument, next, policy, receipt)) = row else {
            return Ok(None);
        };
        let event: Event = serde_json::from_str(&body)?;
        let parse = |s: Option<String>| -> Result<Value> {
            Ok(s.map(|s| serde_json::from_str(&s))
                .transpose()?
                .unwrap_or(Value::Null))
        };
        let fingerprints: Vec<Value> = self
            .conn
            .prepare("SELECT fingerprint,channel_class,autonomous,spoken_at FROM fingerprints WHERE event_id=?1 ORDER BY id")?
            .query_map([event_id], |r| {
                Ok(json!({"fingerprint":r.get::<_,String>(0)?,"channel_class":r.get::<_,String>(1)?,
                          "autonomous":r.get::<_,bool>(2)?,"spoken_at":r.get::<_,i64>(3)?}))
            })?
            .collect::<rusqlite::Result<_>>()?;
        let audit: Vec<Value> = self
            .conn
            .prepare("SELECT id,at,action,instrument,detail FROM audit WHERE event_id=?1 ORDER BY id")?
            .query_map([event_id], |r| {
                Ok(json!({"id":r.get::<_,i64>(0)?,"at":r.get::<_,String>(1)?,"action":r.get::<_,String>(2)?,
                          "instrument":r.get::<_,Option<String>>(3)?,"detail":r.get::<_,Option<String>>(4)?}))
            })?
            .collect::<rusqlite::Result<_>>()?;
        let attempts: Vec<Value> = self
            .conn
            .prepare("SELECT body FROM attempts WHERE event_id=?1 ORDER BY id")?
            .query_map([event_id], |r| r.get::<_, String>(0))?
            .map(|b| Ok(serde_json::from_str(&b?)?))
            .collect::<Result<_>>()?;
        let memory: Option<String> = self
            .conn
            .query_row(
                "SELECT body FROM memory WHERE event_id=?1",
                [event_id],
                |r| r.get(0),
            )
            .optional()?;
        let (behaviour, recorded_at, redacted_at): (Option<String>, Option<i64>, Option<i64>) =
            self.conn.query_row(
                "SELECT behaviour,recorded_at,redacted_at FROM events WHERE event_id=?1",
                [event_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
        // The behaviour chain (ADR 008): the trigger's referenced episodes, this
        // event's own episodes and its provider calls.
        let referenced: Vec<i64> = audit
            .iter()
            .filter(|a| a["action"] == "behaviour_trigger")
            .filter_map(|a| a["detail"].as_str())
            .filter_map(|d| serde_json::from_str::<Value>(d).ok())
            .flat_map(|d| {
                d["episodes"]
                    .as_array()
                    .map(|ids| ids.iter().filter_map(Value::as_i64).collect::<Vec<_>>())
                    .unwrap_or_default()
            })
            .collect();
        let episodes = memory::episodes_of(&self.conn, event_id)?;
        let referenced_episodes = memory::episodes_by_id(&self.conn, &referenced)?;
        let provider_calls = behaviour::provider_calls_of(&self.conn, event_id)?;
        let recording = self.recording_of(event_id)?;
        // A job firing names its job (metadata only, ADR 016).
        let job = match (&event.thread_id, event.event_type == policy::JOB_FIRE) {
            (Some(id), true) => jobs::get(&self.conn, &id.to_string())?.map(|j| j.redacted()),
            _ => None,
        };
        Ok(Some(json!({
            "event": {"event_id":event.event_id,"event_type":event.event_type,"source":event.source,
                      "created_at":event.created_at,"thread_id":event.thread_id,"privacy":event.privacy,
                      "urgency":event.urgency},
            "state": state, "decision": decision, "instrument": instrument, "next_attempt_at": next,
            "behaviour": behaviour, "recorded_at": recorded_at, "redacted_at": redacted_at,
            "policy": parse(policy)?, "fingerprints": fingerprints, "audit": audit,
            "attempts": attempts, "receipt": parse(receipt)?, "memory": parse(memory)?,
            "episodes": episodes, "referenced_episodes": referenced_episodes,
            "provider_calls": provider_calls, "recording": recording, "job": job,
        })))
    }
    pub fn pause(&mut self, paused: bool) -> Result<()> {
        let now = self.clock.now();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE settings SET value=?1 WHERE key='paused'",
            [paused.to_string()],
        )?;
        let action = if paused { "pause" } else { "resume" };
        audit(&tx, now, action, None, None, None)?;
        tx.commit()?;
        Ok(())
    }
    /// Enables or disables delivery to one configured instrument. Takes effect at
    /// the next claim; a job already `dispatching` completes.
    pub fn set_delivery(
        &mut self,
        registry: &Registry,
        instrument_id: &str,
        enabled: bool,
    ) -> Result<()> {
        ensure!(
            registry.get(instrument_id).is_some(),
            "unknown instrument ID"
        );
        let now = self.clock.now();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO instrument_settings(instrument_id,delivery_enabled,updated_at) VALUES (?1,?2,?3) \
             ON CONFLICT(instrument_id) DO UPDATE SET delivery_enabled=excluded.delivery_enabled,updated_at=excluded.updated_at",
            params![instrument_id, enabled, now.to_rfc3339()],
        )?;
        let action = if enabled {
            "delivery_enabled"
        } else {
            "delivery_disabled"
        };
        audit(&tx, now, action, None, Some(instrument_id), None)?;
        tx.commit()?;
        Ok(())
    }
    /// The effective delivery gate of every configured instrument.
    pub fn delivery(&self, registry: &Registry) -> Result<Value> {
        registry
            .iter()
            .map(|i| {
                let (enabled, stored) = delivery_setting(&self.conn, i)?;
                Ok(
                    json!({"instrument":i.id,"physical":i.physical(),"delivery_enabled":enabled,
                          "source":if stored {"setting"} else {"default"}}),
                )
            })
            .collect::<Result<Vec<_>>>()
            .map(Value::Array)
    }
    /// The last `n` audit rows, oldest first.
    pub fn audit(&self, n: u32) -> Result<Vec<Value>> {
        let mut stmt = self.conn.prepare(
            "SELECT id,at,action,event_id,instrument,detail FROM \
             (SELECT * FROM audit ORDER BY id DESC LIMIT ?1) ORDER BY id",
        )?;
        let rows = stmt
            .query_map([n], |r| {
                Ok(json!({"id":r.get::<_,i64>(0)?,"at":r.get::<_,String>(1)?,"action":r.get::<_,String>(2)?,
                          "event_id":r.get::<_,Option<String>>(3)?,"instrument":r.get::<_,Option<String>>(4)?,
                          "detail":r.get::<_,Option<String>>(5)?}))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }
    /// `failed` → `pending` with the same delivery ID.
    pub fn retry(&mut self, id: &str) -> Result<bool> {
        let now = self.clock.now();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let instrument: Option<Option<String>> = tx
            .query_row(
                "UPDATE events SET state='pending',next_attempt_at=NULL WHERE event_id=?1 AND state='failed' RETURNING instrument",
                [id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(instrument) = instrument else {
            return Ok(false);
        };
        audit(&tx, now, "retry", Some(id), instrument.as_deref(), None)?;
        tx.commit()?;
        Ok(true)
    }
    /// An explicit resend from `failed`, `dead_letter` or `delivered` under a new
    /// delivery ID (so artifacts and receipts never collide with the earlier one).
    /// Returns the new delivery ID, or `None` when the state does not allow it.
    pub fn replay(&mut self, id: &str) -> Result<Option<Uuid>> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let row: Option<(String, Option<String>)> = tx
            .query_row(
                "SELECT request,instrument FROM events WHERE event_id=?1 AND state IN ('failed','dead_letter','delivered') \
                 AND redacted_at IS NULL AND request IS NOT NULL",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((request, instrument)) = row else {
            return Ok(None);
        };
        let mut request: DeliveryRequest = serde_json::from_str(&request)?;
        request.delivery_id = Uuid::new_v4();
        tx.execute(
            "UPDATE events SET request=?1,receipt=NULL,state='pending',next_attempt_at=NULL,dispatch_started=NULL WHERE event_id=?2",
            params![serde_json::to_string(&request)?, id],
        )?;
        audit(
            &tx,
            self.clock.now(),
            "replay",
            Some(id),
            instrument.as_deref(),
            Some(&request.delivery_id.to_string()),
        )?;
        tx.commit()?;
        Ok(Some(request.delivery_id))
    }
    /// Whether this connection enforces foreign keys (they are off only while migrating).
    pub fn foreign_keys_enabled(&self) -> Result<bool> {
        Ok(self
            .conn
            .query_row("PRAGMA foreign_keys", [], |r| r.get::<_, i64>(0))?
            == 1)
    }
    pub fn healthy(&self) -> Result<bool> {
        let heartbeat: String = self.conn.query_row(
            "SELECT value FROM settings WHERE key='heartbeat'",
            [],
            |r| r.get(0),
        )?;
        // A negative age is the promise `compose` writes before a provider call
        // (deadline + 5 s); a promise is honoured up to the longest timeout.
        let age = self.clock.now().timestamp() - heartbeat.parse::<i64>()?;
        Ok((-310..=10).contains(&age))
    }
    /// SHA-256 (hex) and byte count of the payload rendered at claim, never its text.
    /// `None` when the event is unknown or has not been claimed yet.
    pub fn rendered_digest(&self, event_id: &str) -> Result<Option<(String, usize)>> {
        let rendered: Option<Option<String>> = self
            .conn
            .query_row(
                "SELECT rendered FROM events WHERE event_id=?1",
                [event_id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(rendered) = rendered.flatten() else {
            return Ok(None);
        };
        let payload: RenderedPayload = serde_json::from_str(&rendered)?;
        Ok(Some((demo::sha256_hex(&payload.body), payload.body.len())))
    }
    /// Redacted status: event payloads, rendered text and source are never returned.
    /// Pending rows carry `waiting`: why the worker is not sending them now.
    pub fn status(&self, registry: &Registry) -> Result<Value> {
        let paused: String =
            self.conn
                .query_row("SELECT value FROM settings WHERE key='paused'", [], |r| {
                    r.get(0)
                })?;
        let paused = paused == "true";
        let now = self.clock.now();
        let mut instruments = Vec::new();
        let mut held = HashMap::new();
        for i in registry.iter() {
            let (enabled, _) = delivery_setting(&self.conn, i)?;
            let b = budget(&self.conn, i, now)?;
            let limits = i.limits();
            instruments.push(json!({"id":i.id,"physical":i.physical(),"delivery_enabled":enabled,
                "channel_classes":i.classes().iter().map(|c| c.as_str()).collect::<Vec<_>>(),"role":i.role(),
                "budget":{"per_hour":limits.map(|l| l.per_hour),"per_day":limits.map(|l| l.per_day),
                          "used_hour":b.used_hour,"used_day":b.used_day,"next_slot_at":b.blocked.map(|(_, s)| s)}}));
            let reason = if !enabled {
                Some("delivery_disabled")
            } else {
                b.blocked.map(|(w, _)| {
                    if w == "day" {
                        "budget_day"
                    } else {
                        "budget_hour"
                    }
                })
            };
            if let Some(reason) = reason {
                held.insert(i.id.clone(), reason);
            }
        }
        // Order: pause, quiet hours, wording, the gate, a retry not yet due, then
        // the budget.
        let waiting = |state: &str,
                       decision: &str,
                       instrument: Option<&str>,
                       next: Option<i64>,
                       composing: bool,
                       attempts: i64,
                       owner_call: bool| {
            if state != "pending" {
                return None;
            }
            if paused {
                return Some("paused");
            }
            if decision == policy::DEFERRED {
                return Some("quiet_hours");
            }
            if decision == inbound::AWAITING {
                return Some("disposition");
            }
            if composing {
                return Some("compose");
            }
            let gate = instrument.and_then(|i| held.get(i).copied());
            if gate == Some("delivery_disabled") {
                return gate;
            }
            // Owner calls are never held by the budget (they still count).
            let gate = gate.filter(|_| !owner_call);
            if next.is_some_and(|t| t > now.timestamp()) {
                return Some(if decision == inbound::SCHEDULED && attempts == 0 {
                    "scheduled"
                } else {
                    "retry_backoff"
                });
            }
            gate
        };
        let mut stmt = self.conn.prepare("SELECT event_id,state,decision,instrument,(SELECT count(*) FROM attempts a WHERE a.event_id=e.event_id),(SELECT json_extract(body,'$.error_code') FROM attempts a WHERE a.event_id=e.event_id ORDER BY id DESC LIMIT 1),next_attempt_at,dispatch_started,behaviour,request IS NULL AND instrument IS NOT NULL,json_extract(receipt,'$.result'),json_extract(body,'$.event_type') FROM events e WHERE json_extract(body,'$.event_type') IS NOT 'heartbeat.tick' ORDER BY rowid")?;
        let rows = stmt.query_map([], |r| {
            let state = r.get::<_, String>(1)?;
            let instrument = r.get::<_, Option<String>>(3)?;
            let next = r.get::<_, Option<i64>>(6)?;
            let decision = r.get::<_, String>(2)?;
            let behaviour = r.get::<_, Option<String>>(8)?;
            let composing = r.get::<_, bool>(9)?;
            let attempts = r.get::<_, i64>(4)?;
            let owner_call = r.get::<_, Option<String>>(11)?.as_deref() == Some(policy::OWNER_CALL);
            let waiting = waiting(&state, &decision, instrument.as_deref(), next, composing, attempts, owner_call);
            Ok(json!({"event_id":r.get::<_,String>(0)?,"state":state,"decision":decision,"instrument":instrument,"attempts":r.get::<_,i64>(4)?,"last_error":r.get::<_,Option<String>>(5)?,"next_attempt_at":next,"dispatch_started":r.get::<_,Option<String>>(7)?,"behaviour":behaviour,"waiting":waiting,"ack":r.get::<_,Option<String>>(10)?}))
        })?.collect::<rusqlite::Result<Vec<_>>>()?;
        let memory: i64 = self
            .conn
            .query_row("SELECT count(*) FROM memory", [], |r| r.get(0))?;
        let episodes: i64 = self
            .conn
            .query_row("SELECT count(*) FROM episodes", [], |r| r.get(0))?;
        let heartbeat_due: Option<String> = self
            .conn
            .query_row(
                "SELECT value FROM settings WHERE key=?1",
                [HEARTBEAT_DUE],
                |r| r.get(0),
            )
            .optional()?;
        let recordings: (i64, i64) = self.conn.query_row(
            "SELECT count(*), count(*) FILTER (WHERE stt_state='pending' AND deleted_at IS NULL) FROM recordings WHERE deleted_at IS NULL",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let mut schedule = self.config.describe();
        schedule["quiet_now"] = json!(self.config.is_quiet(now));
        schedule["heartbeat_next_due"] = json!(heartbeat_due.and_then(|v| v.parse::<i64>().ok()));
        Ok(
            json!({"paused":paused,"schedule":schedule,"instruments":instruments,"events":rows,"memory_records":memory,"episodes":episodes,
                   "recordings":{"stored":recordings.0,"awaiting_transcription":recordings.1},
                   "weather":weather::facts(&self.conn, &self.config, now)?}),
        )
    }
}
