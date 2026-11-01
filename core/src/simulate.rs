//! Accelerated-week simulation (M2-08): the roadmap's M2 exit criteria, checked
//! against a full `Core` driven by a virtual clock.
//!
//! `machinectl simulate week <scenario.yaml>` opens a throwaway database in a
//! fresh directory (never `NEITH_DB`), the file simulator, the `Fake` provider
//! (scripted outages use `Fake::failing`) and a canned weather reading, then
//! advances the clock in steps for N local days, calling the same worker steps
//! as `run` (schedule, compose, tick). No sleeping, no network.
//!
//! Afterwards [`check`] tests the four criteria over the delivered history:
//! 1. per local day, autonomous deliveries per channel class stay within the
//!    communication budget (and physical instruments within their limits);
//! 2. no autonomous fingerprint is delivered twice inside the novelty window;
//! 3. every delivery inside quiet hours is `urgent`; deferred rows print only
//!    after the time they were deferred to;
//! 4. every delivery has its explain chain (policy checks, fingerprint, spoken
//!    episode, delivered attempt and receipt; for behaviours the trigger, the
//!    compose audit row and the provider call).
//!
//! The report holds codes, counts and event IDs, never message text.
use crate::{
    config::RuntimeConfig, demo::sha256_hex, jobs::CreatedBy, policy, weather::SqliteCache, Core,
    JobSpec, Registry,
};
use anyhow::{anyhow, ensure, Result};
use chrono::{DateTime, NaiveDate, NaiveDateTime, NaiveTime, TimeDelta, Utc};
use neith_contracts::*;
use neith_providers::{ErrorKind, Fake, Provider};
use neith_weather::{Cache, HourlyForecast, WeatherReading};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashSet},
    io::Read,
    path::Path,
};
use uuid::Uuid;

