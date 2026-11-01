//! Jobs and reminders (capabilities batch 1, interface 2, ADR 016).
//!
//! A job is a one-shot reminder (`at`), a recurring job (`cron`, five fields,
//! local time zone) or a model check. Optional `lead` durations fire their own
//! reminders before each occurrence. The scheduler step ([`run_due`], called
//! from `Core::schedule`) fires every due job once: it records an internal
//! `job.fire` event that goes through policy (quiet hours, novelty, budgets)
//! and is then worded by the model in the compose step. A job that was due
//! while the worker was down fires once, flagged `late`, when the newest missed
//! instant is at most 12 h old; older ones are skipped (`missed`).
//!
//! *When* is deterministic and recorded (`behaviour_trigger` audit row, the
//! job's `thread_id` link); titles and notes are private text and never reach
//! logs, audit or `explain`.
use crate::{audit, policy, record_event, Core, Registry, RuntimeConfig, DAY, HOUR};
use anyhow::{anyhow, bail, ensure, Result};
use chrono::{DateTime, Datelike, NaiveDate, NaiveDateTime, NaiveTime, TimeDelta, TimeZone, Utc};
use chrono_tz::Tz;
use neith_contracts::*;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;

/// A missed instant older than this is skipped instead of fired late.
pub const MISSED_AFTER_S: i64 = 12 * HOUR;
/// A fire this much after its instant is flagged `late`.
pub const LATE_GRACE_S: i64 = 300;
/// Longest title and note, in characters.
pub const MAX_TITLE_CHARS: usize = 200;
pub const MAX_NOTE_CHARS: usize = 500;
/// At most this many lead reminders per job, each at most `MAX_LEAD_DAYS`.
pub const MAX_LEADS: usize = 4;
pub const MAX_LEAD_DAYS: i64 = 31;
/// Active jobs in total, and of them created by the model.
pub const MAX_ACTIVE: i64 = 500;
pub const MAX_ACTIVE_MODEL: i64 = 50;
/// How far ahead a job's first run may lie.
const MAX_AHEAD_DAYS: i64 = 3_660;
/// Fires collapsed into one late fire, at most (bounds the catch-up loop).
const MAX_COLLAPSE: usize = 5_000;

macro_rules! str_enum {
    ($(#[$m:meta])* $name:ident { $($variant:ident = $text:literal),+ $(,)? }) => {
        $(#[$m])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
        #[serde(rename_all = "lowercase")]
        pub enum $name { $($variant),+ }
        impl $name {
            pub fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $text),+ }
            }
            pub fn parse(text: &str) -> Option<Self> {
                match text { $($text => Some(Self::$variant),)+ _ => None }
            }
        }
    };
}
str_enum!(
    /// `reminder` (one-shot `at`), `recurring` (`cron`) or `check` (either).
    JobKind { Reminder = "reminder", Recurring = "recurring", Check = "check" }
);
str_enum!(
    /// Who created a job: owner jobs are owner traffic (no autonomous budget).
    CreatedBy { Owner = "owner", Model = "model", Config = "config" }
);
str_enum!(JobState { Active = "active", Done = "done", Cancelled = "cancelled", Missed = "missed" });
str_enum!(
    /// Where a firing should speak; a hint the channel resolution may override
    /// when the instrument class is not configured.
    ChannelHint { Print = "print", Call = "call", Any = "any" }
);
str_enum!(JobUrgency { Normal = "normal", Urgent = "urgent" });
impl Default for ChannelHint {
    fn default() -> Self {
        Self::Any
    }
}
impl Default for JobUrgency {
    fn default() -> Self {
        Self::Normal
    }
}

/// A job spec (interface 2). Exactly one of `at` (local ISO date-time, or
/// RFC 3339 with an offset) and `cron` (five fields, local time zone).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobSpec {
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cron: Option<String>,
    /// ISO 8601 durations (`P1D`, `PT1H`, `P1DT2H30M`, `P1W`) before each occurrence.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lead: Vec<String>,
    #[serde(default)]
    pub channel_hint: ChannelHint,
    #[serde(default)]
    pub urgency: JobUrgency,
    /// Private text for the wording; never logged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Defaults to `reminder` for `at` and `recurring` for `cron`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<JobKind>,
}
impl JobSpec {
    /// A one-shot reminder at a local date-time (`YYYY-MM-DDTHH:MM`).
    pub fn at(title: impl Into<String>, at: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            at: Some(at.into()),
            cron: None,
            lead: Vec::new(),
            channel_hint: ChannelHint::Any,
            urgency: JobUrgency::Normal,
            note: None,
            kind: None,
        }
    }
    /// A recurring job on a five-field cron expression.
    pub fn cron(title: impl Into<String>, cron: impl Into<String>) -> Self {
        Self {
            at: None,
            cron: Some(cron.into()),
            ..Self::at(title, "")
        }
    }
    /// The kind this spec stores as.
    pub fn kind(&self) -> JobKind {
        self.kind.unwrap_or(if self.cron.is_some() {
            JobKind::Recurring
        } else {
            JobKind::Reminder
        })
    }
    /// Validates the spec and returns its schedule. Errors never quote values.
    pub fn schedule(&self, tz: Tz) -> Result<Schedule> {
        let title = self.title.trim();
        ensure!(
            !title.is_empty() && self.title.chars().count() <= MAX_TITLE_CHARS,
            "job title must be 1..={MAX_TITLE_CHARS} characters"
        );
        ensure!(
            !self.title.chars().any(char::is_control),
            "job title contains control characters"
        );
        if let Some(note) = &self.note {
            ensure!(
                note.chars().count() <= MAX_NOTE_CHARS,
                "job note must be at most {MAX_NOTE_CHARS} characters"
            );
            ensure!(
                !note.chars().any(|c| c.is_control() && c != '\n'),
                "job note contains control characters"
            );
        }
        let timing = match (&self.at, &self.cron) {
            (Some(at), None) => Timing::At(parse_at(at, tz)?),
            (None, Some(cron)) => Timing::Cron(Cron::parse(cron)?),
            _ => bail!("a job needs exactly one of at and cron"),
        };
        match (self.kind, &timing) {
            (Some(JobKind::Reminder), Timing::Cron(_)) => bail!("a reminder needs at, not cron"),
            (Some(JobKind::Recurring), Timing::At(_)) => bail!("a recurring job needs cron"),
            _ => {}
        }
        ensure!(
            self.lead.len() <= MAX_LEADS,
            "a job has at most {MAX_LEADS} leads"
        );
        let mut leads: Vec<Lead> = Vec::new();
        for text in &self.lead {
            let lead = Lead::parse(text)?;
            if !leads.contains(&lead) {
                leads.push(lead);
            }
        }
        Ok(Schedule { tz, timing, leads })
    }
}

