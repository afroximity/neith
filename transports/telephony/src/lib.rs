//! `telephony` transport (M4, ADR 010): client of the host telephony daemon
//! (`deploy/telephony/`, ADR 009) over a Unix socket.
//!
//! Protocol: one newline-delimited JSON request and one newline-delimited JSON
//! response per connection. A call request carries the `CallIntent` rendered by
//! the `speech` driver plus the endpoint and caller ID from config; the daemon
//! renders the audio, places the call and answers with its outcome. The probe
//! sends `{"op":"health"}`. Nothing here logs or returns the spoken text.
//!
//! Inbound (ADR 014): [`inbox`] asks `{"op":"inbox"}` for completed recordings
//! not yet acknowledged, [`ack`] acknowledges one by ID.
use anyhow::{ensure, Result};
use chrono::Utc;
use neith_contracts::{call_codes as code, *};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    io::{ErrorKind, Read, Write},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use uuid::Uuid;

/// Largest response line accepted from the daemon.
const MAX_RESPONSE_BYTES: usize = 8192;
/// Largest inbox response line (at most 20 recording metadata objects).
const MAX_INBOX_BYTES: usize = 65_536;
/// Deadline of an inbox or ack exchange.
pub const INBOX_TIMEOUT: Duration = Duration::from_secs(5);
/// The daemon promises an answer within `ring_timeout_s + max_call_s + DAEMON_SLACK`.
const DAEMON_SLACK: Duration = Duration::from_secs(10);
/// Extra time the client waits beyond the daemon's promise.
const CLIENT_SLACK: Duration = Duration::from_secs(5);
/// Deadline of a health probe.
const PROBE_TIMEOUT: Duration = Duration::from_secs(3);

pub struct Telephony {
    pub socket: PathBuf,
    /// Daemon endpoint name, e.g. `lab-1` (softphone) or `ht802-1` (the phone).
    pub endpoint: String,
    pub caller_id: String,
}

/// One call request line (ADR 010 §protocol).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CallRequest {
    pub id: String,
    pub delivery_id: Uuid,
    pub endpoint: String,
    pub caller_id: String,
    pub text: String,
    pub preset: String,
    pub pre_silence_ms: u32,
    pub ring_timeout_s: u32,
    pub max_call_s: u32,
    /// Immersion profile (ADR 014); omitted when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub atmosphere: Option<String>,
    /// Preferred text-to-speech engine; omitted when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine: Option<String>,
    /// Interactive segments (ADR 015, spec interface 5); the daemon plays them
    /// instead of `text`. Omitted when unset: plain requests stay byte-identical.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub segments: Option<Vec<CallSegment>>,
}
/// One call response line. Unknown fields are ignored for forward compatibility.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct CallResponse {
    pub id: String,
    pub outcome: String,
    #[serde(default)]
    pub ring_ms: Option<u64>,
    #[serde(default)]
    pub talk_ms: Option<u64>,
    #[serde(default)]
    pub audio_sha256: Option<String>,
    #[serde(default)]
    pub audio_ms: Option<u64>,
    #[serde(default)]
    pub error: Option<String>,
    /// Digits collected by a `collect` segment (`""` when none were pressed).
    #[serde(default)]
    pub collected: Option<String>,
    /// Per-segment timings reported by the daemon (numbers only are kept).
    #[serde(default)]
    pub segments: Option<serde_json::Value>,
}
/// DTMF digits only, at most 16; anything else is dropped.
fn dtmf(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_digit() || "*#ABCD".contains(*c))
        .take(16)
        .collect()
}
/// The numeric fields (and a short `kind` code) of each reported segment.
fn segment_timings(v: &serde_json::Value) -> serde_json::Value {
    let items = v.as_array().map(Vec::as_slice).unwrap_or_default();
    serde_json::Value::Array(
        items
            .iter()
            .take(CallSegment::MAX_SEGMENTS)
            .map(|item| {
                let mut out = serde_json::Map::new();
                if let Some(map) = item.as_object() {
                    for (k, v) in map.iter().take(8) {
                        if !is_code(k) {
                            continue;
                        }
                        if v.is_number() || (k == "kind" && v.as_str().is_some_and(is_code)) {
                            out.insert(k.clone(), v.clone());
                        }
                    }
                }
                serde_json::Value::Object(out)
            })
            .collect(),
    )
}
#[derive(Debug, Deserialize)]
struct HealthResponse {
    ok: bool,
    #[serde(default)]
    registered: BTreeMap<String, bool>,
    #[serde(default)]
    engine: Option<String>,
}