pub const MAX_WEEK_SCENARIO_BYTES: usize = 64 * 1024;
pub const MAX_DAYS: u32 = 14;
pub const MAX_TIMELINE: usize = 200;
/// Upper bound on injections after expanding `repeat` entries.
pub const MAX_INJECTIONS: usize = 2000;
const MAX_REPEAT: u32 = 500;
/// Worker iterations per step; the simulated queue never gets near it.
const MAX_WORK_PER_STEP: usize = 100;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SimEvent {
    #[serde(default)]
    pub event_id: Option<Uuid>,
    #[serde(default)]
    pub event_type: Option<String>,
    pub message: String,
    #[serde(default)]
    pub privacy: Option<Privacy>,
    #[serde(default)]
    pub urgency: Option<Urgency>,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ProviderState {
    Down,
    Up,
}

/// The canned weather from a timeline instant on (ADR 016's rainy afternoon).
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WeatherState {
    /// 14 °C, light wind, 10 % rain probability.
    Clear,
    /// Rain now and for the next hours at 85 %.
    Rainy,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Repeat {
    pub event: SimEvent,
    pub every_minutes: u32,
    pub count: u32,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    pub at: String,
    #[serde(default)]
    pub event: Option<SimEvent>,
    #[serde(default)]
    pub owner_message: Option<String>,
    #[serde(default)]
    pub provider: Option<ProviderState>,
    #[serde(default)]
    pub repeat: Option<Repeat>,
    #[serde(default)]
    pub weather: Option<WeatherState>,
    /// An owner job created at this instant; its `at` may be `D<n> HH:MM`.
    #[serde(default)]
    pub job: Option<JobSpec>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    name: String,
    #[serde(default)]
    description: Option<String>,
    start: String,
    days: u32,
    #[serde(default)]
    step_minutes: Option<u32>,
    /// Sections of `config/neith.toml` (`schedule`, `budget`, `novelty`,
    /// `retention`, `behaviours`) over the owner defaults.
    #[serde(default)]
    config: Option<serde_yaml::Value>,
    timeline: Vec<Entry>,
}

/// What happens at one instant of the simulation.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    Inject(Event),
    Provider(ProviderState),
    Weather(WeatherState),
    /// `Core::create_job` by the owner.
    Job(JobSpec),
}

/// A parsed and validated week scenario.
#[derive(Debug, Clone)]
pub struct WeekScenario {
    pub name: String,
    pub description: Option<String>,
    pub config: RuntimeConfig,
    /// Local start date and time, in `config.timezone`.
    pub start: DateTime<Utc>,
    pub days: u32,
    pub step: TimeDelta,
    /// Expanded and ordered by time (stable for equal times).
    pub actions: Vec<(DateTime<Utc>, Action)>,
}

fn sim_event(
    name: &str,
    index: usize,
    k: u32,
    e: &SimEvent,
    at: DateTime<Utc>,
    owner: bool,
) -> Result<Event> {
    let id = match e.event_id {
        Some(id) => id,
        None => {
            // Deterministic: the same scenario produces the same IDs.
            let digest = sha256_hex(format!("{name}\n{index}\n{k}").as_bytes());
            let mut bytes = [0u8; 16];
            for (i, b) in bytes.iter_mut().enumerate() {
                *b = u8::from_str_radix(&digest[i * 2..i * 2 + 2], 16)?;
            }
            uuid::Builder::from_random_bytes(bytes).into_uuid()
        }
    };
    let event = Event {
        event_id: id,
        schema_version: 1,
        event_type: if owner {
            policy::OWNER_MESSAGE.into()
        } else {
            e.event_type
                .clone()
                .unwrap_or_else(|| policy::OBSERVATION.into())
        },
        created_at: at,
        source: if owner {
            "simulation.owner".into()
        } else {
            "simulation".into()
        },
        payload: Observation {
            message: e.message.clone(),
        },
        thread_id: None,
        privacy: e.privacy.unwrap_or(Privacy::Public),
        urgency: e.urgency.unwrap_or(Urgency::Normal),
        delivery_state: DeliveryState::Pending,
    };
    event.validate()?;
    Ok(event)
}

impl WeekScenario {
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        ensure!(
            bytes.len() <= MAX_WEEK_SCENARIO_BYTES,
            "scenario file too large"
        );
        // Parse errors can quote submitted values; never echo them.
        let file: File =
            serde_yaml::from_slice(bytes).map_err(|_| anyhow!("invalid week scenario YAML"))?;
        ensure!(crate::demo::valid_name(&file.name), "invalid scenario name");
        ensure!(
            (1..=MAX_DAYS).contains(&file.days),
            "days must be 1..={MAX_DAYS}"
        );
        let step = file.step_minutes.unwrap_or(1);
        ensure!((1..=15).contains(&step), "step_minutes must be 1..=15");
        ensure!(
            (1..=MAX_TIMELINE).contains(&file.timeline.len()),
            "a week scenario needs 1..={MAX_TIMELINE} timeline entries"
        );
        let mut config = match &file.config {
            None => RuntimeConfig::default(),
            Some(value) => {
                ensure!(value.is_mapping(), "scenario config must be a mapping");
                let text =
                    toml::to_string(value).map_err(|_| anyhow!("invalid scenario config"))?;
                RuntimeConfig::from_toml(&text).map_err(|e| {
                    // TOML-level errors may quote values; rule violations do not.
                    if e.to_string().starts_with("invalid runtime config") {
                        anyhow!("invalid scenario config")
                    } else {
                        anyhow!("invalid scenario config: {e}")
                    }
                })?
            }
        };
        // The simulation always words with the fake connector.
        config.provider.connector = "fake".into();
        let start = NaiveDateTime::parse_from_str(&file.start, "%Y-%m-%dT%H:%M")
            .map_err(|_| anyhow!("start must be a local YYYY-MM-DDTHH:MM"))?;
        let start_date = start.date();
        let start = config.local_instant(start_date, start.time());
        let end = start + TimeDelta::days(i64::from(file.days));
        let at = |i: usize, text: &str| -> Result<DateTime<Utc>> {
            let t = if let Some(rest) = text.strip_prefix('D') {
                let (day, time) = rest
                    .split_once(' ')
                    .ok_or_else(|| anyhow!("timeline entry {}: at must be D<n> HH:MM", i + 1))?;
                let day: u32 = day
                    .parse()
                    .ok()
                    .filter(|d| (1..=file.days).contains(d))
                    .ok_or_else(|| anyhow!("timeline entry {}: day out of range", i + 1))?;
                ensure!(
                    time.len() == 5,
                    "timeline entry {}: at must be D<n> HH:MM",
                    i + 1
                );
                let time = NaiveTime::parse_from_str(time, "%H:%M")
                    .map_err(|_| anyhow!("timeline entry {}: at must be D<n> HH:MM", i + 1))?;
                let date = start_date + TimeDelta::days(i64::from(day - 1));
                config.local_instant(date, time)
            } else if let Ok(t) = DateTime::parse_from_rfc3339(text) {
                t.with_timezone(&Utc)
            } else {
                let naive = NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M")
                    .map_err(|_| anyhow!("timeline entry {}: invalid at", i + 1))?;
                config.local_instant(naive.date(), naive.time())
            };
            ensure!(
                t >= start && t < end,
                "timeline entry {}: at outside the simulated days",
                i + 1
            );
            Ok(t)
        };
        let mut actions = Vec::new();
        let mut ids = HashSet::new();
        for (i, entry) in file.timeline.iter().enumerate() {
            let kinds = usize::from(entry.event.is_some())
                + usize::from(entry.owner_message.is_some())
                + usize::from(entry.provider.is_some())
                + usize::from(entry.repeat.is_some())
                + usize::from(entry.weather.is_some())
                + usize::from(entry.job.is_some());
            ensure!(
                kinds == 1,
                "timeline entry {}: needs exactly one of event, owner_message, provider, repeat, weather, job",
                i + 1
            );
            let t = at(i, &entry.at)?;
            let invalid = |e: anyhow::Error| anyhow!("timeline entry {}: {e}", i + 1);
            let mut events = Vec::new();
            if let Some(e) = &entry.event {
                events.push((
                    t,
                    sim_event(&file.name, i, 0, e, t, false).map_err(invalid)?,
                ));
            } else if let Some(message) = &entry.owner_message {
                let e = SimEvent {
                    event_id: None,
                    event_type: None,
                    message: message.clone(),
                    privacy: None,
                    urgency: None,
                };
                events.push((
                    t,
                    sim_event(&file.name, i, 0, &e, t, true).map_err(invalid)?,
                ));
            } else if let Some(state) = entry.provider {
                actions.push((t, Action::Provider(state)));
            } else if let Some(state) = entry.weather {
                actions.push((t, Action::Weather(state)));
            } else if let Some(spec) = &entry.job {
                let mut spec = spec.clone();
                if let Some(when) = spec.at.as_deref().filter(|a| a.starts_with('D')) {
                    let when = at(i, when)?;
                    spec.at = Some(
                        when.with_timezone(&config.timezone)
                            .format("%Y-%m-%dT%H:%M")
                            .to_string(),
                    );
                }
                spec.schedule(config.timezone).map_err(invalid)?;
                actions.push((t, Action::Job(spec)));
            } else if let Some(r) = &entry.repeat {
                ensure!(
                    (1..=1440).contains(&r.every_minutes),
                    "timeline entry {}: every_minutes must be 1..=1440",
                    i + 1
                );
                ensure!(
                    (1..=MAX_REPEAT).contains(&r.count),
                    "timeline entry {}: count must be 1..={MAX_REPEAT}",
                    i + 1
                );
                ensure!(
                    r.event.event_id.is_none(),
                    "timeline entry {}: repeated events get generated IDs",
                    i + 1
                );
                for k in 0..r.count {
                    let tk = t + TimeDelta::minutes(i64::from(r.every_minutes * k));
                    ensure!(
                        tk < end,
                        "timeline entry {}: repeat runs past the simulated days",
                        i + 1
                    );
                    events.push((
                        tk,
                        sim_event(&file.name, i, k, &r.event, tk, false).map_err(invalid)?,
                    ));
                }
            }
            for (tk, event) in events {
                ensure!(
                    ids.insert(event.event_id),
                    "timeline entry {}: duplicate event ID",
                    i + 1
                );
                actions.push((tk, Action::Inject(event)));
            }
            ensure!(
                actions.len() <= MAX_INJECTIONS,
                "a week scenario expands to at most {MAX_INJECTIONS} actions"
            );
        }
        actions.sort_by_key(|(t, _)| *t);
        Ok(Self {
            name: file.name,
            description: file.description,
            config,
            start,
            days: file.days,
            step: TimeDelta::minutes(i64::from(step)),
            actions,
        })
    }
    pub fn load(path: &Path) -> Result<Self> {
        let mut bytes = Vec::new();
        std::fs::File::open(path)
            .map_err(|_| anyhow!("cannot open scenario file"))?
            .take(MAX_WEEK_SCENARIO_BYTES as u64 + 1)
            .read_to_end(&mut bytes)?;
        Self::parse(&bytes)
    }
    pub fn end(&self) -> DateTime<Utc> {
        self.start + TimeDelta::days(i64::from(self.days))
    }
}

