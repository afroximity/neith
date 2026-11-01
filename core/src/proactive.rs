//! Proactive heartbeat check (capabilities batch 1, ADR 016).
//!
//! Every `[behaviours] proactive_minutes` outside quiet hours the scheduler
//! computes candidate alerts from deterministic triggers: rain or storm in the
//! next 3 h with probability >= 60 %, wind >= 50 km/h, temperature >= 35 °C or
//! <= 0 °C (cached weather: current values and the hourly forecast), and a
//! one-shot job due tomorrow without a lead. Each trigger has a cooldown
//! (`alert_cooldown_hours`; a job's day-ahead notice is given once). The
//! remaining candidates of one check become a single `proactive.alert` event
//! (autonomous, budgeted) that the model words in the compose step. No
//! candidate, no event, no model call.
use crate::{audit, behaviour, jobs, policy, record_event, Registry, RuntimeConfig, HOUR};
use anyhow::Result;
use chrono::{DateTime, NaiveDateTime, TimeDelta, TimeZone, Utc};
use chrono_tz::Tz;
use neith_contracts::*;
use rusqlite::{Connection, OptionalExtension};
use serde_json::{json, Value};
use uuid::Uuid;

/// `behaviour_state.behaviour` of the check's last run and cooldowns.
const STATE: &str = "proactive";
pub const RAIN_PROBABILITY: u8 = 60;
pub const WIND_KMH: f64 = 50.0;
pub const HEAT_C: f64 = 35.0;
pub const FROST_C: f64 = 0.0;
/// Forecast window after now, in hours.
pub const WINDOW_HOURS: i64 = 3;
/// Current values older than this are not used (the hourly steps carry their
/// own time and are used while the reading is at most `MAX_READING_AGE_S` old).
const MAX_CURRENT_AGE_S: i64 = 2 * HOUR;
const MAX_READING_AGE_S: i64 = 6 * HOUR;
/// Jobs created this recently get no day-ahead notice (the owner just set them).
const FRESH_JOB_S: i64 = 3 * HOUR;

/// One candidate alert: its cooldown key and its facts.
#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    /// `rain`, `wind`, `heat`, `frost` or `job:<id>`.
    pub key: String,
    pub facts: Value,
    /// Carries owner text (a job title).
    pub private: bool,
}

/// Whether a check is due: enabled, outside quiet hours, and the last check is
/// at least `proactive_minutes` old.
pub(crate) fn due(conn: &Connection, config: &RuntimeConfig, now: DateTime<Utc>) -> Result<bool> {
    if !config.proactive.enabled || config.is_quiet(now) {
        return Ok(false);
    }
    let last = behaviour::state_get(conn, STATE, "last_check")?.and_then(|v| v.parse::<i64>().ok());
    let period = i64::from(config.proactive.minutes) * 60;
    Ok(last.is_none_or(|t| now.timestamp() - t >= period || t > now.timestamp()))
}

fn precipitating(code: u8) -> bool {
    matches!(code, 51..=67 | 71..=77 | 80..=86 | 95..=99)
}
fn precipitation_kind(code: u8) -> &'static str {
    match code {
        95..=99 => "storm",
        71..=77 | 85 | 86 => "snow",
        _ => "rain",
    }
}

/// One sample of the next hours (or now): local start, and its values.
struct Sample {
    label: String,
    probability: Option<u8>,
    code: Option<u8>,
    temperature: Option<f64>,
    wind: Option<f64>,
    gusts: Option<f64>,
}

