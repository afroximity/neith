//! Tools answered from the core's own database: `weather` (the cached reading,
//! owner decision 2026-11-01: weather is asked for, not injected), and the
//! private memory tools `memory_search` and `remember` (owner contexts only).
use super::sock::cut;
use crate::{policy, weather, Core, DAY};
use anyhow::Result;
use chrono::DateTime;
use rusqlite::params;
use serde_json::{json, Value};

/// Episode lifetime when no retention is configured.
const DEFAULT_EPISODE_DAYS: u32 = 180;
/// Most rows per memory search part.
const MAX_HITS: i64 = 6;

pub fn weather_args() -> Value {
    json!({"type": "object", "additionalProperties": false, "required": ["when"],
           "properties": {"when": {"type": "string", "enum": ["now", "today", "tomorrow"]}}})
}
pub fn memory_args() -> Value {
    json!({"type": "object", "additionalProperties": false,
           "properties": {"query": {"type": "string", "maxLength": 100},
                          "days": {"type": "integer"},
                          "kind": {"type": "string", "enum": ["any", "messages", "facts", "tastes"]}}})
}
pub fn remember_args() -> Value {
    json!({"type": "object", "additionalProperties": false, "required": ["fact"],
           "properties": {"fact": {"type": "string", "minLength": 1, "maxLength": 300},
                          "kind": {"type": "string", "enum": ["fact", "preference"]}}})
}

/// `%` and `_` escaped for `LIKE … ESCAPE '\'`.
fn like(q: &str) -> String {
    let mut out = String::from("%");
    for c in q.chars() {
        if matches!(c, '%' | '_' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('%');
    out
}

impl Core {
    pub(crate) fn tool_weather(&self, args: &Value) -> Result<(Value, String)> {
        let when = args["when"].as_str().unwrap_or("now");
        if when == "tomorrow" {
            // The cached reading holds today's values only.
            return Ok((
                json!({"ok": false, "error": "no_forecast_for_tomorrow"}),
                "no_forecast".into(),
            ));
        }
        let w = weather::facts(&self.conn, &self.config, self.clock.now())?;
        if w.is_null() {
            return Ok((
                json!({"ok": false, "error": "weather_unavailable"}),
                "weather_unavailable".into(),
            ));
        }
        let mut out = json!({"ok": true, "when": when, "description": w["description"],
                             "temperature_c": w["temperature_c"], "stale": w["stale"],
                             "fetched_local": w["fetched_local"]});
        if when == "today" {
            out["min_c"] = w["min_c"].clone();
            out["max_c"] = w["max_c"].clone();
            out["precipitation_probability_max"] = w["precipitation_probability_max"].clone();
        }
        Ok((out, "ok".into()))
    }

    /// Past owner messages (typed or spoken; not yet redacted) and private
    /// facts and tastes, newest first; `exclude` is the current message.
    pub(crate) fn tool_memory_search(
        &self,
        args: &Value,
        exclude: Option<&str>,
    ) -> Result<(Value, String)> {
        let q = args["query"].as_str().unwrap_or("").trim().to_lowercase();
        let days = args["days"].as_i64().unwrap_or(90).clamp(1, 3650);
        let kind = args["kind"].as_str().unwrap_or("any");
        let since = self.clock.now().timestamp() - days * DAY;
        let tz = self.config.timezone;
        let local = |t: i64| {
            DateTime::from_timestamp(t, 0)
                .unwrap_or_default()
                .with_timezone(&tz)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        };
        let pattern = like(&q);
        let mut messages = Vec::new();
        if matches!(kind, "any" | "messages") {
            let mut stmt = self.conn.prepare(
                "SELECT event_id,coalesce(recorded_at,0),json_extract(body,'$.source'),json_extract(body,'$.payload.message') \
                 FROM events WHERE json_extract(body,'$.event_type')=?1 AND redacted_at IS NULL \
                 AND coalesce(recorded_at,0)>=?2 AND event_id IS NOT ?3 \
                 AND lower(json_extract(body,'$.payload.message')) LIKE ?4 ESCAPE '\\' \
                 ORDER BY rowid DESC LIMIT ?5",
            )?;
            let rows = stmt.query_map(
                params![policy::OWNER_MESSAGE, since, exclude, pattern, MAX_HITS],
                |r| {
                    Ok((
                        r.get::<_, i64>(1)?,
                        r.get::<_, Option<String>>(2)?,
                        r.get::<_, Option<String>>(3)?,
                    ))
                },
            )?;
            for row in rows {
                let (at, source, text) = row?;
                let text = text.unwrap_or_default();
                if text == crate::memory::REDACTED || text == crate::inbound::NO_WORDS {
                    continue;
                }
                messages.push(json!({"at": local(at), "source": source, "text": cut(&text, 240)}));
            }
        }
        let mut episodes = Vec::new();
        let kinds: &[&str] = match kind {
            "facts" => &["remembered"],
            "tastes" => &["taste"],
            "any" => &["remembered", "taste"],
            _ => &[],
        };
        for k in kinds {
            let mut stmt = self.conn.prepare(
                "SELECT at,facts FROM episodes WHERE kind=?1 AND at>=?2 AND lower(facts) LIKE ?3 ESCAPE '\\' \
                 ORDER BY id DESC LIMIT ?4",
            )?;
            let rows = stmt.query_map(params![k, since, pattern, MAX_HITS], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
            })?;
            for row in rows {
                let (at, facts) = row?;
                let mut facts: Value = serde_json::from_str(&facts).unwrap_or(Value::Null);
                if let Some(map) = facts.as_object_mut() {
                    map.remove("event_type");
                }
                episodes.push(json!({"at": local(at), "kind": k, "facts": facts}));
            }
        }
        Ok((
            json!({"ok": true, "messages": messages, "memories": episodes}),
            "ok".into(),
        ))
    }

    /// Stores a private fact or preference episode (kind `remembered`).
    pub(crate) fn tool_remember(
        &mut self,
        args: &Value,
        event_id: Option<&str>,
    ) -> Result<(Value, String)> {
        let fact = cut(args["fact"].as_str().unwrap_or("").trim(), 300);
        if fact.trim().is_empty() {
            return Ok((
                json!({"ok": false, "error": "invalid_args"}),
                "invalid_args".into(),
            ));
        }
        let kind = match args["kind"].as_str() {
            Some("preference") => "preference",
            _ => "fact",
        };
        let now = self.clock.now();
        let days = self
            .config
            .retention
            .map_or(DEFAULT_EPISODE_DAYS, |r| r.episodes_days);
        let facts = json!({"event_type": "owner.fact", "kind": kind, "fact": fact});
        self.conn.execute(
            "INSERT INTO episodes(at,kind,event_id,fingerprint,facts,privacy,expires_at) VALUES (?1,'remembered',?2,NULL,?3,'private',?4)",
            params![now.timestamp(), event_id, facts.to_string(), now.timestamp() + i64::from(days) * DAY],
        )?;
        Ok((json!({"ok": true, "stored": kind}), "ok".into()))
    }
}