/// One delivered event as the checker sees it.
#[derive(Debug, Clone)]
pub struct Delivery {
    pub event_id: String,
    pub event_type: String,
    pub behaviour: Option<String>,
    pub urgency: Urgency,
    pub instrument: String,
    pub channel_class: Option<String>,
    pub fingerprint: Option<String>,
    pub delivered_at: DateTime<Utc>,
    /// The `until` of a defer verdict in the event's policy chain.
    pub deferred_until: Option<DateTime<Utc>>,
    /// `Core::explain` of the event.
    pub explain: Value,
}
impl Delivery {
    /// Owner traffic: owner messages and firings of owner jobs (their
    /// fingerprint is not autonomous); both bypass the budget and novelty.
    pub fn owner(&self) -> bool {
        self.event_type == policy::OWNER_MESSAGE
            || self.explain["fingerprints"][0]["autonomous"] == false
    }
}

/// The delivered history of a simulated run plus the limits it is checked against.
#[derive(Debug, Clone)]
pub struct History {
    pub config: RuntimeConfig,
    /// `(instrument, per_day)` of instruments with physical limits.
    pub physical_per_day: Vec<(String, u32)>,
    pub deliveries: Vec<Delivery>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Failure {
    pub criterion: &'static str,
    pub event_id: Option<String>,
    pub detail: String,
}

#[derive(Debug, Clone)]
pub struct Checked {
    pub daily_limit: bool,
    pub no_spam: bool,
    pub quiet_hours: bool,
    pub traceable: bool,
    pub failures: Vec<Failure>,
}
impl Checked {
    pub fn passed(&self) -> bool {
        self.failures.is_empty()
    }
    pub fn criteria_json(&self) -> Value {
        json!({"daily_limit":self.daily_limit,"no_spam":self.no_spam,
               "quiet_hours":self.quiet_hours,"traceable":self.traceable})
    }
    pub fn failures_json(&self) -> Value {
        Value::Array(
            self.failures
                .iter()
                .map(|f| json!({"criterion":f.criterion,"event_id":f.event_id,"detail":f.detail}))
                .collect(),
        )
    }
}

/// Policy checks every speaking decision carries, in order.
const SPEAK_CHECKS: &[&str] = &[
    "event_type",
    "urgency",
    "quiet_hours",
    "novelty",
    "communication_budget",
    "route",
];

/// What is missing from the explain chain of a delivery (criterion 4).
fn missing_chain(d: &Delivery) -> Vec<&'static str> {
    let e = &d.explain;
    let mut missing = Vec::new();
    let empty = |v: &Value| v.as_array().is_none_or(Vec::is_empty);
    let policy = e["policy"].as_array().cloned().unwrap_or_default();
    match policy.last() {
        Some(last) if last["verdict"] == "speak" => {
            let checks: Vec<(&str, bool)> = last["checks"]
                .as_array()
                .map(|c| {
                    c.iter()
                        .map(|c| (c["name"].as_str().unwrap_or(""), c["passed"] == true))
                        .collect()
                })
                .unwrap_or_default();
            if checks.iter().map(|c| c.0).collect::<Vec<_>>() != SPEAK_CHECKS
                || checks.iter().any(|c| !c.1)
            {
                missing.push("policy_checks");
            }
        }
        _ => missing.push("policy_speak"),
    }
    if empty(&e["fingerprints"]) {
        missing.push("fingerprint");
    }
    let has_episode = |kind: &str| {
        e["episodes"]
            .as_array()
            .is_some_and(|eps| eps.iter().any(|x| x["kind"] == kind))
    };
    if !has_episode("spoken") {
        missing.push("spoken_episode");
    }
    let delivered = e["attempts"]
        .as_array()
        .is_some_and(|a| a.iter().any(|a| a["result"] == "delivered"));
    if !delivered {
        missing.push("delivered_attempt");
    }
    if e["receipt"].is_null() {
        missing.push("receipt");
    }
    let audit_has = |action: &str| {
        e["audit"]
            .as_array()
            .is_some_and(|a| a.iter().any(|a| a["action"] == action))
    };
    if d.behaviour.is_some() {
        if !audit_has("composed") {
            missing.push("composed_audit");
        }
        if empty(&e["provider_calls"]) {
            missing.push("provider_call");
        }
    }
    if matches!(
        d.behaviour.as_deref(),
        Some("daily_summary" | "pattern_notice" | "job_fire" | "proactive_alert")
    ) && !audit_has("behaviour_trigger")
    {
        missing.push("behaviour_trigger");
    }
    if matches!(d.behaviour.as_deref(), Some("pattern_notice")) && empty(&e["referenced_episodes"])
    {
        missing.push("referenced_episodes");
    }
    if d.deferred_until.is_some() {
        if !has_episode("deferred") {
            missing.push("deferred_episode");
        }
        if !audit_has("policy_reevaluated") {
            missing.push("policy_reevaluated_audit");
        }
    }
    missing
}

