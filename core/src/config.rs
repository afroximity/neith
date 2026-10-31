//! Runtime configuration `config/neith.toml` (ADR 006): schedule, quiet hours,
//! communication budget and novelty window. A missing file means the defaults.
use anyhow::{anyhow, bail, ensure, Result};
use chrono::{DateTime, NaiveDate, NaiveTime, TimeZone, Timelike, Utc};
use chrono_tz::Tz;
use serde::Deserialize;
use std::path::Path;

#[derive(Debug, Clone, PartialEq)]
pub struct RuntimeConfig {
    pub timezone: Tz,
    /// Local start of quiet hours; equal to `quiet_end` means no quiet hours.
    pub quiet_start: NaiveTime,
    pub quiet_end: NaiveTime,
    /// Scheduler heartbeat period in minutes; 0 disables the heartbeat.
    pub heartbeat_minutes: u32,
    /// Autonomous (non-owner) speeches per channel class per local day.
    pub autonomous_per_day: u32,
    /// Novelty window in hours; 0 disables the novelty check.
    pub novelty_window_hours: u32,
}

impl Default for RuntimeConfig {
    /// The owner defaults chosen when M2 opened (docs/tasks/m2-batch1.md).
    fn default() -> Self {
        Self {
            timezone: chrono_tz::Europe::Istanbul,
            quiet_start: hm(23, 0),
            quiet_end: hm(8, 0),
            heartbeat_minutes: 15,
            autonomous_per_day: 3,
            novelty_window_hours: 24,
        }
    }
}

