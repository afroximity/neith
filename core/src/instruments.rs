//! Composition of configured instruments: one driver plus one transport per device.
use anyhow::{bail, ensure, Context, Result};
use neith_contracts::*;
use neith_escpos::{Codepage, Cut, EscPos};
use neith_file_transport::FileTransport;
use neith_speech::Speech;
use neith_tcp_raw::TcpRaw;
use neith_telephony_transport::Telephony;
use neith_text_preview::TextPreview;
use neith_usb_lp::UsbLp;
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    path::{Path, PathBuf},
    time::Duration,
};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    #[serde(rename = "instrument", default)]
    instruments: Vec<InstrumentConfig>,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct InstrumentConfig {
    id: String,
    /// One class, or `channel_classes` for several (ADR 014); exactly one of both.
    #[serde(default)]
    channel_class: Option<ChannelClass>,
    #[serde(default)]
    channel_classes: Option<Vec<ChannelClass>>,
    /// Free text the model reads when it chooses an instrument (ADR 014).
    #[serde(default)]
    role: Option<String>,
    driver: DriverConfig,
    transport: TransportConfig,
    #[serde(default)]
    limits: Option<LimitsConfig>,
    #[serde(default)]
    retry: Option<RetryConfig>,
}
/// `retry = { backoff_s = [300, 900] }`: delays before automatic attempts 2, 3, …
/// of this instrument, overriding Core's 15/60 s (ADR 010).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RetryConfig {
    backoff_s: Vec<u64>,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct LimitsConfig {
    per_hour: u32,
    per_day: u32,
}