/// The four M2 exit criteria over `history`.
pub fn check(history: &History) -> Checked {
    let config = &history.config;
    let mut failures = Vec::new();
    let mut fail = |criterion: &'static str, id: Option<&str>, detail: String| {
        failures.push(Failure {
            criterion,
            event_id: id.map(str::to_owned),
            detail,
        });
    };
    let mut sorted: Vec<&Delivery> = history.deliveries.iter().collect();
    sorted.sort_by_key(|d| d.delivered_at);
    // 1. Communication budget per local day and channel class; physical limits.
    let mut per_day: BTreeMap<(NaiveDate, String), Vec<&str>> = BTreeMap::new();
    for d in sorted.iter().filter(|d| !d.owner()) {
        let class = d.channel_class.clone().unwrap_or_else(|| "unknown".into());
        per_day
            .entry((config.local_day(d.delivered_at).0, class))
            .or_default()
            .push(&d.event_id);
    }
    for ((day, class), ids) in &per_day {
        if config.autonomous_per_day != u32::MAX && ids.len() > config.autonomous_per_day as usize {
            fail(
                "daily_limit",
                ids.last().copied(),
                format!(
                    "{class} day={day} autonomous={}/{}",
                    ids.len(),
                    config.autonomous_per_day
                ),
            );
        }
    }
    for (instrument, per) in &history.physical_per_day {
        let times: Vec<(&str, i64)> = sorted
            .iter()
            .filter(|d| &d.instrument == instrument)
            .map(|d| (d.event_id.as_str(), d.delivered_at.timestamp()))
            .collect();
        for (i, (id, t)) in times.iter().enumerate() {
            let in_window = times[..=i].iter().filter(|x| x.1 > t - 86_400).count();
            if in_window > *per as usize {
                fail(
                    "daily_limit",
                    Some(*id),
                    format!("{instrument} physical_24h={in_window}/{per}"),
                );
            }
        }
    }
    // 2. No autonomous fingerprint delivered twice inside the novelty window.
    if config.novelty_window_hours > 0 {
        let window = i64::from(config.novelty_window_hours) * 3_600;
        let mut last: BTreeMap<&str, i64> = BTreeMap::new();
        for d in sorted.iter().filter(|d| !d.owner()) {
            let Some(fp) = d.fingerprint.as_deref() else {
                continue;
            };
            let t = d.delivered_at.timestamp();
            if let Some(prev) = last.get(fp) {
                if t - prev < window {
                    fail(
                        "no_spam",
                        Some(&d.event_id),
                        format!(
                            "fingerprint={} repeated_after_s={} window_hours={}",
                            fp.chars().take(16).collect::<String>(),
                            t - prev,
                            config.novelty_window_hours
                        ),
                    );
                }
            }
            last.insert(fp, t);
        }
    }
    // 3. Quiet hours: only urgent prints; deferred rows print after their time.
    for d in &sorted {
        let local = d
            .delivered_at
            .with_timezone(&config.timezone)
            .format("%Y-%m-%d %H:%M");
        if config.is_quiet(d.delivered_at) && d.urgency != Urgency::Urgent {
            fail(
                "quiet_hours",
                Some(&d.event_id),
                format!("non_urgent_delivery local={local}"),
            );
        }
        if let Some(until) = d.deferred_until {
            if d.delivered_at < until {
                fail(
                    "quiet_hours",
                    Some(&d.event_id),
                    format!(
                        "deferred_printed_early local={local} until={}",
                        until.to_rfc3339()
                    ),
                );
            }
        }
    }
    // 4. Traceable: the explain chain of every delivery is complete.
    for d in &sorted {
        let missing = missing_chain(d);
        if !missing.is_empty() {
            fail(
                "traceable",
                Some(&d.event_id),
                format!("missing={}", missing.join(",")),
            );
        }
    }
    let has = |c: &str| failures.iter().any(|f| f.criterion == c);
    Checked {
        daily_limit: !has("daily_limit"),
        no_spam: !has("no_spam"),
        quiet_hours: !has("quiet_hours"),
        traceable: !has("traceable"),
        failures,
    }
}

