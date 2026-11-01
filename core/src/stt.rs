//! Speech-to-text connectors (ADR 014, spec interface 3).
//!
//! Like the model connectors, every transcription goes through one trait with
//! a local and a cloud option behind it: `service` is the client of the STT
//! socket (`var/run/stt.sock`), which runs whichever engine the host selected
//! (a local model or a cloud transcription endpoint); `disabled` transcribes
//! nothing (messages then carry only their keys); `fake` returns a fixed text
//! for tests. Nothing here logs or returns transcript text except to the caller.
use crate::config::SttSettings;
use serde::Deserialize;
use serde_json::json;
use std::{
    io::{ErrorKind, Read, Write},
    os::unix::net::UnixStream,
    path::PathBuf,
    time::{Duration, Instant},
};

/// Longest response line accepted from the STT service.
const MAX_RESPONSE_BYTES: usize = 65_536;
/// Longest transcript kept, in characters.
pub const MAX_TRANSCRIPT_CHARS: usize = 8_000;
/// Extra client wait beyond the requested timeout.
const CLIENT_SLACK: Duration = Duration::from_secs(5);

/// One transcription request.
#[derive(Debug, Clone)]
pub struct SttRequest {
    /// Recording ID (echoed by the service).
    pub id: String,
    /// WAV path relative to the recordings root.
    pub path: String,
    pub language: String,
    pub timeout: Duration,
}
/// A transcription. `text` is private.
#[derive(Debug, Clone, PartialEq)]
pub struct Transcript {
    pub text: String,
    pub language: Option<String>,
    pub audio_ms: Option<u64>,
    pub duration_ms: Option<u64>,
    pub engine: String,
    pub model: Option<String>,
    pub cost_usd: Option<f64>,
}
/// A failed transcription: a machine code and whether a later retry may help.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SttError {
    pub code: &'static str,
    pub retry: bool,
}
impl SttError {
    fn new(code: &'static str) -> Self {
        let retry = matches!(
            code,
            "timeout" | "engine_unavailable" | "stt_unavailable" | "stt_timeout"
        );
        Self { code, retry }
    }
}

pub trait SpeechToText: Send + Sync {
    /// Connector name (`disabled`, `fake`, `service`).
    fn name(&self) -> &str;
    fn transcribe(&self, req: &SttRequest) -> Result<Transcript, SttError>;
}

/// No transcription: recordings keep their keys and audio only.
#[derive(Debug, Clone, Copy, Default)]
pub struct Disabled;
impl SpeechToText for Disabled {
    fn name(&self) -> &str {
        "disabled"
    }
    fn transcribe(&self, _: &SttRequest) -> Result<Transcript, SttError> {
        Err(SttError {
            code: "stt_disabled",
            retry: false,
        })
    }
}

/// Deterministic test connector: every recording says `text`.
#[derive(Debug, Clone)]
pub struct Fake {
    pub text: String,
}
impl Fake {
    pub fn new(text: &str) -> Self {
        Self { text: text.into() }
    }
}
impl SpeechToText for Fake {
    fn name(&self) -> &str {
        "fake"
    }
    fn transcribe(&self, req: &SttRequest) -> Result<Transcript, SttError> {
        Ok(Transcript {
            text: self.text.clone(),
            language: Some(req.language.clone()),
            audio_ms: None,
            duration_ms: Some(0),
            engine: "fake".into(),
            model: Some("fake".into()),
            cost_usd: None,
        })
    }
}