/// Rolling physical output budget for one instrument (ADR 005).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub per_hour: u32,
    pub per_day: u32,
}
impl Limits {
    /// Default for physical instruments without a `limits` entry.
    pub const PHYSICAL_DEFAULT: Limits = Limits {
        per_hour: 10,
        per_day: 40,
    };
    /// Default for call instruments (ADR 010): calls interrupt more than paper.
    pub const CALL_DEFAULT: Limits = Limits {
        per_hour: 3,
        per_day: 10,
    };
    pub fn new(per_hour: u32, per_day: u32) -> Result<Self> {
        ensure!(
            (1..=1000).contains(&per_hour) && (1..=1000).contains(&per_day),
            "limits must be 1..=1000"
        );
        ensure!(
            per_hour <= per_day,
            "limits.per_hour must not exceed per_day"
        );
        Ok(Self { per_hour, per_day })
    }
}
#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
enum DriverConfig {
    TextPreview {
        #[serde(default = "default_columns")]
        columns: usize,
    },
    Escpos(EscPosConfig),
    /// Spoken call (`CallIntent` JSON) for the `telephony` transport (ADR 010).
    Speech {
        #[serde(default = "default_preset")]
        preset: String,
        #[serde(default = "default_pre_silence_ms")]
        pre_silence_ms: u32,
        #[serde(default = "default_ring_timeout_s")]
        ring_timeout_s: u32,
        #[serde(default = "default_max_call_s")]
        max_call_s: u32,
        /// Immersion profile; unset takes `[telephony] atmosphere` (ADR 014).
        #[serde(default)]
        atmosphere: Option<String>,
        /// Preferred TTS engine; unset takes `[telephony] engine`.
        #[serde(default)]
        engine: Option<String>,
    },
}
/// Runtime defaults of the `speech` driver from `config/neith.toml`
/// `[telephony]` (ADR 014); an instrument's own keys win.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CallDefaults {
    pub atmosphere: Option<String>,
    pub engine: Option<String>,
}
/// Longest `role` text in characters.
pub const MAX_ROLE_CHARS: usize = 200;
fn default_preset() -> String {
    "robot-1".into()
}
fn default_pre_silence_ms() -> u32 {
    1200
}
fn default_ring_timeout_s() -> u32 {
    30
}
fn default_max_call_s() -> u32 {
    90
}
fn default_telephony_socket() -> PathBuf {
    PathBuf::from("/run/neith/telephony.sock")
}
fn default_caller_id() -> String {
    "NEITH".into()
}
/// Retry delays of call instruments without a `retry` entry: calls need minutes.
pub const CALL_RETRY_BACKOFF_S: [u64; 2] = [300, 900];
fn default_columns() -> usize {
    32
}
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
enum CodepageConfig {
    Cp437,
    Cp857,
    Cp1254,
}
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
enum CutConfig {
    Full,
    Partial,
    None,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct EscPosConfig {
    /// "80mm" (48 columns) or "58mm" (32 columns); `columns` overrides.
    #[serde(default)]
    paper: Option<String>,
    #[serde(default)]
    columns: Option<usize>,
    codepage: CodepageConfig,
    /// `ESC t` index for the code page on this printer model.
    #[serde(default)]
    codepage_index: Option<u8>,
    #[serde(default)]
    feed_lines: Option<u8>,
    #[serde(default)]
    cut: Option<CutConfig>,
}
impl EscPosConfig {
    fn build(self) -> Result<EscPos> {
        let paper = match self.paper.as_deref() {
            None => None,
            Some(p) => Some(EscPos::paper_columns(p).context("paper must be 58mm or 80mm")?),
        };
        let columns = self
            .columns
            .or(paper)
            .context("escpos needs paper or columns")?;
        ensure!((16..=80).contains(&columns), "columns must be 16..=80");
        let codepage = match self.codepage {
            CodepageConfig::Cp437 => Codepage::Cp437,
            CodepageConfig::Cp857 => Codepage::Cp857,
            CodepageConfig::Cp1254 => Codepage::Cp1254,
        };
        let mut d = EscPos::new(columns, codepage);
        if let Some(i) = self.codepage_index {
            d.codepage_index = i;
        }
        if let Some(f) = self.feed_lines {
            ensure!(f <= 16, "feed_lines must be 0..=16");
            d.feed_lines = f;
        }
        d.cut = match self.cut.unwrap_or(CutConfig::Partial) {
            CutConfig::Full => Cut::Full,
            CutConfig::Partial => Cut::Partial,
            CutConfig::None => Cut::None,
        };
        Ok(d)
    }
}
#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
enum TransportConfig {
    /// Without `path`, the runtime output directory (`NEITH_OUTPUT`) is used.
    File { path: Option<PathBuf> },
    /// Kernel `usblp` node, e.g. `/dev/usb/lp0` or a udev symlink (ADR 002).
    UsbLp {
        path: PathBuf,
        #[serde(default = "default_write_timeout_ms")]
        write_timeout_ms: u64,
    },
    /// LAN printer over raw TCP (JetDirect).
    TcpRaw {
        host: String,
        #[serde(default = "default_tcp_port")]
        port: u16,
        #[serde(default = "default_write_timeout_ms")]
        write_timeout_ms: u64,
        /// Query `DLE EOT 1..4` and refuse to send unless the printer can print (ADR 004).
        #[serde(default = "default_preflight")]
        preflight: bool,
        #[serde(default = "default_status_timeout_ms")]
        status_timeout_ms: u64,
    },
    /// Host telephony daemon over its Unix socket (ADR 009/010).
    Telephony {
        endpoint: String,
        #[serde(default = "default_telephony_socket")]
        socket: PathBuf,
        #[serde(default = "default_caller_id")]
        caller_id: String,
    },
}
fn default_preflight() -> bool {
    true
}
fn default_status_timeout_ms() -> u64 {
    2_000
}
fn default_write_timeout_ms() -> u64 {
    10_000
}
fn default_tcp_port() -> u16 {
    9100
}
fn write_timeout(ms: u64) -> Result<Duration> {
    // A worker is busy for the whole send; keep device waits short.
    ensure!(
        (100..=30_000).contains(&ms),
        "write_timeout_ms must be 100..=30000"
    );
    Ok(Duration::from_millis(ms))
}
fn status_timeout(ms: u64) -> Result<Duration> {
    ensure!(
        (100..=10_000).contains(&ms),
        "status_timeout_ms must be 100..=10000"
    );
    Ok(Duration::from_millis(ms))
}

pub struct Instrument {
    pub id: String,
    /// The primary (first) class; `classes()` lists every class served.
    pub channel_class: ChannelClass,
    channel_classes: Vec<ChannelClass>,
    role: Option<String>,
    /// Daemon endpoint of a call instrument (answers go back on the same line).
    endpoint: Option<String>,
    driver: Box<dyn Driver>,
    transport: Box<dyn Transport>,
    limits: Option<Limits>,
    retry_backoff: Option<Vec<Duration>>,
}
impl Instrument {
    pub fn new(
        id: &str,
        channel_class: ChannelClass,
        driver: Box<dyn Driver>,
        transport: Box<dyn Transport>,
    ) -> Result<Self> {
        ensure!(
            !id.is_empty()
                && id.len() <= 64
                && id
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c)),
            "invalid instrument ID"
        );
        Ok(Self {
            id: id.into(),
            channel_class,
            channel_classes: vec![channel_class],
            role: None,
            endpoint: None,
            driver,
            transport,
            limits: None,
            retry_backoff: None,
        })
    }
    /// Serves several classes (an explicit owner opt-in, ADR 014); the first is
    /// the primary. Call instruments serve `call` only.
    pub fn with_classes(mut self, classes: Vec<ChannelClass>) -> Result<Self> {
        ensure!(!classes.is_empty(), "channel_classes must not be empty");
        for (i, c) in classes.iter().enumerate() {
            ensure!(
                !classes[..i].contains(c),
                "duplicate entry in channel_classes"
            );
        }
        ensure!(
            !classes.contains(&ChannelClass::Call) || classes.len() == 1,
            "a call instrument serves only the call class"
        );
        self.channel_class = classes[0];
        self.channel_classes = classes;
        Ok(self)
    }
    /// Free-text role the model reads (at most 200 characters, one line).
    pub fn with_role(mut self, role: &str) -> Result<Self> {
        let role = role.trim();
        ensure!(
            !role.is_empty()
                && role.chars().count() <= MAX_ROLE_CHARS
                && !role.chars().any(char::is_control),
            "role must be 1..=200 characters without control characters"
        );
        self.role = Some(role.into());
        Ok(self)
    }
    /// Every channel class this instrument serves, primary first.
    pub fn classes(&self) -> &[ChannelClass] {
        &self.channel_classes
    }
    /// Whether this instrument serves `class`.
    pub fn serves(&self, class: ChannelClass) -> bool {
        self.channel_classes.contains(&class)
    }
    /// Whether one of its classes accepts content of `privacy`.
    pub fn accepts(&self, privacy: Privacy) -> bool {
        self.channel_classes.iter().any(|c| c.accepts(privacy))
    }
    pub fn role(&self) -> Option<&str> {
        self.role.as_deref()
    }
    /// The daemon endpoint of a call instrument.
    pub fn call_endpoint(&self) -> Option<&str> {
        self.endpoint.as_deref()
    }
    /// `call` or `print`: the kind the model sees among offered instruments.
    pub fn kind(&self) -> &'static str {
        if self.is_call() {
            "call"
        } else {
            "print"
        }
    }
    /// Overrides Core's automatic retry delays for this instrument.
    pub fn with_retry_backoff(mut self, backoff: Vec<Duration>) -> Self {
        self.retry_backoff = Some(backoff);
        self
    }
    /// This instrument's retry delays; `None` means Core's default. Call
    /// instruments default to 300 s and 900 s.
    pub fn retry_backoff(&self) -> Option<Vec<Duration>> {
        self.retry_backoff.clone().or_else(|| {
            self.is_call().then(|| {
                CALL_RETRY_BACKOFF_S
                    .iter()
                    .map(|s| Duration::from_secs(*s))
                    .collect()
            })
        })
    }
    /// Whether this instrument places calls; call jobs run on their own worker
    /// lane so a long call never holds printer jobs back (ADR 010).
    pub fn is_call(&self) -> bool {
        self.channel_class == ChannelClass::Call
    }
    /// Sets an explicit budget (otherwise physical instruments get the default).
    pub fn with_limits(mut self, limits: Limits) -> Self {
        self.limits = Some(limits);
        self
    }
    /// Whether output reaches a real device: every transport except `file`.
    pub fn physical(&self) -> bool {
        self.transport.kind() != "file"
    }
    /// The effective budget; `None` means unlimited (simulators by default).
    pub fn limits(&self) -> Option<Limits> {
        self.limits.or_else(|| {
            self.physical().then_some(if self.is_call() {
                Limits::CALL_DEFAULT
            } else {
                Limits::PHYSICAL_DEFAULT
            })
        })
    }
    pub fn render(&self, request: &DeliveryRequest) -> Result<RenderedPayload> {
        self.driver.render(request)
    }
    /// Enforces the channel's privacy class and size limit at the device boundary.
    pub fn deliver(
        &self,
        request: &DeliveryRequest,
        payload: &RenderedPayload,
    ) -> Result<DeliveryReceipt> {
        ensure!(
            self.accepts(request.intent.privacy),
            "privacy class not accepted by this instrument"
        );
        ensure!(
            payload.body.len() <= self.transport.max_bytes(),
            "payload too large"
        );
        self.transport.send(
            Job {
                instrument_id: &self.id,
                request,
            },
            payload,
        )
    }
    /// Read-only device status: never sends a payload and needs no database.
    pub fn probe(&self) -> Result<DeviceStatus> {
        self.transport.probe()
    }
    /// The `machinectl probe` report.
    pub fn probe_report(&self) -> Result<Value> {
        let s = self.probe()?;
        Ok(json!({"action": "probe", "instrument": self.id,
                  "transport": self.transport.kind(), "ready": s.ready,
                  "code": s.code, "detail": s.detail}))
    }
    fn describe(&self) -> Value {
        let limits = self
            .limits()
            .map(|l| json!({"per_hour": l.per_hour, "per_day": l.per_day}));
        let retry = self
            .retry_backoff()
            .map(|b| b.iter().map(Duration::as_secs).collect::<Vec<_>>());
        json!({"id": self.id, "channel_class": self.channel_class.as_str(),
               "channel_classes": self.channel_classes.iter().map(|c| c.as_str()).collect::<Vec<_>>(),
               "role": self.role,
               "driver": self.driver.kind(), "transport": self.transport.kind(),
               "physical": self.physical(), "limits": limits, "retry_backoff_s": retry})
    }
}

