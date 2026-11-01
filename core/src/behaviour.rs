//! Behaviours and the compose step (M2-07, M2-03 wiring; ADR 008).
//!
//! *When* is deterministic: the scheduler creates the daily summary, intake
//! creates a pattern notice, and an `owner.message` asks for a reply. *What* is
//! phrased by a provider in [`Core::compose`], outside any transaction, with a
//! deterministic Turkish fallback text. Every call is traced in
//! `provider_calls`; nothing here logs message content.
//!
//! Behaviours listed in `[tools] compose_behaviours` (by default the owner
//! reply, job firings and proactive alerts) are worded through the tool loop
//! (ADR 015): structured output `{"text": …}` with tools before it. Weather is
//! no longer a default fact (owner decision 2026-11-01): the model asks the
//! `weather` tool, and the daily summary carries it only with
//! `[behaviours] summary_weather = true`.
use crate::{audit, policy, record_event, tools, weather, Core, Registry, RuntimeConfig, DAY};
use anyhow::{ensure, Result};
use chrono::{DateTime, Datelike, NaiveDate, NaiveTime, Utc};
use neith_contracts::*;
use neith_providers::{with_fallback, ComposeRequest, Provider, UsageRecord, UsageSink};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};
use uuid::Uuid;

/// Repeats (suppressed as `repeated_within_window`) that trigger a pattern notice.
pub const PATTERN_THRESHOLD: usize = 3;
/// Window of those repeats and cooldown per fingerprint after a notice, in days.
pub const PATTERN_DAYS: i64 = 7;
/// Longest intent text handed to an instrument (drivers accept 2048 bytes).
const MAX_INTENT_BYTES: usize = 2000;
/// Characters of the owner's message repeated in a reply's header.
const HEADER_CHARS: usize = 60;
/// Episode IDs kept in a trigger's audit detail.
const MAX_REFERENCED: usize = 100;

pub(crate) fn state_get(conn: &Connection, behaviour: &str, key: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT value FROM behaviour_state WHERE behaviour=?1 AND key=?2",
            [behaviour, key],
            |r| r.get(0),
        )
        .optional()?)
}
pub(crate) fn state_set(conn: &Connection, behaviour: &str, key: &str, value: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO behaviour_state(behaviour,key,value) VALUES (?1,?2,?3) \
         ON CONFLICT(behaviour,key) DO UPDATE SET value=excluded.value",
        [behaviour, key, value],
    )?;
    Ok(())
}

/// Creates one behaviour event inside the caller's transaction: intake (policy,
/// routing, episode) plus a `behaviour_trigger` audit row naming what caused it.
#[allow(clippy::too_many_arguments)]
fn create(
    conn: &Connection,
    config: &RuntimeConfig,
    now: DateTime<Utc>,
    registry: &Registry,
    event_type: &str,
    facts: &Value,
    privacy: Privacy,
    trigger: &Value,
) -> Result<(String, &'static str)> {
    let message = facts.to_string();
    ensure!(message.len() <= 2048, "behaviour facts too large");
    let event = Event {
        event_id: Uuid::new_v4(),
        schema_version: 1,
        event_type: event_type.into(),
        created_at: now,
        source: policy::BEHAVIOUR_SOURCE.into(),
        payload: Observation { message },
        thread_id: None,
        privacy,
        urgency: Urgency::Normal,
        delivery_state: DeliveryState::Pending,
    };
    let routed = record_event(conn, config, now, &event, registry, false, None)?;
    let id = event.event_id.to_string();
    audit(
        conn,
        now,
        "behaviour_trigger",
        Some(&id),
        None,
        Some(&trigger.to_string()),
    )?;
    Ok((id, routed.decision))
}