/// `at` as a local date-time (`YYYY-MM-DDTHH:MM[:SS]`) or RFC 3339.
fn parse_at(text: &str, tz: Tz) -> Result<DateTime<Utc>> {
    if let Ok(t) = DateTime::parse_from_rfc3339(text) {
        return Ok(t.with_timezone(&Utc));
    }
    let naive = ["%Y-%m-%dT%H:%M", "%Y-%m-%dT%H:%M:%S", "%Y-%m-%d %H:%M"]
        .iter()
        .find_map(|f| NaiveDateTime::parse_from_str(text, f).ok())
        .ok_or_else(|| anyhow!("job at must be a local YYYY-MM-DDTHH:MM"))?;
    Ok(local_instant(tz, naive.date(), naive.time()))
}

/// The UTC instant of a local date and time, as `RuntimeConfig::local_instant`:
/// a time skipped by a DST gap moves forward one hour; an ambiguous time takes
/// the earlier instant.
pub fn local_instant(tz: Tz, date: NaiveDate, time: NaiveTime) -> DateTime<Utc> {
    let naive = date.and_time(time);
    tz.from_local_datetime(&naive)
        .earliest()
        .or_else(|| {
            tz.from_local_datetime(&(naive + TimeDelta::hours(1)))
                .earliest()
        })
        .map_or_else(|| Utc.from_utc_datetime(&naive), |t| t.with_timezone(&Utc))
}

/// A lead before an occurrence: calendar days (same local time) then a fixed
/// number of seconds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lead {
    pub text: String,
    pub days: i64,
    pub seconds: i64,
}
impl Lead {
    /// ISO 8601 duration `PnW`, `PnD`, `PTnHnMnS` and combinations; positive,
    /// at most `MAX_LEAD_DAYS`.
    pub fn parse(text: &str) -> Result<Self> {
        let invalid = || anyhow!("job lead must be an ISO 8601 duration such as P1D or PT1H");
        let upper = text.trim().to_ascii_uppercase();
        let rest = upper.strip_prefix('P').ok_or_else(invalid)?;
        let (date, time) = match rest.split_once('T') {
            Some((d, t)) => {
                ensure!(!t.is_empty(), invalid());
                (d, t)
            }
            None => (rest, ""),
        };
        let mut days = 0i64;
        let mut seconds = 0i64;
        let mut any = false;
        for (part, units) in [
            (date, &[('W', 7 * DAY), ('D', DAY)][..]),
            (time, &[('H', HOUR), ('M', 60), ('S', 1)][..]),
        ] {
            let mut number = String::new();
            let mut last = 0usize;
            for c in part.chars() {
                if c.is_ascii_digit() {
                    ensure!(number.len() < 6, invalid());
                    number.push(c);
                    continue;
                }
                let index = units
                    .iter()
                    .position(|(u, _)| *u == c)
                    .ok_or_else(invalid)?;
                ensure!(!number.is_empty() && index >= last, invalid());
                last = index + 1;
                let n: i64 = number.parse().map_err(|_| invalid())?;
                number.clear();
                any = true;
                match c {
                    'W' => days += 7 * n,
                    'D' => days += n,
                    _ => seconds += n * units[index].1,
                }
            }
            ensure!(number.is_empty(), invalid());
        }
        ensure!(any && days * DAY + seconds > 0, invalid());
        ensure!(
            days * DAY + seconds <= MAX_LEAD_DAYS * DAY,
            "job lead must be at most {MAX_LEAD_DAYS} days"
        );
        Ok(Self {
            text: upper,
            days,
            seconds,
        })
    }
    /// The instant this lead fires before `occurrence`.
    pub fn before(&self, tz: Tz, occurrence: DateTime<Utc>) -> DateTime<Utc> {
        let local = occurrence.with_timezone(&tz);
        let date = local.date_naive() - TimeDelta::days(self.days);
        local_instant(tz, date, local.time()) - TimeDelta::seconds(self.seconds)
    }
    /// Rough length, for the search start of cron leads.
    fn approx_seconds(&self) -> i64 {
        self.days * DAY + self.seconds
    }
    /// Turkish phrase for the time left ("1 gün", "2 saat 30 dakika").
    pub fn turkish(&self) -> String {
        let mut parts = Vec::new();
        let (weeks, days) = if self.days % 7 == 0 && self.days > 0 {
            (self.days / 7, 0)
        } else {
            (0, self.days)
        };
        let (h, m, s) = (
            self.seconds / HOUR,
            self.seconds % HOUR / 60,
            self.seconds % 60,
        );
        for (n, unit) in [
            (weeks, "hafta"),
            (days, "gün"),
            (h, "saat"),
            (m, "dakika"),
            (s, "saniye"),
        ] {
            if n > 0 {
                parts.push(format!("{n} {unit}"));
            }
        }
        parts.join(" ")
    }
}

