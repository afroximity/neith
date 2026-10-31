//! Weather wiring (M2-06, ADR 008): `neith-weather` with a SQLite cache.
//!
//! The worker polls the source at most once a minute; the source itself only
//! requests Open-Meteo when the cached reading is older than an hour (and backs
//! off after a failure). Coordinates come from `NEITH_HOME_LAT`/`NEITH_HOME_LON`
//! and are never logged or stored; missing coordinates disable weather.
use crate::RuntimeConfig;
use anyhow::{ensure, Result};
use chrono::{DateTime, TimeDelta, Utc};
use neith_weather::{
    Cache, Freshness, OpenMeteoClient, WeatherConfig, WeatherReading, WeatherSource,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::{path::Path, time::Duration};

/// The `weather_cache` row of a Neith database, through its own connection.
pub struct SqliteCache {
    conn: Connection,
}
impl SqliteCache {
    /// Opens the cache of an existing database (schema 5 or later).
    pub fn open(db: &Path) -> Result<Self> {
        let conn = Connection::open(db)?;
        conn.busy_timeout(Duration::from_secs(10))?;
        let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        ensure!(version >= 5, "weather cache needs database schema 5");
        Ok(Self { conn })
    }
}
impl Cache for SqliteCache {
    fn load(&self) -> Option<WeatherReading> {
        let reading: Option<String> = self
            .conn
            .query_row("SELECT reading FROM weather_cache WHERE id=1", [], |r| {
                r.get(0)
            })
            .optional()
            .ok()
            .flatten();
        reading.and_then(|r| serde_json::from_str(&r).ok())
    }
    fn store(&self, reading: &WeatherReading) {
        let Ok(text) = serde_json::to_string(reading) else {
            return;
        };
        // A failed write only means the next poll fetches again.
        let _ = self.conn.execute(
            "INSERT INTO weather_cache(id,reading,fetched_at) VALUES (1,?1,?2) \
             ON CONFLICT(id) DO UPDATE SET reading=excluded.reading,fetched_at=excluded.fetched_at",
            params![text, reading.fetched_at.timestamp()],
        );
    }
}

/// Poll interval of the worker loop; the source decides whether to fetch.
const POLL: TimeDelta = TimeDelta::seconds(60);

pub struct WeatherWorker {
    source: WeatherSource<SqliteCache>,
    next_poll: Option<DateTime<Utc>>,
    last: Option<&'static str>,
}
impl WeatherWorker {
    pub fn new(config: WeatherConfig, db: &Path) -> Result<Self> {
        Ok(Self {
            source: WeatherSource::new(
                OpenMeteoClient::new(config),
                SqliteCache::open(db)?,
                Freshness::default(),
            ),
            next_poll: None,
            last: None,
        })
    }
    /// Coordinates from `NEITH_HOME_LAT`/`NEITH_HOME_LON`; `Ok(None)` (weather
    /// disabled) when either is missing, empty or out of range.
    pub fn from_env(db: &Path, timezone: &str) -> Result<Option<Self>> {
        let coord = |name: &str| {
            std::env::var(name)
                .ok()
                .and_then(|v| v.trim().parse::<f64>().ok())
        };
        let (Some(lat), Some(lon)) = (coord("NEITH_HOME_LAT"), coord("NEITH_HOME_LON")) else {
            return Ok(None);
        };
        let Ok(mut config) = WeatherConfig::new(lat, lon) else {
            return Ok(None);
        };
        config.timezone = timezone.to_owned();
        Ok(Some(Self::new(config, db)?))
    }
    /// One poll when due: `fetched`, `cached`, `stale` or `unavailable`. Returns
    /// the result only when it differs from the previous poll or is a fetch, so
    /// the caller logs changes, not every minute.
    pub fn poll(&mut self, now: DateTime<Utc>) -> Option<&'static str> {
        if self.next_poll.is_some_and(|t| now < t) {
            return None;
        }
        self.next_poll = Some(now + POLL);
        let result = match self.source.latest(now) {
            Some(r) if r.stale => "stale",
            Some(r) if r.fetched_at == now => "fetched",
            Some(_) => "cached",
            None => "unavailable",
        };
        let report = result == "fetched" || self.last != Some(result);
        self.last = Some(result);
        report.then_some(result)
    }
}

impl crate::Core {
    /// The weather facts behaviours would use now (also in `status`).
    pub fn weather_facts(&self) -> Result<Value> {
        facts(&self.conn, &self.config, self.clock.now())
    }
}

/// Weather facts for behaviours from the cache: fresh (at most an hour old and
/// for today), stale-flagged (at most six hours old), or `null`.
pub(crate) fn facts(
    conn: &Connection,
    config: &RuntimeConfig,
    now: DateTime<Utc>,
) -> Result<Value> {
    let row: Option<(String, i64)> = conn
        .query_row(
            "SELECT reading,fetched_at FROM weather_cache WHERE id=1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((reading, fetched_at)) = row else {
        return Ok(Value::Null);
    };
    let Ok(reading) = serde_json::from_str::<WeatherReading>(&reading) else {
        return Ok(Value::Null);
    };
    let freshness = Freshness::default();
    let age = now.timestamp() - fetched_at;
    if age < -300 || age > freshness.max_stale.as_secs() as i64 {
        return Ok(Value::Null);
    }
    let today = config.local_day(now).0;
    let stale =
        reading.stale || age > freshness.max_age.as_secs() as i64 || reading.valid_for != today;
    Ok(json!({
        "description": reading.description,
        "temperature_c": reading.temperature_c.round() as i64,
        "min_c": reading.temperature_min_c.round() as i64,
        "max_c": reading.temperature_max_c.round() as i64,
        "precipitation_probability_max": reading.precipitation_probability_max,
        "stale": stale,
        "fetched_local": DateTime::from_timestamp(fetched_at, 0)
            .map(|t| t.with_timezone(&config.timezone).format("%H:%M").to_string()),
    }))
}
