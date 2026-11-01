//! Episodic memory and retention (M2-05, ADR 008).
//!
//! Every spoken, suppressed or deferred decision leaves an episode: kind, time,
//! the novelty fingerprint (a hash) and facts made of codes and counts, never raw
//! owner text. A daily retention pass redacts old message text, deletes expired
//! episodes and old heartbeat rows, and writes one audit row with counts only.
use crate::{audit, behaviour, policy, Routed, RuntimeConfig, DAY};
use anyhow::Result;
use chrono::{DateTime, Utc};
use neith_contracts::*;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};

/// Text that replaces redacted message content.
pub const REDACTED: &str = "[redacted]";
/// Episode lifetime when no retention is configured (the unrestricted default).
const DEFAULT_EPISODE_DAYS: u32 = 180;

/// Writes the episode of one policy decision about `event`.
pub(crate) fn record_episode(
    conn: &Connection,
    config: &RuntimeConfig,
    now: DateTime<Utc>,
    event: &Event,
    routed: &Routed,
) -> Result<i64> {
    let days = config
        .retention
        .map_or(DEFAULT_EPISODE_DAYS, |r| r.episodes_days);
    let urgency = match event.urgency {
        Urgency::Low => "low",
        Urgency::Normal => "normal",
        Urgency::Urgent => "urgent",
    };
    let facts = json!({
        "event_type": event.event_type,
        "decision": routed.decision,
        "urgency": urgency,
        "channel_class": routed.spoken.map(|c| c.as_str()),
        "behaviour": routed.behaviour,
        "owner": event.event_type == policy::OWNER_MESSAGE,
    });
    let privacy = match event.privacy {
        Privacy::Public => "public",
        Privacy::Private => "private",
    };
    conn.execute(
        "INSERT INTO episodes(at,kind,event_id,fingerprint,facts,privacy,expires_at) VALUES (?1,?2,?3,?4,?5,?6,?7)",
        params![
            now.timestamp(),
            routed.episode_kind(),
            event.event_id.to_string(),
            policy::fingerprint(event),
            facts.to_string(),
            privacy,
            now.timestamp() + i64::from(days) * DAY
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

/// One episode as `explain` and `memory` show it. Private episodes keep their
/// kind and time but not their facts.
fn episode_json(r: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    let privacy: String = r.get(6)?;
    let facts: String = r.get(5)?;
    let facts = if privacy == "public" {
        serde_json::from_str(&facts).unwrap_or(Value::Null)
    } else {
        json!("redacted_private")
    };
    let at: i64 = r.get(1)?;
    Ok(json!({
        "id": r.get::<_, i64>(0)?,
        "at": at,
        "at_utc": DateTime::from_timestamp(at, 0).map(|t| t.to_rfc3339()),
        "kind": r.get::<_, String>(2)?,
        "event_id": r.get::<_, Option<String>>(3)?,
        "fingerprint": r.get::<_, Option<String>>(4)?.map(|f| f.chars().take(16).collect::<String>()),
        "facts": facts,
        "privacy": privacy,
        "expires_at": r.get::<_, i64>(7)?,
    }))
}
const EPISODE_COLUMNS: &str = "id,at,kind,event_id,fingerprint,facts,privacy,expires_at";

pub(crate) fn episodes_of(conn: &Connection, event_id: &str) -> Result<Vec<Value>> {
    Ok(conn
        .prepare(&format!(
            "SELECT {EPISODE_COLUMNS} FROM episodes WHERE event_id=?1 ORDER BY id"
        ))?
        .query_map([event_id], episode_json)?
        .collect::<rusqlite::Result<_>>()?)
}

/// Episodes by ID (those a behaviour trigger referenced); expired ones are gone.
pub(crate) fn episodes_by_id(conn: &Connection, ids: &[i64]) -> Result<Vec<Value>> {
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT {EPISODE_COLUMNS} FROM episodes WHERE id=?1"
    ))?;
    let mut out = Vec::new();
    for id in ids {
        if let Some(v) = stmt.query_row([id], episode_json).optional()? {
            out.push(v);
        }
    }
    Ok(out)
}

/// Whether today's (local) retention pass has not run yet.
pub(crate) fn retention_due(
    conn: &Connection,
    config: &RuntimeConfig,
    now: DateTime<Utc>,
) -> Result<bool> {
    if config.retention.is_none() {
        return Ok(false);
    }
    let (today, _, _) = config.local_day(now);
    Ok(
        behaviour::state_get(conn, "retention", "last_day")?.as_deref()
            != Some(today.to_string().as_str()),
    )
}

/// The intake time of a row: `recorded_at`, or `created_at` for rows older
/// than schema 5 whose backfill failed.
const RECORDED: &str =
    "coalesce(recorded_at, CAST(strftime('%s', json_extract(body,'$.created_at')) AS INTEGER))";

/// Replaces the message text of one event row; IDs, decisions, policy,
/// fingerprints, attempts and receipts stay.
pub(crate) fn redact(conn: &Connection, now: DateTime<Utc>, id: &str) -> Result<()> {
    let (body, request): (String, Option<String>) = conn.query_row(
        "SELECT body,request FROM events WHERE event_id=?1",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let mut event: Event = serde_json::from_str(&body)?;
    event.payload.message = REDACTED.into();
    let request = request
        .map(|r| -> Result<String> {
            let mut request: DeliveryRequest = serde_json::from_str(&r)?;
            request.intent.text = REDACTED.into();
            request.intent.segments = None;
            Ok(serde_json::to_string(&request)?)
        })
        .transpose()?;
    conn.execute(
        "UPDATE events SET body=?1,request=?2,rendered=NULL,redacted_at=?3 WHERE event_id=?4",
        params![serde_json::to_string(&event)?, request, now.timestamp(), id],
    )?;
    Ok(())
}

/// The daily pass, inside the scheduler's transaction. Pending and in-flight
/// rows are left alone (their text is still needed). Returns the counts that
/// also go to the `retention` audit row.
pub(crate) fn retention_pass(
    conn: &Connection,
    config: &RuntimeConfig,
    now: DateTime<Utc>,
) -> Result<Value> {
    let Some(r) = config.retention else {
        return Ok(Value::Null);
    };
    let now_s = now.timestamp();
    let ids = |sql: String, cutoff: i64| -> Result<Vec<String>> {
        Ok(conn
            .prepare(&sql)?
            .query_map([cutoff], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    };
    let settled = "redacted_at IS NULL AND state NOT IN ('pending','dispatching')";
    let owner = ids(
        format!(
            "SELECT event_id FROM events WHERE {settled} AND json_extract(body,'$.event_type') IN ('owner.message','owner.call') AND {RECORDED}<?1"
        ),
        now_s - i64::from(r.owner_text_days) * DAY,
    )?;
    for id in &owner {
        redact(conn, now, id)?;
    }
    let other = ids(
        format!(
            "SELECT event_id FROM events WHERE {settled} AND json_extract(body,'$.event_type') NOT IN ('owner.message','owner.call','heartbeat.tick') AND {RECORDED}<?1"
        ),
        now_s - i64::from(r.events_days) * DAY,
    )?;
    for id in &other {
        redact(conn, now, id)?;
    }
    let heartbeats = ids(
        format!(
            "SELECT event_id FROM events WHERE json_extract(body,'$.event_type')='heartbeat.tick' AND {RECORDED}<?1"
        ),
        now_s - i64::from(r.events_days) * DAY,
    )?;
    for id in &heartbeats {
        conn.execute("DELETE FROM audit WHERE event_id=?1", [id])?;
        conn.execute("DELETE FROM events WHERE event_id=?1", [id])?;
    }
    let episodes = conn.execute("DELETE FROM episodes WHERE expires_at<=?1", [now_s])?;
    // Pattern-notice cooldowns that have run out (their key is a fingerprint).
    conn.execute(
        "DELETE FROM behaviour_state WHERE behaviour='pattern_notice' AND CAST(value AS INTEGER)<=?1",
        [now_s - behaviour::PATTERN_DAYS * DAY],
    )?;
    let counts = json!({
        "owner_text_redacted": owner.len(),
        "events_redacted": other.len(),
        "heartbeats_deleted": heartbeats.len(),
        "episodes_deleted": episodes,
    });
    audit(
        conn,
        now,
        "retention",
        None,
        None,
        Some(&counts.to_string()),
    )?;
    let (today, _, _) = config.local_day(now);
    behaviour::state_set(conn, "retention", "last_day", &today.to_string())?;
    Ok(counts)
}

impl crate::Core {
    /// `machinectl memory [--kind K] [N]`: the newest `n` episodes, oldest first,
    /// redacted (codes and counts; private facts withheld).
    pub fn memory(&self, kind: Option<&str>, n: u32) -> Result<Vec<Value>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {EPISODE_COLUMNS} FROM (SELECT * FROM episodes WHERE ?1 IS NULL OR kind=?1 ORDER BY id DESC LIMIT ?2) ORDER BY id"
        ))?;
        let rows = stmt
            .query_map(params![kind, n], episode_json)?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }
}