/// A parsed five-field cron expression (minute hour day-of-month month
/// day-of-week) in local time. Lists, ranges, steps, `*`, month and weekday
/// names, weekday 7 = Sunday, and `@hourly`/`@daily`/`@weekly`/`@monthly`/
/// `@yearly`. As in Vixie cron, when both day fields are restricted a day
/// matching either one matches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cron {
    minutes: u64,
    hours: u32,
    days: u32,
    months: u16,
    weekdays: u8,
    days_any: bool,
    weekdays_any: bool,
}
const MONTH_NAMES: [&str; 12] = [
    "JAN", "FEB", "MAR", "APR", "MAY", "JUN", "JUL", "AUG", "SEP", "OCT", "NOV", "DEC",
];
const DAY_NAMES: [&str; 7] = ["SUN", "MON", "TUE", "WED", "THU", "FRI", "SAT"];
/// Days searched for the next occurrence (covers 29 February patterns).
const CRON_SEARCH_DAYS: i64 = 366 * 8 + 2;

fn cron_field(text: &str, min: u32, max: u32, names: &[&str]) -> Result<(u64, bool)> {
    let invalid = || anyhow!("job cron must have five valid fields");
    let value = |s: &str| -> Result<u32> {
        if let Some(i) = names.iter().position(|n| n.eq_ignore_ascii_case(s)) {
            return Ok(min + i as u32);
        }
        ensure!(!s.is_empty() && s.len() <= 2, invalid());
        s.parse().map_err(|_| invalid())
    };
    let mut bits = 0u64;
    for item in text.split(',') {
        let (range, step) = match item.split_once('/') {
            Some((r, s)) => {
                let s: u32 = s.parse().map_err(|_| invalid())?;
                ensure!((1..=max.max(1)).contains(&s), invalid());
                (r, s)
            }
            None => (item, 1),
        };
        let (lo, hi) = if range == "*" {
            (min, max)
        } else if let Some((a, b)) = range.split_once('-') {
            (value(a)?, value(b)?)
        } else {
            let v = value(range)?;
            (v, if item.contains('/') { max } else { v })
        };
        ensure!(min <= lo && lo <= hi && hi <= max, invalid());
        let mut v = lo;
        while v <= hi {
            bits |= 1 << v;
            v += step;
        }
    }
    Ok((bits, text.starts_with('*')))
}