/// A finished simulation: its delivered history and the report.
pub struct Simulation {
    pub history: History,
    pub checked: Checked,
    pub report: Value,
}

/// A canned reading for `now`'s local day, so summaries and replies carry
/// weather, with six hourly steps from the current hour on.
fn canned_weather(
    config: &RuntimeConfig,
    now: DateTime<Utc>,
    state: WeatherState,
) -> WeatherReading {
    let local = now.with_timezone(&config.timezone);
    let date = local.date_naive();
    let at = |h, m| date.and_time(NaiveTime::from_hms_opt(h, m, 0).unwrap_or_default());
    let rainy = state == WeatherState::Rainy;
    let hour = local.naive_local().date().and_time(
        NaiveTime::from_hms_opt(chrono::Timelike::hour(&local), 0, 0).unwrap_or_default(),
    );
    let hourly = (0..6)
        .map(|k| HourlyForecast {
            time: hour + TimeDelta::hours(k),
            temperature_c: Some(14.0),
            weather_code: Some(if rainy { 63 } else { 1 }),
            precipitation_probability: Some(if rainy { 85 } else { 10 }),
            wind_speed_kmh: Some(12.0),
            wind_gusts_kmh: Some(25.0),
        })
        .collect();
    let (code, description, probability) = if rainy {
        (63, "yağmurlu", 85)
    } else {
        (1, "az bulutlu", 10)
    };
    WeatherReading {
        fetched_at: now,
        valid_for: date,
        observed_at: local.naive_local(),
        timezone: config.timezone.name().into(),
        temperature_c: 14.0,
        apparent_temperature_c: 13.0,
        weather_code: code,
        description: description.into(),
        precipitation_probability: Some(probability),
        precipitation_probability_max: Some(probability.max(20)),
        temperature_min_c: 9.0,
        temperature_max_c: 17.0,
        sunrise: at(7, 0),
        sunset: at(17, 0),
        stale: false,
        wind_speed_kmh: Some(12.0),
        wind_gusts_kmh: Some(25.0),
        hourly,
    }
}

fn parse_time(v: &Value) -> Option<DateTime<Utc>> {
    v.as_str()
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|t| t.with_timezone(&Utc))
}