/// Weather candidates from a cached reading (JSON of `neith_weather::WeatherReading`).
pub fn weather_candidates(
    reading: &Value,
    fetched_at: i64,
    now: DateTime<Utc>,
    tz: Tz,
) -> Vec<Candidate> {
    let age = now.timestamp() - fetched_at;
    if !(-300..=MAX_READING_AGE_S).contains(&age) {
        return Vec::new();
    }
    let f = |v: &Value| v.as_f64().filter(|x| x.is_finite());
    let u = |v: &Value| v.as_u64().and_then(|x| u8::try_from(x).ok());
    let mut samples = Vec::new();
    if age <= MAX_CURRENT_AGE_S {
        samples.push(Sample {
            label: "now".into(),
            probability: u(&reading["precipitation_probability"]),
            code: u(&reading["weather_code"]),
            temperature: f(&reading["temperature_c"]),
            wind: f(&reading["wind_speed_kmh"]),
            gusts: f(&reading["wind_gusts_kmh"]),
        });
    }
    let hourly = reading["hourly"].as_array().cloned().unwrap_or_default();
    let has_hourly = !hourly.is_empty();
    for step in hourly.iter().take(48) {
        let Ok(time) = serde_json::from_value::<NaiveDateTime>(step["time"].clone()) else {
            continue;
        };
        let Some(start) = tz.from_local_datetime(&time).earliest() else {
            continue;
        };
        let start = start.with_timezone(&Utc);
        // The step covers [start, start + 1 h); keep those overlapping (now, now + 3 h].
        if start + TimeDelta::hours(1) <= now || start > now + TimeDelta::hours(WINDOW_HOURS) {
            continue;
        }
        samples.push(Sample {
            label: time.format("%H:%M").to_string(),
            probability: u(&step["precipitation_probability"]),
            code: u(&step["weather_code"]),
            temperature: f(&step["temperature_c"]),
            wind: f(&step["wind_speed_kmh"]),
            gusts: f(&step["wind_gusts_kmh"]),
        });
    }
    let mut out = Vec::new();
    // Rain: the forecast steps decide; without them the current probability.
    let rainy: Vec<&Sample> = samples
        .iter()
        .filter(|s| !has_hourly || s.label != "now")
        .filter(|s| s.probability.is_some_and(|p| p >= RAIN_PROBABILITY))
        .collect();
    if let Some(first) = rainy.first() {
        let probability = rainy.iter().filter_map(|s| s.probability).max();
        let code = rainy
            .iter()
            .filter_map(|s| s.code)
            .filter(|c| precipitating(*c))
            .max();
        out.push(Candidate {
            key: "rain".into(),
            facts: json!({"trigger": "rain", "kind": code.map_or("rain", precipitation_kind),
                          "probability": probability, "from": first.label}),
            private: false,
        });
    }
    let windy = samples
        .iter()
        .filter_map(|s| s.wind.map(|w| (s, w)))
        .filter(|(_, w)| *w >= WIND_KMH)
        .max_by(|a, b| a.1.total_cmp(&b.1));
    if let Some((s, w)) = windy {
        out.push(Candidate {
            key: "wind".into(),
            facts: json!({"trigger": "wind", "speed_kmh": w.round() as i64,
                          "gusts_kmh": s.gusts.map(|g| g.round() as i64), "from": s.label}),
            private: false,
        });
    }
    let temps: Vec<(&Sample, f64)> = samples
        .iter()
        .filter_map(|s| s.temperature.map(|t| (s, t)))
        .collect();
    if let Some((s, t)) = temps
        .iter()
        .filter(|(_, t)| *t >= HEAT_C)
        .max_by(|a, b| a.1.total_cmp(&b.1))
    {
        out.push(Candidate {
            key: "heat".into(),
            facts: json!({"trigger": "heat", "temperature_c": t.round() as i64, "from": s.label}),
            private: false,
        });
    }
    if let Some((s, t)) = temps
        .iter()
        .filter(|(_, t)| *t <= FROST_C)
        .min_by(|a, b| a.1.total_cmp(&b.1))
    {
        out.push(Candidate {
            key: "frost".into(),
            facts: json!({"trigger": "frost", "temperature_c": t.round() as i64, "from": s.label}),
            private: false,
        });
    }
    out
}