impl Cron {
    pub fn parse(text: &str) -> Result<Self> {
        let text = match text.trim() {
            "@hourly" => "0 * * * *",
            "@daily" | "@midnight" => "0 0 * * *",
            "@weekly" => "0 0 * * 0",
            "@monthly" => "0 0 1 * *",
            "@yearly" | "@annually" => "0 0 1 1 *",
            other => other,
        };
        let fields: Vec<&str> = text.split_whitespace().collect();
        ensure!(
            fields.len() == 5 && text.len() <= 200,
            "job cron must have five fields"
        );
        let (minutes, _) = cron_field(fields[0], 0, 59, &[])?;
        let (hours, _) = cron_field(fields[1], 0, 23, &[])?;
        let (days, days_any) = cron_field(fields[2], 1, 31, &[])?;
        let (months, _) = cron_field(fields[3], 1, 12, &MONTH_NAMES)?;
        let (mut weekdays, weekdays_any) = cron_field(fields[4], 0, 7, &DAY_NAMES)?;
        if weekdays & (1 << 7) != 0 {
            weekdays = (weekdays | 1) & 0x7f;
        }
        Ok(Self {
            minutes,
            hours: hours as u32,
            days: days as u32,
            months: months as u16,
            weekdays: weekdays as u8,
            days_any,
            weekdays_any,
        })
    }
    fn matches_date(&self, date: NaiveDate) -> bool {
        if self.months & (1 << date.month()) == 0 {
            return false;
        }
        let day = self.days & (1 << date.day()) != 0;
        let weekday = self.weekdays & (1 << date.weekday().num_days_from_sunday()) != 0;
        match (self.days_any, self.weekdays_any) {
            (false, false) => day || weekday,
            _ => day && weekday,
        }
    }
    /// The first occurrence strictly after `t`, in `tz`.
    pub fn next_after(&self, tz: Tz, t: DateTime<Utc>) -> Option<DateTime<Utc>> {
        let start = t.with_timezone(&tz).date_naive();
        for offset in 0..CRON_SEARCH_DAYS {
            let date = start + TimeDelta::days(offset);
            if !self.matches_date(date) {
                continue;
            }
            // Ascending local times map to ascending instants, except that a
            // DST gap shifts its skipped times onto the hour after it; the first
            // instant after `t` is still the earliest one.
            for h in (0..24).filter(|h| self.hours & (1 << h) != 0) {
                for m in (0..60).filter(|m| self.minutes & (1 << m) != 0) {
                    let time = NaiveTime::from_hms_opt(h, m, 0)?;
                    let at = local_instant(tz, date, time);
                    if at > t {
                        return Some(at);
                    }
                }
            }
        }
        None
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Timing {
    At(DateTime<Utc>),
    Cron(Cron),
}

/// One firing: the instant it fires, the occurrence it belongs to, and which
/// lead produced it (`None`: the occurrence itself).
#[derive(Debug, Clone, PartialEq)]
pub struct Fire {
    pub at: DateTime<Utc>,
    pub occurrence: DateTime<Utc>,
    pub lead: Option<usize>,
}

/// A validated job schedule.
#[derive(Debug, Clone, PartialEq)]
pub struct Schedule {
    pub tz: Tz,
    pub timing: Timing,
    pub leads: Vec<Lead>,
}
impl Schedule {
    fn occurrence_after(&self, t: DateTime<Utc>) -> Option<DateTime<Utc>> {
        match &self.timing {
            Timing::At(at) => (*at > t).then_some(*at),
            Timing::Cron(c) => c.next_after(self.tz, t),
        }
    }
    /// The first occurrence strictly after `t` (without leads).
    pub fn next_occurrence(&self, t: DateTime<Utc>) -> Option<DateTime<Utc>> {
        self.occurrence_after(t)
    }
    /// The first firing strictly after `t` (the occurrence or one of its leads).
    /// On equal instants the occurrence wins over a lead.
    pub fn next_fire_after(&self, t: DateTime<Utc>) -> Option<Fire> {
        let mut best: Option<Fire> = self.occurrence_after(t).map(|o| Fire {
            at: o,
            occurrence: o,
            lead: None,
        });
        for (i, lead) in self.leads.iter().enumerate() {
            // Occurrences whose lead fires after `t`: start a little before the
            // first one that could (DST may shift a calendar day by an hour).
            let mut from = t + TimeDelta::seconds(lead.approx_seconds() - 2 * HOUR);
            let mut found = None;
            for _ in 0..1000 {
                let Some(o) = self.occurrence_after(from) else {
                    break;
                };
                let at = lead.before(self.tz, o);
                if at > t {
                    found = Some(Fire {
                        at,
                        occurrence: o,
                        lead: Some(i),
                    });
                    break;
                }
                from = o;
            }
            if let Some(f) = found {
                if best.as_ref().is_none_or(|b| f.at < b.at) {
                    best = Some(f);
                }
            }
        }
        best
    }
}

/// One stored job.
#[derive(Debug, Clone, PartialEq)]
pub struct Job {
    pub id: String,
    pub kind: JobKind,
    pub created_by: CreatedBy,
    pub spec: JobSpec,
    pub next_run: Option<DateTime<Utc>>,
    pub last_run: Option<DateTime<Utc>>,
    pub state: JobState,
    /// The `job.fire` event of the last firing.
    pub event_id: Option<String>,
    pub created_at: DateTime<Utc>,
    pub fired: u32,
}
impl Job {
    /// `machinectl jobs` line: the title (owner command) but never the note.
    pub fn describe(&self, tz: Tz) -> Value {
        let local = |t: Option<DateTime<Utc>>| {
            t.map(|t| t.with_timezone(&tz).format("%Y-%m-%d %H:%M").to_string())
        };
        json!({
            "job_id": self.id, "kind": self.kind.as_str(), "created_by": self.created_by.as_str(),
            "state": self.state.as_str(), "title": self.spec.title, "at": self.spec.at,
            "cron": self.spec.cron, "lead": self.spec.lead, "channel_hint": self.spec.channel_hint.as_str(),
            "urgency": self.spec.urgency.as_str(), "has_note": self.spec.note.is_some(),
            "next_run": self.next_run.map(|t| t.timestamp()), "next_run_local": local(self.next_run),
            "last_run": self.last_run.map(|t| t.timestamp()), "last_run_local": local(self.last_run),
            "event_id": self.event_id, "fired": self.fired,
            "created_at": self.created_at.timestamp(),
        })
    }
    /// Metadata only (no title or note), for `explain` and logs.
    pub fn redacted(&self) -> Value {
        json!({
            "job_id": self.id, "kind": self.kind.as_str(), "created_by": self.created_by.as_str(),
            "state": self.state.as_str(), "cron": self.spec.cron.is_some(), "leads": self.spec.lead.len(),
            "channel_hint": self.spec.channel_hint.as_str(), "urgency": self.spec.urgency.as_str(),
            "next_run": self.next_run.map(|t| t.timestamp()), "last_run": self.last_run.map(|t| t.timestamp()),
            "fired": self.fired, "created_at": self.created_at.timestamp(),
        })
    }
}

/// Which jobs `Core::jobs` returns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobFilter {
    All,
    Active,
    State(JobState),
}

const JOB_COLUMNS: &str =
    "id,kind,created_by,spec,next_run,last_run,state,event_id,created_at,fired";
fn job_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<(Job, String)> {
    let ts = |v: Option<i64>| v.and_then(|t| DateTime::from_timestamp(t, 0));
    let spec: String = r.get(3)?;
    let kind: String = r.get(1)?;
    let by: String = r.get(2)?;
    let state: String = r.get(6)?;
    let bad =
        |c: usize| rusqlite::Error::InvalidColumnType(c, "job".into(), rusqlite::types::Type::Text);
    Ok((
        Job {
            id: r.get(0)?,
            kind: JobKind::parse(&kind).ok_or_else(|| bad(1))?,
            created_by: CreatedBy::parse(&by).ok_or_else(|| bad(2))?,
            spec: serde_json::from_str(&spec).map_err(|_| bad(3))?,
            next_run: ts(r.get(4)?),
            last_run: ts(r.get(5)?),
            state: JobState::parse(&state).ok_or_else(|| bad(6))?,
            event_id: r.get(7)?,
            created_at: ts(Some(r.get(8)?)).unwrap_or_default(),
            fired: r.get(9)?,
        },
        spec,
    ))
}

pub(crate) fn get(conn: &Connection, id: &str) -> Result<Option<Job>> {
    Ok(conn
        .query_row(
            &format!("SELECT {JOB_COLUMNS} FROM jobs WHERE id=?1"),
            [id],
            job_row,
        )
        .optional()?
        .map(|(j, _)| j))
}

/// Whether an active job is due at `now`.
pub(crate) fn due(conn: &Connection, now: DateTime<Utc>) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM jobs WHERE state='active' AND next_run<=?1)",
        [now.timestamp()],
        |r| r.get(0),
    )?)
}