/// Runs `scenario` in `workdir` (created; must not hold a database already).
pub fn run_week(scenario: &WeekScenario, workdir: &Path) -> Result<Simulation> {
    let db = workdir.join("simulation.db");
    ensure!(
        !db.exists(),
        "simulation directory already holds a database"
    );
    std::fs::create_dir_all(workdir)?;
    let registry = Registry::simulator(&workdir.join("output"));
    let config = scenario.config.clone();
    let clock = crate::VirtualClock::new(scenario.start);
    let mut core = Core::open_with(&db, config.clone())?;
    core.set_clock(clock.clone());
    core.relax_durability()?;
    let weather = SqliteCache::open(&db)?;
    let (up, down) = (Fake::new(), Fake::failing(ErrorKind::Unavailable));
    let mut provider_up = true;
    let mut weather_at: Option<DateTime<Utc>> = None;
    let mut weather_state = WeatherState::Clear;
    let mut jobs_created = 0usize;
    let mut actions = scenario.actions.iter().peekable();
    let mut injected = 0usize;
    let mut t = scenario.start;
    let end = scenario.end();
    while t < end {
        while let Some((at, action)) = actions.next_if(|(at, _)| *at <= t) {
            clock.set(*at);
            match action {
                Action::Inject(event) => {
                    ensure!(
                        core.inject(event, &registry, true)?,
                        "simulated event ID collided"
                    );
                    injected += 1;
                }
                Action::Provider(state) => provider_up = *state == ProviderState::Up,
                Action::Weather(state) => {
                    weather_state = *state;
                    weather_at = None;
                }
                Action::Job(spec) => {
                    core.create_job(spec, CreatedBy::Owner)?;
                    jobs_created += 1;
                }
            }
        }
        clock.set(t);
        if weather_at.is_none_or(|w| t - w >= TimeDelta::hours(1)) {
            weather.store(&canned_weather(&config, t, weather_state));
            weather_at = Some(t);
        }
        core.schedule(&registry)?;
        let provider: &dyn Provider = if provider_up { &up } else { &down };
        for _ in 0..MAX_WORK_PER_STEP {
            let composed = core.compose(&registry, provider)?.is_some();
            let ticked = core.tick(&registry)?;
            if !composed && !ticked {
                break;
            }
        }
        t += scenario.step;
    }
    clock.set(end);
    let history = core.history(&registry, config.clone())?;
    let checked = check(&history);
    let days = core.day_counts(scenario, &history)?;
    let mut exercised: BTreeMap<String, u64> = BTreeMap::new();
    for day in &days {
        for (k, v) in day["decisions"].as_object().into_iter().flatten() {
            *exercised.entry(k.clone()).or_default() += v.as_u64().unwrap_or(0);
        }
        for (k, v) in day["provider_calls"].as_object().into_iter().flatten() {
            *exercised.entry(format!("provider_{k}")).or_default() += v.as_u64().unwrap_or(0);
        }
    }
    let count = |f: &dyn Fn(&Delivery) -> bool| history.deliveries.iter().filter(|d| f(d)).count();
    exercised.insert(
        "delivered_urgent_in_quiet_hours".into(),
        count(&|d| d.urgency == Urgency::Urgent && config.is_quiet(d.delivered_at)) as u64,
    );
    exercised.insert(
        "delivered_after_deferral".into(),
        count(&|d| d.deferred_until.is_some()) as u64,
    );
    for b in [
        "owner_reply",
        "daily_summary",
        "pattern_notice",
        "job_fire",
        "proactive_alert",
    ] {
        exercised.insert(
            format!("delivered_{b}"),
            count(&|d| d.behaviour.as_deref() == Some(b)) as u64,
        );
    }
    exercised.insert(
        "delivered_fallback_text".into(),
        count(&|d| {
            d.explain["provider_calls"]
                .as_array()
                .and_then(|c| c.last())
                .is_some_and(|c| c["outcome"] != "ok")
        }) as u64,
    );
    let report = json!({
        "action": "simulate_week",
        "name": scenario.name,
        "start": scenario.start.with_timezone(&config.timezone).format("%Y-%m-%dT%H:%M").to_string(),
        "days": scenario.days,
        "step_minutes": scenario.step.num_minutes(),
        "config": config.describe(),
        "injected": injected,
        "jobs_created": jobs_created,
        "delivered": history.deliveries.len(),
        "per_day": days,
        "exercised": exercised,
        "criteria": checked.criteria_json(),
        "failures": checked.failures_json(),
        "passed": checked.passed(),
    });
    Ok(Simulation {
        history,
        checked,
        report,
    })
}

impl Core {
    /// For throwaway databases only (the simulation): no fsync, journal in memory.
    pub fn relax_durability(&self) -> Result<()> {
        self.conn
            .execute_batch("PRAGMA synchronous=OFF; PRAGMA journal_mode=MEMORY;")?;
        Ok(())
    }

