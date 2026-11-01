//! Inbound phone messages (phone batch 2, ADR 014).
//!
//! The owner lifts the handset, speaks, hangs up; Neith never answers on that
//! call. Afterwards, in three layers:
//! 1. **Intake**: [`Core::poll_inbox`] stores each completed recording from the
//!    telephony inbox and acknowledges it; [`Core::transcribe`] runs the
//!    speech-to-text connector outside any transaction and records an
//!    `owner.message` (source `phone`, private) whose payload is the transcript.
//! 2. **Disposition**: [`Core::dispose`] asks the model (any connector) for a
//!    structured disposition: channel among the *offered* instruments or
//!    `none`, delay class, register, text, hook, reason.
//! 3. **Envelope and dice**: keys (`0` remember only, `9` an answer is owed),
//!    quiet hours and a per-event seeded roll (HMAC of a secret salt and the
//!    event ID) fix the actual delivery time, a rare silence and a rare late
//!    echo. The reply is then an ordinary deferred job (`next_attempt_at`), so
//!    crash safety, the gate, budgets, pause and `explain` work unchanged.
//!
//! Transcripts and the model's private reason live only in `recordings` and
//! the event body; logs, status, audit and explain carry IDs, codes, keys,
//! timings and dice rolls.
use crate::{
    audit, behaviour, delivery_setting, memory, policy, tools, Core, Registry, Routed,
    RuntimeConfig, DAY,
};
use anyhow::Result;
use chrono::{DateTime, NaiveTime, TimeDelta, Utc};
use neith_contracts::*;
use neith_providers::{Provider, Usage};
use neith_telephony_transport::{self as telephony, RecordingMeta};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    path::{Path, PathBuf},
    time::Duration,
};
use uuid::Uuid;

/// `source` of owner messages left on the phone.
pub const PHONE_SOURCE: &str = "phone";
/// `events.behaviour` of a phone message: its own row carries the reply.
pub const PHONE_REPLY: &str = "phone_reply";
/// `events.decision` while the disposition step has not run.
pub const AWAITING: &str = "awaiting_disposition";
/// `events.decision` of a reply waiting for its rolled time.
pub const SCHEDULED: &str = "phone_reply_scheduled";
/// Behaviour name of the model call (`provider_calls.behaviour`).
pub const DISPOSITION_BEHAVIOUR: &str = "phone_disposition";
/// Payload of a phone message without words (empty, untranscribed).
pub const NO_WORDS: &str = "[ses kaydı: metin yok]";
/// Printed/spoken when the model cannot reply.
pub const FALLBACK_TEXT: &str = "Duydum. Not ettim.";
/// `settings` key of the dice salt (hex, never shown).
const SALT_KEY: &str = "dice_salt";
/// STT retry delays in seconds (attempts 2, 3, 4).
const STT_BACKOFF_S: [i64; 3] = [60, 300, 900];
/// Delay classes of the disposition schema.
pub const DELAYS: [&str; 4] = ["soon", "hours", "tomorrow", "when_relevant"];
pub const REGISTERS: [&str; 3] = ["plain", "cryptic", "single_line"];
/// Longest reply of the `single_line` register.
const SINGLE_LINE_CHARS: usize = 80;

/// What the owner's keys ask for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyIntent {
    /// `9` anywhere: an answer is owed (wins over `0`).
    NeedAnswer,
    /// `0` (and no `9`): remember only, no model call, no reply.
    RememberOnly,
    /// Neither: Neith decides.
    Free,
}
pub fn key_intent(keys: &str) -> KeyIntent {
    if keys.contains('9') {
        KeyIntent::NeedAnswer
    } else if keys.contains('0') {
        KeyIntent::RememberOnly
    } else {
        KeyIntent::Free
    }
}
impl KeyIntent {
    fn as_str(self) -> &'static str {
        match self {
            Self::NeedAnswer => "need_answer",
            Self::RememberOnly => "remember_only",
            Self::Free => "free",
        }
    }
}

