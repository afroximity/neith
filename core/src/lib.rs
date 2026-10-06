use anyhow::{bail, ensure, Result};
use chrono::Utc;
use neith_contracts::*;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde_json::{json, Value};
use std::{path::Path, time::Duration};

pub mod instruments;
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
pub struct Core {
    conn: Connection,
}
impl Core {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        let mut conn = Connection::open(path)?;
        conn.busy_timeout(Duration::from_secs(10))?;
        conn.execute_batch(
            "PRAGMA foreign_keys=ON; PRAGMA journal_mode=DELETE; PRAGMA synchronous=FULL;",
        )?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let version: i64 = tx.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        match version {
            0 => tx.execute_batch(include_str!("../migrations/001_initial.sql"))?,
            1 => (),
            _ => bail!("unsupported database schema"),
        }
        tx.commit()?;
        Ok(Self { conn })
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
                    let intent = if fake_provider {
                        FakeProvider.intent(&event.payload, event.privacy)
                    } else {
                        MessageIntent {
                            text: event.payload.message.clone(),
                            privacy: event.privacy,
                        }
                    };
                    let request = DeliveryRequest {
                        delivery_id: event.event_id,
                        event_id: event.event_id,
                        created_at: event.created_at,
                        intent,
                    };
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
    /// One worker step. The write lock fences other workers and pause/resume.
    pub fn tick(&mut self, registry: &Registry) -> Result<bool> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE settings SET value=?1 WHERE key='heartbeat'",
            [Utc::now().timestamp().to_string()],
        )?;
        let paused: String =
            tx.query_row("SELECT value FROM settings WHERE key='paused'", [], |r| {
                r.get(0)
            })?;
        if paused == "true" {
            tx.commit()?;
            return Ok(false);
        }
        let row: Option<(String, String, String)> = tx
            .query_row(
                "SELECT event_id,request,instrument FROM events WHERE state='pending' ORDER BY rowid LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((id, request, instrument_id)) = row else {
            tx.commit()?;
            return Ok(false);
        };
        let request: DeliveryRequest = serde_json::from_str(&request)?;
        let started_at = Utc::now();
        // The decision recorded at intake names the instrument; a config change that
        // removes it fails the delivery rather than silently rerouting.
        let outcome = match registry.get(&instrument_id) {
            None => Err("instrument_unavailable"),
            Some(instrument) => (|| -> Result<DeliveryReceipt> {
                let payload = instrument.render(&request)?;
                tx.execute(
                    "UPDATE events SET rendered=?1 WHERE event_id=?2",
                    params![serde_json::to_string(&payload)?, id],
                )?;
                instrument.deliver(&request, &payload)
            })()
            .map_err(|e| {
                e.downcast_ref::<DeviceError>()
                    .map_or("render_or_delivery_failed", |d| d.0)
            }),
        };
        let (state, receipt, error_code) = match outcome {
            Ok(receipt) => ("delivered", Some(serde_json::to_string(&receipt)?), None),
            Err(code) => ("failed", None, Some(code.to_string())),
        };
        let attempt = DeliveryAttempt {
            event_id: request.event_id,
            delivery_id: request.delivery_id,
            adapter_id: instrument_id.clone(),
            started_at,
            completed_at: Utc::now(),
            result: state.into(),
            error_code,
        };
        tx.execute(
            "INSERT INTO attempts(event_id,body) VALUES (?1,?2)",
            params![id, serde_json::to_string(&attempt)?],
        )?;
        tx.execute(
            "UPDATE events SET state=?1,receipt=?2 WHERE event_id=?3",
            params![state, receipt, id],
        )?;
        tx.commit()?;
        println!(
            "{}",
            json!({"action":"delivery", "event_id":id, "result":state})
        );
        Ok(true)
    }
    pub fn pause(&mut self, paused: bool) -> Result<()> {
        self.conn.execute(
            "UPDATE settings SET value=?1 WHERE key='paused'",
            [paused.to_string()],
        )?;
        Ok(())
    }
    pub fn retry(&mut self, id: &str) -> Result<bool> {
        Ok(self.conn.execute(
            "UPDATE events SET state='pending' WHERE event_id=?1 AND state='failed'",
            [id],
        )? == 1)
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
    /// Redacted status: event payloads, rendered text and source are never returned.
    pub fn status(&self) -> Result<Value> {
        let paused: String =
            self.conn
                .query_row("SELECT value FROM settings WHERE key='paused'", [], |r| {
                    r.get(0)
                })?;
        let mut stmt = self.conn.prepare("SELECT event_id,state,decision,instrument,(SELECT count(*) FROM attempts a WHERE a.event_id=e.event_id),(SELECT json_extract(body,'$.error_code') FROM attempts a WHERE a.event_id=e.event_id ORDER BY id DESC LIMIT 1) FROM events e ORDER BY rowid")?;
        let rows = stmt.query_map([], |r| Ok(json!({"event_id":r.get::<_,String>(0)?,"state":r.get::<_,String>(1)?,"decision":r.get::<_,String>(2)?,"instrument":r.get::<_,Option<String>>(3)?,"attempts":r.get::<_,i64>(4)?,"last_error":r.get::<_,Option<String>>(5)?})))?.collect::<rusqlite::Result<Vec<_>>>()?;
        let memory: i64 = self
            .conn
            .query_row("SELECT count(*) FROM memory", [], |r| r.get(0))?;
        Ok(json!({"paused":paused == "true","events":rows,"memory_records":memory}))
    }
}
