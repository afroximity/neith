//! Runtime configuration `config/neith.toml` (ADR 006, ADR 008): schedule, quiet
//! hours, communication budget, novelty window, provider connector, retention,
//! behaviours, and the inbound phone pipeline (ADR 014: telephony inbox, speech-
//! to-text connector, disposition dice). A missing file means the defaults.
use anyhow::{anyhow, bail, ensure, Result};
use chrono::{DateTime, NaiveDate, NaiveTime, TimeZone, Timelike, Utc};
use chrono_tz::Tz;
use serde::Deserialize;
use std::path::{Path, PathBuf};

/// Provider connectors `[provider] connector` and `NEITH_PROVIDER` accept (ADR 007).
/// `openai-compatible` (agent P, ADR 013) is any HTTP endpoint with that API
/// shape: a hosted API, a router, or a local server.
pub const CONNECTORS: &[&str] = &["disabled", "fake", "claude-code", "openai-compatible"];

/// `[provider]`: which connector phrases behaviour text, and how to reach it.
#[derive(Debug, Clone, PartialEq)]
pub struct ProviderSettings {
    /// `disabled`, `fake` or `claude-code`; `NEITH_PROVIDER` overrides it.
    pub connector: String,
    /// Gateway socket of the `claude-code` connector.
    pub socket: PathBuf,
    /// Deadline of one provider call in seconds, `5..=300`.
    pub timeout_s: u32,
    /// HTTP connectors (`openai-compatible`): endpoint base URL, model name and
    /// the name of the environment variable holding the API key (never the key).
    pub base_url: Option<String>,
    pub model: Option<String>,
    pub api_key_env: Option<String>,
}
impl Default for ProviderSettings {
    fn default() -> Self {
        Self {
            connector: "disabled".into(),
            socket: PathBuf::from("/run/neith/provider.sock"),
            timeout_s: 60,
            base_url: None,
            model: None,
            api_key_env: None,
        }
    }
}

/// Speech-to-text connectors `[stt] connector` accepts (ADR 014).
pub const STT_CONNECTORS: &[&str] = &["disabled", "fake", "service"];

/// `[telephony]` (ADR 014): the inbound inbox and the call voice defaults.
#[derive(Debug, Clone, PartialEq)]
pub struct TelephonySettings {
    /// Poll the telephony daemon's inbox for owner recordings.
    pub inbound: bool,
    /// Telephony daemon socket (inbox and ack).
    pub socket: PathBuf,
    /// Seconds between inbox polls, `1..=300`.
    pub poll_s: u32,
    /// Default atmosphere profile of every call (`none`, `line`, `old-line`, `ominous`).
    pub atmosphere: Option<String>,
    /// Preferred TTS engine of every call; unset leaves it to the daemon.
    pub engine: Option<String>,
}
impl Default for TelephonySettings {
    fn default() -> Self {
        Self {
            inbound: false,
            socket: PathBuf::from("/run/neith/telephony.sock"),
            poll_s: 5,
            atmosphere: Some("line".into()),
            engine: None,
        }
    }
}

/// `[stt]` (ADR 014): which speech-to-text connector transcribes recordings.
#[derive(Debug, Clone, PartialEq)]
pub struct SttSettings {
    /// `disabled`, `fake` or `service` (the STT socket, spec interface 3).
    pub connector: String,
    pub socket: PathBuf,
    /// Deadline of one transcription in seconds, `5..=300`.
    pub timeout_s: u32,
    /// Spoken language hint (`[a-z]{2,3}`).
    pub language: String,
}
impl Default for SttSettings {
    fn default() -> Self {
        Self {
            connector: "disabled".into(),
            socket: PathBuf::from("/run/neith/stt.sock"),
            timeout_s: 60,
            language: "tr".into(),
        }
    }
}

