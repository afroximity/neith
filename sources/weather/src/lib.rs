//! Weather source for the Neith heartbeat (M2-06).
//!
//! Fetches one Open-Meteo forecast for a caller-supplied location, maps the
//! WMO weather code to a short Turkish description, and keeps the last
//! reading in a [`Cache`]. [`WeatherSource::latest`] never returns an error:
//! it yields a fresh reading, a stale one flagged `stale: true`, or `None`.

use std::fmt;
use std::sync::Mutex;
use std::time::Duration;

use chrono::{DateTime, NaiveDate, NaiveDateTime, Utc};
use serde::{Deserialize, Serialize};

/// Public Open-Meteo endpoint; no API key is required.
pub const DEFAULT_BASE_URL: &str = "https://api.open-meteo.com";
/// Timezone used for daily values and local times.
pub const DEFAULT_TIMEZONE: &str = "Europe/Istanbul";
/// Connect and overall request timeout.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);

const CURRENT_FIELDS: &str =
    "temperature_2m,apparent_temperature,weather_code,precipitation_probability,wind_speed_10m,wind_gusts_10m";
/// Next hours for the proactive heartbeat check (ADR 016): rain, wind, heat, frost.
const HOURLY_FIELDS: &str =
    "temperature_2m,weather_code,precipitation_probability,wind_speed_10m,wind_gusts_10m";
/// Hourly steps requested from the current hour on.
pub const FORECAST_HOURS: u32 = 6;
const DAILY_FIELDS: &str =
    "weather_code,temperature_2m_min,temperature_2m_max,precipitation_probability_max,sunrise,sunset";
const LOCAL_TIME_FORMAT: &str = "%Y-%m-%dT%H:%M";

/// Where and how to fetch. Coordinates come from the caller (the core reads
/// `NEITH_HOME_LAT` / `NEITH_HOME_LON` from the environment at integration).
#[derive(Debug, Clone, PartialEq)]
pub struct WeatherConfig {
    pub base_url: String,
    pub latitude: f64,
    pub longitude: f64,
    pub timezone: String,
    pub timeout: Duration,
}

impl WeatherConfig {
    pub fn new(latitude: f64, longitude: f64) -> Result<Self, WeatherError> {
        if !latitude.is_finite() || !(-90.0..=90.0).contains(&latitude) {
            return Err(WeatherError::Config("latitude out of range".into()));
        }
        if !longitude.is_finite() || !(-180.0..=180.0).contains(&longitude) {
            return Err(WeatherError::Config("longitude out of range".into()));
        }
        Ok(Self {
            base_url: DEFAULT_BASE_URL.to_string(),
            latitude,
            longitude,
            timezone: DEFAULT_TIMEZONE.to_string(),
            timeout: DEFAULT_TIMEOUT,
        })
    }

    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }
}

/// One weather observation plus today's forecast, in the configured timezone.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WeatherReading {
    /// When Neith fetched it (caller clock, UTC).
    pub fetched_at: DateTime<Utc>,
    /// Local date the daily values (min/max, sunrise/sunset) refer to.
    pub valid_for: NaiveDate,
    /// Local time of the current-conditions sample reported by Open-Meteo.
    pub observed_at: NaiveDateTime,
    pub timezone: String,
    pub temperature_c: f64,
    pub apparent_temperature_c: f64,
    pub weather_code: u8,
    /// Short Turkish description of `weather_code`.
    pub description: String,
    pub precipitation_probability: Option<u8>,
    pub precipitation_probability_max: Option<u8>,
    pub temperature_min_c: f64,
    pub temperature_max_c: f64,
    pub sunrise: NaiveDateTime,
    pub sunset: NaiveDateTime,
    /// True when this reading was served from cache after a failed refresh.
    #[serde(default)]
    pub stale: bool,
    /// Current wind in km/h (absent in readings cached before schema 7).
    #[serde(default)]
    pub wind_speed_kmh: Option<f64>,
    #[serde(default)]
    pub wind_gusts_kmh: Option<f64>,
    /// The next hours from the current one (local times), oldest first.
    #[serde(default)]
    pub hourly: Vec<HourlyForecast>,
}

/// One hourly forecast step; `time` is the local start of the hour.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HourlyForecast {
    pub time: NaiveDateTime,
    pub temperature_c: Option<f64>,
    pub weather_code: Option<u8>,
    pub precipitation_probability: Option<u8>,
    pub wind_speed_kmh: Option<f64>,
    pub wind_gusts_kmh: Option<f64>,
}