/// HMAC-SHA256 (RFC 2104), so the seed needs no extra dependency.
pub fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    let mut k = [0u8; 64];
    if key.len() > 64 {
        k[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    inner.update(k.map(|b| b ^ 0x36));
    inner.update(message);
    let mut outer = Sha256::new();
    outer.update(k.map(|b| b ^ 0x5c));
    outer.update(inner.finalize());
    outer.finalize().into()
}

/// The seeded rolls of one event, each uniform in `[0, 1)`.
#[derive(Debug, Clone, PartialEq)]
pub struct Rolls {
    /// HMAC(salt, event ID), hex. Reveals nothing without the salt.
    pub seed: String,
    pub silence: f64,
    pub echo: f64,
    pub delay: f64,
    pub extra: f64,
}
/// Deterministic rolls for `event_id` under `salt`.
pub fn roll(salt: &[u8], event_id: &str) -> Rolls {
    let seed = hmac_sha256(salt, event_id.as_bytes());
    let u = |k: u8| {
        let mut h = Sha256::new();
        h.update(seed);
        h.update([k]);
        let d = h.finalize();
        let mut b = [0u8; 8];
        b.copy_from_slice(&d[..8]);
        // 53 random bits → [0, 1).
        (u64::from_be_bytes(b) >> 11) as f64 / (1u64 << 53) as f64
    };
    Rolls {
        seed: seed.iter().map(|b| format!("{b:02x}")).collect(),
        silence: u(0),
        echo: u(1),
        delay: u(2),
        extra: u(3),
    }
}

/// A validated disposition (spec interface 5).
#[derive(Debug, Clone, PartialEq)]
pub struct Disposition {
    /// Offered instrument ID, or `None` for no reply.
    pub channel: Option<String>,
    pub delay: &'static str,
    pub register: &'static str,
    pub text: String,
    pub mention_later: bool,
    pub reason: String,
}
fn pick(value: &Value, allowed: &[&'static str]) -> Option<&'static str> {
    value
        .as_str()
        .and_then(|v| allowed.iter().copied().find(|a| *a == v))
}
/// Parses a model value; `None` when it does not fit the schema or the offer.
pub fn parse_disposition(v: &Value, offered: &[String], max_chars: usize) -> Option<Disposition> {
    let channel = v["channel"].as_str()?;
    let channel = match channel {
        "none" => None,
        id if offered.iter().any(|o| o == id) => Some(id.to_owned()),
        _ => return None,
    };
    let hook = &v["hook"];
    let mention_later = match hook {
        Value::Null => false,
        Value::Object(_) if hook["kind"] == "mention_later" => true,
        _ => return None,
    };
    Some(Disposition {
        channel,
        delay: pick(&v["delay"], &DELAYS)?,
        register: pick(&v["register"], &REGISTERS)?,
        text: neith_providers::sanitize_text(v["text"].as_str()?, max_chars),
        mention_later,
        reason: behaviour::one_line(v["reason"].as_str().unwrap_or(""), 200),
    })
}
/// The JSON schema offered to the model.
pub fn disposition_schema(offered: &[String], allow_none: bool, max_chars: usize) -> Value {
    let mut channels: Vec<Value> = offered.iter().map(|o| json!(o)).collect();
    if allow_none {
        channels.push(json!("none"));
    }
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["channel", "delay", "register", "text", "hook", "reason"],
        "properties": {
            "channel": {"type": "string", "enum": channels},
            "delay": {"type": "string", "enum": DELAYS},
            "register": {"type": "string", "enum": REGISTERS},
            "text": {"type": "string", "maxLength": max_chars},
            "hook": {"type": ["object", "null"], "properties": {"kind": {"type": "string", "enum": ["mention_later"]}}},
            "reason": {"type": "string", "maxLength": 200},
        },
    })
}

/// The instant `t` moved out of quiet hours, and whether it moved.
fn out_of_quiet(config: &RuntimeConfig, t: DateTime<Utc>) -> (DateTime<Utc>, bool) {
    if config.is_quiet(t) {
        (config.quiet_ends_after(t), true)
    } else {
        (t, false)
    }
}
/// The next instant after `now` whose local time is `at`.
fn next_local(config: &RuntimeConfig, now: DateTime<Utc>, at: NaiveTime) -> DateTime<Utc> {
    let today = now.with_timezone(&config.timezone).date_naive();
    let t = config.local_instant(today, at);
    if t > now {
        t
    } else {
        config.local_instant(today.succ_opt().unwrap_or(today), at)
    }
}
fn lerp_s(lo_s: i64, hi_s: i64, u: f64) -> i64 {
    lo_s + ((hi_s - lo_s) as f64 * u).floor() as i64
}
/// The rolled delivery time of a delay class, before the envelope.
pub fn rolled_time(
    config: &RuntimeConfig,
    now: DateTime<Utc>,
    delay: &str,
    u: f64,
) -> DateTime<Utc> {
    let d = &config.disposition;
    let minutes = |(lo, hi): (u32, u32)| {
        now + TimeDelta::seconds(lerp_s(i64::from(lo) * 60, i64::from(hi) * 60, u))
    };
    match delay {
        "soon" => minutes(d.soon_minutes),
        "hours" => minutes(d.hours_minutes),
        "tomorrow" => {
            let today = now.with_timezone(&config.timezone).date_naive();
            let tomorrow = today.succ_opt().unwrap_or(today);
            let start = config.local_instant(tomorrow, config.quiet_end) + TimeDelta::minutes(30);
            let end = config.local_instant(tomorrow, d.tomorrow_latest).max(start);
            start + TimeDelta::seconds(lerp_s(0, (end - start).num_seconds(), u))
        }
        // Rides with the next daily summary, or 1–4 days later.
        _ => match config.daily_summary_at {
            Some(at) => next_local(config, now, at) + TimeDelta::seconds(lerp_s(60, 900, u)),
            None => {
                let (lo, hi) = d.when_relevant_days;
                now + TimeDelta::seconds(lerp_s(i64::from(lo) * DAY, i64::from(hi) * DAY, u))
            }
        },
    }
}
/// Key `9`: the latest acceptable reply time, the end of the next allowed
/// window: tonight's quiet start, or shortly after quiet hours end when they
/// are on now; five hours without quiet hours.
pub fn key9_cap(config: &RuntimeConfig, now: DateTime<Utc>) -> DateTime<Utc> {
    let soon_hi = TimeDelta::minutes(i64::from(config.disposition.soon_minutes.1));
    if !config.quiet_hours_enabled() {
        now + TimeDelta::hours(5)
    } else if config.is_quiet(now) {
        config.quiet_ends_after(now) + soon_hi
    } else {
        next_local(config, now, config.quiet_start) - TimeDelta::minutes(1)
    }
}

/// The reply text of a disposition in its register; the printed slip opens
/// with the time of the owner's message and no greeting.
fn reply_text(d: &Disposition, call: bool, said_at: &str) -> String {
    let text = if d.text.trim().is_empty() {
        FALLBACK_TEXT.to_owned()
    } else if d.register == "single_line" {
        behaviour::one_line(&d.text, SINGLE_LINE_CHARS)
    } else {
        d.text.clone()
    };
    if call {
        behaviour::one_line(&text, CallIntent::MAX_TEXT_CHARS)
    } else {
        behaviour::fit(format!("KAYIT {said_at}\n\n{text}"), 2000)
    }
}

/// Recording WAV path relative to the root: the daemon's `path`, else
/// `<YYYY-MM>/<id>.wav` from `started_at`, else whichever month holds it.
fn resolve_path(root: &Path, meta: &RecordingMeta) -> String {
    if let Some(p) = meta.path.as_deref().filter(|p| {
        !p.starts_with('/') && !p.split('/').any(|s| s == ".." || s.is_empty()) && p.len() <= 200
    }) {
        return p.to_owned();
    }
    let file = format!("{}.wav", meta.id);
    let month = meta
        .started_at
        .as_deref()
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|t| t.with_timezone(&Utc).format("%Y-%m").to_string());
    if let Some(m) = &month {
        if root.join(m).join(&file).exists() {
            return format!("{m}/{file}");
        }
    }
    if let Ok(dirs) = std::fs::read_dir(root) {
        for dir in dirs.flatten() {
            if dir.path().join(&file).is_file() {
                if let Some(name) = dir.file_name().to_str() {
                    return format!("{name}/{file}");
                }
            }
        }
    }
    format!("{}/{file}", month.unwrap_or_else(|| "unknown".into()))
}