/// Metadata of one completed inbound recording (spec interface 1). The audio
/// itself stays in the recordings directory; unknown fields are ignored.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecordingMeta {
    pub id: String,
    #[serde(default)]
    pub endpoint: Option<String>,
    #[serde(default)]
    pub started_at: Option<String>,
    #[serde(default)]
    pub ended_at: Option<String>,
    #[serde(default)]
    pub duration_ms: Option<u64>,
    /// DTMF digits pressed during the call, in order (e.g. `"9"`, `"0#"`).
    #[serde(default)]
    pub keys: String,
    /// `caller`, `timeout` or `neith`.
    #[serde(default)]
    pub hangup_by: Option<String>,
    #[serde(default)]
    pub audio_sha256: Option<String>,
    /// Less than 0.5 s of speech energy.
    #[serde(default)]
    pub empty: bool,
    /// Optional WAV path relative to the recordings root; otherwise derived.
    #[serde(default)]
    pub path: Option<String>,
}
impl RecordingMeta {
    /// Whether the ID is safe as a file name and a database key.
    pub fn valid_id(id: &str) -> bool {
        !id.is_empty()
            && id.len() <= 64
            && !id.starts_with('.')
            && id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
    }
    /// The ID is valid and the keys are DTMF digits only.
    pub fn validate(&self) -> bool {
        Self::valid_id(&self.id)
            && self.keys.len() <= 64
            && self
                .keys
                .bytes()
                .all(|c| c.is_ascii_digit() || b"*#ABCD".contains(&c))
    }
}
#[derive(Debug, Deserialize)]
struct InboxResponse {
    ok: bool,
    #[serde(default)]
    items: Vec<serde_json::Value>,
}
#[derive(Debug, Deserialize)]
struct AckResponse {
    ok: bool,
}

/// `{"op":"inbox"}`: completed recordings not yet acknowledged, oldest first.
/// Items that fail validation are dropped (and stay unacknowledged). Errors are
/// `telephony_unavailable`, `telephony_timeout` or `telephony_protocol`.
pub fn inbox(socket: &Path) -> std::result::Result<Vec<RecordingMeta>, &'static str> {
    let raw = exchange(
        socket,
        b"{\"op\":\"inbox\"}\n",
        Instant::now() + INBOX_TIMEOUT,
        MAX_INBOX_BYTES,
    )?;
    let response: InboxResponse = serde_json::from_slice(&raw).map_err(|_| code::PROTOCOL)?;
    ensure_or(response.ok, code::UNAVAILABLE)?;
    Ok(response
        .items
        .into_iter()
        .filter_map(|v| serde_json::from_value::<RecordingMeta>(v).ok())
        .filter(RecordingMeta::validate)
        .collect())
}
/// `{"op":"ack","id":...}`: the recording is stored on the Core side.
pub fn ack(socket: &Path, id: &str) -> std::result::Result<(), &'static str> {
    ensure_or(RecordingMeta::valid_id(id), code::INVALID)?;
    let mut line = serde_json::to_vec(&serde_json::json!({"op": "ack", "id": id}))
        .map_err(|_| code::INVALID)?;
    line.push(b'\n');
    let raw = exchange(
        socket,
        &line,
        Instant::now() + INBOX_TIMEOUT,
        MAX_RESPONSE_BYTES,
    )?;
    let response: AckResponse = serde_json::from_slice(&raw).map_err(|_| code::PROTOCOL)?;
    ensure_or(response.ok, code::PROTOCOL)
}