impl WeatherReading {
    /// Whether the reading is no older than `max_age` at `now`. A reading
    /// marked stale is never fresh.
    pub fn is_fresh(&self, now: DateTime<Utc>, max_age: Duration) -> bool {
        !self.stale && age_within(self.fetched_at, now, max_age)
    }
}

fn age_within(fetched_at: DateTime<Utc>, now: DateTime<Utc>, limit: Duration) -> bool {
    let age = now.signed_duration_since(fetched_at);
    match chrono::Duration::from_std(limit) {
        Ok(limit) => age <= limit,
        Err(_) => true,
    }
}

/// Short Turkish description of a WMO weather interpretation code, as used by
/// Open-Meteo.
pub fn describe_wmo(code: u8) -> &'static str {
    match code {
        0 => "açık",
        1 => "az bulutlu",
        2 => "parçalı bulutlu",
        3 => "kapalı",
        45 => "sisli",
        48 => "kırağılı sis",
        51 => "hafif çisenti",
        53 => "çisenti",
        55 => "yoğun çisenti",
        56 | 57 => "dondurucu çisenti",
        61 => "hafif yağmurlu",
        63 => "yağmurlu",
        65 => "kuvvetli yağmurlu",
        66 | 67 => "dondurucu yağmur",
        71 => "hafif karlı",
        73 => "karlı",
        75 => "yoğun karlı",
        77 => "kar taneli",
        80 => "hafif sağanak",
        81 => "sağanak",
        82 => "şiddetli sağanak",
        85 => "hafif kar sağanağı",
        86 => "yoğun kar sağanağı",
        95 => "gök gürültülü fırtına",
        96 | 99 => "dolulu fırtına",
        _ => "bilinmeyen hava",
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WeatherError {
    Config(String),
    /// Connection, DNS, TLS or timeout failure.
    Transport(String),
    /// Non-2xx HTTP status.
    Status(u16),
    /// Body was not the expected Open-Meteo JSON shape.
    Parse(String),
}

impl fmt::Display for WeatherError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Config(detail) => write!(f, "weather config: {detail}"),
            Self::Transport(detail) => write!(f, "weather transport: {detail}"),
            Self::Status(code) => write!(f, "weather http status {code}"),
            Self::Parse(detail) => write!(f, "weather response: {detail}"),
        }
    }
}

impl std::error::Error for WeatherError {}