/// Client of the STT service socket: one NDJSON request per connection.
#[derive(Debug, Clone)]
pub struct Service {
    pub socket: PathBuf,
}
#[derive(Deserialize)]
struct Response {
    id: String,
    ok: bool,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    language: Option<String>,
    #[serde(default)]
    audio_ms: Option<u64>,
    #[serde(default)]
    duration_ms: Option<u64>,
    #[serde(default)]
    engine: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    usage: Option<Usage>,
}
#[derive(Deserialize)]
struct Usage {
    #[serde(default)]
    cost_usd: Option<f64>,
}
/// `[a-z0-9._-]`, 1..=64: engine and model names in traces.
fn is_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"._-/".contains(&c))
}
fn service_code(code: &str) -> &'static str {
    match code {
        "not_found" => "not_found",
        "invalid" => "invalid",
        "timeout" => "timeout",
        "engine_unavailable" => "engine_unavailable",
        _ => "failed",
    }
}
impl Service {
    fn exchange(&self, line: &[u8], deadline: Instant) -> Result<Vec<u8>, SttError> {
        let left = || {
            let d = deadline.saturating_duration_since(Instant::now());
            if d.is_zero() {
                Err(SttError::new("stt_timeout"))
            } else {
                Ok(d)
            }
        };
        let unavailable = |_| SttError::new("stt_unavailable");
        let mut stream = UnixStream::connect(&self.socket).map_err(unavailable)?;
        stream
            .set_write_timeout(Some(left()?))
            .map_err(unavailable)?;
        stream.write_all(line).map_err(unavailable)?;
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            stream
                .set_read_timeout(Some(left()?))
                .map_err(|_| SttError::new("stt_protocol"))?;
            let n = match stream.read(&mut chunk) {
                Ok(n) => n,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    return Err(SttError::new("stt_timeout"))
                }
                Err(_) => return Err(SttError::new("stt_protocol")),
            };
            if n == 0 {
                return Err(SttError::new("stt_protocol"));
            }
            buf.extend_from_slice(&chunk[..n]);
            if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                buf.truncate(pos);
                return Ok(buf);
            }
            if buf.len() >= MAX_RESPONSE_BYTES {
                return Err(SttError::new("stt_protocol"));
            }
        }
    }
}
impl SpeechToText for Service {
    fn name(&self) -> &str {
        "service"
    }
    fn transcribe(&self, req: &SttRequest) -> Result<Transcript, SttError> {
        let timeout_ms = u64::try_from(req.timeout.as_millis()).unwrap_or(u64::MAX);
        let mut line = serde_json::to_vec(&json!({"id": req.id, "path": req.path,
            "language": req.language, "timeout_ms": timeout_ms}))
        .map_err(|_| SttError::new("invalid"))?;
        line.push(b'\n');
        let raw = self.exchange(&line, Instant::now() + req.timeout + CLIENT_SLACK)?;
        let r: Response =
            serde_json::from_slice(&raw).map_err(|_| SttError::new("stt_protocol"))?;
        if r.id != req.id {
            return Err(SttError::new("stt_protocol"));
        }
        if !r.ok {
            return Err(SttError::new(service_code(
                r.error.as_deref().unwrap_or(""),
            )));
        }
        let text = r.text.ok_or(SttError::new("stt_protocol"))?;
        let text: String = text
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .take(MAX_TRANSCRIPT_CHARS)
            .collect();
        Ok(Transcript {
            text: text.trim().to_owned(),
            language: r
                .language
                .filter(|l| l.len() <= 8 && l.bytes().all(|b| b.is_ascii_alphabetic())),
            audio_ms: r.audio_ms,
            duration_ms: r.duration_ms,
            engine: r
                .engine
                .filter(|e| is_name(e))
                .unwrap_or_else(|| "unknown".into()),
            model: r.model.filter(|m| is_name(m)),
            cost_usd: r.usage.and_then(|u| u.cost_usd),
        })
    }
}

/// Builds the configured connector (`[stt] connector`).
pub fn build(settings: &SttSettings) -> Box<dyn SpeechToText> {
    match settings.connector.as_str() {
        "service" => Box::new(Service {
            socket: settings.socket.clone(),
        }),
        "fake" => Box::new(Fake::new("fake transcript")),
        _ => Box::new(Disabled),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader},
        os::unix::net::UnixListener,
        sync::mpsc,
        thread,
    };
    fn serve(
        reply: impl FnOnce(serde_json::Value) -> Option<String> + Send + 'static,
    ) -> (
        tempfile::TempDir,
        PathBuf,
        mpsc::Receiver<serde_json::Value>,
    ) {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("stt.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(stream.try_clone().unwrap())
                .read_line(&mut line)
                .unwrap();
            let request: serde_json::Value = serde_json::from_str(&line).unwrap();
            let _ = tx.send(request.clone());
            if let Some(out) = reply(request) {
                let mut s = stream;
                let _ = s.write_all(format!("{out}\n").as_bytes());
            }
        });
        (dir, path, rx)
    }
    fn req() -> SttRequest {
        SttRequest {
            id: "rec-1".into(),
            path: "2026-11/rec-1.wav".into(),
            language: "tr".into(),
            timeout: Duration::from_secs(2),
        }
    }
    #[test]
    fn service_protocol_and_errors() {
        let (_d, path, seen) = serve(|r| {
            Some(json!({"id": r["id"], "ok": true, "text": "merhaba\u{7} dünya", "language": "tr",
                        "audio_ms": 4000, "duration_ms": 900, "engine": "local-engine", "model": "small",
                        "error": null, "usage": {"cost_usd": null}}).to_string())
        });
        let t = Service { socket: path }.transcribe(&req()).unwrap();
        assert_eq!(t.text, "merhaba  dünya");
        assert_eq!(
            (t.engine.as_str(), t.model.as_deref()),
            ("local-engine", Some("small"))
        );
        let r = seen.recv().unwrap();
        assert_eq!(
            r,
            json!({"id":"rec-1","path":"2026-11/rec-1.wav","language":"tr","timeout_ms":2000})
        );
        for (reply, code, retry) in [
            (
                json!({"id":"rec-1","ok":false,"error":"not_found"}).to_string(),
                "not_found",
                false,
            ),
            (
                json!({"id":"rec-1","ok":false,"error":"engine_unavailable"}).to_string(),
                "engine_unavailable",
                true,
            ),
            (
                json!({"id":"rec-1","ok":false,"error":"weird"}).to_string(),
                "failed",
                false,
            ),
            (
                json!({"id":"other","ok":true,"text":"x"}).to_string(),
                "stt_protocol",
                false,
            ),
            ("garbage".to_string(), "stt_protocol", false),
        ] {
            let (_d, path, _) = serve(move |_| Some(reply));
            let e = Service { socket: path }.transcribe(&req()).unwrap_err();
            assert_eq!((e.code, e.retry), (code, retry));
        }
        let e = Service {
            socket: "/nonexistent/stt.sock".into(),
        }
        .transcribe(&req())
        .unwrap_err();
        assert_eq!((e.code, e.retry), ("stt_unavailable", true));
        assert_eq!(
            Disabled.transcribe(&req()).unwrap_err().code,
            "stt_disabled"
        );
        assert_eq!(Fake::new("x").transcribe(&req()).unwrap().text, "x");
    }
}
