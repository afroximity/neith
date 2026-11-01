//! `play_clip` (spec interface 4) and the interactive call it turns into (spec
//! interface 5): the media service cuts a short, phone-ready clip; a final
//! answer that attaches it as `media` makes a call reply a list of segments
//! (the reply spoken, the clip, the question, one digit). The digit the owner
//! presses comes back in the call receipt and becomes a private `taste`
//! episode that `memory_search` and later picks can use.
use super::sock::{self, cut, Service};
use crate::{audit, behaviour, config::ToolSettings, RuntimeConfig, DAY};
use anyhow::Result;
use chrono::{DateTime, Utc};
use neith_contracts::{CallSegment, Collect, DeliveryReceipt};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::time::Duration;

/// The question after a clip; `1` yes, `2` no.
pub const QUESTION: &str = "Beğendin mi? Evet için 1, hayır için 2.";
/// `behaviour_state` namespace of a clip attached to a pending call.
const CLIP_STATE: &str = "clip";
/// Episode lifetime when no retention is configured.
const DEFAULT_EPISODE_DAYS: u32 = 180;

/// A clip the media service prepared during one tool loop.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Clip {
    pub clip_id: String,
    /// Relative to `var/media/clips`.
    pub path: String,
    pub title: String,
    pub artist: String,
    pub source: String,
    pub duration_ms: u64,
}

pub fn clip_args() -> Value {
    json!({"type": "object", "additionalProperties": false, "required": ["query"],
           "properties": {"query": {"type": "string", "minLength": 1, "maxLength": 120},
                          "seconds": {"type": "integer"},
                          "source": {"type": "string", "enum": ["any", "local", "yt-dlp"]}}})
}

fn id_ok(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
}

/// `(result for the model, outcome code, the clip)`.
pub fn play_clip(
    settings: &ToolSettings,
    args: &Value,
    timeout: Duration,
) -> (Value, String, Option<Clip>) {
    let query = args["query"].as_str().unwrap_or("").trim();
    if query.is_empty() {
        return (
            json!({"ok": false, "error": "invalid_args"}),
            "invalid_args".into(),
            None,
        );
    }
    let seconds = args["seconds"].as_u64().unwrap_or(30).clamp(10, 45);
    let source = args["source"]
        .as_str()
        .filter(|s| ["any", "local", "yt-dlp"].contains(s))
        .unwrap_or(&settings.media_source);
    let request = json!({"op": "clip", "query": query, "seconds": seconds, "start": "auto",
                         "source": source});
    let r = match sock::exchange(&settings.media_socket, Service::Media, &request, timeout) {
        Err(code) => return (json!({"ok": false, "error": code}), code.into(), None),
        Ok(r) if r["ok"] != true => {
            let code = sock::error_code(&r);
            return (json!({"ok": false, "error": code}), code, None);
        }
        Ok(r) => r,
    };
    let clip_id = r["clip_id"].as_str().unwrap_or("");
    let path = r["path"].as_str().unwrap_or("");
    if !id_ok(clip_id) || !CallSegment::valid_clip_path(&format!("clips/{path}")) {
        return (
            json!({"ok": false, "error": "media_protocol"}),
            "media_protocol".into(),
            None,
        );
    }
    let clip = Clip {
        clip_id: clip_id.into(),
        path: path.into(),
        title: cut(r["title"].as_str().unwrap_or(""), 120),
        artist: cut(r["artist"].as_str().unwrap_or(""), 120),
        source: cut(r["source"].as_str().unwrap_or(""), 16),
        duration_ms: r["duration_ms"].as_u64().unwrap_or(0),
    };
    (
        json!({"ok": true, "clip_id": clip.clip_id, "title": clip.title, "artist": clip.artist,
               "duration_ms": clip.duration_ms}),
        "ok".into(),
        Some(clip),
    )
}

/// The segments of a call reply with a clip: the reply (if any) spoken, the
/// clip, a short pause, the question, one digit `1`/`2` within 8 s.
pub fn segments(intro: &str, clip: &Clip) -> Vec<CallSegment> {
    let mut out = Vec::new();
    let intro = intro.split_whitespace().collect::<Vec<_>>().join(" ");
    if !intro.is_empty() {
        out.push(CallSegment::Tts(behaviour::one_line(&intro, 600)));
        out.push(CallSegment::PauseMs(500));
    }
    out.push(CallSegment::Audio(format!("clips/{}", clip.path)));
    out.push(CallSegment::PauseMs(600));
    out.push(CallSegment::Tts(QUESTION.into()));
    out.push(CallSegment::Collect(Collect {
        max_digits: 1,
        timeout_s: 8,
        valid: "12".into(),
    }));
    out
}

/// Inside the caller's transaction: remembers which clip a pending call plays,
/// so its receipt can become a taste episode.
pub(crate) fn attach(conn: &Connection, event_id: &str, clip: &Clip) -> Result<()> {
    behaviour::state_set(conn, CLIP_STATE, event_id, &serde_json::to_string(clip)?)
}

/// Inside the completion transaction of a delivered call: when the call played
/// an attached clip and reports `collected`, records a private `taste` episode
/// (`liked` for 1, `disliked` for 2, `none` otherwise) and an audit row with
/// the answer code only. Returns the answer.
pub(crate) fn record_feedback(
    conn: &Connection,
    config: &RuntimeConfig,
    now: DateTime<Utc>,
    event_id: &str,
    receipt: &DeliveryReceipt,
) -> Result<Option<&'static str>> {
    let Some(collected) = receipt
        .detail
        .as_ref()
        .and_then(|d| d.get("collected"))
        .and_then(Value::as_str)
    else {
        return Ok(None);
    };
    let stored: Option<String> = conn
        .query_row(
            "SELECT value FROM behaviour_state WHERE behaviour=?1 AND key=?2",
            [CLIP_STATE, event_id],
            |r| r.get(0),
        )
        .optional()?;
    let Some(clip) = stored.and_then(|s| serde_json::from_str::<Clip>(&s).ok()) else {
        return Ok(None);
    };
    conn.execute(
        "DELETE FROM behaviour_state WHERE behaviour=?1 AND key=?2",
        [CLIP_STATE, event_id],
    )?;
    let answer = match collected {
        "1" => "liked",
        "2" => "disliked",
        _ => "none",
    };
    let days = config
        .retention
        .map_or(DEFAULT_EPISODE_DAYS, |r| r.episodes_days);
    let facts = json!({"event_type": "taste", "clip_id": clip.clip_id, "title": clip.title,
                       "artist": clip.artist, "source": clip.source, "answer": answer});
    conn.execute(
        "INSERT INTO episodes(at,kind,event_id,fingerprint,facts,privacy,expires_at) VALUES (?1,'taste',?2,NULL,?3,'private',?4)",
        params![now.timestamp(), event_id, facts.to_string(), now.timestamp() + i64::from(days) * DAY],
    )?;
    audit(
        conn,
        now,
        "taste",
        Some(event_id),
        None,
        Some(&json!({"answer": answer, "clip_id": clip.clip_id}).to_string()),
    )?;
    Ok(Some(answer))
}
