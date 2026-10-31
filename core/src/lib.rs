use anyhow::{ensure, Result};
use chrono::{DateTime, Utc};
use neith_contracts::*;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    path::Path,
    time::Duration,
};
use uuid::Uuid;

pub mod demo;
pub mod instruments;
pub use demo::{preview, PreviewOutcome, Scenario};
pub use instruments::{Instrument, Limits, Registry};

#[derive(Debug, PartialEq)]
pub enum Decision {
    Speak(ChannelClass),
    Suppress(&'static str),
}
/// Decides whether to speak and on which semantic channel; never names a device.
pub fn should_speak(event: &Event) -> Decision {
    if event.event_type != "observation.manual" {
        return Decision::Suppress("unsupported_event_type");
    }
    if event.urgency == Urgency::Low {
        return Decision::Suppress("low_urgency");
    }
    Decision::Speak(match event.privacy {
        Privacy::Public => ChannelClass::PrintPublic,
        Privacy::Private => ChannelClass::PrintPrivate,
    })
}
fn unavailable_reason(class: ChannelClass) -> &'static str {
    match class {
        ChannelClass::PrintPublic => "no_eligible_instrument",
        ChannelClass::PrintPrivate => "private_channel_unavailable",
    }
}
fn eligible_reason(class: ChannelClass) -> &'static str {
    match class {
        ChannelClass::PrintPublic => "eligible_public_observation",
        ChannelClass::PrintPrivate => "eligible_private_observation",
    }
}
/// A local test double, with no network client or model dependency.
pub struct FakeProvider;
impl FakeProvider {
    pub fn intent(&self, observation: &Observation, privacy: Privacy) -> MessageIntent {
        MessageIntent {
            text: observation.message.clone(),
            privacy,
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
];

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
}

enum Claimed {
    Idle,
    /// Failed inside the claim transaction (unknown instrument, render error).
    Failed(String),
    Ready(Claim),
}

/// Database schema written and accepted by this binary (`PRAGMA user_version`).
pub const SCHEMA_VERSION: i64 = 3;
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

pub struct Core {
    conn: Connection,
    retry_backoff: Vec<Duration>,
    /// Added to `Utc::now()`; zero in production, moved by tests.
    clock_offset: chrono::TimeDelta,
    /// Instruments holding a due job back on budget, with the binding window; the
    /// `budget_wait` line is logged only when an instrument enters this map.
    budget_waits: HashMap<String, &'static str>,
}
impl Core {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        let mut conn = Connection::open(path)?;
        conn.busy_timeout(Duration::from_secs(10))?;
        // foreign_keys is a no-op inside a transaction, so the table rebuild in
        // migration 002 turns it off here and back on after the commit.
        conn.execute_batch(
            "PRAGMA foreign_keys=OFF; PRAGMA journal_mode=DELETE; PRAGMA synchronous=FULL;",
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
        tx.commit()?;
        conn.execute_batch("PRAGMA foreign_keys=ON;")?;
        Ok(Self {
            conn,
            retry_backoff: vec![Duration::from_secs(15), Duration::from_secs(60)],
            clock_offset: chrono::TimeDelta::zero(),
            budget_waits: HashMap::new(),
        })
    }
    fn now(&self) -> DateTime<Utc> {
        Utc::now() + self.clock_offset
    }
    /// Shifts this Core's clock (budgets, schedules, heartbeat, audit); for tests.
    pub fn set_clock_offset(&mut self, offset: chrono::TimeDelta) {
        self.clock_offset = offset;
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
        event.validate()?;
        let body = serde_json::to_string(event)?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let old: Option<String> = tx
            .query_row(
                "SELECT body FROM events WHERE event_id=?1",
                [event.event_id.to_string()],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(old) = old {
            ensure!(
                old == body,
                "event ID already exists with different content"
            );
            let id = event.event_id.to_string();
            audit(
                &tx,
                Utc::now() + self.clock_offset,
                "suppressed_duplicate",
                Some(&id),
                None,
                None,
            )?;
            tx.commit()?;
            return Ok(false);
        }
        let (state, decision, instrument, request) = match should_speak(event) {
            Decision::Suppress(reason) => ("suppressed", reason, None, None),
            Decision::Speak(class) => match registry.route(class) {
                None => ("suppressed", unavailable_reason(class), None, None),
                Some(instrument) => {
                    let request = delivery_request(event, fake_provider);
                    (
                        "pending",
                        eligible_reason(class),
                        Some(instrument.id.as_str()),
                        Some(serde_json::to_string(&request)?),
                    )
                }
            },
        };
        tx.execute("INSERT INTO events(event_id,body,state,decision,instrument,request) VALUES (?1,?2,?3,?4,?5,?6)", params![event.event_id.to_string(),body,state,decision,instrument,request])?;
        let memory = MemoryRecord {
            event_id: event.event_id,
            observed_at: Utc::now(),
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
        let claim = match self.claim_inner(registry)? {
            Claimed::Idle => return Ok(false),
            Claimed::Failed(id) => {
                println!(
                    "{}",
                    json!({"action":"delivery", "event_id":id, "result":"failed"})
                );
                return Ok(true);
            }
            Claimed::Ready(claim) => claim,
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
        Ok(match self.claim_inner(registry)? {
            Claimed::Ready(claim) => Some(claim),
            Claimed::Idle | Claimed::Failed(_) => None,
        })
    }
    fn claim_inner(&mut self, registry: &Registry) -> Result<Claimed> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = Utc::now() + self.clock_offset;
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
        const DUE: &str = "state='pending' AND (next_attempt_at IS NULL OR next_attempt_at<=?1)";
        // Instruments with due work that the gate or the budget holds back. Their
        // jobs stay `pending` with no attempt; unknown instruments are not held and
        // fail below as `instrument_unavailable`.
        let waiting_for: Vec<String> = tx
            .prepare(&format!(
                "SELECT DISTINCT instrument FROM events WHERE {DUE}"
            ))?
            .query_map([now.timestamp()], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let mut held = HashSet::new();
        let mut waits = HashMap::new();
        for instrument in waiting_for.iter().filter_map(|id| registry.get(id)) {
            if !delivery_setting(&tx, instrument)?.0 {
                held.insert(instrument.id.clone());
            } else if let Some((window, slot)) = budget(&tx, instrument, now)?.blocked {
                held.insert(instrument.id.clone());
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
        let row: Option<(String, String, String, u32)> = {
            let mut stmt = tx.prepare(&format!(
                "SELECT event_id,request,instrument,(SELECT count(*) FROM attempts a WHERE a.event_id=e.event_id) \
                 FROM events e WHERE {DUE} ORDER BY rowid"
            ))?;
            let mut rows = stmt.query([now.timestamp()])?;
            let mut found = None;
            while let Some(r) = rows.next()? {
                let instrument: String = r.get(2)?;
                if !held.contains(&instrument) {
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
                    completed_at: Utc::now() + self.clock_offset,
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
        Ok(Claimed::Ready(Claim {
            event_id: id,
            instrument_id,
            request,
            payload,
            started_at: now,
            attempt: attempts + 1,
        }))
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
        let now = Utc::now() + self.clock_offset;
        let (attempt_result, error_code) = match &outcome {
            Ok(_) => ("delivered", None),
            Err(code) => ("failed", Some(code.to_string())),
        };
        let attempt = DeliveryAttempt {
            event_id: claim.request.event_id,
            delivery_id: claim.request.delivery_id,
            adapter_id: claim.instrument_id,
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
            .and_then(|i| self.retry_backoff.get(i));
        let result = match (outcome, backoff) {
            (Ok(receipt), _) => {
                tx.execute(
                    "UPDATE events SET state='delivered',receipt=?1,dispatch_started=NULL WHERE event_id=?2 AND state='dispatching'",
                    params![serde_json::to_string(&receipt)?, claim.event_id],
                )?;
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
            (Err(_), _) => {
                tx.execute(
                    "UPDATE events SET state='failed',dispatch_started=NULL WHERE event_id=?1 AND state='dispatching'",
                    [&claim.event_id],
                )?;
                "failed"
            }
        };
        tx.commit()?;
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
        let now = Utc::now() + self.clock_offset;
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
    pub fn pause(&mut self, paused: bool) -> Result<()> {
        let now = self.now();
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
        let now = self.now();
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
        let now = self.now();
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
                "SELECT request,instrument FROM events WHERE event_id=?1 AND state IN ('failed','dead_letter','delivered')",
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
            Utc::now() + self.clock_offset,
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
        let age = self.now().timestamp() - heartbeat.parse::<i64>()?;
        Ok((0..=10).contains(&age))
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
        let now = self.now();
        let mut instruments = Vec::new();
        let mut held = HashMap::new();
        for i in registry.iter() {
            let (enabled, _) = delivery_setting(&self.conn, i)?;
            let b = budget(&self.conn, i, now)?;
            let limits = i.limits();
            instruments.push(json!({"id":i.id,"physical":i.physical(),"delivery_enabled":enabled,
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
        // Order: pause, the gate, a retry not yet due, then the budget.
        let waiting = |state: &str, instrument: Option<&str>, next: Option<i64>| {
            if state != "pending" {
                return None;
            }
            if paused {
                return Some("paused");
            }
            let gate = instrument.and_then(|i| held.get(i).copied());
            if gate == Some("delivery_disabled") {
                return gate;
            }
            if next.is_some_and(|t| t > now.timestamp()) {
                return Some("retry_backoff");
            }
            gate
        };
        let mut stmt = self.conn.prepare("SELECT event_id,state,decision,instrument,(SELECT count(*) FROM attempts a WHERE a.event_id=e.event_id),(SELECT json_extract(body,'$.error_code') FROM attempts a WHERE a.event_id=e.event_id ORDER BY id DESC LIMIT 1),next_attempt_at,dispatch_started FROM events e ORDER BY rowid")?;
        let rows = stmt.query_map([], |r| {
            let state = r.get::<_, String>(1)?;
            let instrument = r.get::<_, Option<String>>(3)?;
            let next = r.get::<_, Option<i64>>(6)?;
            let waiting = waiting(&state, instrument.as_deref(), next);
            Ok(json!({"event_id":r.get::<_,String>(0)?,"state":state,"decision":r.get::<_,String>(2)?,"instrument":instrument,"attempts":r.get::<_,i64>(4)?,"last_error":r.get::<_,Option<String>>(5)?,"next_attempt_at":next,"dispatch_started":r.get::<_,Option<String>>(7)?,"waiting":waiting}))
        })?.collect::<rusqlite::Result<Vec<_>>>()?;
        let memory: i64 = self
            .conn
            .query_row("SELECT count(*) FROM memory", [], |r| r.get(0))?;
        Ok(json!({"paused":paused,"instruments":instruments,"events":rows,"memory_records":memory}))
    }
}