/// Sends one line to `socket` and reads one line (at most `max` bytes) before
/// `deadline`.
fn exchange(
    socket: &Path,
    line: &[u8],
    deadline: Instant,
    max: usize,
) -> std::result::Result<Vec<u8>, &'static str> {
    let left = || {
        let d = deadline.saturating_duration_since(Instant::now());
        if d.is_zero() {
            Err(code::TIMEOUT)
        } else {
            Ok(d)
        }
    };
    // A local socket: connect is immediate (refused, missing or accepted).
    let mut stream = UnixStream::connect(socket).map_err(|_| code::UNAVAILABLE)?;
    stream
        .set_write_timeout(Some(left()?))
        .map_err(|_| code::UNAVAILABLE)?;
    stream.write_all(line).map_err(|_| code::UNAVAILABLE)?;
    stream.flush().map_err(|_| code::UNAVAILABLE)?;
    let mut buf = Vec::with_capacity(512);
    let mut chunk = [0u8; 2048];
    loop {
        stream
            .set_read_timeout(Some(left()?))
            .map_err(|_| code::PROTOCOL)?;
        let n = match stream.read(&mut chunk) {
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                return Err(code::TIMEOUT)
            }
            Err(_) => return Err(code::PROTOCOL),
        };
        // Closed before a full line: the request was delivered, so the call
        // may have happened; this is not a pre-message failure.
        ensure_or(n > 0, code::PROTOCOL)?;
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            buf.truncate(pos);
            return Ok(buf);
        }
        ensure_or(buf.len() < max, code::PROTOCOL)?;
    }
}

/// `[a-z0-9_-]`, 1..=64: endpoint names and daemon error codes.
fn is_code(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"_-".contains(&c))
}

/// Maps a daemon outcome to `Ok(())` (answered) or a `DeviceError` code.
pub fn outcome_code(outcome: &str) -> std::result::Result<(), &'static str> {
    match outcome {
        "answered" => Ok(()),
        "no_answer" => Err(code::NO_ANSWER),
        "busy" => Err(code::BUSY),
        "rejected" => Err(code::REJECTED),
        "unavailable" => Err(code::UNAVAILABLE),
        "failed" => Err(code::FAILED),
        "invalid" => Err(code::INVALID),
        _ => Err(code::PROTOCOL),
    }
}