/// Deletes the files of one recording and redacts its private text; inside the
/// caller's transaction. `false` when unknown or already deleted.
fn delete_in(
    conn: &Connection,
    root: &Path,
    now: DateTime<Utc>,
    id: &str,
    why: &str,
) -> Result<bool> {
    let row: Option<(String, Option<String>)> = conn
        .query_row(
            "SELECT path,event_id FROM recordings WHERE id=?1 AND deleted_at IS NULL",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((path, event_id)) = row else {
        return Ok(false);
    };
    let wav = root.join(&path);
    for file in [wav.clone(), wav.with_extension("json")] {
        match std::fs::remove_file(&file) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => anyhow::bail!("cannot delete recording file: {}", e.kind()),
        }
    }
    conn.execute(
        "UPDATE recordings SET transcript=CASE WHEN transcript IS NULL THEN NULL ELSE ?1 END,\
         reason=NULL,deleted_at=?2 WHERE id=?3",
        params![memory::REDACTED, now.timestamp(), id],
    )?;
    if let Some(event_id) = &event_id {
        let settled: Option<bool> = conn
            .query_row(
                "SELECT state NOT IN ('pending','dispatching') AND redacted_at IS NULL FROM events WHERE event_id=?1",
                [event_id],
                |r| r.get(0),
            )
            .optional()?;
        match settled {
            Some(true) => memory::redact(conn, now, event_id)?,
            Some(false) => {
                // A reply still waiting keeps its own text; the owner's words go.
                let body: String = conn.query_row(
                    "SELECT body FROM events WHERE event_id=?1",
                    [event_id],
                    |r| r.get(0),
                )?;
                let mut event: Event = serde_json::from_str(&body)?;
                event.payload.message = memory::REDACTED.into();
                conn.execute(
                    "UPDATE events SET body=?1 WHERE event_id=?2",
                    params![serde_json::to_string(&event)?, event_id],
                )?;
            }
            None => {}
        }
    }
    audit(
        conn,
        now,
        "recording_deleted",
        event_id.as_deref(),
        None,
        Some(&json!({"recording": id, "why": why}).to_string()),
    )?;
    Ok(true)
}

/// The retention pass part for recordings (`recordings_days`, 0 = forever).
pub(crate) fn retention(
    conn: &Connection,
    root: &Path,
    config: &RuntimeConfig,
    now: DateTime<Utc>,
) -> Result<usize> {
    let days = config.retention.map_or(0, |r| r.recordings_days);
    if days == 0 {
        return Ok(0);
    }
    let ids: Vec<String> = conn
        .prepare("SELECT id FROM recordings WHERE deleted_at IS NULL AND received_at<?1")?
        .query_map([now.timestamp() - i64::from(days) * DAY], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut n = 0;
    for id in ids {
        n += usize::from(delete_in(conn, root, now, &id, "retention")?);
    }
    Ok(n)
}

/// What one inbox poll did (no content).
#[derive(Debug, Default, PartialEq)]
pub struct InboxPoll {
    pub received: usize,
    pub acked: usize,
    /// Telephony error code of the poll or of the last failed ack.
    pub error: Option<&'static str>,
}

fn salt(conn: &Connection) -> Result<Vec<u8>> {
    let stored: Option<String> = conn
        .query_row("SELECT value FROM settings WHERE key=?1", [SALT_KEY], |r| {
            r.get(0)
        })
        .optional()?;
    let hex = match stored {
        Some(h) => h,
        None => {
            let h = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
            conn.execute(
                "INSERT INTO settings(key,value) VALUES (?1,?2)",
                params![SALT_KEY, h],
            )?;
            h
        }
    };
    Ok(hex.into_bytes())
}

/// `(event body, keys, endpoint, empty)` of a phone message row.
type PhoneRow = (String, String, Option<String>, bool);

impl Core {
    /// Recordings root (`/recordings` in Compose, `var/recordings` by default).
    pub fn set_recordings_dir(&mut self, dir: PathBuf) {
        self.recordings = dir;
    }
    pub fn recordings_dir(&self) -> &Path {
        &self.recordings
    }
    /// Fixes the dice salt (tests; production generates one on first use).
    pub fn set_dice_salt(&mut self, hex: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO settings(key,value) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![SALT_KEY, hex],
        )?;
        Ok(())
    }
    /// Takes new recordings from the telephony inbox at `[telephony] socket`.
    pub fn poll_inbox(&mut self) -> Result<InboxPoll> {
        let socket = self.config.telephony.socket.clone();
        self.poll_inbox_at(&socket)
    }
    /// One inbox poll: stores each item (idempotent by recording ID) and acks
    /// it after the commit; an unacknowledged item returns next time.
    pub fn poll_inbox_at(&mut self, socket: &Path) -> Result<InboxPoll> {
        let items = match telephony::inbox(socket) {
            Ok(items) => items,
            Err(code) => {
                return Ok(InboxPoll {
                    error: Some(code),
                    ..InboxPoll::default()
                })
            }
        };
        let mut out = InboxPoll::default();
        for meta in items {
            let now = self.clock.now();
            let path = resolve_path(&self.recordings, &meta);
            let tx = self
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            let inserted = tx.execute(
                "INSERT OR IGNORE INTO recordings(id,path,endpoint,audio_sha256,duration_ms,keys,started_at,ended_at,hangup_by,empty,received_at) \
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
                params![meta.id, path, meta.endpoint, meta.audio_sha256, meta.duration_ms.map(|d| d as i64),
                        meta.keys, meta.started_at, meta.ended_at, meta.hangup_by, meta.empty, now.timestamp()],
            )?;
            if inserted == 1 {
                let detail = json!({"recording": meta.id, "keys": meta.keys,
                                    "duration_ms": meta.duration_ms, "empty": meta.empty});
                audit(
                    &tx,
                    now,
                    "recording_received",
                    None,
                    None,
                    Some(&detail.to_string()),
                )?;
                out.received += 1;
            }
            tx.commit()?;
            match telephony::ack(socket, &meta.id) {
                Ok(()) => out.acked += 1,
                Err(code) => out.error = Some(code),
            }
        }
        Ok(out)
    }

    /// Transcribes the oldest due recording (outside any transaction) and
    /// records its `owner.message`. `None` when nothing is due. The returned
    /// summary holds no text.
    pub fn transcribe(&mut self, stt: &dyn crate::stt::SpeechToText) -> Result<Option<Value>> {
        let now = self.clock.now();
        let row: Option<(String, String, bool, i64)> = self
            .conn
            .query_row(
                "SELECT id,path,empty,stt_attempts FROM recordings WHERE stt_state='pending' AND deleted_at IS NULL \
                 AND (stt_next_at IS NULL OR stt_next_at<=?1) ORDER BY received_at,id LIMIT 1",
                [now.timestamp()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        let Some((id, path, empty, attempts)) = row else {
            return Ok(None);
        };
        let result = if empty {
            Err(crate::stt::SttError {
                code: "empty_recording",
                retry: false,
            })
        } else {
            stt.transcribe(&crate::stt::SttRequest {
                id: id.clone(),
                path,
                language: self.config.stt.language.clone(),
                timeout: Duration::from_secs(u64::from(self.config.stt.timeout_s)),
            })
        };
        let done = self.clock.now();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let still: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM recordings WHERE id=?1 AND stt_state='pending' AND deleted_at IS NULL)",
            [&id],
            |r| r.get(0),
        )?;
        if !still {
            tx.commit()?;
            return Ok(None);
        }
        let (state, transcript, engine, model, error) = match &result {
            Ok(t) => (
                "done",
                Some(t.text.clone()),
                Some(t.engine.clone()),
                t.model.clone(),
                None,
            ),
            Err(e) if e.retry && attempts < STT_BACKOFF_S.len() as i64 => {
                let next = done.timestamp() + STT_BACKOFF_S[attempts as usize];
                tx.execute(
                    "UPDATE recordings SET stt_attempts=stt_attempts+1,stt_next_at=?1,stt_error=?2 WHERE id=?3",
                    params![next, e.code, id],
                )?;
                let detail = json!({"recording": id, "code": e.code, "attempt": attempts + 1, "next_at": next});
                audit(
                    &tx,
                    done,
                    "stt_retry",
                    None,
                    None,
                    Some(&detail.to_string()),
                )?;
                tx.commit()?;
                return Ok(Some(
                    json!({"action":"transcribe","recording":id,"result":"retry","code":e.code}),
                ));
            }
            Err(e) if e.code == "stt_disabled" => ("skipped", None, None, None, Some(e.code)),
            Err(e) if e.code == "empty_recording" => ("not_needed", None, None, None, None),
            Err(e) => ("failed", None, None, None, Some(e.code)),
        };
        tx.execute(
            "UPDATE recordings SET stt_state=?1,transcript=?2,stt_engine=?3,stt_model=?4,stt_error=?5,\
             stt_attempts=stt_attempts+?6,transcribed_at=?7 WHERE id=?8",
            params![state, transcript, engine, model, error, i64::from(!empty && state != "skipped"),
                    (state == "done").then_some(done.timestamp()), id],
        )?;
        let event_id = record_phone_message(&tx, &self.config, done, &id)?;
        tx.commit()?;
        Ok(Some(
            json!({"action":"transcribe","recording":id,"result":state,
                       "engine":engine,"code":error,"event_id":event_id}),
        ))
    }
}

