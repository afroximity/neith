use anyhow::{bail, ensure, Result};
use chrono::Utc;
use neith_contracts::*;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde_json::{json, Value};
use std::{path::Path, time::Duration};

#[derive(Debug, PartialEq)]
pub enum Decision {
    Speak,
    Suppress(&'static str),
}
pub fn should_speak(event: &Event) -> Decision {
    if event.privacy != Privacy::Public {
        return Decision::Suppress("private_channel_unavailable");
    }
    if event.event_type != "observation.manual" {
        return Decision::Suppress("unsupported_event_type");
    }
    if event.urgency == Urgency::Low {
        return Decision::Suppress("low_urgency");
    }
    Decision::Speak
}
pub fn select_instrument(adapter: &dyn InstrumentAdapter) -> Option<&'static str> {
    let c = adapter.capabilities();
    (c.modality == "text" && c.persistent && c.acknowledgement && c.max_bytes >= 8192)
        .then(|| adapter.id())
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
        adapter: &dyn InstrumentAdapter,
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
            Decision::Speak => match select_instrument(adapter) {
                None => ("suppressed", "no_eligible_instrument", None, None),
                Some(id) => {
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
                        "eligible_public_observation",
                        Some(id),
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
    pub fn tick(
        &mut self,
        renderer: &dyn Renderer,
        adapter: &dyn InstrumentAdapter,
    ) -> Result<bool> {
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
        let row: Option<(String, String)> = tx
            .query_row(
                "SELECT event_id,request FROM events WHERE state='pending' ORDER BY rowid LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((id, request)) = row else {
            tx.commit()?;
            return Ok(false);
        };
        let request: DeliveryRequest = serde_json::from_str(&request)?;
        let started_at = Utc::now();
        let outcome = (|| -> Result<DeliveryReceipt> {
            let payload = renderer.render(&request)?;
            tx.execute(
                "UPDATE events SET rendered=?1 WHERE event_id=?2",
                params![serde_json::to_string(&payload)?, id],
            )?;
            let instrument: String = tx.query_row(
                "SELECT instrument FROM events WHERE event_id=?1",
                [&id],
                |r| r.get(0),
            )?;
            ensure!(
                instrument == adapter.id(),
                "adapter does not match recorded decision"
            );
            adapter.deliver(&request, &payload)
        })();
        let (state, receipt, error_code) = match outcome {
            Ok(receipt) => ("delivered", Some(serde_json::to_string(&receipt)?), None),
            Err(_) => (
                "failed",
                None,
                Some("render_or_delivery_failed".to_string()),
            ),
        };
        let attempt = DeliveryAttempt {
            event_id: request.event_id,
            delivery_id: request.delivery_id,
            adapter_id: adapter.id().into(),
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
        let mut stmt = self.conn.prepare("SELECT event_id,state,decision,instrument,(SELECT count(*) FROM attempts a WHERE a.event_id=e.event_id) FROM events e ORDER BY rowid")?;
        let rows = stmt.query_map([], |r| Ok(json!({"event_id":r.get::<_,String>(0)?,"state":r.get::<_,String>(1)?,"decision":r.get::<_,String>(2)?,"instrument":r.get::<_,Option<String>>(3)?,"attempts":r.get::<_,i64>(4)?})))?.collect::<rusqlite::Result<Vec<_>>>()?;
        let memory: i64 = self
            .conn
            .query_row("SELECT count(*) FROM memory", [], |r| r.get(0))?;
        Ok(json!({"paused":paused == "true","events":rows,"memory_records":memory}))
    }
}
