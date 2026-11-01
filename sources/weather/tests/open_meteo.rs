use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use neith_weather::{
    parse_forecast, Cache, Freshness, MemoryCache, OpenMeteoClient, WeatherConfig, WeatherError,
    WeatherReading, WeatherSource,
};

const FIXTURE: &str = include_str!("fixtures/forecast.json");

#[derive(Clone)]
enum Reply {
    Ok(String),
    Status(u16),
    Hang(Duration),
}

struct FakeServer {
    base_url: String,
    hits: Arc<AtomicUsize>,
    requests: Arc<Mutex<Vec<String>>>,
}

impl FakeServer {
    fn start(reply: Reply) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind fake server");
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let hits = Arc::new(AtomicUsize::new(0));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let (thread_hits, thread_requests) = (hits.clone(), requests.clone());
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                thread_hits.fetch_add(1, Ordering::SeqCst);
                let reply = reply.clone();
                let requests = thread_requests.clone();
                thread::spawn(move || serve(stream, reply, requests));
            }
        });
        Self {
            base_url,
            hits,
            requests,
        }
    }

    fn hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }

    fn client(&self) -> OpenMeteoClient {
        OpenMeteoClient::new(config().with_base_url(&self.base_url))
    }
}

fn serve(mut stream: TcpStream, reply: Reply, requests: Arc<Mutex<Vec<String>>>) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut request_line = String::new();
    let _ = reader.read_line(&mut request_line);
    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) if line == "\r\n" => break,
            Ok(_) => {}
            Err(_) => return,
        }
    }
    requests
        .lock()
        .unwrap()
        .push(request_line.trim_end().to_string());
    let (status, body) = match reply {
        Reply::Ok(body) => ("200 OK".to_string(), body),
        Reply::Status(code) => (
            format!("{code} Error"),
            "{\"error\":true,\"reason\":\"fake\"}".to_string(),
        ),
        Reply::Hang(duration) => {
            thread::sleep(duration);
            return;
        }
    };
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes());
}

fn config() -> WeatherConfig {
    WeatherConfig::new(41.0, 29.0)
        .unwrap()
        .with_timeout(Duration::from_millis(500))
}

fn at(hour: u32, minute: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 10, 31, hour, minute, 0).unwrap()
}

/// A base URL nothing listens on: bind, read the port, drop the listener.
fn refused_client() -> OpenMeteoClient {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    OpenMeteoClient::new(config().with_base_url(format!("http://{address}")))
}

fn cached_reading(fetched_at: DateTime<Utc>) -> WeatherReading {
    parse_forecast(FIXTURE, fetched_at).unwrap()
}

#[test]
fn fixture_parses_into_reading() {
    let reading = parse_forecast(FIXTURE, at(17, 5)).unwrap();
    assert_eq!(reading.fetched_at, at(17, 5));
    assert_eq!(
        reading.valid_for,
        NaiveDate::from_ymd_opt(2026, 10, 31).unwrap()
    );
    assert_eq!(reading.timezone, "Europe/Istanbul");
    assert_eq!(reading.temperature_c, 13.9);
    assert_eq!(reading.apparent_temperature_c, 12.8);
    assert_eq!(reading.weather_code, 3);
    assert_eq!(reading.description, "kapalı");
    assert_eq!(reading.precipitation_probability, Some(0));
    assert_eq!(reading.precipitation_probability_max, Some(20));
    assert_eq!(reading.temperature_min_c, 13.8);
    assert_eq!(reading.temperature_max_c, 16.0);
    assert_eq!(reading.sunrise.format("%H:%M").to_string(), "07:33");
    assert_eq!(reading.sunset.format("%H:%M").to_string(), "18:01");
    assert!(!reading.stale);
}