/// Active one-shot jobs without a lead whose occurrence falls on local `date`
/// (the proactive check's `job_tomorrow` trigger). Jobs created within the
/// last `fresh_s` seconds are left out: the owner just set them.
pub(crate) fn due_on_without_lead(
    conn: &Connection,
    tz: Tz,
    date: NaiveDate,
    now: DateTime<Utc>,
    fresh_s: i64,
) -> Result<Vec<Job>> {
    let rows: Vec<(Job, String)> = conn
        .prepare(&format!(
            "SELECT {JOB_COLUMNS} FROM jobs WHERE state='active' AND created_at<=?1 ORDER BY created_at,id"
        ))?
        .query_map([now.timestamp() - fresh_s], job_row)?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows
        .into_iter()
        .map(|(j, _)| j)
        .filter(|j| j.spec.lead.is_empty() && j.spec.at.is_some())
        .filter(|j| {
            j.spec
                .schedule(tz)
                .ok()
                .and_then(|s| s.next_occurrence(now))
                .is_some_and(|o| o.with_timezone(&tz).date_naive() == date)
        })
        .collect())
}

/// Privacy of a print firing: private when a private printer is routable,
/// else public (the owner asked for it to be printed; ADR 016).
pub(crate) fn print_privacy(registry: &Registry) -> Privacy {
    if registry.route(ChannelClass::PrintPrivate).is_some() {
        Privacy::Private
    } else {
        Privacy::Public
    }
}

/// Resolves a hint to `print` or `call` against the configured instruments.
fn resolve_channel(hint: ChannelHint, registry: &Registry) -> &'static str {
    let call = registry.route(ChannelClass::Call).is_some();
    let print = registry.route(ChannelClass::PrintPrivate).is_some()
        || registry.route(ChannelClass::PrintPublic).is_some();
    match hint {
        ChannelHint::Call if call => "call",
        ChannelHint::Any if !print && call => "call",
        _ => "print",
    }
}

fn local_text(tz: Tz, t: DateTime<Utc>) -> String {
    t.with_timezone(&tz).format("%Y-%m-%d %H:%M").to_string()
}