fn hm(h: u32, m: u32) -> NaiveTime {
    NaiveTime::from_hms_opt(h, m, 0).unwrap_or_default()
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct File {
    #[serde(default)]
    schedule: Schedule,
    #[serde(default)]
    budget: Budget,
    #[serde(default)]
    novelty: Novelty,
}
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Schedule {
    timezone: Option<String>,
    quiet_start: Option<String>,
    quiet_end: Option<String>,
    heartbeat_minutes: Option<u32>,
}
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Budget {
    autonomous_per_day: Option<u32>,
}
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Novelty {
    window_hours: Option<u32>,
}

fn parse_time(field: &str, value: &str) -> Result<NaiveTime> {
    ensure!(value.len() == 5, "{field} must be HH:MM");
    NaiveTime::parse_from_str(value, "%H:%M").map_err(|_| anyhow!("{field} must be HH:MM"))
}

impl RuntimeConfig {
    /// M0/M1 intake semantics: no quiet hours, no novelty window, no communication
    /// budget. Used by `Core::open` and `demo::preview`; production loads a file.
    pub fn unrestricted() -> Self {
        Self {
            timezone: chrono_tz::UTC,
            quiet_start: hm(0, 0),
            quiet_end: hm(0, 0),
            heartbeat_minutes: 15,
            autonomous_per_day: u32::MAX,
            novelty_window_hours: 0,
        }
    }
    pub fn from_toml(text: &str) -> Result<Self> {
        let file: File =
            toml::from_str(text).map_err(|e| anyhow!("invalid runtime config: {}", e.message()))?;
        let mut c = Self::default();
        if let Some(tz) = file.schedule.timezone {
            c.timezone = tz
                .parse()
                .map_err(|_| anyhow!("unknown timezone in runtime config"))?;
        }
        if let Some(t) = file.schedule.quiet_start {
            c.quiet_start = parse_time("quiet_start", &t)?;
        }
        if let Some(t) = file.schedule.quiet_end {
            c.quiet_end = parse_time("quiet_end", &t)?;
        }
        if let Some(m) = file.schedule.heartbeat_minutes {
            ensure!(m <= 1440, "heartbeat_minutes must be 0..=1440");
            c.heartbeat_minutes = m;
        }
        if let Some(n) = file.budget.autonomous_per_day {
            ensure!(n <= 1000, "autonomous_per_day must be 0..=1000");
            c.autonomous_per_day = n;
        }
        if let Some(h) = file.novelty.window_hours {
            ensure!(h <= 8760, "window_hours must be 0..=8760");
            c.novelty_window_hours = h;
        }
        Ok(c)
    }
    /// Loads `path` when it exists; otherwise the defaults. `(config, "file"|"default")`.
    pub fn load(path: &Path) -> Result<(Self, &'static str)> {
        match std::fs::read_to_string(path) {
            Ok(text) => Ok((Self::from_toml(&text)?, "file")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok((Self::default(), "default")),
            Err(e) => bail!("cannot read runtime config: {e}"),
        }
    }

    pub fn quiet_hours_enabled(&self) -> bool {
        self.quiet_start != self.quiet_end
    }
    /// Whether local time-of-day `t` falls in `[quiet_start, quiet_end)`, wrapping
    /// over midnight when start > end.
    pub fn is_quiet_time(&self, t: NaiveTime) -> bool {
        let (s, e) = (self.quiet_start, self.quiet_end);
        if s == e {
            false
        } else if s < e {
            s <= t && t < e
        } else {
            t >= s || t < e
        }
    }
    pub fn is_quiet(&self, now: DateTime<Utc>) -> bool {
        self.is_quiet_time(now.with_timezone(&self.timezone).time())
    }
    /// The first instant after `now` at which the local clock reads `quiet_end`.
    pub fn quiet_ends_after(&self, now: DateTime<Utc>) -> DateTime<Utc> {
        let local = now.with_timezone(&self.timezone);
        let mut date = local.date_naive();
        if local.time() >= self.quiet_end {
            date = date.succ_opt().unwrap_or(date);
        }
        self.local_instant(date, self.quiet_end)
    }
    /// The UTC instant of a local date and time. A time skipped by a DST gap moves
    /// forward one hour; an ambiguous time takes the earlier instant.
    pub fn local_instant(&self, date: NaiveDate, time: NaiveTime) -> DateTime<Utc> {
        let naive = date.and_time(time);
        self.timezone
            .from_local_datetime(&naive)
            .earliest()
            .or_else(|| {
                self.timezone
                    .from_local_datetime(&(naive + chrono::TimeDelta::hours(1)))
                    .earliest()
            })
            .map_or_else(|| Utc.from_utc_datetime(&naive), |t| t.with_timezone(&Utc))
    }
    /// `[start, end)` of the local calendar day containing `now`, in UTC.
    pub fn local_day(&self, now: DateTime<Utc>) -> (NaiveDate, DateTime<Utc>, DateTime<Utc>) {
        let date = now.with_timezone(&self.timezone).date_naive();
        let next = date.succ_opt().unwrap_or(date);
        (
            date,
            self.local_instant(date, NaiveTime::MIN),
            self.local_instant(next, NaiveTime::MIN),
        )
    }
    /// Facts carried by a `heartbeat.tick` event.
    pub fn heartbeat_facts(&self, now: DateTime<Utc>) -> serde_json::Value {
        let local = now.with_timezone(&self.timezone);
        let part = match local.hour() {
            0..=5 => "night",
            6..=11 => "morning",
            12..=17 => "afternoon",
            _ => "evening",
        };
        serde_json::json!({
            "date": local.format("%Y-%m-%d").to_string(),
            "weekday": local.format("%A").to_string().to_lowercase(),
            "local_time": local.format("%H:%M").to_string(),
            "part_of_day": part,
            "quiet": self.is_quiet(now),
            "timezone": self.timezone.name(),
        })
    }
    /// Short description for `status` and logs.
    pub fn describe(&self) -> serde_json::Value {
        serde_json::json!({
            "timezone": self.timezone.name(),
            "quiet_hours": self.quiet_hours_enabled().then(|| format!(
                "{}-{}", self.quiet_start.format("%H:%M"), self.quiet_end.format("%H:%M"))),
            "heartbeat_minutes": self.heartbeat_minutes,
            "autonomous_per_day": (self.autonomous_per_day != u32::MAX).then_some(self.autonomous_per_day),
            "novelty_window_hours": self.novelty_window_hours,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_defaults_and_rejects_mistakes() {
        assert_eq!(
            RuntimeConfig::from_toml("").unwrap(),
            RuntimeConfig::default()
        );
        let c = RuntimeConfig::from_toml(
            "[schedule]\ntimezone = \"UTC\"\nquiet_start = \"22:30\"\nquiet_end = \"07:15\"\nheartbeat_minutes = 5\n\
             [budget]\nautonomous_per_day = 0\n[novelty]\nwindow_hours = 0\n",
        )
        .unwrap();
        assert_eq!(c.timezone, chrono_tz::UTC);
        assert_eq!(c.quiet_start, hm(22, 30));
        assert_eq!(c.quiet_end, hm(7, 15));
        assert_eq!(
            (
                c.heartbeat_minutes,
                c.autonomous_per_day,
                c.novelty_window_hours
            ),
            (5, 0, 0)
        );
        for bad in [
            "[schedule]\ntimezone = \"Mars/Olympus\"",
            "[schedule]\nquiet_start = \"7:00\"",
            "[schedule]\nquiet_end = \"24:00\"",
            "[schedule]\nheartbeat_minutes = 1441",
            "[schedule]\nunknown = 1",
            "[budget]\nautonomous_per_day = 1001",
            "[novelty]\nwindow_hours = -1",
            "[other]\nx = 1",
        ] {
            assert!(RuntimeConfig::from_toml(bad).is_err(), "{bad}");
        }
    }
}