/// All candidates at `now`: weather from the cache, jobs due tomorrow.
fn candidates(
    conn: &Connection,
    config: &RuntimeConfig,
    now: DateTime<Utc>,
) -> Result<(Vec<Candidate>, Option<i64>)> {
    let tz = config.timezone;
    let row: Option<(String, i64)> = conn
        .query_row(
            "SELECT reading,fetched_at FROM weather_cache WHERE id=1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let mut out = Vec::new();
    let mut age = None;
    if let Some((reading, fetched_at)) = row {
        if let Ok(reading) = serde_json::from_str::<Value>(&reading) {
            age = Some(now.timestamp() - fetched_at);
            out.extend(weather_candidates(&reading, fetched_at, now, tz));
        }
    }
    let tomorrow = now.with_timezone(&tz).date_naive() + TimeDelta::days(1);
    for job in jobs::due_on_without_lead(conn, tz, tomorrow, now, FRESH_JOB_S)? {
        let occurrence = job
            .spec
            .schedule(tz)
            .ok()
            .and_then(|s| s.next_occurrence(now));
        out.push(Candidate {
            key: format!("job:{}", job.id),
            facts: json!({"trigger": "job_tomorrow", "job_id": job.id, "title": job.spec.title,
                          "at_local": occurrence.map(|o| o.with_timezone(&tz).format("%Y-%m-%d %H:%M").to_string()),
                          "weekday": occurrence.map(|o| config.weekday_tr(o))}),
            private: true,
        });
    }
    Ok((out, age))
}

/// Whether `key` is cooling down: a weather trigger for `alert_cooldown_hours`
/// after its alert, a job's day-ahead notice for good.
fn cooling(
    conn: &Connection,
    config: &RuntimeConfig,
    now: DateTime<Utc>,
    key: &str,
) -> Result<bool> {
    let last = behaviour::state_get(conn, STATE, key)?.and_then(|v| v.parse::<i64>().ok());
    let cooldown = i64::from(config.proactive.alert_cooldown_hours) * HOUR;
    Ok(last.is_some_and(|t| key.starts_with("job:") || now.timestamp() - t < cooldown))
}

/// One check (inside `Core::schedule`'s transaction). Returns the alert event
/// and its policy decision when a candidate survived its cooldown.
pub(crate) fn check(
    conn: &Connection,
    config: &RuntimeConfig,
    now: DateTime<Utc>,
    registry: &Registry,
) -> Result<Option<(String, &'static str)>> {
    behaviour::state_set(conn, STATE, "last_check", &now.timestamp().to_string())?;
    let (all, age) = candidates(conn, config, now)?;
    let mut fresh = Vec::new();
    let mut cooled = Vec::new();
    for c in all {
        if cooling(conn, config, now, &c.key)? {
            cooled.push(c.key);
        } else {
            fresh.push(c);
        }
    }
    if fresh.is_empty() {
        return Ok(None);
    }
    for c in &fresh {
        behaviour::state_set(conn, STATE, &c.key, &now.timestamp().to_string())?;
    }
    let private = fresh.iter().any(|c| c.private);
    let privacy = if private {
        jobs::print_privacy(registry)
    } else {
        Privacy::Public
    };
    let local = now.with_timezone(&config.timezone);
    let mut facts = json!({
        "date": local.format("%Y-%m-%d").to_string(),
        "weekday": config.weekday_tr(now),
        "local_time": local.format("%H:%M").to_string(),
        "alerts": fresh.iter().map(|c| c.facts.clone()).collect::<Vec<_>>(),
    });
    // Titles are the only free text; cut them if the facts do not fit.
    while facts.to_string().len() > 2000 {
        let Some(alerts) = facts["alerts"].as_array_mut() else {
            break;
        };
        if alerts.len() <= 1 {
            alerts.iter_mut().for_each(|a| a["title"] = json!("…"));
            break;
        }
        alerts.pop();
    }
    let event = Event {
        event_id: Uuid::new_v4(),
        schema_version: 1,
        event_type: policy::PROACTIVE_ALERT.into(),
        created_at: now,
        source: policy::BEHAVIOUR_SOURCE.into(),
        payload: Observation {
            message: facts.to_string(),
        },
        thread_id: None,
        privacy,
        urgency: Urgency::Normal,
        delivery_state: DeliveryState::Pending,
    };
    event.validate()?;
    let routed = record_event(conn, config, now, &event, registry, false, None)?;
    let id = event.event_id.to_string();
    let trigger = json!({
        "behaviour": "proactive_alert",
        "triggers": fresh.iter().map(|c| c.key.clone()).collect::<Vec<_>>(),
        "cooling": cooled,
        "weather_age_s": age,
        "proactive_minutes": config.proactive.minutes,
        "alert_cooldown_hours": config.proactive.alert_cooldown_hours,
    });
    audit(
        conn,
        now,
        "behaviour_trigger",
        Some(&id),
        None,
        Some(&trigger.to_string()),
    )?;
    Ok(Some((id, routed.decision)))
}
