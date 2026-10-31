use anyhow::{ensure, Result};
use chrono::{DateTime, Utc};
use neith_contracts::*;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde_json::{json, Value};
use std::{path::Path, time::Duration};
use uuid::Uuid;

pub mod demo;
pub mod instruments;
pub use demo::{preview, PreviewOutcome, Scenario};
pub use instruments::{Instrument, Registry};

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

fn error_code(e: anyhow::Error) -> &'static str {
    e.downcast_ref::<DeviceError>()
        .map_or("render_or_delivery_failed", |d| d.0)
}

pub struct Core {
    conn: Connection,
    retry_backoff: Vec<Duration>,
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
        ensure!((0..=2).contains(&version), "unsupported database schema");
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
        tx.commit()?;
        conn.execute_batch("PRAGMA foreign_keys=ON;")?;
        Ok(Self {
            conn,
            retry_backoff: vec![Duration::from_secs(15), Duration::from_secs(60)],
        })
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
        let now = Utc::now();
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
        let row: Option<(String, String, String, u32)> = tx
            .query_row(
                "SELECT event_id,request,instrument,(SELECT count(*) FROM attempts a WHERE a.event_id=e.event_id) FROM events e \
                 WHERE state='pending' AND (next_attempt_at IS NULL OR next_attempt_at<=?1) ORDER BY rowid LIMIT 1",
                [now.timestamp()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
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
                    completed_at: Utc::now(),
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
        let now = Utc::now();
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
        let now = Utc::now();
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
        }
        tx.commit()?;
        if !rows.is_empty() {
            println!("{}", json!({"action":"recover","dead_letter":rows.len()}));
        }
        Ok(rows.len())
    }
    pub fn pause(&mut self, paused: bool) -> Result<()> {
        self.conn.execute(
            "UPDATE settings SET value=?1 WHERE key='paused'",
            [paused.to_string()],
        )?;
        Ok(())
    }
    /// `failed` → `pending` with the same delivery ID.
    pub fn retry(&mut self, id: &str) -> Result<bool> {
        Ok(self.conn.execute(
            "UPDATE events SET state='pending',next_attempt_at=NULL WHERE event_id=?1 AND state='failed'",
            [id],
        )? == 1)
    }
    /// An explicit resend from `failed`, `dead_letter` or `delivered` under a new
    /// delivery ID (so artifacts and receipts never collide with the earlier one).
    /// Returns the new delivery ID, or `None` when the state does not allow it.
    pub fn replay(&mut self, id: &str) -> Result<Option<Uuid>> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let request: Option<String> = tx
            .query_row(
                "SELECT request FROM events WHERE event_id=?1 AND state IN ('failed','dead_letter','delivered')",
                [id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(request) = request else {
            return Ok(None);
        };
        let mut request: DeliveryRequest = serde_json::from_str(&request)?;
        request.delivery_id = Uuid::new_v4();
        tx.execute(
            "UPDATE events SET request=?1,receipt=NULL,state='pending',next_attempt_at=NULL,dispatch_started=NULL WHERE event_id=?2",
            params![serde_json::to_string(&request)?, id],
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
        let age = Utc::now().timestamp() - heartbeat.parse::<i64>()?;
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
    pub fn status(&self) -> Result<Value> {
        let paused: String =
            self.conn
                .query_row("SELECT value FROM settings WHERE key='paused'", [], |r| {
                    r.get(0)
                })?;
        let mut stmt = self.conn.prepare("SELECT event_id,state,decision,instrument,(SELECT count(*) FROM attempts a WHERE a.event_id=e.event_id),(SELECT json_extract(body,'$.error_code') FROM attempts a WHERE a.event_id=e.event_id ORDER BY id DESC LIMIT 1),next_attempt_at,dispatch_started FROM events e ORDER BY rowid")?;
        let rows = stmt.query_map([], |r| Ok(json!({"event_id":r.get::<_,String>(0)?,"state":r.get::<_,String>(1)?,"decision":r.get::<_,String>(2)?,"instrument":r.get::<_,Option<String>>(3)?,"attempts":r.get::<_,i64>(4)?,"last_error":r.get::<_,Option<String>>(5)?,"next_attempt_at":r.get::<_,Option<i64>>(6)?,"dispatch_started":r.get::<_,Option<String>>(7)?})))?.collect::<rusqlite::Result<Vec<_>>>()?;
        let memory: i64 = self
            .conn
            .query_row("SELECT count(*) FROM memory", [], |r| r.get(0))?;
        Ok(json!({"paused":paused == "true","events":rows,"memory_records":memory}))
    }
}