#[test]
fn hourly_steps_and_wind_parse_and_old_readings_still_load() {
    // The fixture predates the hourly block: no steps, no wind.
    let reading = parse_forecast(FIXTURE, at(17, 5)).unwrap();
    assert!(reading.hourly.is_empty());
    assert_eq!(reading.wind_speed_kmh, None);
    let mut body: serde_json::Value = serde_json::from_str(FIXTURE).unwrap();
    body["current"]["wind_speed_10m"] = serde_json::json!(31.4);
    body["current"]["wind_gusts_10m"] = serde_json::json!(55.0);
    body["hourly"] = serde_json::json!({
        "time": ["2026-10-31T20:00", "2026-10-31T21:00", "bad"],
        "temperature_2m": [13.5, null, 1.0],
        "weather_code": [61, 95, 0],
        "precipitation_probability": [65, 80, 0],
        "wind_speed_10m": [20.0, 52.5, 0.0],
        "wind_gusts_10m": [35.0]
    });
    let reading = parse_forecast(&body.to_string(), at(17, 5)).unwrap();
    assert_eq!(reading.wind_speed_kmh, Some(31.4));
    assert_eq!(reading.wind_gusts_kmh, Some(55.0));
    assert_eq!(reading.hourly.len(), 2);
    let h = &reading.hourly[1];
    assert_eq!(h.time.format("%H:%M").to_string(), "21:00");
    assert_eq!((h.temperature_c, h.weather_code), (None, Some(95)));
    assert_eq!(h.precipitation_probability, Some(80));
    assert_eq!((h.wind_speed_kmh, h.wind_gusts_kmh), (Some(52.5), None));
    // A reading cached before these fields existed still deserializes.
    let mut old = serde_json::to_value(&reading).unwrap();
    for key in ["hourly", "wind_speed_kmh", "wind_gusts_kmh"] {
        old.as_object_mut().unwrap().remove(key);
    }
    let old: WeatherReading = serde_json::from_value(old).unwrap();
    assert!(old.hourly.is_empty() && old.wind_speed_kmh.is_none());
}

#[test]
fn reading_round_trips_through_json() {
    let reading = cached_reading(at(17, 5));
    let json = serde_json::to_string(&reading).unwrap();
    let back: WeatherReading = serde_json::from_str(&json).unwrap();
    assert_eq!(back, reading);
}

#[test]
fn freshness_follows_max_age_and_stale_flag() {
    let mut reading = cached_reading(at(17, 0));
    let hour = Duration::from_secs(3600);
    assert!(reading.is_fresh(at(17, 59), hour));
    assert!(reading.is_fresh(at(18, 0), hour));
    assert!(!reading.is_fresh(at(18, 1), hour));
    reading.stale = true;
    assert!(!reading.is_fresh(at(17, 1), hour));
}

#[test]
fn fetch_sends_expected_query_and_parses() {
    let server = FakeServer::start(Reply::Ok(FIXTURE.to_string()));
    let reading = server.client().fetch(at(17, 5)).unwrap();
    assert_eq!(reading.description, "kapalı");
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    let line = &requests[0];
    assert!(line.starts_with("GET /v1/forecast?"), "{line}");
    for expected in [
        "latitude=41.0000",
        "longitude=29.0000",
        "timezone=Europe%2FIstanbul",
        "forecast_days=1",
        "weather_code",
        "temperature_2m_min",
        "sunrise",
        "hourly=",
        "wind_speed_10m",
        "forecast_hours=6",
    ] {
        assert!(line.contains(expected), "missing {expected} in {line}");
    }
    assert!(!line.contains("apikey"));
}

#[test]
fn server_error_is_reported_as_status() {
    let server = FakeServer::start(Reply::Status(500));
    assert_eq!(
        server.client().fetch(at(17, 5)),
        Err(WeatherError::Status(500))
    );
}

#[test]
fn malformed_json_is_a_parse_error() {
    let server = FakeServer::start(Reply::Ok("{\"current\": [".to_string()));
    assert!(matches!(
        server.client().fetch(at(17, 5)),
        Err(WeatherError::Parse(_))
    ));
    let server = FakeServer::start(Reply::Ok("{\"latitude\": 41.0}".to_string()));
    assert!(matches!(
        server.client().fetch(at(17, 5)),
        Err(WeatherError::Parse(_))
    ));
}

#[test]
fn empty_daily_arrays_are_a_parse_error() {
    let mut value: serde_json::Value = serde_json::from_str(FIXTURE).unwrap();
    value["daily"]["time"] = serde_json::json!([]);
    let error = parse_forecast(&value.to_string(), at(17, 5)).unwrap_err();
    assert!(matches!(error, WeatherError::Parse(_)));
}

#[test]
fn slow_server_times_out() {
    let server = FakeServer::start(Reply::Hang(Duration::from_secs(5)));
    let started = Instant::now();
    let result = server.client().fetch(at(17, 5));
    assert!(
        matches!(result, Err(WeatherError::Transport(_))),
        "{result:?}"
    );
    assert!(started.elapsed() < Duration::from_secs(3));
}

#[test]
fn refused_connection_is_transport_error() {
    assert!(matches!(
        refused_client().fetch(at(17, 5)),
        Err(WeatherError::Transport(_))
    ));
}

#[test]
fn latest_serves_fresh_cache_without_request() {
    let server = FakeServer::start(Reply::Ok(FIXTURE.to_string()));
    let cache = MemoryCache::with_reading(cached_reading(at(17, 0)));
    let mut source = WeatherSource::new(server.client(), cache, Freshness::default());
    let reading = source.latest(at(17, 30)).unwrap();
    assert!(!reading.stale);
    assert_eq!(reading.fetched_at, at(17, 0));
    assert_eq!(server.hits(), 0);
}