/// Inside the transcribe transaction: the `owner.message` of a recording.
fn record_phone_message(
    tx: &Connection,
    config: &RuntimeConfig,
    now: DateTime<Utc>,
    id: &str,
) -> Result<String> {
    let (transcript, keys, started_at, endpoint, empty): (
        Option<String>,
        String,
        Option<String>,
        Option<String>,
        bool,
    ) = tx.query_row(
        "SELECT transcript,keys,started_at,endpoint,empty FROM recordings WHERE id=?1",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
    )?;
    let words = transcript
        .as_deref()
        .map(|t| {
            t.chars()
                .map(|c| if c.is_control() && c != '\n' { ' ' } else { c })
                .collect::<String>()
        })
        .filter(|t| !t.trim().is_empty());
    let message = behaviour::fit(words.clone().unwrap_or_else(|| NO_WORDS.into()), 2048);
    let created_at = started_at
        .as_deref()
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map_or(now, |t| t.with_timezone(&Utc));
    let event = Event {
        event_id: Uuid::new_v4(),
        schema_version: 1,
        event_type: policy::OWNER_MESSAGE.into(),
        created_at,
        source: PHONE_SOURCE.into(),
        payload: Observation { message },
        thread_id: None,
        privacy: Privacy::Private,
        urgency: Urgency::Normal,
        delivery_state: DeliveryState::Pending,
    };
    event.validate()?;
    let intent = key_intent(&keys);
    let remember = intent == KeyIntent::RememberOnly;
    let (state, decision) = if remember {
        ("suppressed", "remember_only")
    } else {
        ("pending", AWAITING)
    };
    let checks = json!([
        {"name": "event_type", "passed": true, "detail": "phone"},
        {"name": "keys", "passed": !remember, "detail": intent.as_str()},
    ]);
    let record = json!([{"at": now, "stage": "intake",
                             "verdict": if remember {"suppress"} else {"dispose"},
                             "reason": remember.then_some("remember_only"), "checks": checks}]);
    let event_id = event.event_id.to_string();
    tx.execute(
            "INSERT INTO events(event_id,body,state,decision,policy,behaviour,recorded_at) VALUES (?1,?2,?3,?4,?5,?6,?7)",
            params![event_id, serde_json::to_string(&event)?, state, decision, record.to_string(), PHONE_REPLY, now.timestamp()],
        )?;
    let memory = MemoryRecord {
        event_id: event.event_id,
        observed_at: now,
        kind: "witness_recorded".into(),
    };
    tx.execute(
        "INSERT INTO memory VALUES (?1,?2)",
        params![event_id, serde_json::to_string(&memory)?],
    )?;
    tx.execute(
        "UPDATE recordings SET event_id=?1 WHERE id=?2",
        params![event_id, id],
    )?;
    if remember {
        let routed = Routed {
            state,
            decision,
            instrument: None,
            request: None,
            next_attempt_at: None,
            spoken: None,
            policy: crate::PolicyDecision {
                at: now,
                verdict: crate::Verdict::Suppress {
                    reason: "remember_only",
                },
                checks: Vec::new(),
            },
            behaviour: Some(PHONE_REPLY),
        };
        memory::record_episode(tx, config, now, &event, &routed)?;
    }
    let detail = json!({"recording": id, "keys": keys, "intent": intent.as_str(),
                            "transcript": words.is_some(), "empty": empty, "endpoint": endpoint});
    audit(
        tx,
        now,
        "phone_message",
        Some(&event_id),
        None,
        Some(&detail.to_string()),
    )?;
    Ok(event_id)
}