/// The local date whose daily summary is due now: past `daily_summary_at`, not
/// in quiet hours, and not yet run that day. After downtime this catches up at
/// most once, for the current day only.
pub(crate) fn summary_due(
    conn: &Connection,
    config: &RuntimeConfig,
    now: DateTime<Utc>,
) -> Result<Option<NaiveDate>> {
    let Some(at) = config.daily_summary_at else {
        return Ok(None);
    };
    let local = now.with_timezone(&config.timezone);
    if local.time() < at || config.is_quiet(now) {
        return Ok(None);
    }
    let today = local.date_naive();
    let last = state_get(conn, "daily_summary", "last_day")?;
    Ok((last.as_deref() != Some(today.to_string().as_str())).then_some(today))
}

/// Creates today's summary event: date, weekday, cached weather and yesterday's
/// counts from episodes, which the trigger references.
pub(crate) fn daily_summary(
    conn: &Connection,
    config: &RuntimeConfig,
    now: DateTime<Utc>,
    today: NaiveDate,
    registry: &Registry,
) -> Result<(String, &'static str)> {
    state_set(conn, "daily_summary", "last_day", &today.to_string())?;
    let yesterday = today.pred_opt().unwrap_or(today);
    let (from, to) = (
        config.local_instant(yesterday, NaiveTime::MIN),
        config.local_instant(today, NaiveTime::MIN),
    );
    let rows: Vec<(i64, String, Option<String>, String)> = conn
        .prepare("SELECT id,kind,event_id,facts FROM episodes WHERE at>=?1 AND at<?2 ORDER BY id")?
        .query_map(params![from.timestamp(), to.timestamp()], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let (mut spoken, mut owner) = (BTreeSet::new(), BTreeSet::new());
    let mut suppressed: BTreeMap<String, u32> = BTreeMap::new();
    for (_, kind, event_id, facts) in &rows {
        let facts: Value = serde_json::from_str(facts).unwrap_or(Value::Null);
        if facts["owner"] == true {
            owner.insert(event_id.clone());
        }
        match kind.as_str() {
            "spoken" => {
                spoken.insert(event_id.clone());
            }
            "suppressed" => {
                let reason = facts["decision"].as_str().unwrap_or("unknown").to_owned();
                *suppressed.entry(reason).or_default() += 1;
            }
            _ => {}
        }
    }
    // A due late echo of a phone message (ADR 014): only its weekday and time.
    let echo = crate::inbound::take_echo(conn, config, now)?;
    let mut facts = json!({
        "date": today.to_string(),
        "weekday": config.weekday_tr(now),
        "yesterday": {
            "date": yesterday.to_string(),
            "spoken": spoken.len(),
            "suppressed": suppressed,
            "owner_messages": owner.len(),
        },
    });
    if config.summary_weather {
        facts["weather"] = weather::facts(conn, config, now)?;
    }
    if let Some((_, e)) = &echo {
        facts["echo"] = e.clone();
    }
    let scheduled = config.daily_summary_at.unwrap_or(NaiveTime::MIN);
    let late = now - config.local_instant(today, scheduled);
    let trigger = json!({
        "echo_event": echo.as_ref().map(|(id, _)| id),
        "behaviour": "daily_summary",
        "day": today.to_string(),
        "scheduled": scheduled.format("%H:%M").to_string(),
        "catch_up": late.num_seconds() > 15 * 60,
        "episode_count": rows.len(),
        "episodes": rows.iter().take(MAX_REFERENCED).map(|r| r.0).collect::<Vec<_>>(),
    });
    let created = create(
        conn,
        config,
        now,
        registry,
        policy::DAILY_SUMMARY,
        &facts,
        Privacy::Public,
        &trigger,
    )?;
    if let Some((phone, _)) = &echo {
        let detail = json!({"summary_event": created.0}).to_string();
        audit(conn, now, "late_echo", Some(phone), None, Some(&detail))?;
    }
    Ok(created)
}

/// After `event` was suppressed as a repeat: when its fingerprint has been
/// suppressed so `PATTERN_THRESHOLD` times within `PATTERN_DAYS` and is not
/// cooling down, creates one notice and starts the cooldown.
pub(crate) fn pattern_notice(
    conn: &Connection,
    config: &RuntimeConfig,
    now: DateTime<Utc>,
    event: &Event,
    registry: &Registry,
) -> Result<Option<(String, &'static str)>> {
    let fingerprint = policy::fingerprint(event);
    let window = PATTERN_DAYS * DAY;
    let rows: Vec<(i64, i64)> = conn
        .prepare(
            "SELECT id,at FROM episodes WHERE fingerprint=?1 AND at>?2 AND kind='suppressed' \
             AND json_extract(facts,'$.decision')='repeated_within_window' ORDER BY id",
        )?
        .query_map(params![fingerprint, now.timestamp() - window], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    if rows.len() < PATTERN_THRESHOLD {
        return Ok(None);
    }
    let cooling = state_get(conn, "pattern_notice", &fingerprint)?
        .and_then(|v| v.parse::<i64>().ok())
        .is_some_and(|t| now.timestamp() - t < window);
    if cooling {
        return Ok(None);
    }
    state_set(
        conn,
        "pattern_notice",
        &fingerprint,
        &now.timestamp().to_string(),
    )?;
    let local = |t: i64| {
        DateTime::from_timestamp(t, 0)
            .unwrap_or_default()
            .with_timezone(&config.timezone)
            .format("%Y-%m-%d %H:%M")
            .to_string()
    };
    // Raw text only for a public observation; never for owner or private text.
    let observation = (event.event_type == policy::OBSERVATION && event.privacy == Privacy::Public)
        .then(|| one_line(&event.payload.message, 200));
    let facts = json!({
        "count": rows.len(),
        "window_days": PATTERN_DAYS,
        "first_seen": local(rows[0].1),
        "last_seen": local(rows[rows.len() - 1].1),
        "event_type": event.event_type,
        "observation": observation,
    });
    let trigger = json!({
        "behaviour": "pattern_notice",
        "fingerprint": fingerprint.chars().take(16).collect::<String>(),
        "count": rows.len(),
        "episodes": rows.iter().take(MAX_REFERENCED).map(|r| r.0).collect::<Vec<_>>(),
    });
    create(
        conn,
        config,
        now,
        registry,
        policy::PATTERN_NOTICE,
        &facts,
        event.privacy,
        &trigger,
    )
    .map(Some)
}

/// One line of at most `max` characters (with `…` when cut).
pub(crate) fn one_line(text: &str, max: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        flat
    } else {
        let mut cut: String = flat.chars().take(max.saturating_sub(1)).collect();
        cut.push('…');
        cut
    }
}

/// Cuts `text` to at most `max` bytes on a character boundary.
pub(crate) fn fit(mut text: String, max: usize) -> String {
    while text.len() > max {
        text.pop();
    }
    text
}

pub(crate) const MONTHS: [&str; 12] = [
    "Ocak", "Şubat", "Mart", "Nisan", "Mayıs", "Haziran", "Temmuz", "Ağustos", "Eylül", "Ekim",
    "Kasım", "Aralık",
];

fn long_date(date: &str) -> String {
    NaiveDate::parse_from_str(date, "%Y-%m-%d").map_or_else(
        |_| date.to_owned(),
        |d| format!("{} {} {}", d.day(), MONTHS[d.month0() as usize], d.year()),
    )
}

fn weather_line(w: &Value) -> String {
    if w.is_null() {
        return "Hava bilgisi yok.".into();
    }
    let stale = if w["stale"] == true {
        " (eski veri)"
    } else {
        ""
    };
    format!(
        "Hava: {}, {}°C ({}/{}°C){stale}.",
        w["description"].as_str().unwrap_or("?"),
        w["temperature_c"],
        w["min_c"],
        w["max_c"]
    )
}

/// The deterministic Turkish text printed when the provider cannot phrase it.
pub fn fallback_text(behaviour: &str, facts: &Value) -> String {
    match behaviour {
        "daily_summary" => {
            let y = &facts["yesterday"];
            let suppressed: u64 = y["suppressed"]
                .as_object()
                .map(|m| m.values().filter_map(Value::as_u64).sum())
                .unwrap_or(0);
            // The weather line only when the summary carries weather facts.
            let weather = facts
                .get("weather")
                .map(|w| format!("\n{}", weather_line(w)))
                .unwrap_or_default();
            let mut text = format!(
                "Günaydın. {}, {}.{weather}\nDün: {} not, {} bastırılan, {} mesaj.",
                long_date(facts["date"].as_str().unwrap_or("")),
                facts["weekday"].as_str().unwrap_or(""),
                y["spoken"].as_u64().unwrap_or(0),
                suppressed,
                y["owner_messages"].as_u64().unwrap_or(0),
            );
            if let Some(e) = facts["echo"].as_object() {
                text.push_str(&format!(
                    "\n{} {}. Unutmadım.",
                    e.get("weekday").and_then(Value::as_str).unwrap_or(""),
                    e.get("time").and_then(Value::as_str).unwrap_or("")
                ));
            }
            text
        }
        "owner_reply" => format!(
            "Mesajını aldım ({} {}).\nŞu an yanıt yazamıyorum; not ettim.",
            facts["date"].as_str().unwrap_or(""),
            facts["local_time"].as_str().unwrap_or("")
        ),
        "pattern_notice" => {
            let mut text = format!(
                "Tekrar eden gözlem: {} gün içinde {} kez.\nİlk: {}\nSon: {}",
                facts["window_days"],
                facts["count"],
                facts["first_seen"].as_str().unwrap_or(""),
                facts["last_seen"].as_str().unwrap_or("")
            );
            if let Some(o) = facts["observation"].as_str() {
                text.push_str(&format!("\n\"{o}\""));
            }
            text
        }
        "job_fire" => job_fallback(facts),
        "proactive_alert" => alert_fallback(facts),
        _ => "Neith".into(),
    }
}

/// Fallback of a job firing: the title, when, and how far ahead.
fn job_fallback(facts: &Value) -> String {
    let title = facts["title"].as_str().unwrap_or("");
    let at = facts["at_local"].as_str().unwrap_or("");
    let mut text = match facts["lead_tr"].as_str() {
        Some(lead) => format!("Hatırlatma: {title}\n{lead} sonra ({at})."),
        None => format!("Hatırlatma: {title}\n{at}."),
    };
    if facts["late"] == true {
        text.push_str("\nGeç kaldım.");
    }
    text
}

/// Fallback of a proactive alert: one short line per trigger.
fn alert_fallback(facts: &Value) -> String {
    let lines: Vec<String> = facts["alerts"]
        .as_array()
        .map(|alerts| {
            alerts
                .iter()
                .map(|a| match a["trigger"].as_str().unwrap_or("") {
                    "rain" => match a["kind"].as_str() {
                        Some("storm") => "Fırtına geliyor. Camları kapat.".to_owned(),
                        Some("snow") => "Kar geliyor. Camları kapat.".to_owned(),
                        _ => "Yağmur geliyor. Camları kapat.".to_owned(),
                    },
                    "wind" => format!("Rüzgâr sertleşiyor ({} km/sa).", a["speed_kmh"]),
                    "heat" => format!("Hava çok sıcak ({}°C). Su iç.", a["temperature_c"]),
                    "frost" => format!("Don var ({}°C).", a["temperature_c"]),
                    "job_tomorrow" => format!(
                        "Yarın: {} ({}).",
                        a["title"].as_str().unwrap_or(""),
                        a["at_local"].as_str().unwrap_or("")
                    ),
                    _ => String::new(),
                })
                .filter(|l| !l.is_empty())
                .collect()
        })
        .unwrap_or_default();
    if lines.is_empty() {
        "Neith".into()
    } else {
        lines.join("\n")
    }
}

fn max_chars(behaviour: &str) -> usize {
    match behaviour {
        "owner_reply" => 480,
        "daily_summary" => 400,
        _ => 300,
    }
}

/// The owner-facing slip of a reply: the owner's message, truncated, then the reply.
fn owner_slip(message: &str, reply: &str) -> String {
    fit(
        format!("Mesajın: {}\n--\n{reply}", one_line(message, HEADER_CHARS)),
        MAX_INTENT_BYTES,
    )
}

/// What one `Core::compose` call did (no text).
#[derive(Debug, Clone, PartialEq)]
pub struct Composition {
    pub event_id: String,
    pub behaviour: String,
    /// `ok` or `fallback_<reason>`.
    pub outcome: String,
    /// `provider_calls.id` of the call.
    pub provider_call: i64,
    /// False when the row changed during the call (nothing stored but the trace).
    pub stored: bool,
}

/// Appends one usage trace; returns its `provider_calls.id`.
pub(crate) fn record_usage(conn: &Connection, r: &UsageRecord) -> rusqlite::Result<i64> {
    let u = &r.usage;
    conn.execute(
        "INSERT INTO provider_calls(at,connector,model,input_tokens,output_tokens,cost_usd,duration_ms,outcome,event_id,behaviour) \
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
        params![r.at.timestamp(), u.connector, u.model, i64::try_from(u.input_tokens).unwrap_or(i64::MAX),
                i64::try_from(u.output_tokens).unwrap_or(i64::MAX), u.cost_usd,
                i64::try_from(u.duration_ms).unwrap_or(i64::MAX), u.outcome,
                r.event_id.map(|id| id.to_string()), r.behaviour],
    )?;
    Ok(conn.last_insert_rowid())
}

/// SQLite storage of provider traces (ADR 007's `UsageSink` seam).
impl UsageSink for Core {
    fn record(&self, record: &UsageRecord) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        record_usage(&self.conn, record)?;
        Ok(())
    }
}