#[test]
fn latest_fetches_when_expired_and_stores() {
    let server = FakeServer::start(Reply::Ok(FIXTURE.to_string()));
    let cache = MemoryCache::with_reading(cached_reading(at(15, 0)));
    let mut source = WeatherSource::new(server.client(), cache, Freshness::default());
    let reading = source.latest(at(17, 0)).unwrap();
    assert_eq!(reading.fetched_at, at(17, 0));
    assert!(!reading.stale);
    assert_eq!(server.hits(), 1);
    assert_eq!(source.cache().load().unwrap().fetched_at, at(17, 0));
    // The new reading is fresh for the next hour: no further request.
    source.latest(at(17, 45)).unwrap();
    assert_eq!(server.hits(), 1);
}

#[test]
fn latest_without_cache_fetches_then_none_on_failure() {
    let server = FakeServer::start(Reply::Ok(FIXTURE.to_string()));
    let mut source = WeatherSource::new(server.client(), MemoryCache::new(), Freshness::default());
    assert!(source.latest(at(17, 0)).is_some());

    let mut offline =
        WeatherSource::new(refused_client(), MemoryCache::new(), Freshness::default());
    assert_eq!(offline.latest(at(17, 0)), None);
    assert!(matches!(
        offline.last_error(),
        Some(WeatherError::Transport(_))
    ));
}

#[test]
fn failed_refresh_returns_stale_reading_flagged() {
    let server = FakeServer::start(Reply::Status(500));
    let cache = MemoryCache::with_reading(cached_reading(at(15, 0)));
    let mut source = WeatherSource::new(server.client(), cache, Freshness::default());
    let reading = source.latest(at(17, 0)).unwrap();
    assert!(reading.stale);
    assert_eq!(reading.fetched_at, at(15, 0));
    assert!(!reading.is_fresh(at(17, 0), Duration::from_secs(3600)));
    // The cache itself keeps the original, unflagged reading.
    assert!(!source.cache().load().unwrap().stale);
    assert_eq!(source.last_error(), Some(&WeatherError::Status(500)));
}

#[test]
fn malformed_refresh_returns_stale_reading() {
    let server = FakeServer::start(Reply::Ok("not json".to_string()));
    let cache = MemoryCache::with_reading(cached_reading(at(15, 0)));
    let mut source = WeatherSource::new(server.client(), cache, Freshness::default());
    assert!(source.latest(at(17, 0)).unwrap().stale);
}

#[test]
fn reading_older_than_max_stale_is_dropped() {
    let cache = MemoryCache::with_reading(cached_reading(at(5, 0)));
    let mut source = WeatherSource::new(refused_client(), cache, Freshness::default());
    // 6 h is the default stale limit: 11:00 still stale-served, 11:01 dropped.
    assert!(source.latest(at(11, 0)).unwrap().stale);
    let cache = MemoryCache::with_reading(cached_reading(at(5, 0)));
    let mut source = WeatherSource::new(refused_client(), cache, Freshness::default());
    assert_eq!(source.latest(at(11, 1)), None);
}

#[test]
fn failure_backs_off_before_retrying() {
    let server = FakeServer::start(Reply::Status(503));
    let cache = MemoryCache::with_reading(cached_reading(at(15, 0)));
    let mut source = WeatherSource::new(server.client(), cache, Freshness::default());
    assert!(source.latest(at(17, 0)).unwrap().stale);
    assert!(source.latest(at(17, 5)).unwrap().stale);
    assert_eq!(server.hits(), 1);
    assert!(source.latest(at(17, 11)).unwrap().stale);
    assert_eq!(server.hits(), 2);
}

#[test]
fn recovery_after_failure_clears_stale_state() {
    let failing = FakeServer::start(Reply::Status(500));
    let cache = MemoryCache::with_reading(cached_reading(at(15, 0)));
    let mut source = WeatherSource::new(failing.client(), cache, Freshness::default());
    assert!(source.latest(at(17, 0)).unwrap().stale);

    let healthy = FakeServer::start(Reply::Ok(FIXTURE.to_string()));
    let cache = MemoryCache::with_reading(source.cache().load().unwrap());
    let mut source = WeatherSource::new(healthy.client(), cache, Freshness::default());
    let reading = source.latest(at(17, 20)).unwrap();
    assert!(!reading.stale);
    assert_eq!(reading.fetched_at, at(17, 20));
    assert_eq!(source.last_error(), None);
}