impl Core {
    /// Instruments a reply to this phone message may use: enabled, and either
    /// a printer that accepts private content or a call instrument on the line
    /// the message came from (answers go back the way they came, ADR 014).
    fn offered(&self, registry: &Registry, endpoint: Option<&str>) -> Result<Vec<Value>> {
        let mut out = Vec::new();
        for i in registry.iter() {
            let allowed = if i.is_call() {
                endpoint.is_some() && i.call_endpoint() == endpoint
            } else {
                i.accepts(Privacy::Private)
            };
            if allowed && delivery_setting(&self.conn, i)?.0 {
                out.push(json!({"id": i.id, "kind": i.kind(), "role": i.role()}));
            }
        }
        Ok(out)
    }

    /// Recent episodes for the model: kinds, times and public decision codes.
    fn recent_episodes(&self) -> Result<Vec<Value>> {
        let tz = self.config.timezone;
        Ok(self
            .conn
            .prepare("SELECT at,kind,facts,privacy FROM episodes ORDER BY id DESC LIMIT 8")?
            .query_map([], |r| {
                let at: i64 = r.get(0)?;
                let facts: String = r.get(2)?;
                let public = r.get::<_, String>(3)? == "public";
                let facts: Value = serde_json::from_str(&facts).unwrap_or(Value::Null);
                Ok(json!({
                    "at": DateTime::from_timestamp(at, 0).unwrap_or_default().with_timezone(&tz).format("%Y-%m-%d %H:%M").to_string(),
                    "kind": r.get::<_, String>(1)?,
                    "event_type": facts["event_type"],
                    "decision": if public { facts["decision"].clone() } else { Value::Null },
                }))
            })?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// One model call for the disposition (no tools), traced in `provider_calls`.
    fn ask(
        &mut self,
        provider: &dyn Provider,
        facts: &Value,
        schema: &Value,
        event_id: Uuid,
    ) -> Result<(Option<Value>, Usage, i64)> {
        let timeout = Duration::from_secs(u64::from(self.config.provider.timeout_s));
        let max_chars = self.config.disposition.max_chars;
        self.ask_json(
            provider,
            DISPOSITION_BEHAVIOUR,
            facts,
            schema,
            Some(event_id),
            max_chars,
            timeout,
        )
    }

    /// One disposition step: picks the oldest phone message awaiting its
    /// disposition, asks the model (no transaction open), applies the envelope
    /// and the dice, and schedules the reply as a deferred job or settles the
    /// row without one. Skipped while paused. The summary holds no text.
    pub fn dispose(
        &mut self,
        registry: &Registry,
        provider: &dyn Provider,
    ) -> Result<Option<Value>> {
        let paused: String =
            self.conn
                .query_row("SELECT value FROM settings WHERE key='paused'", [], |r| {
                    r.get(0)
                })?;
        if paused == "true" {
            return Ok(None);
        }
        let row: Option<(String, PhoneRow)> = self
            .conn
            .query_row(
                "SELECT e.event_id,e.body,coalesce(r.keys,''),r.endpoint,coalesce(r.empty,0) FROM events e \
                 LEFT JOIN recordings r ON r.event_id=e.event_id \
                 WHERE e.state='pending' AND e.decision=?1 AND e.behaviour=?2 ORDER BY e.rowid LIMIT 1",
                [AWAITING, PHONE_REPLY],
                |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))),
            )
            .optional()?;
        let Some((id, (body, keys, endpoint, empty))) = row else {
            return Ok(None);
        };
        let event: Event = serde_json::from_str(&body)?;
        let now = self.clock.now();
        let config = self.config.clone();
        let tz = config.timezone;
        let said = event.created_at.with_timezone(&tz);
        let said_at = said.format("%H:%M").to_string();
        let need = key_intent(&keys) == KeyIntent::NeedAnswer;
        let offered = self.offered(registry, endpoint.as_deref())?;
        let ids: Vec<String> = offered
            .iter()
            .filter_map(|o| o["id"].as_str().map(str::to_owned))
            .collect();
        let max_chars = config.disposition.max_chars;
        let words = (event.payload.message != NO_WORDS
            && event.payload.message != memory::REDACTED)
            .then(|| event.payload.message.clone());
        let mut facts = json!({
            "transcript": words,
            "keys": keys,
            "need_answer": need,
            "empty_recording": empty,
            "said_at": said.format("%Y-%m-%d %H:%M").to_string(),
            "said_weekday": config.weekday_tr(event.created_at),
            "now": now.with_timezone(&tz).format("%Y-%m-%d %H:%M").to_string(),
            "weekday": config.weekday_tr(now),
            "quiet_hours": {"enabled": config.quiet_hours_enabled(), "now": config.is_quiet(now),
                            "start": config.quiet_start.format("%H:%M").to_string(),
                            "end": config.quiet_end.format("%H:%M").to_string()},
            "recent_episodes": self.recent_episodes()?,
            "offered_instruments": offered,
            "max_chars": max_chars,
        });
        let mut checks = vec![json!({"name": "keys", "passed": true,
            "detail": if need {"need_answer"} else {"free"}})];
        let mut model_detail = json!({});
        let mut fallback = false;
        let mut lp = tools::LoopOutcome::default();
        let disposition = if ids.is_empty() {
            checks.push(
                json!({"name": "offered", "passed": false, "detail": "no_offered_instrument"}),
            );
            None
        } else {
            checks.push(json!({"name": "offered", "passed": true, "detail": ids.join(",")}));
            // The tool loop (ADR 015): the model may search, look up memory,
            // set reminders or prepare a clip before it decides.
            let call_possible = offered.iter().any(|o| o["kind"] == "call");
            lp = self.tool_loop(
                provider,
                tools::LoopRequest {
                    behaviour: DISPOSITION_BEHAVIOUR,
                    event_id: Some(event.event_id),
                    facts: facts.clone(),
                    final_schema: disposition_schema(&ids, true, max_chars),
                    max_chars,
                    context: tools::Context::Owner,
                    call_possible,
                },
            )?;
            facts = lp.facts.clone();
            let value = lp.value.clone();
            let call = lp.provider_calls.last().copied();
            let mut d = value
                .as_ref()
                .and_then(|v| parse_disposition(v, &ids, max_chars));
            model_detail = json!({"provider_call": call, "connector": lp.connector,
                                  "outcome": if value.is_some() && d.is_none() {"fallback_invalid".to_owned()} else {lp.outcome.clone()},
                                  "tools": lp.summary()});
            checks.push(
                json!({"name": "model", "passed": d.is_some(), "detail": model_detail["outcome"]}),
            );
            if need && d.as_ref().is_some_and(|d| d.channel.is_none()) {
                // Key 9: silence is not an answer. Ask once more without `none`.
                facts["none_not_allowed"] = json!(true);
                // The re-ask offers no tools; their results stay in the facts.
                if let Some(map) = facts.as_object_mut() {
                    map.remove("tools");
                }
                let schema = disposition_schema(&ids, false, max_chars);
                let (value, usage, call) = self.ask(provider, &facts, &schema, event.event_id)?;
                let again = value
                    .as_ref()
                    .and_then(|v| parse_disposition(v, &ids, max_chars))
                    .filter(|d| d.channel.is_some());
                model_detail["reask"] = json!({"provider_call": call, "outcome": usage.outcome, "accepted": again.is_some()});
                checks.push(json!({"name": "key9_reask", "passed": again.is_some(), "detail": usage.outcome}));
                d = again.or_else(|| {
                    d.map(|mut d| {
                        d.channel = None;
                        d
                    })
                });
            }
            match d {
                Some(d) if d.channel.is_some() || !need => Some(d),
                other => {
                    // Model unavailable or invalid, or key 9 still silent: the
                    // deterministic fallback, on the first offered printer.
                    fallback = true;
                    let channel = offered
                        .iter()
                        .find(|o| o["kind"] == "print")
                        .or(offered.first())
                        .and_then(|o| o["id"].as_str())
                        .map(str::to_owned);
                    let text = other
                        .as_ref()
                        .map(|d| d.text.clone())
                        .filter(|t| !t.trim().is_empty())
                        .unwrap_or_else(|| FALLBACK_TEXT.into());
                    Some(Disposition {
                        channel,
                        delay: "hours",
                        register: "plain",
                        text,
                        mention_later: false,
                        reason: other.map(|d| d.reason).unwrap_or_default(),
                    })
                }
            }
        };
        // Every created reminder or job is restated in the reply text.
        let disposition = disposition.map(|mut d| {
            if !lp.confirms.is_empty() {
                d.text = tools::jobs::restate(&d.text, &lp.confirms);
            }
            d
        });
        // Dice.
        let rolls = {
            let salt = salt(&self.conn)?;
            roll(&salt, &id)
        };
        let dcfg = &config.disposition;
        let mut channel = disposition.as_ref().and_then(|d| d.channel.clone());
        let model_none = disposition.is_some() && channel.is_none();
        // A reply that confirms a reminder is never silenced by the dice.
        let silenced =
            channel.is_some() && !need && lp.confirms.is_empty() && rolls.silence < dcfg.silence_p;
        if silenced {
            channel = None;
        }
        let echo =
            rolls.echo < dcfg.echo_p || disposition.as_ref().is_some_and(|d| d.mention_later);
        let echo_due =
            echo.then(|| now + TimeDelta::seconds(lerp_s(2 * DAY, 6 * DAY, rolls.extra)));
        let delay = disposition.as_ref().map_or("none", |d| d.delay);
        let mut deliver_at = None;
        if let (Some(target), Some(d)) = (&channel, &disposition) {
            let rolled = rolled_time(&config, now, d.delay, rolls.delay);
            let mut t = rolled;
            if need {
                let cap = key9_cap(&config, now);
                let capped = t > cap;
                t = t.min(cap);
                checks.push(json!({"name": "key9_cap", "passed": true,
                    "detail": format!("{} cap={}", if capped {"capped"} else {"within"}, cap.to_rfc3339())}));
            }
            let (moved, quiet) = out_of_quiet(&config, t.max(now));
            let call = registry.get(target).is_some_and(|i| i.is_call());
            t = moved;
            checks.push(json!({"name": "quiet_hours", "passed": !quiet,
            "detail": match (quiet, call) {
                (false, _) => "outside".to_owned(),
                (true, true) => format!("call_waits until={}", t.to_rfc3339()),
                (true, false) => format!("moved until={}", t.to_rfc3339()),
            }}));
            deliver_at = Some(t);
        }
        let dice = json!({"seed": rolls.seed, "rolls": {"silence": rolls.silence, "echo": rolls.echo,
                          "delay": rolls.delay, "extra": rolls.extra},
                          "silence_p": dcfg.silence_p, "echo_p": dcfg.echo_p,
                          "silenced": silenced, "echo_due": echo_due.map(|t| t.timestamp()),
                          "delay": delay, "deliver_at": deliver_at.map(|t| t.timestamp())});
        checks.push(json!({"name": "dice", "passed": !silenced,
            "detail": format!("silence={:.4}/{} echo={:.4}/{} delay={:.4}", rolls.silence, dcfg.silence_p, rolls.echo, dcfg.echo_p, rolls.delay)}));
        // Store.
        let done = self.clock.now();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let open: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM events WHERE event_id=?1 AND state='pending' AND decision=?2)",
            params![id, AWAITING],
            |r| r.get(0),
        )?;
        if !open {
            tx.commit()?;
            return Ok(None);
        }
        let (state, decision) = match (&channel, &disposition) {
            (Some(_), _) => ("pending", SCHEDULED),
            (None, None) => ("suppressed", "no_offered_instrument"),
            (None, Some(_)) if silenced => ("suppressed", "dice_silence"),
            (None, Some(_)) => ("suppressed", "disposition_silence"),
        };
        let instrument = channel.as_deref().and_then(|c| registry.get(c));
        // A clip attached as `media` turns a call reply into segments (ADR 015).
        let clip = instrument
            .filter(|i| i.is_call())
            .and_then(|_| lp.media().cloned());
        let request = match (instrument, &disposition) {
            (Some(i), Some(d)) => {
                let call = i.is_call();
                let text = reply_text(d, call, &said_at);
                let segments = clip.as_ref().map(|c| {
                    let intro = if d.text.trim().is_empty() {
                        ""
                    } else {
                        text.as_str()
                    };
                    tools::media::segments(intro, c)
                });
                Some(DeliveryRequest {
                    delivery_id: event.event_id,
                    event_id: event.event_id,
                    created_at: event.created_at,
                    intent: MessageIntent {
                        text,
                        // A call goes back on the owner's own line (ADR 014).
                        privacy: if call {
                            Privacy::Public
                        } else {
                            Privacy::Private
                        },
                        segments,
                    },
                })
            }
            _ => None,
        };
        let class = instrument.map(|i| {
            if i.is_call() {
                ChannelClass::Call
            } else if i.serves(ChannelClass::PrintPrivate) {
                ChannelClass::PrintPrivate
            } else {
                i.channel_class
            }
        });
        let verdict = if channel.is_some() {
            "speak"
        } else {
            "suppress"
        };
        let record = json!({"at": done, "stage": "disposition", "verdict": verdict,
                            "reason": (state == "suppressed").then_some(decision),
                            "channel_class": class.map(|c| c.as_str()), "checks": checks});
        tx.execute(
            "UPDATE events SET state=?1,decision=?2,instrument=?3,request=?4,next_attempt_at=?5,\
             policy=json_insert(coalesce(policy,'[]'),'$[#]',json(?6)) WHERE event_id=?7",
            params![
                state,
                decision,
                channel,
                request.as_ref().map(serde_json::to_string).transpose()?,
                deliver_at.map(|t| t.timestamp()),
                record.to_string(),
                id
            ],
        )?;
        let routed = Routed {
            state,
            decision,
            instrument: channel.clone(),
            request: None,
            next_attempt_at: None,
            spoken: class,
            policy: crate::PolicyDecision {
                at: done,
                verdict: match class {
                    Some(channel_class) => crate::Verdict::Speak { channel_class },
                    None => crate::Verdict::Suppress { reason: decision },
                },
                checks: Vec::new(),
            },
            behaviour: Some(PHONE_REPLY),
        };
        routed.remember(&tx, &event)?;
        memory::record_episode(&tx, &config, done, &event, &routed)?;
        if let Some(due) = echo_due {
            behaviour::state_set(&tx, "echo", &id, &due.timestamp().to_string())?;
        }
        if let (Some(c), Some(_)) = (&clip, &request) {
            tools::media::attach(&tx, &id, c)?;
        }
        if let Some(d) = &disposition {
            tx.execute(
                "UPDATE recordings SET reason=?1 WHERE event_id=?2",
                params![(!d.reason.is_empty()).then_some(&d.reason), id],
            )?;
        }
        let summary = json!({"channel": channel, "model_channel": disposition.as_ref().map(|d| d.channel.clone()),
                             "delay": delay, "register": disposition.as_ref().map(|d| d.register),
                             "hook": disposition.as_ref().map(|d| d.mention_later),
                             "need_answer": need, "model_none": model_none, "fallback": fallback,
                             "model": model_detail});
        audit(
            &tx,
            done,
            "disposition",
            Some(&id),
            channel.as_deref(),
            Some(&summary.to_string()),
        )?;
        audit(&tx, done, "dice", Some(&id), None, Some(&dice.to_string()))?;
        tx.commit()?;
        Ok(Some(
            json!({"action": "disposition", "event_id": id, "decision": decision,
                       "instrument": channel, "delay": delay,
                       "deliver_at": deliver_at.map(|t| t.timestamp()), "fallback": fallback,
                       "silenced": silenced, "echo": echo}),
        ))
    }

    /// `machinectl recordings [N]`: the newest `n` recordings, oldest first;
    /// metadata only (never the transcript or the reason).
    pub fn recordings(&self, n: u32) -> Result<Vec<Value>> {
        let root = self.recordings.clone();
        let mut stmt = self.conn.prepare(
            "SELECT id,path,endpoint,started_at,duration_ms,keys,empty,stt_state,stt_engine,stt_model,\
             transcribed_at,event_id,deleted_at,hangup_by,received_at,transcript IS NOT NULL AND deleted_at IS NULL FROM \
             (SELECT * FROM recordings ORDER BY received_at DESC, id DESC LIMIT ?1) ORDER BY received_at, id",
        )?;
        let rows = stmt
            .query_map([n], |r| {
                let path: String = r.get(1)?;
                let deleted: Option<i64> = r.get(12)?;
                Ok(json!({"action": "recording", "id": r.get::<_, String>(0)?,
                    "endpoint": r.get::<_, Option<String>>(2)?, "started_at": r.get::<_, Option<String>>(3)?,
                    "duration_ms": r.get::<_, Option<i64>>(4)?, "keys": r.get::<_, String>(5)?,
                    "empty": r.get::<_, bool>(6)?, "stt": r.get::<_, String>(7)?,
                    "stt_engine": r.get::<_, Option<String>>(8)?, "stt_model": r.get::<_, Option<String>>(9)?,
                    "transcribed_at": r.get::<_, Option<i64>>(10)?, "event_id": r.get::<_, Option<String>>(11)?,
                    "deleted_at": deleted, "hangup_by": r.get::<_, Option<String>>(13)?,
                    "received_at": r.get::<_, i64>(14)?, "transcript": r.get::<_, bool>(15)?,
                    "audio": deleted.is_none() && root.join(&path).is_file()}))
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// `machinectl recordings delete <id>`: removes the WAV and JSON files,
    /// redacts the transcript and the owner's words in the event, audits it.
    pub fn delete_recording(&mut self, id: &str) -> Result<bool> {
        let now = self.clock.now();
        let root = self.recordings.clone();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let deleted = delete_in(&tx, &root, now, id, "owner")?;
        tx.commit()?;
        Ok(deleted)
    }
    /// `machinectl recordings delete --all`.
    pub fn delete_all_recordings(&mut self) -> Result<usize> {
        let now = self.clock.now();
        let root = self.recordings.clone();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let ids: Vec<String> = tx
            .prepare("SELECT id FROM recordings WHERE deleted_at IS NULL ORDER BY received_at")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let mut n = 0;
        for id in ids {
            n += usize::from(delete_in(&tx, &root, now, &id, "owner")?);
        }
        tx.commit()?;
        Ok(n)
    }

    /// The recording behind a phone event, for `explain` (metadata only).
    pub(crate) fn recording_of(&self, event_id: &str) -> Result<Value> {
        Ok(self
            .conn
            .query_row(
                "SELECT id,endpoint,started_at,duration_ms,keys,empty,stt_state,stt_engine,stt_model,deleted_at \
                 FROM recordings WHERE event_id=?1",
                [event_id],
                |r| {
                    Ok(json!({"id": r.get::<_, String>(0)?, "endpoint": r.get::<_, Option<String>>(1)?,
                        "started_at": r.get::<_, Option<String>>(2)?, "duration_ms": r.get::<_, Option<i64>>(3)?,
                        "keys": r.get::<_, String>(4)?, "empty": r.get::<_, bool>(5)?,
                        "stt": r.get::<_, String>(6)?, "stt_engine": r.get::<_, Option<String>>(7)?,
                        "stt_model": r.get::<_, Option<String>>(8)?, "deleted_at": r.get::<_, Option<i64>>(9)?}))
                },
            )
            .optional()?
            .unwrap_or(Value::Null))
    }
}

/// A due late echo for the daily summary: removes it and returns the phone
/// event ID and the local weekday and time of the owner's message.
pub(crate) fn take_echo(
    conn: &Connection,
    config: &RuntimeConfig,
    now: DateTime<Utc>,
) -> Result<Option<(String, Value)>> {
    let row: Option<String> = conn
        .query_row(
            "SELECT key FROM behaviour_state WHERE behaviour='echo' AND CAST(value AS INTEGER)<=?1 \
             ORDER BY CAST(value AS INTEGER) LIMIT 1",
            [now.timestamp()],
            |r| r.get(0),
        )
        .optional()?;
    let Some(event_id) = row else {
        return Ok(None);
    };
    conn.execute(
        "DELETE FROM behaviour_state WHERE behaviour='echo' AND key=?1",
        [&event_id],
    )?;
    let created: Option<String> = conn
        .query_row(
            "SELECT json_extract(body,'$.created_at') FROM events WHERE event_id=?1",
            [&event_id],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    let Some(at) = created
        .as_deref()
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|t| t.with_timezone(&Utc))
    else {
        return Ok(None);
    };
    let local = at.with_timezone(&config.timezone);
    Ok(Some((
        event_id,
        json!({"weekday": config.weekday_tr(at), "time": local.format("%H:%M").to_string(),
               "days_ago": (now - at).num_days()}),
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn hmac_matches_rfc4231() {
        let mac = hmac_sha256(b"Jefe", b"what do ya want for nothing?");
        let hex: String = mac.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            hex,
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        let long = hmac_sha256(
            &[0xaa; 131],
            b"Test Using Larger Than Block-Size Key - Hash Key First",
        );
        let hex: String = long.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            hex,
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
        );
    }
    #[test]
    fn rolls_are_deterministic_and_uniform_enough() {
        let a = roll(b"salt", "e1");
        assert_eq!(a, roll(b"salt", "e1"));
        assert_ne!(a.seed, roll(b"other", "e1").seed);
        assert_ne!(a.delay, roll(b"salt", "e2").delay);
        let n = 2000;
        let silent = (0..n)
            .filter(|i| roll(b"s", &i.to_string()).silence < 0.1)
            .count();
        assert!((120..=280).contains(&silent), "{silent}");
        assert!((0..n).all(|i| {
            let r = roll(b"s", &i.to_string());
            [r.silence, r.echo, r.delay, r.extra]
                .iter()
                .all(|u| (0.0..1.0).contains(u))
        }));
    }
    #[test]
    fn keys_and_parsing() {
        assert_eq!(key_intent("9"), KeyIntent::NeedAnswer);
        assert_eq!(key_intent("09#"), KeyIntent::NeedAnswer);
        assert_eq!(key_intent("0#"), KeyIntent::RememberOnly);
        assert_eq!(key_intent(""), KeyIntent::Free);
        let offered = vec!["printer-1".to_owned()];
        let v = json!({"channel":"printer-1","delay":"soon","register":"cryptic","text":"  x\u{7}y ",
                       "hook":{"kind":"mention_later"},"reason":"r"});
        let d = parse_disposition(&v, &offered, 100).unwrap();
        assert_eq!(
            (d.channel.as_deref(), d.text.as_str(), d.mention_later),
            (Some("printer-1"), "xy", true)
        );
        let mut bad = v.clone();
        bad["channel"] = json!("phone-1");
        assert!(parse_disposition(&bad, &offered, 100).is_none());
        let mut none = v.clone();
        none["channel"] = json!("none");
        assert!(parse_disposition(&none, &offered, 100)
            .unwrap()
            .channel
            .is_none());
        let mut bad = v;
        bad["delay"] = json!("never");
        assert!(parse_disposition(&bad, &offered, 100).is_none());
        let d = Disposition {
            channel: None,
            delay: "soon",
            register: "single_line",
            text: "bir\n\niki ".repeat(30),
            mention_later: false,
            reason: String::new(),
        };
        let printed = reply_text(&d, false, "23:14");
        assert!(printed.starts_with("KAYIT 23:14\n\nbir iki"));
        assert!(printed.lines().count() == 3);
        assert!(reply_text(&d, true, "23:14").chars().count() <= SINGLE_LINE_CHARS);
    }
    #[test]
    fn delay_classes_and_envelope() {
        let c = RuntimeConfig::default(); // Istanbul, quiet 23:00-08:00, summary 08:30
                                          // 2026-11-02 12:00 local = 09:00Z.
        let now: DateTime<Utc> = "2026-11-02T09:00:00Z".parse().unwrap();
        assert_eq!(
            rolled_time(&c, now, "soon", 0.0),
            now + TimeDelta::minutes(2)
        );
        assert_eq!(
            rolled_time(&c, now, "hours", 0.0),
            now + TimeDelta::minutes(40)
        );
        let t = rolled_time(&c, now, "tomorrow", 0.0);
        assert_eq!(t, "2026-11-03T05:30:00Z".parse::<DateTime<Utc>>().unwrap());
        let t = rolled_time(&c, now, "tomorrow", 0.999_999);
        assert!(t <= "2026-11-03T18:00:00Z".parse::<DateTime<Utc>>().unwrap());
        let t = rolled_time(&c, now, "when_relevant", 0.0);
        assert_eq!(t, "2026-11-03T05:31:00Z".parse::<DateTime<Utc>>().unwrap());
        // Key 9 at noon: before tonight's 23:00 quiet start.
        assert_eq!(
            key9_cap(&c, now),
            "2026-11-02T19:59:00Z".parse::<DateTime<Utc>>().unwrap()
        );
        // At 01:00 local (quiet): shortly after 08:00.
        let night: DateTime<Utc> = "2026-11-02T22:00:00Z".parse().unwrap();
        assert_eq!(
            key9_cap(&c, night),
            "2026-11-03T05:20:00Z".parse::<DateTime<Utc>>().unwrap()
        );
        let (t, moved) = out_of_quiet(&c, night);
        assert!(moved && t == "2026-11-03T05:00:00Z".parse::<DateTime<Utc>>().unwrap());
    }
}