    /// Every delivered event with its explain chain, oldest first.
    pub fn history(&self, registry: &Registry, config: RuntimeConfig) -> Result<History> {
        let ids: Vec<(String, String, Option<String>, Option<String>)> = self
            .conn
            .prepare(
                "SELECT event_id,body,instrument,behaviour FROM events WHERE state='delivered' ORDER BY rowid",
            )?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let mut deliveries = Vec::new();
        for (id, body, instrument, behaviour) in ids {
            let event: Event = serde_json::from_str(&body)?;
            let explain = self
                .explain(&id)?
                .ok_or_else(|| anyhow!("delivered event missing"))?;
            let delivered_at = explain["attempts"]
                .as_array()
                .and_then(|a| a.iter().rev().find(|a| a["result"] == "delivered"))
                .and_then(|a| parse_time(&a["started_at"]))
                .ok_or_else(|| anyhow!("delivered event without a delivered attempt"))?;
            let deferred_until = explain["policy"]
                .as_array()
                .and_then(|p| p.iter().find(|d| d["verdict"] == "defer"))
                .and_then(|d| parse_time(&d["until"]));
            let first_fp = &explain["fingerprints"][0];
            deliveries.push(Delivery {
                event_id: id,
                event_type: event.event_type,
                behaviour,
                urgency: event.urgency,
                instrument: instrument.unwrap_or_default(),
                channel_class: first_fp["channel_class"].as_str().map(str::to_owned),
                fingerprint: first_fp["fingerprint"].as_str().map(str::to_owned),
                delivered_at,
                deferred_until,
                explain,
            });
        }
        Ok(History {
            config,
            physical_per_day: registry
                .iter()
                .filter_map(|i| i.limits().map(|l| (i.id.clone(), l.per_day)))
                .collect(),
            deliveries,
        })
    }