pub(crate) fn provider_calls_of(conn: &Connection, event_id: &str) -> Result<Vec<Value>> {
    Ok(conn
        .prepare(
            "SELECT id,at,connector,model,input_tokens,output_tokens,cost_usd,duration_ms,outcome,behaviour \
             FROM provider_calls WHERE event_id=?1 ORDER BY id",
        )?
        .query_map([event_id], |r| {
            Ok(json!({"id":r.get::<_,i64>(0)?,"at":r.get::<_,i64>(1)?,"connector":r.get::<_,String>(2)?,
                      "model":r.get::<_,Option<String>>(3)?,"input_tokens":r.get::<_,i64>(4)?,
                      "output_tokens":r.get::<_,i64>(5)?,"cost_usd":r.get::<_,Option<f64>>(6)?,
                      "duration_ms":r.get::<_,i64>(7)?,"outcome":r.get::<_,String>(8)?,
                      "behaviour":r.get::<_,String>(9)?}))
        })?
        .collect::<rusqlite::Result<_>>()?)
}

#[derive(Default)]
struct Totals {
    calls: u64,
    input_tokens: i64,
    output_tokens: i64,
    cost_usd: Option<f64>,
    duration_ms: i64,
    outcomes: BTreeMap<String, u64>,
}
impl Totals {
    fn add(&mut self, input: i64, output: i64, cost: Option<f64>, duration: i64, outcome: String) {
        self.calls += 1;
        self.input_tokens += input;
        self.output_tokens += output;
        if let Some(c) = cost {
            self.cost_usd = Some(self.cost_usd.unwrap_or(0.0) + c);
        }
        self.duration_ms += duration;
        *self.outcomes.entry(outcome).or_default() += 1;
    }
    fn json(&self) -> Value {
        json!({"calls":self.calls,"input_tokens":self.input_tokens,"output_tokens":self.output_tokens,
               "cost_usd":self.cost_usd,"duration_ms":self.duration_ms,"outcomes":self.outcomes})
    }
}