impl Telephony {
    pub fn new(socket: PathBuf, endpoint: &str, caller_id: &str) -> Result<Self> {
        ensure!(
            socket.is_absolute() && socket.as_os_str().len() <= 100,
            "telephony socket must be an absolute path"
        );
        ensure!(is_code(endpoint), "invalid telephony endpoint");
        ensure!(
            !caller_id.is_empty()
                && caller_id.len() <= 20
                && caller_id
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b" _-".contains(&c)),
            "caller_id must be 1..=20 ASCII letters, digits, space, _ or -"
        );
        Ok(Self {
            socket,
            endpoint: endpoint.into(),
            caller_id: caller_id.into(),
        })
    }
    /// How long the client waits for a call's response (daemon promise + 5 s).
    pub fn deadline(intent: &CallIntent) -> Duration {
        Duration::from_secs(u64::from(intent.ring_timeout_s) + u64::from(intent.max_call_s))
            + DAEMON_SLACK
            + CLIENT_SLACK
    }
    /// Sends one line and reads one line before `deadline`.
    fn exchange(
        &self,
        line: &[u8],
        deadline: Instant,
    ) -> std::result::Result<Vec<u8>, &'static str> {
        exchange(&self.socket, line, deadline, MAX_RESPONSE_BYTES)
    }
    /// One call with an explicit client deadline (tests use a short one).
    fn call(
        &self,
        job: Job<'_>,
        intent: &CallIntent,
        wait: Duration,
    ) -> std::result::Result<DeliveryReceipt, &'static str> {
        let started_at = Utc::now();
        let id = Uuid::new_v4().to_string();
        let request = CallRequest {
            id: id.clone(),
            delivery_id: job.request.delivery_id,
            endpoint: self.endpoint.clone(),
            caller_id: self.caller_id.clone(),
            text: intent.text.clone(),
            preset: intent.preset.clone(),
            pre_silence_ms: intent.pre_silence_ms,
            ring_timeout_s: intent.ring_timeout_s,
            max_call_s: intent.max_call_s,
            atmosphere: intent.atmosphere.clone(),
            engine: intent.engine.clone(),
            segments: intent.segments.clone(),
        };
        let mut line = serde_json::to_vec(&request).map_err(|_| code::INVALID)?;
        line.push(b'\n');
        let raw = self.exchange(&line, Instant::now() + wait)?;
        let response: CallResponse = serde_json::from_slice(&raw).map_err(|_| code::PROTOCOL)?;
        ensure_or(response.id == id, code::PROTOCOL)?;
        outcome_code(&response.outcome)?;
        let sha = response
            .audio_sha256
            .filter(|s| s.len() == 64 && s.bytes().all(|c| c.is_ascii_hexdigit()));
        // `hangup_during_message`: the callee hung up mid-message; still delivered.
        let error = response
            .error
            .map(|e| if is_code(&e) { e } else { "other".into() });
        let mut detail = serde_json::json!({
            "endpoint": self.endpoint, "outcome": "answered", "ring_ms": response.ring_ms,
            "talk_ms": response.talk_ms, "audio_ms": response.audio_ms,
            "audio_sha256": sha, "error": error,
        });
        // Interactive calls (ADR 015): the collected digits and segment timings.
        if intent.segments.is_some() {
            detail["collected"] =
                serde_json::json!(response.collected.as_deref().map(dtmf).unwrap_or_default());
            if let Some(t) = &response.segments {
                detail["segments"] = segment_timings(t);
            }
        }
        Ok(DeliveryReceipt {
            event_id: job.request.event_id,
            delivery_id: job.request.delivery_id,
            adapter_id: job.instrument_id.into(),
            started_at,
            completed_at: Utc::now(),
            result: AckLevel::Answered,
            artifact: None,
            detail: Some(detail),
        })
    }
}
fn ensure_or(ok: bool, code: &'static str) -> std::result::Result<(), &'static str> {
    if ok {
        Ok(())
    } else {
        Err(code)
    }
}

impl Transport for Telephony {
    fn kind(&self) -> &'static str {
        "telephony"
    }
    fn max_bytes(&self) -> usize {
        8192
    }
    fn send(&self, job: Job<'_>, payload: &RenderedPayload) -> Result<DeliveryReceipt> {
        let intent = (payload.media_type == CallIntent::MEDIA_TYPE)
            .then(|| serde_json::from_slice::<CallIntent>(&payload.body).ok())
            .flatten()
            .filter(|i| i.validate().is_ok())
            .ok_or(DeviceError(code::INVALID))?;
        self.call(job, &intent, Self::deadline(&intent))
            .map_err(|c| anyhow::Error::new(DeviceError(c)))
    }
    /// Asks the daemon `{"op":"health"}`; ready when it is healthy and this
    /// instrument's endpoint is registered. Never places a call.
    fn probe(&self) -> Result<DeviceStatus> {
        let raw = match self.exchange(b"{\"op\":\"health\"}\n", Instant::now() + PROBE_TIMEOUT) {
            Ok(raw) => raw,
            Err(c) => {
                return Ok(DeviceStatus::new(
                    Err(c),
                    serde_json::json!({"endpoint": self.endpoint}),
                ))
            }
        };
        let Ok(health) = serde_json::from_slice::<HealthResponse>(&raw) else {
            return Ok(DeviceStatus::new(
                Err(code::PROTOCOL),
                serde_json::json!({"endpoint": self.endpoint}),
            ));
        };
        let registered = health.registered.get(&self.endpoint).copied();
        let engine = health.engine.filter(|e| is_code(e));
        let check = if !health.ok {
            Err("telephony_unhealthy")
        } else if registered != Some(true) {
            Err("endpoint_unregistered")
        } else {
            Ok(())
        };
        Ok(DeviceStatus::new(
            check,
            serde_json::json!({"endpoint": self.endpoint, "registered": registered, "engine": engine}),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader},
        os::unix::net::UnixListener,
        path::Path,
        sync::{
            atomic::{AtomicUsize, Ordering},
            mpsc,
        },
        thread,
    };

    static N: AtomicUsize = AtomicUsize::new(0);
    fn socket_path() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "neith-tel-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("t.sock")
    }
    /// Serves one connection: hands the request line to `reply`, which returns
    /// the response line (without newline) or `None` to close without one.
    fn serve(
        path: &Path,
        reply: impl FnOnce(&str) -> Option<String> + Send + 'static,
    ) -> mpsc::Receiver<String> {
        let listener = UnixListener::bind(path).unwrap();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let _ = tx.send(line.clone());
            if let Some(out) = reply(&line) {
                let mut s = stream;
                let _ = s.write_all(format!("{out}\n").as_bytes());
            }
        });
        rx
    }
    fn intent() -> CallIntent {
        CallIntent {
            text: "Merhaba".into(),
            preset: "robot-1".into(),
            pre_silence_ms: 1200,
            ring_timeout_s: 30,
            max_call_s: 90,
            atmosphere: None,
            engine: None,
            segments: None,
        }
    }
    fn request() -> DeliveryRequest {
        DeliveryRequest {
            delivery_id: Uuid::new_v4(),
            event_id: Uuid::new_v4(),
            created_at: Utc::now(),
            intent: MessageIntent {
                text: "Merhaba".into(),
                privacy: Privacy::Public,
                segments: None,
            },
        }
    }
    fn payload() -> RenderedPayload {
        RenderedPayload {
            media_type: CallIntent::MEDIA_TYPE.into(),
            preview: "Merhaba".into(),
            body: serde_json::to_vec(&intent()).unwrap(),
        }
    }
    fn transport(path: &Path) -> Telephony {
        Telephony::new(path.into(), "lab-1", "NEITH").unwrap()
    }
    fn answer(
        outcome: &'static str,
        extra: serde_json::Value,
    ) -> impl FnOnce(&str) -> Option<String> {
        move |line| {
            let req: serde_json::Value = serde_json::from_str(line).unwrap();
            let mut out = serde_json::json!({"id": req["id"], "outcome": outcome, "ring_ms": 3000,
                "talk_ms": 5000, "audio_sha256": "ab".repeat(32), "audio_ms": 4100, "error": null});
            for (k, v) in extra.as_object().unwrap() {
                out[k] = v.clone();
            }
            Some(out.to_string())
        }
    }
    fn send(
        t: &Telephony,
        req: &DeliveryRequest,
    ) -> std::result::Result<DeliveryReceipt, &'static str> {
        t.send(
            Job {
                instrument_id: "lab-1",
                request: req,
            },
            &payload(),
        )
        .map_err(|e| e.downcast_ref::<DeviceError>().unwrap().0)
    }

    #[test]
    fn answered_call_sends_the_protocol_request_and_returns_an_answered_receipt() {
        let path = socket_path();
        let seen = serve(&path, answer("answered", serde_json::json!({})));
        let req = request();
        let receipt = send(&transport(&path), &req).unwrap();
        let line: serde_json::Value = serde_json::from_str(&seen.recv().unwrap()).unwrap();
        assert_eq!(line["delivery_id"], req.delivery_id.to_string());
        assert_eq!(line["endpoint"], "lab-1");
        assert_eq!(line["caller_id"], "NEITH");
        assert_eq!(line["text"], "Merhaba");
        assert_eq!(line["preset"], "robot-1");
        assert_eq!(
            (
                &line["pre_silence_ms"],
                &line["ring_timeout_s"],
                &line["max_call_s"]
            ),
            (
                &serde_json::json!(1200),
                &serde_json::json!(30),
                &serde_json::json!(90)
            )
        );
        assert!(line.get("atmosphere").is_none() && line.get("engine").is_none());
        serde_json::from_value::<CallRequest>(line).unwrap();
        assert_eq!(receipt.result, AckLevel::Answered);
        assert_eq!(receipt.adapter_id, "lab-1");
        let d = receipt.detail.unwrap();
        assert_eq!(d["talk_ms"], 5000);
        assert_eq!(d["audio_sha256"], "ab".repeat(32));
        assert!(!d.to_string().contains("Merhaba"));
    }

    #[test]
    fn segments_are_sent_and_collected_digits_come_back() {
        let path = socket_path();
        let seen = serve(
            &path,
            answer(
                "answered",
                serde_json::json!({"collected": "1x", "segments": [{"kind": "tts", "ms": 900, "text": "no"}, {"kind": "audio", "ms": 30000}]}),
            ),
        );
        let mut i = intent();
        i.segments = Some(vec![
            CallSegment::Audio("clips/a.wav".into()),
            CallSegment::Tts("Beğendin mi?".into()),
            CallSegment::Collect(Collect {
                max_digits: 1,
                timeout_s: 8,
                valid: "12".into(),
            }),
        ]);
        let payload = RenderedPayload {
            media_type: CallIntent::MEDIA_TYPE.into(),
            preview: "x".into(),
            body: serde_json::to_vec(&i).unwrap(),
        };
        let req = request();
        let receipt = transport(&path)
            .send(
                Job {
                    instrument_id: "lab-1",
                    request: &req,
                },
                &payload,
            )
            .unwrap();
        let line: serde_json::Value = serde_json::from_str(&seen.recv().unwrap()).unwrap();
        assert_eq!(line["segments"][0]["audio"], "clips/a.wav");
        assert_eq!(line["segments"][2]["collect"]["valid"], "12");
        serde_json::from_value::<CallRequest>(line).unwrap();
        let d = receipt.detail.unwrap();
        assert_eq!(d["collected"], "1");
        assert_eq!(
            d["segments"][0],
            serde_json::json!({"kind": "tts", "ms": 900})
        );
        // A plain call has no `collected` key.
        let path = socket_path();
        let _ = serve(
            &path,
            answer("answered", serde_json::json!({"collected": "1"})),
        );
        let d = send(&transport(&path), &request()).unwrap().detail.unwrap();
        assert!(d.get("collected").is_none());
    }

    #[test]
    fn hangup_during_message_is_still_answered() {
        let path = socket_path();
        let _ = serve(
            &path,
            answer(
                "answered",
                serde_json::json!({"error": "hangup_during_message"}),
            ),
        );
        let receipt = send(&transport(&path), &request()).unwrap();
        assert_eq!(receipt.detail.unwrap()["error"], "hangup_during_message");
    }

    #[test]
    fn every_outcome_maps_to_its_code() {
        for (outcome, expected) in [
            ("no_answer", code::NO_ANSWER),
            ("busy", code::BUSY),
            ("rejected", code::REJECTED),
            ("unavailable", code::UNAVAILABLE),
            ("failed", code::FAILED),
            ("invalid", code::INVALID),
            ("teleported", code::PROTOCOL),
        ] {
            let path = socket_path();
            let _ = serve(&path, answer(outcome, serde_json::json!({})));
            assert_eq!(
                send(&transport(&path), &request()).unwrap_err(),
                expected,
                "{outcome}"
            );
        }
    }

    #[test]
    fn protocol_failures_and_missing_daemon() {
        let missing = socket_path();
        assert_eq!(
            send(&transport(&missing), &request()).unwrap_err(),
            code::UNAVAILABLE
        );
        for reply in [
            Box::new(|_: &str| None) as Box<dyn FnOnce(&str) -> Option<String> + Send>,
            Box::new(|_: &str| Some("not json".into())),
            Box::new(|_: &str| Some(r#"{"id":"other","outcome":"answered"}"#.into())),
        ] {
            let path = socket_path();
            let _ = serve(&path, reply);
            assert_eq!(
                send(&transport(&path), &request()).unwrap_err(),
                code::PROTOCOL
            );
        }
        // A daemon that never answers: the client gives up at its deadline.
        let path = socket_path();
        let _ = serve(&path, |_| {
            thread::sleep(Duration::from_millis(1500));
            None
        });
        let t = transport(&path);
        let req = request();
        let job = Job {
            instrument_id: "lab-1",
            request: &req,
        };
        let started = Instant::now();
        assert_eq!(
            t.call(job, &intent(), Duration::from_millis(200))
                .unwrap_err(),
            code::TIMEOUT
        );
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(Telephony::deadline(&intent()), Duration::from_secs(135));
    }

    #[test]
    fn invalid_payloads_are_refused_before_connecting() {
        let path = socket_path();
        let t = transport(&path);
        let req = request();
        let job = Job {
            instrument_id: "lab-1",
            request: &req,
        };
        let mut p = payload();
        p.media_type = "text/plain".into();
        let err = t.send(job, &p).unwrap_err();
        assert_eq!(err.downcast_ref::<DeviceError>().unwrap().0, code::INVALID);
        let mut p = payload();
        p.body = br#"{"text":"","preset":"robot-1","pre_silence_ms":0,"ring_timeout_s":30,"max_call_s":90}"#.to_vec();
        assert!(t.send(job, &p).is_err());
        assert!(Telephony::new("relative.sock".into(), "lab-1", "NEITH").is_err());
        assert!(Telephony::new("/run/t.sock".into(), "Lab 1", "NEITH").is_err());
        assert!(Telephony::new("/run/t.sock".into(), "lab-1", "NEITH\n").is_err());
    }

    #[test]
    fn atmosphere_and_engine_reach_the_daemon() {
        let path = socket_path();
        let seen = serve(&path, answer("answered", serde_json::json!({})));
        let mut i = intent();
        i.atmosphere = Some("ominous".into());
        i.engine = Some("espeak".into());
        let mut p = payload();
        p.body = serde_json::to_vec(&i).unwrap();
        let req = request();
        transport(&path)
            .send(
                Job {
                    instrument_id: "lab-1",
                    request: &req,
                },
                &p,
            )
            .unwrap();
        let line: serde_json::Value = serde_json::from_str(&seen.recv().unwrap()).unwrap();
        assert_eq!(
            (&line["atmosphere"], &line["engine"]),
            (&serde_json::json!("ominous"), &serde_json::json!("espeak"))
        );
    }

    #[test]
    fn inbox_and_ack() {
        let path = socket_path();
        let seen = serve(&path, |_| {
            Some(
                serde_json::json!({"ok": true, "items": [
                    {"id": "rec-1", "endpoint": "ht802-1", "started_at": "2026-11-01T20:14:00Z",
                     "ended_at": "2026-11-01T20:14:09Z", "duration_ms": 9000, "keys": "9",
                     "hangup_by": "caller", "audio_sha256": "ab".repeat(32), "future": 1},
                    {"id": "../etc", "keys": ""},
                    {"id": "rec-2", "keys": "x"},
                    {"nope": true}
                ]})
                .to_string(),
            )
        });
        let items = inbox(&path).unwrap();
        assert_eq!(seen.recv().unwrap(), "{\"op\":\"inbox\"}\n");
        assert_eq!(items.len(), 1);
        assert_eq!(
            (items[0].id.as_str(), items[0].keys.as_str(), items[0].empty),
            ("rec-1", "9", false)
        );
        assert_eq!(items[0].duration_ms, Some(9000));
        let path = socket_path();
        let seen = serve(&path, |_| Some(r#"{"ok":true}"#.into()));
        ack(&path, "rec-1").unwrap();
        let line: serde_json::Value = serde_json::from_str(&seen.recv().unwrap()).unwrap();
        assert_eq!(line, serde_json::json!({"op": "ack", "id": "rec-1"}));
        assert_eq!(ack(&path, "../x"), Err(code::INVALID));
        assert_eq!(inbox(&socket_path()), Err(code::UNAVAILABLE));
        let path = socket_path();
        let _ = serve(&path, |_| Some(r#"{"ok":false}"#.into()));
        assert_eq!(inbox(&path), Err(code::UNAVAILABLE));
    }

    #[test]
    fn probe_reports_registration_without_calling() {
        for (body, ready, code_) in [
            (
                r#"{"ok":true,"registered":{"lab-1":true,"ht802-1":false},"engine":"piper"}"#,
                true,
                None,
            ),
            (
                r#"{"ok":true,"registered":{"lab-1":false},"engine":"piper"}"#,
                false,
                Some("endpoint_unregistered"),
            ),
            (
                r#"{"ok":false,"registered":{"lab-1":true}}"#,
                false,
                Some("telephony_unhealthy"),
            ),
            ("garbage", false, Some(code::PROTOCOL)),
        ] {
            let path = socket_path();
            let seen = serve(&path, move |_| Some(body.into()));
            let s = transport(&path).probe().unwrap();
            assert_eq!(seen.recv().unwrap(), "{\"op\":\"health\"}\n");
            assert_eq!((s.ready, s.code), (ready, code_), "{body}");
            assert_eq!(s.detail["endpoint"], "lab-1");
        }
        let s = transport(&socket_path()).probe().unwrap();
        assert_eq!(s.code, Some(code::UNAVAILABLE));
    }
}