/// `[disposition]` (ADR 014): the dice of phone replies. Minutes and days are
/// inclusive ranges `[lo, hi]`.
#[derive(Debug, Clone, PartialEq)]
pub struct DispositionSettings {
    /// Probability that a reply is silently dropped (never with key `9`).
    pub silence_p: f64,
    /// Probability that a later daily summary echoes the message days after.
    pub echo_p: f64,
    pub soon_minutes: (u32, u32),
    pub hours_minutes: (u32, u32),
    /// Latest local time of a `tomorrow` reply; the earliest is quiet_end + 30 min.
    pub tomorrow_latest: NaiveTime,
    /// Days of a `when_relevant` reply when no daily summary is configured.
    pub when_relevant_days: (u32, u32),
    /// Longest reply text in characters.
    pub max_chars: usize,
}
impl Default for DispositionSettings {
    fn default() -> Self {
        Self {
            silence_p: 0.1,
            echo_p: 0.05,
            soon_minutes: (2, 20),
            hours_minutes: (40, 300),
            tomorrow_latest: hm(21, 0),
            when_relevant_days: (1, 4),
            max_chars: 280,
        }
    }
}

/// `[behaviours] proactive*` (ADR 016): the proactive heartbeat check.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ProactiveSettings {
    /// Whether the check runs at all.
    pub enabled: bool,
    /// Minutes between checks outside quiet hours, `5..=1440`.
    pub minutes: u32,
    /// Hours a trigger stays quiet after it raised an alert, `1..=168`.
    pub alert_cooldown_hours: u32,
}
impl Default for ProactiveSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            minutes: 60,
            alert_cooldown_hours: 6,
        }
    }
}
/// Every tool the model may be offered (ADR 015).
pub const TOOL_NAMES: &[&str] = &[
    "web_search",
    "fetch_page",
    "weather",
    "memory_search",
    "remember",
    "create_reminder",
    "create_job",
    "list_jobs",
    "cancel_job",
    "play_clip",
];

/// `[tools]` (ADR 015): the tool loop of the model and its backends.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolSettings {
    /// Whether the model may call tools at all; off means one final answer.
    pub enabled: bool,
    /// Tool rounds before the model is asked for a final answer, `0..=8`.
    pub max_rounds: u32,
    /// Largest tool result handed back to the model, in bytes, `512..=16384`.
    pub max_result_bytes: usize,
    /// Wall time of one loop in seconds, `10..=600`.
    pub wall_s: u32,
    /// Tools offered (a subset of [`TOOL_NAMES`]).
    pub offer: Vec<String>,
    /// Behaviours worded in the compose step through the tool loop (JSON output).
    pub compose_behaviours: Vec<String>,
    /// Search and fetch service socket (spec interface 3).
    pub search_socket: PathBuf,
    /// Media clip service socket (spec interface 4).
    pub media_socket: PathBuf,
    /// Language hint of searches (`[a-z]{2,3}`).
    pub search_lang: String,
    /// Deadline of one search or fetch, `1..=120` seconds.
    pub search_timeout_s: u32,
    /// Deadline of one clip request, `1..=300` seconds.
    pub media_timeout_s: u32,
    /// `source` of clip requests: `local`, `yt-dlp` or `any`.
    pub media_source: String,
}
impl Default for ToolSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            max_rounds: 4,
            max_result_bytes: 4096,
            wall_s: 180,
            offer: TOOL_NAMES.iter().map(|t| (*t).to_owned()).collect(),
            compose_behaviours: ["owner_reply", "job_fire", "proactive_alert"]
                .map(String::from)
                .to_vec(),
            search_socket: PathBuf::from("/run/neith/search.sock"),
            media_socket: PathBuf::from("/run/neith/media.sock"),
            search_lang: "tr".into(),
            search_timeout_s: 20,
            media_timeout_s: 120,
            media_source: "any".into(),
        }
    }
}