/// Inserts a validated job inside the caller's transaction.
fn insert(
    conn: &Connection,
    config: &RuntimeConfig,
    now: DateTime<Utc>,
    spec: &JobSpec,
    created_by: CreatedBy,
) -> Result<(String, DateTime<Utc>)> {
    let schedule = spec.schedule(config.timezone)?;
    if let Timing::At(at) = schedule.timing {
        ensure!(at > now, "job at must be in the future");
        ensure!(
            at - now <= TimeDelta::days(MAX_AHEAD_DAYS),
            "job at is too far ahead"
        );
    }
    let first = schedule
        .next_fire_after(now)
        .ok_or_else(|| anyhow!("job cron never matches"))?;
    let (active, model): (i64, i64) = conn.query_row(
        "SELECT count(*), count(*) FILTER (WHERE created_by='model') FROM jobs WHERE state='active'",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    ensure!(active < MAX_ACTIVE, "too many active jobs");
    ensure!(
        created_by != CreatedBy::Model || model < MAX_ACTIVE_MODEL,
        "too many active model jobs"
    );
    let id = Uuid::new_v4().to_string();
    let mut stored = spec.clone();
    stored.title = stored.title.trim().to_owned();
    stored.kind = Some(spec.kind());
    stored.lead = schedule.leads.iter().map(|l| l.text.clone()).collect();
    conn.execute(
        "INSERT INTO jobs(id,kind,created_by,spec,next_run,state,created_at,updated_at) VALUES (?1,?2,?3,?4,?5,'active',?6,?6)",
        params![id, spec.kind().as_str(), created_by.as_str(), serde_json::to_string(&stored)?,
                first.at.timestamp(), now.timestamp()],
    )?;
    let detail = json!({"job_id": id, "kind": spec.kind().as_str(), "created_by": created_by.as_str(),
                        "next_run": first.at.timestamp(), "leads": schedule.leads.len(), "cron": spec.cron.is_some()});
    audit(
        conn,
        now,
        "job_created",
        None,
        None,
        Some(&detail.to_string()),
    )?;
    Ok((id, first.at))
}

/// The newest firing at or before `now`, starting from the stored `next_run`;
/// instants older than `MISSED_AFTER_S` are not fired. Returns the firing and
/// how many earlier ones were folded into it.
fn latest_due(
    schedule: &Schedule,
    next_run: DateTime<Utc>,
    now: DateTime<Utc>,
) -> (Option<Fire>, usize, bool) {
    let mut dropped = false;
    let mut current = schedule.next_fire_after(next_run - TimeDelta::seconds(1));
    let horizon = now - TimeDelta::seconds(MISSED_AFTER_S);
    if current.as_ref().is_none_or(|f| f.at < horizon) {
        dropped = current.is_some();
        current = schedule.next_fire_after(horizon - TimeDelta::seconds(1));
    }
    let Some(mut fire) = current.filter(|f| f.at <= now) else {
        return (None, 0, dropped);
    };
    let mut folded = 0;
    while folded < MAX_COLLAPSE {
        match schedule.next_fire_after(fire.at) {
            Some(next) if next.at <= now => {
                fire = next;
                folded += 1;
            }
            _ => break,
        }
    }
    (Some(fire), folded, dropped)
}

/// The scheduler step for jobs (inside `Core::schedule`'s transaction): every
/// due active job fires at most once. Returns one summary per job (no text).
pub(crate) fn run_due(
    conn: &Connection,
    config: &RuntimeConfig,
    now: DateTime<Utc>,
    registry: &Registry,
) -> Result<Vec<Value>> {
    let tz = config.timezone;
    let rows: Vec<(Job, String)> = conn
        .prepare(&format!(
            "SELECT {JOB_COLUMNS} FROM jobs WHERE state='active' AND next_run<=?1 ORDER BY next_run,created_at,id"
        ))?
        .query_map([now.timestamp()], job_row)?
        .collect::<rusqlite::Result<_>>()?;
    let mut out = Vec::new();
    for (job, _) in rows {
        let Some(next_run) = job.next_run else {
            continue;
        };
        let schedule = match job.spec.schedule(tz) {
            Ok(s) => s,
            Err(_) => {
                // A spec that no longer validates (e.g. a removed time zone rule).
                conn.execute(
                    "UPDATE jobs SET state='missed',next_run=NULL,updated_at=?1 WHERE id=?2",
                    params![now.timestamp(), job.id],
                )?;
                let detail = json!({"job_id": job.id, "reason": "invalid_spec"});
                audit(
                    conn,
                    now,
                    "job_missed",
                    None,
                    None,
                    Some(&detail.to_string()),
                )?;
                out.push(json!({"action":"job","job_id":job.id,"outcome":"missed","reason":"invalid_spec"}));
                continue;
            }
        };
        let (fire, folded, dropped) = latest_due(&schedule, next_run, now);
        let next = schedule.next_fire_after(now);
        let state = match (&fire, &next) {
            (_, Some(_)) => JobState::Active,
            (Some(_), None) => JobState::Done,
            (None, None) => JobState::Missed,
        };
        let Some(fire) = fire else {
            conn.execute(
                "UPDATE jobs SET state=?1,next_run=?2,updated_at=?3 WHERE id=?4",
                params![
                    state.as_str(),
                    next.as_ref().map(|f| f.at.timestamp()),
                    now.timestamp(),
                    job.id
                ],
            )?;
            let detail = json!({"job_id": job.id, "due": next_run.timestamp(), "reason": "older_than_12h",
                                "state": state.as_str(), "next_run": next.as_ref().map(|f| f.at.timestamp())});
            audit(
                conn,
                now,
                "job_missed",
                None,
                None,
                Some(&detail.to_string()),
            )?;
            out.push(
                json!({"action":"job","job_id":job.id,"outcome":"missed","state":state.as_str()}),
            );
            continue;
        };
        let late = (now - fire.at).num_seconds() > LATE_GRACE_S;
        let lead = fire.lead.map(|i| &schedule.leads[i]);
        let channel = resolve_channel(job.spec.channel_hint, registry);
        let privacy = if channel == "call" {
            // A call goes to the owner's own line (as phone replies, ADR 014).
            Privacy::Public
        } else {
            print_privacy(registry)
        };
        let mut facts = json!({
            "job_id": job.id,
            "kind": job.kind.as_str(),
            "created_by": job.created_by.as_str(),
            "title": job.spec.title,
            "at_local": local_text(tz, fire.occurrence),
            "weekday": config.weekday_tr(fire.occurrence),
            "lead": lead.map(|l| l.text.clone()),
            "lead_tr": lead.map(Lead::turkish),
            "due_local": local_text(tz, fire.at),
            "now_local": local_text(tz, now),
            "late": late,
            "recurring": matches!(schedule.timing, Timing::Cron(_)),
            "channel": channel,
            "urgency": job.spec.urgency.as_str(),
        });
        if privacy == Privacy::Private || channel == "call" {
            if let Some(note) = &job.spec.note {
                facts["note"] = json!(note);
            }
        }
        if facts.to_string().len() > 2000 {
            facts["note"] = Value::Null;
        }
        let job_uuid = Uuid::parse_str(&job.id).ok();
        let event = Event {
            event_id: Uuid::new_v4(),
            schema_version: 1,
            event_type: policy::JOB_FIRE.into(),
            created_at: now,
            source: policy::JOBS_SOURCE.into(),
            payload: Observation {
                message: facts.to_string(),
            },
            thread_id: job_uuid,
            privacy,
            urgency: match job.spec.urgency {
                JobUrgency::Normal => Urgency::Normal,
                JobUrgency::Urgent => Urgency::Urgent,
            },
            delivery_state: DeliveryState::Pending,
        };
        event.validate()?;
        let routed = record_event(conn, config, now, &event, registry, false, None)?;
        let id = event.event_id.to_string();
        let trigger = json!({
            "behaviour": "job_fire", "job_id": job.id, "kind": job.kind.as_str(),
            "created_by": job.created_by.as_str(), "due": fire.at.timestamp(),
            "occurrence": fire.occurrence.timestamp(), "lead": lead.map(|l| l.text.clone()),
            "late": late, "folded": folded, "dropped_older_than_12h": dropped,
            "channel": channel, "channel_hint": job.spec.channel_hint.as_str(),
            "next_run": next.as_ref().map(|f| f.at.timestamp()),
        });
        audit(
            conn,
            now,
            "behaviour_trigger",
            Some(&id),
            None,
            Some(&trigger.to_string()),
        )?;
        conn.execute(
            "UPDATE jobs SET state=?1,next_run=?2,last_run=?3,event_id=?4,fired=fired+1,updated_at=?3 WHERE id=?5",
            params![state.as_str(), next.as_ref().map(|f| f.at.timestamp()), now.timestamp(), id, job.id],
        )?;
        out.push(json!({"action":"job","job_id":job.id,"outcome":"fired","event_id":id,
                        "decision":routed.decision,"late":late,"lead":lead.is_some(),"state":state.as_str()}));
    }
    Ok(out)
}

/// The daily retention step: finished jobs (and their proactive cooldown keys)
/// are deleted `owner_text_days` after they finished; returns the count.
pub(crate) fn retention(
    conn: &Connection,
    config: &RuntimeConfig,
    now: DateTime<Utc>,
) -> Result<usize> {
    let Some(r) = config.retention else {
        return Ok(0);
    };
    let before = now.timestamp() - i64::from(r.owner_text_days) * DAY;
    let n = conn.execute(
        "DELETE FROM jobs WHERE state!='active' AND updated_at<?1",
        [before],
    )?;
    conn.execute(
        "DELETE FROM behaviour_state WHERE behaviour='proactive' AND key LIKE 'job:%' \
         AND substr(key,5) NOT IN (SELECT id FROM jobs)",
        [],
    )?;
    Ok(n)
}

impl Core {
    /// Creates a job (interface 2) and returns its ID. Owner jobs are owner
    /// traffic when they fire; model and config jobs are autonomous.
    pub fn create_job(&mut self, spec: &JobSpec, created_by: CreatedBy) -> Result<String> {
        let now = self.clock.now();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (id, _) = insert(&tx, &self.config, now, spec, created_by)?;
        tx.commit()?;
        Ok(id)
    }
    /// Jobs by filter, by next run (finished ones last), then creation.
    pub fn jobs(&self, filter: JobFilter) -> Result<Vec<Job>> {
        let (clause, state) = match filter {
            JobFilter::All => ("1=1 OR ?1 IS NULL", None),
            JobFilter::Active => ("state=?1", Some(JobState::Active)),
            JobFilter::State(s) => ("state=?1", Some(s)),
        };
        let rows: Vec<(Job, String)> = self
            .conn
            .prepare(&format!(
                "SELECT {JOB_COLUMNS} FROM jobs WHERE {clause} ORDER BY next_run IS NULL,next_run,created_at,id"
            ))?
            .query_map([state.map(JobState::as_str)], job_row)?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows.into_iter().map(|(j, _)| j).collect())
    }
    /// One job by ID.
    pub fn job(&self, id: &str) -> Result<Option<Job>> {
        get(&self.conn, id)
    }
    /// Cancels an active job; `false` when it is unknown or not active. An
    /// event it already fired is not withdrawn.
    pub fn cancel_job(&mut self, id: &str) -> Result<bool> {
        let now = self.clock.now();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let n = tx.execute(
            "UPDATE jobs SET state='cancelled',next_run=NULL,updated_at=?1 WHERE id=?2 AND state='active'",
            params![now.timestamp(), id],
        )?;
        if n > 0 {
            let detail = json!({"job_id": id});
            audit(
                &tx,
                now,
                "job_cancelled",
                None,
                None,
                Some(&detail.to_string()),
            )?;
        }
        tx.commit()?;
        Ok(n > 0)
    }
}