#[derive(Deserialize)]
struct ForecastResponse {
    timezone: String,
    current: CurrentBlock,
    daily: DailyBlock,
    #[serde(default)]
    hourly: Option<HourlyBlock>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct HourlyBlock {
    time: Vec<String>,
    temperature_2m: Vec<Option<f64>>,
    weather_code: Vec<Option<f64>>,
    precipitation_probability: Vec<Option<f64>>,
    wind_speed_10m: Vec<Option<f64>>,
    wind_gusts_10m: Vec<Option<f64>>,
}

fn finite(value: Option<f64>) -> Option<f64> {
    value.filter(|v| v.is_finite())
}

/// Hourly steps with a parsable time; a missing column leaves its values `None`.
fn hourly_steps(block: Option<HourlyBlock>) -> Vec<HourlyForecast> {
    let Some(b) = block else {
        return Vec::new();
    };
    let at = |v: &[Option<f64>], i: usize| v.get(i).copied().flatten();
    b.time
        .iter()
        .enumerate()
        .filter_map(|(i, t)| {
            let time = NaiveDateTime::parse_from_str(t, LOCAL_TIME_FORMAT).ok()?;
            Some(HourlyForecast {
                time,
                temperature_c: finite(at(&b.temperature_2m, i)),
                weather_code: finite(at(&b.weather_code, i))
                    .filter(|c| (0.0..=255.0).contains(c))
                    .map(|c| c as u8),
                precipitation_probability: percent(at(&b.precipitation_probability, i)),
                wind_speed_kmh: finite(at(&b.wind_speed_10m, i)),
                wind_gusts_kmh: finite(at(&b.wind_gusts_10m, i)),
            })
        })
        .take(48)
        .collect()
}

#[derive(Deserialize)]
struct CurrentBlock {
    time: String,
    temperature_2m: f64,
    apparent_temperature: f64,
    weather_code: u8,
    precipitation_probability: Option<f64>,
    #[serde(default)]
    wind_speed_10m: Option<f64>,
    #[serde(default)]
    wind_gusts_10m: Option<f64>,
}

#[derive(Deserialize)]
struct DailyBlock {
    time: Vec<String>,
    temperature_2m_min: Vec<Option<f64>>,
    temperature_2m_max: Vec<Option<f64>>,
    precipitation_probability_max: Vec<Option<f64>>,
    sunrise: Vec<String>,
    sunset: Vec<String>,
}

fn first<T: Clone>(values: &[T], name: &str) -> Result<T, WeatherError> {
    values
        .first()
        .cloned()
        .ok_or_else(|| WeatherError::Parse(format!("daily.{name} is empty")))
}

fn local_time(value: &str, name: &str) -> Result<NaiveDateTime, WeatherError> {
    NaiveDateTime::parse_from_str(value, LOCAL_TIME_FORMAT)
        .map_err(|_| WeatherError::Parse(format!("{name} is not a local time")))
}

fn percent(value: Option<f64>) -> Option<u8> {
    value
        .filter(|value| value.is_finite())
        .map(|value| value.round().clamp(0.0, 100.0) as u8)
}

/// Parse an Open-Meteo forecast body requested with this crate's fields.
pub fn parse_forecast(
    body: &str,
    fetched_at: DateTime<Utc>,
) -> Result<WeatherReading, WeatherError> {
    let response: ForecastResponse = serde_json::from_str(body).map_err(|error| {
        WeatherError::Parse(format!("invalid JSON shape at line {}", error.line()))
    })?;
    let daily = response.daily;
    let valid_for = NaiveDate::parse_from_str(&first(&daily.time, "time")?, "%Y-%m-%d")
        .map_err(|_| WeatherError::Parse("daily.time is not a date".into()))?;
    let temperature_min_c = first(&daily.temperature_2m_min, "temperature_2m_min")?
        .ok_or_else(|| WeatherError::Parse("daily.temperature_2m_min is null".into()))?;
    let temperature_max_c = first(&daily.temperature_2m_max, "temperature_2m_max")?
        .ok_or_else(|| WeatherError::Parse("daily.temperature_2m_max is null".into()))?;
    let precipitation_probability_max = daily
        .precipitation_probability_max
        .first()
        .copied()
        .and_then(percent);
    let current = response.current;
    Ok(WeatherReading {
        fetched_at,
        valid_for,
        observed_at: local_time(&current.time, "current.time")?,
        timezone: response.timezone,
        temperature_c: current.temperature_2m,
        apparent_temperature_c: current.apparent_temperature,
        weather_code: current.weather_code,
        description: describe_wmo(current.weather_code).to_string(),
        precipitation_probability: percent(current.precipitation_probability),
        precipitation_probability_max,
        temperature_min_c,
        temperature_max_c,
        sunrise: local_time(&first(&daily.sunrise, "sunrise")?, "daily.sunrise")?,
        sunset: local_time(&first(&daily.sunset, "sunset")?, "daily.sunset")?,
        stale: false,
        wind_speed_kmh: finite(current.wind_speed_10m),
        wind_gusts_kmh: finite(current.wind_gusts_10m),
        hourly: hourly_steps(response.hourly),
    })
}

/// Blocking Open-Meteo client.
pub struct OpenMeteoClient {
    config: WeatherConfig,
    agent: ureq::Agent,
}

impl OpenMeteoClient {
    pub fn new(config: WeatherConfig) -> Self {
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(config.timeout)
            .timeout(config.timeout)
            .redirects(0)
            .build();
        Self { config, agent }
    }

    pub fn config(&self) -> &WeatherConfig {
        &self.config
    }

    /// One HTTP request. `now` is the caller's clock and becomes `fetched_at`.
    pub fn fetch(&self, now: DateTime<Utc>) -> Result<WeatherReading, WeatherError> {
        let url = format!("{}/v1/forecast", self.config.base_url.trim_end_matches('/'));
        let latitude = format!("{:.4}", self.config.latitude);
        let longitude = format!("{:.4}", self.config.longitude);
        let response = self
            .agent
            .get(&url)
            .query("latitude", &latitude)
            .query("longitude", &longitude)
            .query("current", CURRENT_FIELDS)
            .query("daily", DAILY_FIELDS)
            .query("hourly", HOURLY_FIELDS)
            .query("forecast_hours", &FORECAST_HOURS.to_string())
            .query("timezone", &self.config.timezone)
            .query("forecast_days", "1")
            .call()
            .map_err(|error| match error {
                ureq::Error::Status(code, _) => WeatherError::Status(code),
                ureq::Error::Transport(transport) => {
                    WeatherError::Transport(transport.kind().to_string())
                }
            })?;
        let body = response
            .into_string()
            .map_err(|error| WeatherError::Transport(error.kind().to_string()))?;
        parse_forecast(&body, now)
    }
}

/// Storage for the last good reading. The SQLite implementation is wired in
/// the core at integration time.
pub trait Cache {
    fn load(&self) -> Option<WeatherReading>;
    fn store(&self, reading: &WeatherReading);
}

#[derive(Default)]
pub struct MemoryCache {
    reading: Mutex<Option<WeatherReading>>,
}

impl MemoryCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_reading(reading: WeatherReading) -> Self {
        Self {
            reading: Mutex::new(Some(reading)),
        }
    }
}