impl Core {
    /// One compose step (ADR 008): picks the oldest routed behaviour row that has
    /// no request yet, asks `provider` for the wording with no transaction open,
    /// then stores the `DeliveryRequest` (provider text or the fallback) and the
    /// trace. A crash between the call and the store composes again; nothing was
    /// printed. Skipped while paused. `registry` tells whether the instrument
    /// is a call (a tool-loop answer may then attach a clip).
    pub fn compose(
        &mut self,
        registry: &Registry,
        provider: &dyn Provider,
    ) -> Result<Option<Composition>> {
        let paused: String =
            self.conn
                .query_row("SELECT value FROM settings WHERE key='paused'", [], |r| {
                    r.get(0)
                })?;
        if paused == "true" {
            return Ok(None);
        }
        let row: Option<(String, String, String, String)> = self
            .conn
            .query_row(
                "SELECT event_id,body,behaviour,instrument FROM events WHERE state='pending' AND request IS NULL \
                 AND behaviour IS NOT NULL AND instrument IS NOT NULL ORDER BY rowid LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        let Some((id, body, behaviour, instrument)) = row else {
            return Ok(None);
        };
        let event: Event = serde_json::from_str(&body)?;
        let now = self.clock.now();
        let facts = if behaviour == "owner_reply" {
            let local = now.with_timezone(&self.config.timezone);
            json!({
                "message": event.payload.message,
                "date": local.format("%Y-%m-%d").to_string(),
                "weekday": self.config.weekday_tr(now),
                "local_time": local.format("%H:%M").to_string(),
            })
        } else {
            serde_json::from_str(&event.payload.message).unwrap_or(Value::Null)
        };
        let fallback = fallback_text(&behaviour, &facts);
        let is_call = registry.get(&instrument).is_some_and(|i| i.is_call());
        let looped = self
            .config
            .tools
            .compose_behaviours
            .iter()
            .any(|b| b.replace('.', "_") == behaviour.replace('.', "_"));
        let (composed, lp) = if looped {
            self.compose_loop(provider, &behaviour, &event, facts, is_call, &fallback)?
        } else {
            let timeout = u64::from(self.config.provider.timeout_s);
            // The worker cannot refresh its heartbeat during the call: promise a
            // return by the deadline so `health` stays green (see `healthy`).
            self.conn.execute(
                "UPDATE settings SET value=?1 WHERE key='heartbeat'",
                [(now.timestamp() + i64::try_from(timeout)? + 5).to_string()],
            )?;
            let request = ComposeRequest::new(
                behaviour.clone(),
                facts.clone(),
                max_chars(&behaviour),
                Duration::from_secs(timeout),
            );
            (with_fallback(provider, &request, &fallback), None)
        };
        let done = self.clock.now();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        // The tool loop traces each of its calls itself.
        let call = match lp.as_ref().and_then(|l| l.provider_calls.last()) {
            Some(call) => *call,
            None => record_usage(
                &tx,
                &UsageRecord {
                    at: done,
                    behaviour: behaviour.clone(),
                    event_id: Some(event.event_id),
                    usage: composed.usage.clone(),
                },
            )?,
        };
        let open: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM events WHERE event_id=?1 AND state='pending' AND request IS NULL)",
            [&id],
            |r| r.get(0),
        )?;
        if open {
            let text = if behaviour == "owner_reply" {
                owner_slip(&event.payload.message, &composed.text)
            } else {
                fit(composed.text.clone(), MAX_INTENT_BYTES)
            };
            let clip = lp.as_ref().filter(|_| is_call).and_then(|l| l.media());
            let segments = clip.map(|c| tools::media::segments(&composed.text, c));
            let request = DeliveryRequest {
                delivery_id: event.event_id,
                event_id: event.event_id,
                created_at: event.created_at,
                intent: MessageIntent {
                    text,
                    privacy: event.privacy,
                    segments,
                },
            };
            if let Some(c) = clip {
                tools::media::attach(&tx, &id, c)?;
            }
            tx.execute(
                "UPDATE events SET request=?1 WHERE event_id=?2",
                params![serde_json::to_string(&request)?, id],
            )?;
            let mut detail = json!({"provider_call":call,"connector":composed.usage.connector,
                                "outcome":composed.usage.outcome});
            if let Some(l) = &lp {
                detail["tools"] = l.summary();
            }
            audit(
                &tx,
                done,
                "composed",
                Some(&id),
                None,
                Some(&detail.to_string()),
            )?;
        }
        tx.execute(
            "UPDATE settings SET value=?1 WHERE key='heartbeat'",
            [done.timestamp().to_string()],
        )?;
        tx.commit()?;
        Ok(Some(Composition {
            event_id: id,
            behaviour,
            outcome: composed.usage.outcome,
            provider_call: call,
            stored: open,
        }))
    }

    /// The compose step through the tool loop: final answer `{"text": …}`;
    /// a missing or empty text is the deterministic fallback. Created jobs are
    /// restated in the text.
    fn compose_loop(
        &mut self,
        provider: &dyn Provider,
        behaviour: &str,
        event: &Event,
        facts: Value,
        call: bool,
        fallback: &str,
    ) -> Result<(neith_providers::Composed, Option<tools::LoopOutcome>)> {
        let max = max_chars(behaviour);
        let context = if behaviour == "owner_reply" {
            tools::Context::Owner
        } else {
            tools::Context::Behaviour
        };
        let final_schema = json!({"type": "object", "additionalProperties": false,
            "required": ["text"], "properties": {"text": {"type": "string", "maxLength": max}}});
        let lp = self.tool_loop(
            provider,
            tools::LoopRequest {
                behaviour,
                event_id: Some(event.event_id),
                facts,
                final_schema,
                max_chars: max,
                context,
                call_possible: call,
            },
        )?;
        let text = lp
            .value
            .as_ref()
            .and_then(|v| v["text"].as_str())
            .map(|t| neith_providers::sanitize_text(t, max))
            .filter(|t| !t.is_empty());
        let outcome = match (&lp.value, &text) {
            (Some(_), Some(_)) => lp.outcome.clone(),
            (Some(_), None) => "fallback_empty".to_owned(),
            (None, _) => lp.outcome.clone(),
        };
        let text = tools::jobs::restate(
            &text.unwrap_or_else(|| neith_providers::sanitize_text(fallback, max)),
            &lp.confirms,
        );
        let usage = neith_providers::Usage {
            outcome,
            ..neith_providers::Usage::empty(&lp.connector, Duration::ZERO, "")
        };
        Ok((
            neith_providers::Composed {
                text,
                json: lp.value.clone(),
                usage,
            },
            Some(lp),
        ))
    }

    /// `machinectl provider usage`: totals per local day and connector (calls,
    /// tokens, cost, duration, outcomes), oldest day first, then the grand total
    /// as the last element. `since_hours` limits the rows to that many hours.
    pub fn provider_usage(&self, since_hours: Option<u32>) -> Result<Vec<Value>> {
        let since = since_hours.map_or(i64::MIN, |h| {
            self.clock.now().timestamp() - i64::from(h) * 3_600
        });
        let mut stmt = self.conn.prepare(
            "SELECT at,connector,input_tokens,output_tokens,cost_usd,duration_ms,outcome \
             FROM provider_calls WHERE at>=?1 ORDER BY at,id",
        )?;
        let mut rows = stmt.query([since])?;
        let mut days: BTreeMap<(String, String), Totals> = BTreeMap::new();
        let mut total = Totals::default();
        while let Some(r) = rows.next()? {
            let at: i64 = r.get(0)?;
            let day = DateTime::from_timestamp(at, 0)
                .unwrap_or_default()
                .with_timezone(&self.config.timezone)
                .format("%Y-%m-%d")
                .to_string();
            let (input, output, cost, duration, outcome): (i64, i64, Option<f64>, i64, String) =
                (r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?);
            days.entry((day, r.get(1)?)).or_default().add(
                input,
                output,
                cost,
                duration,
                outcome.clone(),
            );
            total.add(input, output, cost, duration, outcome);
        }
        let mut out: Vec<Value> = days
            .into_iter()
            .map(|((day, connector), t)| {
                let mut v = t.json();
                v["action"] = json!("provider_usage");
                v["day"] = json!(day);
                v["connector"] = json!(connector);
                v
            })
            .collect();
        let mut t = total.json();
        t["action"] = json!("provider_usage_total");
        t["since_hours"] = json!(since_hours);
        out.push(t);
        Ok(out)
    }
}