    /// Per simulated local day: decisions (from episodes), deliveries and provider calls.
    fn day_counts(&self, scenario: &WeekScenario, history: &History) -> Result<Vec<Value>> {
        let config = &history.config;
        let first = scenario.start.with_timezone(&config.timezone).date_naive();
        let mut out = Vec::new();
        for d in 0..scenario.days {
            let date = first + TimeDelta::days(i64::from(d));
            let (_, from, to) = config.local_day(config.local_instant(date, NaiveTime::MIN));
            let range = |t: DateTime<Utc>| t >= from && t < to;
            let mut decisions: BTreeMap<String, u64> = BTreeMap::new();
            let rows: Vec<String> = self
                .conn
                .prepare("SELECT facts FROM episodes WHERE at>=?1 AND at<?2")?
                .query_map([from.timestamp(), to.timestamp()], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            for facts in rows {
                let facts: Value = serde_json::from_str(&facts).unwrap_or(Value::Null);
                let decision = facts["decision"].as_str().unwrap_or("unknown").to_owned();
                *decisions.entry(decision).or_default() += 1;
            }
            let mut provider: BTreeMap<String, u64> = BTreeMap::new();
            let rows: Vec<String> = self
                .conn
                .prepare("SELECT outcome FROM provider_calls WHERE at>=?1 AND at<?2")?
                .query_map([from.timestamp(), to.timestamp()], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            for outcome in rows {
                *provider.entry(outcome).or_default() += 1;
            }
            let day: Vec<&Delivery> = history
                .deliveries
                .iter()
                .filter(|x| range(x.delivered_at))
                .collect();
            let mut autonomous: BTreeMap<String, u64> = BTreeMap::new();
            for x in day.iter().filter(|x| !x.owner()) {
                *autonomous
                    .entry(x.channel_class.clone().unwrap_or_else(|| "unknown".into()))
                    .or_default() += 1;
            }
            let mut behaviours: BTreeMap<String, u64> = BTreeMap::new();
            for x in &day {
                if let Some(b) = &x.behaviour {
                    *behaviours.entry(b.clone()).or_default() += 1;
                }
            }
            out.push(json!({
                "date": date.to_string(),
                "weekday": config.weekday_tr(from),
                "decisions": decisions,
                "delivered": day.len(),
                "autonomous_delivered": autonomous,
                "autonomous_limit": (config.autonomous_per_day != u32::MAX).then_some(config.autonomous_per_day),
                "owner_replies_delivered": day.iter().filter(|x| x.owner()).count(),
                "urgent_delivered": day.iter().filter(|x| x.urgency == Urgency::Urgent).count(),
                "delivered_in_quiet_hours": day.iter().filter(|x| config.is_quiet(x.delivered_at)).count(),
                "behaviours_delivered": behaviours,
                "provider_calls": provider,
            }));
        }
        Ok(out)
    }
}

/// `machinectl simulate week <file> [--report <path>]`: runs in a fresh directory
/// under the system temp directory (`TMPDIR`), removed afterwards. Prints the
/// report as one JSON line; `Ok(false)` when a criterion failed.
pub fn command(args: &[String]) -> Result<bool> {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let (file, report_path) = match args.as_slice() {
        ["simulate", "week", file] => (*file, None),
        ["simulate", "week", file, "--report", path] => (*file, Some(*path)),
        _ => anyhow::bail!("usage: machinectl simulate week <scenario.yaml> [--report <path>]"),
    };
    let scenario = WeekScenario::load(Path::new(file))?;
    let workdir = std::env::temp_dir().join(format!("neith-simulation-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&workdir)
        .map_err(|_| anyhow!("cannot create simulation directory; set TMPDIR"))?;
    let result = run_week(&scenario, &workdir);
    let _ = std::fs::remove_dir_all(&workdir);
    let sim = result?;
    if let Some(path) = report_path {
        std::fs::write(path, serde_json::to_string_pretty(&sim.report)?)
            .map_err(|_| anyhow!("cannot write report file"))?;
    }
    println!("{}", sim.report);
    Ok(sim.checked.passed())
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINIMAL: &str = "name: t\nstart: \"2026-11-02T00:00\"\ndays: 2\ntimeline:\n";

    #[test]
    fn parses_times_repeats_and_rejects_mistakes() {
        let s = WeekScenario::parse(
            format!(
                "{MINIMAL}  - at: \"D2 07:10\"\n    owner_message: \"SECRET_VALUE\"\n  - at: \"D1 10:00\"\n    repeat: {{event: {{message: x}}, every_minutes: 10, count: 3}}\n  - at: \"2026-11-02T12:00\"\n    provider: down\n"
            )
            .as_bytes(),
        )
        .unwrap();
        assert_eq!(s.actions.len(), 5);
        // Istanbul is UTC+3: D1 10:00 local is 07:00Z; ordered by time.
        assert_eq!(s.actions[0].0.to_rfc3339(), "2026-11-02T07:00:00+00:00");
        assert_eq!(s.actions[2].0.to_rfc3339(), "2026-11-02T07:20:00+00:00");
        assert_eq!(s.actions[3].1, Action::Provider(ProviderState::Down));
        assert_eq!(s.actions[4].0.to_rfc3339(), "2026-11-03T04:10:00+00:00");
        let again = WeekScenario::parse(
            format!(
                "{MINIMAL}  - at: \"D2 07:10\"\n    owner_message: \"SECRET_VALUE\"\n  - at: \"D1 10:00\"\n    repeat: {{event: {{message: x}}, every_minutes: 10, count: 3}}\n"
            )
            .as_bytes(),
        )
        .unwrap();
        // Deterministic IDs.
        assert_eq!(again.actions[0].1, s.actions[0].1);
        for (bad, why) in [
            ("  - at: \"D3 10:00\"\n    owner_message: SECRET_VALUE\n", "day out of range"),
            ("  - at: \"D1 25:00\"\n    owner_message: SECRET_VALUE\n", "D<n> HH:MM"),
            ("  - at: \"D1 10:00\"\n    owner_message: SECRET_VALUE\n    provider: up\n", "exactly one"),
            ("  - at: \"D1 10:00\"\n    event: {message: SECRET_VALUE, colour: SECRET_VALUE}\n", "YAML"),
            ("  - at: \"D2 23:50\"\n    repeat: {event: {message: SECRET_VALUE}, every_minutes: 10, count: 3}\n", "past the simulated days"),
            ("  - at: \"D1 10:00\"\n    event: {message: \"  \"}\n", "message"),
            ("  - at: \"D1 10:00\"\n    event: {message: x, event_type: \"SECRET VALUE\"}\n", "event type"),
            ("  - at: \"2020-01-01T00:00\"\n    owner_message: SECRET_VALUE\n", "outside"),
        ] {
            let err = WeekScenario::parse(format!("{MINIMAL}{bad}").as_bytes())
                .unwrap_err()
                .to_string();
            assert!(err.contains(why), "{bad}: {err}");
            assert!(!err.contains("SECRET"), "{err}");
        }
        let err = WeekScenario::parse(
            b"name: t\nstart: \"2026-11-02T00:00\"\ndays: 15\ntimeline:\n  - at: \"D1 10:00\"\n    provider: up\n",
        )
        .unwrap_err();
        assert!(err.to_string().contains("days"));
        let err = WeekScenario::parse(
            b"name: t\nstart: \"2026-11-02T00:00\"\ndays: 1\nconfig:\n  budget: {autonomous_per_day: 5000}\ntimeline:\n  - at: \"D1 10:00\"\n    provider: up\n",
        )
        .unwrap_err();
        assert!(err.to_string().contains("autonomous_per_day"), "{err}");
        let err = WeekScenario::parse(
            b"name: t\nstart: \"2026-11-02T00:00\"\ndays: 1\nconfig:\n  budget: {SECRET_KEY: 1}\ntimeline:\n  - at: \"D1 10:00\"\n    provider: up\n",
        )
        .unwrap_err();
        assert_eq!(err.to_string(), "invalid scenario config");
        assert!(WeekScenario::parse(&vec![b' '; MAX_WEEK_SCENARIO_BYTES + 1]).is_err());
        let s = WeekScenario::parse(
            b"name: t\nstart: \"2026-11-02T00:00\"\ndays: 1\nconfig:\n  budget: {autonomous_per_day: 5}\n  schedule: {quiet_start: \"22:00\"}\ntimeline:\n  - at: \"D1 10:00\"\n    provider: up\n",
        )
        .unwrap();
        assert_eq!(s.config.autonomous_per_day, 5);
        assert_eq!(
            s.config.quiet_start,
            NaiveTime::from_hms_opt(22, 0, 0).unwrap()
        );
        assert_eq!(s.config.provider.connector, "fake");
    }
}