/// `[retention]` (M2-05): ages in days after which the daily retention pass
/// redacts or deletes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Retention {
    /// Owner message text (event body, request, rendered payload) is redacted.
    pub owner_text_days: u32,
    /// Episodes expire and are deleted.
    pub episodes_days: u32,
    /// Other event text is redacted; heartbeat rows are deleted.
    pub events_days: u32,
    /// Phone recordings (audio, metadata file, transcript) are deleted; 0 keeps
    /// them forever (owner decision, ADR 014).
    pub recordings_days: u32,
}
impl Default for Retention {
    fn default() -> Self {
        Self {
            owner_text_days: 30,
            episodes_days: 180,
            events_days: 180,
            recordings_days: 0,
        }
    }
}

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
    pub provider: ProviderSettings,
    /// `None`: no retention pass (the unrestricted library default).
    pub retention: Option<Retention>,
    /// Local time of the daily summary; `None` disables it.
    pub daily_summary_at: Option<NaiveTime>,
    /// Whether repeated suppressions produce a pattern notice.
    pub pattern_notice: bool,
    pub telephony: TelephonySettings,
    pub stt: SttSettings,
    pub disposition: DispositionSettings,
    /// The proactive heartbeat check (ADR 016).
    pub proactive: ProactiveSettings,
    /// The tool loop (ADR 015).
    pub tools: ToolSettings,
    /// Whether the daily summary carries a weather line (owner decision
    /// 2026-11-01: weather is a tool, not a default fact; default false).
    pub summary_weather: bool,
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
            provider: ProviderSettings::default(),
            retention: Some(Retention::default()),
            daily_summary_at: Some(hm(8, 30)),
            pattern_notice: true,
            telephony: TelephonySettings::default(),
            stt: SttSettings::default(),
            disposition: DispositionSettings::default(),
            proactive: ProactiveSettings::default(),
            tools: ToolSettings::default(),
            summary_weather: false,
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
    #[serde(default)]
    provider: Provider,
    #[serde(default)]
    retention: RetentionFile,
    #[serde(default)]
    behaviours: Behaviours,
    #[serde(default)]
    telephony: TelephonyFile,
    #[serde(default)]
    stt: SttFile,
    #[serde(default)]
    disposition: DispositionFile,
    #[serde(default)]
    tools: ToolsFile,
}
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct ToolsFile {
    enabled: Option<bool>,
    max_rounds: Option<u32>,
    max_result_bytes: Option<usize>,
    wall_s: Option<u32>,
    offer: Option<Vec<String>>,
    compose_behaviours: Option<Vec<String>>,
    search_socket: Option<String>,
    media_socket: Option<String>,
    search_lang: Option<String>,
    search_timeout_s: Option<u32>,
    media_timeout_s: Option<u32>,
    media_source: Option<String>,
}
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct TelephonyFile {
    inbound: Option<bool>,
    socket: Option<String>,
    poll_s: Option<u32>,
    atmosphere: Option<String>,
    engine: Option<String>,
}
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct SttFile {
    connector: Option<String>,
    socket: Option<String>,
    timeout_s: Option<u32>,
    language: Option<String>,
}
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct DispositionFile {
    silence_p: Option<f64>,
    echo_p: Option<f64>,
    soon_minutes: Option<[u32; 2]>,
    hours_minutes: Option<[u32; 2]>,
    tomorrow_latest: Option<String>,
    when_relevant_days: Option<[u32; 2]>,
    max_chars: Option<usize>,
}
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Provider {
    connector: Option<String>,
    socket: Option<String>,
    timeout_s: Option<u32>,
    base_url: Option<String>,
    model: Option<String>,
    api_key_env: Option<String>,
}
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RetentionFile {
    owner_text_days: Option<u32>,
    episodes_days: Option<u32>,
    events_days: Option<u32>,
    recordings_days: Option<u32>,
}
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Behaviours {
    daily_summary: Option<bool>,
    daily_summary_at: Option<String>,
    pattern_notice: Option<bool>,
    proactive: Option<bool>,
    proactive_minutes: Option<u32>,
    alert_cooldown_hours: Option<u32>,
    summary_weather: Option<bool>,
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

fn socket_path(field: &str, socket: String) -> Result<PathBuf> {
    ensure!(
        socket.starts_with('/') && socket.len() <= 100,
        "{field} must be an absolute path"
    );
    Ok(PathBuf::from(socket))
}
/// `[a-z0-9_-]{1,32}`: atmosphere and engine names (the daemon decides which exist).
fn voice_name(field: &str, value: String) -> Result<Option<String>> {
    ensure!(
        !value.is_empty()
            && value.len() <= 32
            && value
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"-_".contains(&c)),
        "{field} must be 1..=32 of a-z, 0-9, - and _"
    );
    Ok(Some(value))
}
/// `[lo, hi]` with `min <= lo <= hi <= max`.
fn range(field: &str, [lo, hi]: [u32; 2], min: u32, max: u32) -> Result<(u32, u32)> {
    ensure!(
        lo >= min && lo <= hi && hi <= max,
        "{field} must be [lo, hi] with {min} <= lo <= hi <= {max}"
    );
    Ok((lo, hi))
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
            provider: ProviderSettings::default(),
            retention: None,
            daily_summary_at: None,
            pattern_notice: false,
            telephony: TelephonySettings::default(),
            stt: SttSettings::default(),
            disposition: DispositionSettings::default(),
            proactive: ProactiveSettings {
                enabled: false,
                ..ProactiveSettings::default()
            },
            tools: ToolSettings::default(),
            summary_weather: false,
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
        if let Some(name) = file.provider.connector {
            ensure!(
                CONNECTORS.contains(&name.as_str()),
                "provider connector must be disabled, fake, claude-code or openai-compatible"
            );
            c.provider.connector = name;
        }
        if let Some(socket) = file.provider.socket {
            c.provider.socket = socket_path("provider socket", socket)?;
        }
        if let Some(t) = file.provider.timeout_s {
            ensure!((5..=300).contains(&t), "provider timeout_s must be 5..=300");
            c.provider.timeout_s = t;
        }
        if let Some(url) = file.provider.base_url {
            ensure!(
                (url.starts_with("http://") || url.starts_with("https://"))
                    && url.len() <= 200
                    && !url.chars().any(|c| c.is_whitespace() || c.is_control()),
                "provider base_url must be an http(s) URL"
            );
            c.provider.base_url = Some(url);
        }
        if let Some(model) = file.provider.model {
            ensure!(
                !model.is_empty()
                    && model.len() <= 128
                    && !model.chars().any(|c| c.is_whitespace() || c.is_control()),
                "provider model must be 1..=128 characters without spaces"
            );
            c.provider.model = Some(model);
        }
        if let Some(name) = file.provider.api_key_env {
            ensure!(
                !name.is_empty()
                    && name.len() <= 64
                    && !name.starts_with(|c: char| c.is_ascii_digit())
                    && name
                        .bytes()
                        .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == b'_'),
                "provider api_key_env must be an environment variable name"
            );
            c.provider.api_key_env = Some(name);
        }
        let mut retention = Retention::default();
        for (field, value, slot) in [
            (
                "owner_text_days",
                file.retention.owner_text_days,
                &mut retention.owner_text_days,
            ),
            (
                "episodes_days",
                file.retention.episodes_days,
                &mut retention.episodes_days,
            ),
            (
                "events_days",
                file.retention.events_days,
                &mut retention.events_days,
            ),
        ] {
            if let Some(days) = value {
                ensure!((1..=3650).contains(&days), "{field} must be 1..=3650");
                *slot = days;
            }
        }
        if let Some(days) = file.retention.recordings_days {
            ensure!(days <= 3650, "recordings_days must be 0..=3650");
            retention.recordings_days = days;
        }
        c.retention = Some(retention);
        let t = file.telephony;
        if let Some(on) = t.inbound {
            c.telephony.inbound = on;
        }
        if let Some(socket) = t.socket {
            c.telephony.socket = socket_path("telephony socket", socket)?;
        }
        if let Some(p) = t.poll_s {
            ensure!((1..=300).contains(&p), "telephony poll_s must be 1..=300");
            c.telephony.poll_s = p;
        }
        if let Some(a) = t.atmosphere {
            c.telephony.atmosphere = voice_name("telephony atmosphere", a)?;
        }
        if let Some(e) = t.engine {
            c.telephony.engine = voice_name("telephony engine", e)?;
        }
        let stt = file.stt;
        if let Some(name) = stt.connector {
            ensure!(
                STT_CONNECTORS.contains(&name.as_str()),
                "stt connector must be disabled, fake or service"
            );
            c.stt.connector = name;
        }
        if let Some(socket) = stt.socket {
            c.stt.socket = socket_path("stt socket", socket)?;
        }
        if let Some(t) = stt.timeout_s {
            ensure!((5..=300).contains(&t), "stt timeout_s must be 5..=300");
            c.stt.timeout_s = t;
        }
        if let Some(l) = stt.language {
            ensure!(
                (2..=3).contains(&l.len()) && l.bytes().all(|b| b.is_ascii_lowercase()),
                "stt language must be a 2..3 letter code"
            );
            c.stt.language = l;
        }
        let d = file.disposition;
        for (field, value, slot) in [
            ("silence_p", d.silence_p, &mut c.disposition.silence_p),
            ("echo_p", d.echo_p, &mut c.disposition.echo_p),
        ] {
            if let Some(p) = value {
                ensure!((0.0..=1.0).contains(&p), "{field} must be 0..=1");
                *slot = p;
            }
        }
        if let Some(r) = d.soon_minutes {
            c.disposition.soon_minutes = range("soon_minutes", r, 0, 1440)?;
        }
        if let Some(r) = d.hours_minutes {
            c.disposition.hours_minutes = range("hours_minutes", r, 0, 2880)?;
        }
        if let Some(t) = d.tomorrow_latest {
            c.disposition.tomorrow_latest = parse_time("tomorrow_latest", &t)?;
        }
        if let Some(r) = d.when_relevant_days {
            c.disposition.when_relevant_days = range("when_relevant_days", r, 1, 30)?;
        }
        if let Some(n) = d.max_chars {
            ensure!(
                (20..=1000).contains(&n),
                "disposition max_chars must be 20..=1000"
            );
            c.disposition.max_chars = n;
        }
        if let Some(t) = file.behaviours.daily_summary_at {
            c.daily_summary_at = Some(parse_time("daily_summary_at", &t)?);
        }
        if file.behaviours.daily_summary == Some(false) {
            c.daily_summary_at = None;
        }
        if let Some(on) = file.behaviours.pattern_notice {
            c.pattern_notice = on;
        }
        if let Some(on) = file.behaviours.proactive {
            c.proactive.enabled = on;
        }
        if let Some(m) = file.behaviours.proactive_minutes {
            ensure!(
                (5..=1440).contains(&m),
                "proactive_minutes must be 5..=1440"
            );
            c.proactive.minutes = m;
        }
        if let Some(h) = file.behaviours.alert_cooldown_hours {
            ensure!(
                (1..=168).contains(&h),
                "alert_cooldown_hours must be 1..=168"
            );
            c.proactive.alert_cooldown_hours = h;
        }
        if let Some(on) = file.behaviours.summary_weather {
            c.summary_weather = on;
        }
        let t = file.tools;
        if let Some(on) = t.enabled {
            c.tools.enabled = on;
        }
        if let Some(n) = t.max_rounds {
            ensure!(n <= 8, "tools max_rounds must be 0..=8");
            c.tools.max_rounds = n;
        }
        if let Some(n) = t.max_result_bytes {
            ensure!(
                (512..=16_384).contains(&n),
                "tools max_result_bytes must be 512..=16384"
            );
            c.tools.max_result_bytes = n;
        }
        if let Some(n) = t.wall_s {
            ensure!((10..=600).contains(&n), "tools wall_s must be 10..=600");
            c.tools.wall_s = n;
        }
        if let Some(offer) = t.offer {
            for name in &offer {
                ensure!(
                    TOOL_NAMES.contains(&name.as_str()),
                    "unknown tool in tools offer"
                );
            }
            c.tools.offer = offer;
        }
        if let Some(list) = t.compose_behaviours {
            ensure!(
                list.len() <= 16 && list.iter().all(|b| neith_providers::is_identifier(b)),
                "tools compose_behaviours must be behaviour names"
            );
            c.tools.compose_behaviours = list;
        }
        if let Some(socket) = t.search_socket {
            c.tools.search_socket = socket_path("tools search_socket", socket)?;
        }
        if let Some(socket) = t.media_socket {
            c.tools.media_socket = socket_path("tools media_socket", socket)?;
        }
        if let Some(l) = t.search_lang {
            ensure!(
                (2..=3).contains(&l.len()) && l.bytes().all(|b| b.is_ascii_lowercase()),
                "tools search_lang must be a 2..3 letter code"
            );
            c.tools.search_lang = l;
        }
        if let Some(n) = t.search_timeout_s {
            ensure!(
                (1..=120).contains(&n),
                "tools search_timeout_s must be 1..=120"
            );
            c.tools.search_timeout_s = n;
        }
        if let Some(n) = t.media_timeout_s {
            ensure!(
                (1..=300).contains(&n),
                "tools media_timeout_s must be 1..=300"
            );
            c.tools.media_timeout_s = n;
        }
        if let Some(source) = t.media_source {
            ensure!(
                ["local", "yt-dlp", "any"].contains(&source.as_str()),
                "tools media_source must be local, yt-dlp or any"
            );
            c.tools.media_source = source;
        }
        Ok(c)
    }
    /// Applies `NEITH_PROVIDER` (when set and non-empty) over `[provider] connector`.
    pub fn override_connector(&mut self, name: Option<&str>) -> Result<()> {
        if let Some(name) = name.filter(|n| !n.is_empty()) {
            ensure!(
                CONNECTORS.contains(&name),
                "provider must be disabled, fake, claude-code or openai-compatible"
            );
            self.provider.connector = name.to_owned();
        }
        Ok(())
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
    /// Turkish weekday name of the local date of `now`.
    pub fn weekday_tr(&self, now: DateTime<Utc>) -> &'static str {
        use chrono::Datelike;
        const DAYS: [&str; 7] = [
            "Pazartesi",
            "Salı",
            "Çarşamba",
            "Perşembe",
            "Cuma",
            "Cumartesi",
            "Pazar",
        ];
        DAYS[now
            .with_timezone(&self.timezone)
            .weekday()
            .num_days_from_monday() as usize]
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
            "provider": self.provider.connector,
            "daily_summary_at": self.daily_summary_at.map(|t| t.format("%H:%M").to_string()),
            "pattern_notice": self.pattern_notice,
            "proactive": self.proactive.enabled.then(|| serde_json::json!({
                "minutes": self.proactive.minutes,
                "alert_cooldown_hours": self.proactive.alert_cooldown_hours})),
            "retention": self.retention.map(|r| serde_json::json!({
                "owner_text_days": r.owner_text_days, "episodes_days": r.episodes_days,
                "events_days": r.events_days, "recordings_days": r.recordings_days})),
            "telephony": {"inbound": self.telephony.inbound, "atmosphere": self.telephony.atmosphere,
                          "engine": self.telephony.engine},
            "stt": self.stt.connector,
            "disposition": {"silence_p": self.disposition.silence_p, "echo_p": self.disposition.echo_p},
            "tools": {"enabled": self.tools.enabled, "max_rounds": self.tools.max_rounds,
                      "offer": self.tools.offer},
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
        let c = RuntimeConfig::from_toml(
            "[provider]\nconnector = \"fake\"\ntimeout_s = 30\n[retention]\nowner_text_days = 7\n\
             [behaviours]\ndaily_summary = false\npattern_notice = false\n",
        )
        .unwrap();
        assert_eq!(
            (c.provider.connector.as_str(), c.provider.timeout_s),
            ("fake", 30)
        );
        assert_eq!(c.retention.unwrap().owner_text_days, 7);
        assert_eq!(c.retention.unwrap().episodes_days, 180);
        assert_eq!((c.daily_summary_at, c.pattern_notice), (None, false));
        assert_eq!(c.proactive, ProactiveSettings::default());
        let c = RuntimeConfig::from_toml(
            "[behaviours]\nproactive = false\nproactive_minutes = 30\nalert_cooldown_hours = 12\n",
        )
        .unwrap();
        assert_eq!(
            c.proactive,
            ProactiveSettings {
                enabled: false,
                minutes: 30,
                alert_cooldown_hours: 12
            }
        );
        assert!(!RuntimeConfig::unrestricted().proactive.enabled);
        let mut c = RuntimeConfig::default();
        c.override_connector(Some("")).unwrap();
        assert_eq!(c.provider.connector, "disabled");
        c.override_connector(Some("claude-code")).unwrap();
        assert_eq!(c.provider.connector, "claude-code");
        assert!(c.override_connector(Some("codex")).is_err());
        let c = RuntimeConfig::from_toml(
            "[provider]\nconnector = \"openai-compatible\"\nbase_url = \"http://127.0.0.1:11434/v1\"\n\
             model = \"qwen2.5:7b\"\napi_key_env = \"NEITH_MODEL_API_KEY\"\n",
        )
        .unwrap();
        assert_eq!(c.provider.connector, "openai-compatible");
        assert_eq!(c.provider.model.as_deref(), Some("qwen2.5:7b"));
        assert_eq!(
            c.provider.api_key_env.as_deref(),
            Some("NEITH_MODEL_API_KEY")
        );
        let c = RuntimeConfig::from_toml(
            "[retention]\nrecordings_days = 0\n[telephony]\ninbound = true\natmosphere = \"old-line\"\n\
             engine = \"piper\"\n[stt]\nconnector = \"service\"\ntimeout_s = 90\n\
             [disposition]\nsilence_p = 0\necho_p = 1\nsoon_minutes = [1, 1]\ntomorrow_latest = \"20:00\"\n",
        )
        .unwrap();
        assert!(c.telephony.inbound);
        assert_eq!(c.telephony.atmosphere.as_deref(), Some("old-line"));
        assert_eq!(c.telephony.engine.as_deref(), Some("piper"));
        assert_eq!((c.stt.connector.as_str(), c.stt.timeout_s), ("service", 90));
        assert_eq!(c.retention.unwrap().recordings_days, 0);
        assert_eq!((c.disposition.silence_p, c.disposition.echo_p), (0.0, 1.0));
        assert_eq!(c.disposition.soon_minutes, (1, 1));
        assert_eq!(c.disposition.tomorrow_latest, hm(20, 0));
        let d = RuntimeConfig::default();
        assert!(!d.telephony.inbound);
        assert_eq!(d.telephony.atmosphere.as_deref(), Some("line"));
        assert_eq!(d.stt.connector, "disabled");
        assert_eq!(d.disposition.hours_minutes, (40, 300));
        for bad in [
            "[schedule]\ntimezone = \"Mars/Olympus\"",
            "[schedule]\nquiet_start = \"7:00\"",
            "[schedule]\nquiet_end = \"24:00\"",
            "[schedule]\nheartbeat_minutes = 1441",
            "[schedule]\nunknown = 1",
            "[budget]\nautonomous_per_day = 1001",
            "[novelty]\nwindow_hours = -1",
            "[other]\nx = 1",
            "[provider]\nconnector = \"openai\"",
            "[provider]\nbase_url = \"ftp://x\"",
            "[provider]\napi_key_env = \"lower\"",
            "[provider]\ntimeout_s = 1",
            "[provider]\nsocket = \"relative.sock\"",
            "[retention]\nowner_text_days = 0",
            "[behaviours]\ndaily_summary_at = \"8:30\"",
            "[behaviours]\nweekly = true",
            "[retention]\nrecordings_days = 4000",
            "[telephony]\nsocket = \"x.sock\"",
            "[telephony]\npoll_s = 0",
            "[telephony]\natmosphere = \"Old Line\"",
            "[stt]\nconnector = \"whisper\"",
            "[stt]\ntimeout_s = 1",
            "[stt]\nlanguage = \"TR\"",
            "[disposition]\nsilence_p = 1.5",
            "[disposition]\nsoon_minutes = [20, 2]",
            "[disposition]\nwhen_relevant_days = [0, 4]",
            "[disposition]\nmax_chars = 5",
            "[disposition]\nmood = \"dark\"",
            "[behaviours]\nproactive_minutes = 1",
            "[behaviours]\nalert_cooldown_hours = 0",
        ] {
            assert!(RuntimeConfig::from_toml(bad).is_err(), "{bad}");
        }
    }
}