impl Cache for MemoryCache {
    fn load(&self) -> Option<WeatherReading> {
        self.reading
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or(None)
    }

    fn store(&self, reading: &WeatherReading) {
        if let Ok(mut guard) = self.reading.lock() {
            *guard = Some(reading.clone());
        }
    }
}

/// Freshness policy for [`WeatherSource`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Freshness {
    /// A cached reading younger than this is served without a request (hourly).
    pub max_age: Duration,
    /// After a failed refresh, a cached reading younger than this is served
    /// flagged stale; older readings are dropped (`None`).
    pub max_stale: Duration,
    /// Minimum wait after a failed request before trying again.
    pub retry_after: Duration,
}

impl Default for Freshness {
    fn default() -> Self {
        Self {
            max_age: Duration::from_secs(60 * 60),
            max_stale: Duration::from_secs(6 * 60 * 60),
            retry_after: Duration::from_secs(10 * 60),
        }
    }
}

/// Cache-first weather source for the heartbeat loop.
pub struct WeatherSource<C: Cache> {
    client: OpenMeteoClient,
    cache: C,
    freshness: Freshness,
    last_failure: Option<DateTime<Utc>>,
    last_error: Option<WeatherError>,
}

impl<C: Cache> WeatherSource<C> {
    pub fn new(client: OpenMeteoClient, cache: C, freshness: Freshness) -> Self {
        Self {
            client,
            cache,
            freshness,
            last_failure: None,
            last_error: None,
        }
    }

    pub fn cache(&self) -> &C {
        &self.cache
    }

    /// Last fetch failure (no coordinates or response content), for status.
    pub fn last_error(&self) -> Option<&WeatherError> {
        self.last_error.as_ref()
    }

    /// Fresh cached reading, else a new fetch; on failure the cached reading
    /// flagged `stale: true` if it is within `max_stale`, else `None`.
    pub fn latest(&mut self, now: DateTime<Utc>) -> Option<WeatherReading> {
        let cached = self.cache.load();
        if let Some(reading) = &cached {
            if reading.is_fresh(now, self.freshness.max_age) {
                return cached;
            }
        }
        let backing_off = self.last_failure.is_some_and(|failed_at| {
            age_within(failed_at, now, self.freshness.retry_after) && failed_at <= now
        });
        if !backing_off {
            match self.client.fetch(now) {
                Ok(reading) => {
                    self.cache.store(&reading);
                    self.last_failure = None;
                    self.last_error = None;
                    return Some(reading);
                }
                Err(error) => {
                    self.last_failure = Some(now);
                    self.last_error = Some(error);
                }
            }
        }
        cached
            .filter(|reading| age_within(reading.fetched_at, now, self.freshness.max_stale))
            .map(|mut reading| {
                reading.stale = true;
                reading
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wmo_codes_map_to_turkish() {
        assert_eq!(describe_wmo(0), "açık");
        assert_eq!(describe_wmo(2), "parçalı bulutlu");
        assert_eq!(describe_wmo(81), "sağanak");
        assert_eq!(describe_wmo(99), "dolulu fırtına");
        assert_eq!(describe_wmo(42), "bilinmeyen hava");
        for code in [
            0, 1, 2, 3, 45, 48, 51, 53, 55, 56, 57, 61, 63, 65, 66, 67, 71, 73, 75, 77, 80, 81, 82,
            85, 86, 95, 96, 99,
        ] {
            assert_ne!(describe_wmo(code), "bilinmeyen hava", "code {code}");
        }
    }

    #[test]
    fn config_rejects_bad_coordinates() {
        assert!(WeatherConfig::new(91.0, 0.0).is_err());
        assert!(WeatherConfig::new(0.0, -181.0).is_err());
        assert!(WeatherConfig::new(f64::NAN, 0.0).is_err());
        assert!(WeatherConfig::new(41.0, 29.0).is_ok());
    }

    #[test]
    fn errors_do_not_echo_coordinates() {
        let error = WeatherConfig::new(95.123, 29.0).unwrap_err();
        assert!(!error.to_string().contains("95.123"));
    }
}