pub struct Registry {
    instruments: Vec<Instrument>,
}
impl Registry {
    pub fn new(instruments: Vec<Instrument>) -> Result<Self> {
        ensure!(!instruments.is_empty(), "no instruments configured");
        for (i, a) in instruments.iter().enumerate() {
            for b in &instruments[..i] {
                ensure!(a.id != b.id, "duplicate instrument ID {}", a.id);
                // Several instruments per class need a reviewed routing rule (M3).
                // Calls are the exception (ADR 010): policy routes to the first
                // call instrument, `machinectl call` names one explicitly.
                for class in a.classes() {
                    ensure!(
                        !b.serves(*class) || a.is_call(),
                        "more than one instrument for {}",
                        class.as_str()
                    );
                }
            }
        }
        Ok(Self { instruments })
    }
    /// The M0 default: one public text simulator writing to `output`.
    pub fn simulator(output: &Path) -> Self {
        Self {
            instruments: vec![Instrument {
                id: "simulated-printer-1".into(),
                channel_class: ChannelClass::PrintPublic,
                channel_classes: vec![ChannelClass::PrintPublic],
                role: None,
                endpoint: None,
                driver: Box::new(TextPreview::default()),
                transport: Box::new(FileTransport {
                    output: output.into(),
                }),
                limits: None,
                retry_backoff: None,
            }],
        }
    }
    /// No instruments; for recording internal events that never route.
    pub(crate) fn empty() -> Self {
        Self {
            instruments: Vec::new(),
        }
    }
    pub fn from_toml(text: &str, default_output: &Path) -> Result<Self> {
        Self::from_toml_with(text, default_output, &CallDefaults::default())
    }
    /// `from_toml` with the runtime defaults of call instruments.
    pub fn from_toml_with(
        text: &str,
        default_output: &Path,
        defaults: &CallDefaults,
    ) -> Result<Self> {
        let config: Config = toml::from_str(text).context("invalid instrument config")?;
        let mut instruments = Vec::new();
        for c in config.instruments {
            let classes = match (c.channel_class, c.channel_classes) {
                (Some(class), None) => vec![class],
                (None, Some(classes)) => classes,
                _ => bail!("set exactly one of channel_class and channel_classes"),
            };
            ensure!(!classes.is_empty(), "channel_classes must not be empty");
            let call = classes.contains(&ChannelClass::Call);
            ensure!(
                call == matches!(c.driver, DriverConfig::Speech { .. })
                    && call == matches!(c.transport, TransportConfig::Telephony { .. }),
                "channel_class call needs driver speech and transport telephony (and only it)"
            );
            let driver: Box<dyn Driver> = match c.driver {
                DriverConfig::TextPreview { columns } => {
                    ensure!((16..=80).contains(&columns), "columns must be 16..=80");
                    Box::new(TextPreview { columns })
                }
                DriverConfig::Escpos(c) => Box::new(c.build()?),
                DriverConfig::Speech {
                    preset,
                    pre_silence_ms,
                    ring_timeout_s,
                    max_call_s,
                    atmosphere,
                    engine,
                } => Box::new(
                    Speech::new(&preset, pre_silence_ms, ring_timeout_s, max_call_s)?.with_voice(
                        atmosphere.as_deref().or(defaults.atmosphere.as_deref()),
                        engine.as_deref().or(defaults.engine.as_deref()),
                    )?,
                ),
            };
            let endpoint = match &c.transport {
                TransportConfig::Telephony { endpoint, .. } => Some(endpoint.clone()),
                _ => None,
            };
            let transport: Box<dyn Transport> = match c.transport {
                TransportConfig::File { path } => Box::new(FileTransport {
                    output: path.unwrap_or_else(|| default_output.into()),
                }),
                TransportConfig::UsbLp {
                    path,
                    write_timeout_ms,
                } => Box::new(UsbLp {
                    path,
                    write_timeout: write_timeout(write_timeout_ms)?,
                }),
                TransportConfig::TcpRaw {
                    host,
                    port,
                    write_timeout_ms,
                    preflight,
                    status_timeout_ms,
                } => {
                    ensure!(!host.is_empty() && port != 0, "tcp-raw needs host and port");
                    Box::new(TcpRaw {
                        host,
                        port,
                        connect_timeout: Duration::from_secs(3),
                        write_timeout: write_timeout(write_timeout_ms)?,
                        preflight,
                        status_timeout: status_timeout(status_timeout_ms)?,
                    })
                }
                TransportConfig::Telephony {
                    endpoint,
                    socket,
                    caller_id,
                } => Box::new(Telephony::new(socket, &endpoint, &caller_id)?),
            };
            let mut instrument =
                Instrument::new(&c.id, classes[0], driver, transport)?.with_classes(classes)?;
            instrument.endpoint = endpoint;
            if let Some(role) = c.role {
                instrument = instrument.with_role(&role)?;
            }
            if let Some(l) = c.limits {
                instrument = instrument.with_limits(Limits::new(l.per_hour, l.per_day)?);
            }
            if let Some(r) = c.retry {
                ensure!(
                    r.backoff_s.len() <= 5 && r.backoff_s.iter().all(|s| (1..=86_400).contains(s)),
                    "retry.backoff_s must hold at most 5 delays of 1..=86400 s"
                );
                instrument = instrument
                    .with_retry_backoff(r.backoff_s.into_iter().map(Duration::from_secs).collect());
            }
            instruments.push(instrument);
        }
        Self::new(instruments)
    }
    /// Loads `path` when it exists; otherwise the simulator default.
    pub fn load(path: &Path, default_output: &Path) -> Result<(Self, &'static str)> {
        Self::load_with(path, default_output, &CallDefaults::default())
    }
    /// `load` with the runtime defaults of call instruments.
    pub fn load_with(
        path: &Path,
        default_output: &Path,
        defaults: &CallDefaults,
    ) -> Result<(Self, &'static str)> {
        match std::fs::read_to_string(path) {
            Ok(text) => Ok((
                Self::from_toml_with(&text, default_output, defaults)?,
                "file",
            )),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                Ok((Self::simulator(default_output), "default"))
            }
            Err(e) => bail!("cannot read instrument config: {e}"),
        }
    }
    pub fn route(&self, class: ChannelClass) -> Option<&Instrument> {
        self.instruments.iter().find(|i| i.serves(class))
    }
    pub fn get(&self, id: &str) -> Option<&Instrument> {
        self.instruments.iter().find(|i| i.id == id)
    }
    pub fn iter(&self) -> impl Iterator<Item = &Instrument> {
        self.instruments.iter()
    }
    pub fn describe(&self) -> Value {
        Value::Array(self.instruments.iter().map(Instrument::describe).collect())
    }
}