/// `machinectl jobs [list [all|active|done|cancelled|missed] | cancel <id> | add <json|->]`.
/// Jobs added here are created by the owner.
pub fn command(core: &mut Core, args: &[String]) -> Result<()> {
    let tz = core.config().timezone;
    let rest: Vec<&str> = args.iter().skip(1).map(String::as_str).collect();
    match rest.as_slice() {
        [] | ["list"] => list(core, JobFilter::Active, tz),
        ["list", which] => {
            let filter = match *which {
                "all" => JobFilter::All,
                s => JobFilter::State(JobState::parse(s).ok_or_else(|| {
                    anyhow!("jobs list takes all, active, done, cancelled or missed")
                })?),
            };
            list(core, filter, tz)
        }
        ["cancel", id] => {
            let id = Uuid::parse_str(id).map_err(|_| anyhow!("invalid job ID"))?;
            let cancelled = core.cancel_job(&id.to_string())?;
            println!(
                "{}",
                json!({"action":"job_cancel","job_id":id,"cancelled":cancelled})
            );
            Ok(())
        }
        ["add", source] => {
            let text = if *source == "-" {
                let mut buf = String::new();
                std::io::Read::read_to_string(
                    &mut std::io::Read::take(std::io::stdin(), 8193),
                    &mut buf,
                )?;
                buf
            } else {
                (*source).to_owned()
            };
            ensure!(text.len() <= 8192, "job spec too large");
            // Parse errors can quote values; never echo them.
            let spec: JobSpec =
                serde_json::from_str(&text).map_err(|_| anyhow!("invalid job spec JSON"))?;
            let id = core.create_job(&spec, CreatedBy::Owner)?;
            let job = core
                .job(&id)?
                .ok_or_else(|| anyhow!("job missing after insert"))?;
            println!(
                "{}",
                json!({"action":"job_add","job_id":id,"kind":job.kind.as_str(),
                       "next_run":job.next_run.map(|t| t.timestamp()),
                       "next_run_local":job.next_run.map(|t| local_text(tz, t))})
            );
            Ok(())
        }
        _ => bail!("usage: machinectl jobs [list [all|<state>] | cancel <job-id> | add <json|->]"),
    }
}
fn list(core: &Core, filter: JobFilter, tz: Tz) -> Result<()> {
    for job in core.jobs(filter)? {
        println!("{}", job.describe(tz));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn utc(s: &str) -> DateTime<Utc> {
        s.parse().unwrap()
    }
    #[test]
    fn leads_parse_and_reject() {
        let l = Lead::parse("P1D").unwrap();
        assert_eq!((l.days, l.seconds), (1, 0));
        let l = Lead::parse("pt1h30m").unwrap();
        assert_eq!((l.days, l.seconds, l.text.as_str()), (0, 5400, "PT1H30M"));
        assert_eq!(l.turkish(), "1 saat 30 dakika");
        let l = Lead::parse("P1W2DT3H").unwrap();
        assert_eq!((l.days, l.seconds), (9, 3 * 3600));
        assert_eq!(Lead::parse("P2W").unwrap().turkish(), "2 hafta");
        for bad in [
            "", "P", "PT", "1D", "P1H", "PT1D", "P0D", "P32D", "PT-1H", "P1DT", "PD", "P1M2D",
        ] {
            assert!(Lead::parse(bad).is_err(), "{bad}");
        }
    }
    #[test]
    fn cron_fields() {
        let c = Cron::parse("*/15 9-17 * * mon-fri").unwrap();
        let tz = chrono_tz::UTC;
        // 2026-11-07 is a Saturday: next is Monday 09:00.
        assert_eq!(
            c.next_after(tz, utc("2026-11-06T17:50:00Z")),
            Some(utc("2026-11-09T09:00:00Z"))
        );
        assert_eq!(
            c.next_after(tz, utc("2026-11-09T09:00:00Z")),
            Some(utc("2026-11-09T09:15:00Z"))
        );
        // Day-of-month OR weekday when both are restricted.
        let c = Cron::parse("0 8 1 * 0").unwrap();
        assert_eq!(
            c.next_after(tz, utc("2026-11-02T00:00:00Z")),
            Some(utc("2026-11-08T08:00:00Z"))
        );
        assert_eq!(
            c.next_after(tz, utc("2026-11-29T09:00:00Z")),
            Some(utc("2026-12-01T08:00:00Z"))
        );
        // Weekday 7 is Sunday; names; 29 February.
        assert_eq!(
            Cron::parse("0 0 * * 7").unwrap(),
            Cron::parse("0 0 * * SUN").unwrap()
        );
        assert_eq!(
            Cron::parse("0 12 29 feb *")
                .unwrap()
                .next_after(tz, utc("2026-11-01T00:00:00Z")),
            Some(utc("2028-02-29T12:00:00Z"))
        );
        assert_eq!(
            Cron::parse("@daily").unwrap(),
            Cron::parse("0 0 * * *").unwrap()
        );
        assert!(Cron::parse("0 0 31 2 *")
            .unwrap()
            .next_after(tz, utc("2026-01-01T00:00:00Z"))
            .is_none());
        for bad in [
            "",
            "* * * *",
            "60 * * * *",
            "* 24 * * *",
            "* * 0 * *",
            "* * * 13 *",
            "* * * * 8",
            "*/0 * * * *",
            "5-1 * * * *",
            "a * * * *",
            "* * * * * *",
            "1,,2 * * * *",
        ] {
            assert!(Cron::parse(bad).is_err(), "{bad}");
        }
    }
}
