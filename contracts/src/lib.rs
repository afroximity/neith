use anyhow::{ensure, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
/// Re-exported so transports can build `DeviceStatus::detail` without their own dependency.
pub use serde_json;
use uuid::Uuid;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Privacy {
    Public,
    Private,
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Urgency {
    Low,
    Normal,
    Urgent,
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryState {
    Pending,
    Suppressed,
    Delivered,
    Failed,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Observation {
    pub message: String,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Event {
    pub event_id: Uuid,
    pub schema_version: u32,
    pub event_type: String,
    pub created_at: DateTime<Utc>,
    pub source: String,
    pub payload: Observation,
    pub thread_id: Option<Uuid>,
    pub privacy: Privacy,
    pub urgency: Urgency,
    pub delivery_state: DeliveryState,
}
impl Event {
    pub fn validate(&self) -> Result<()> {
        ensure!(self.schema_version == 1, "unsupported schema version");
        ensure!(!self.event_id.is_nil(), "event ID must not be nil");
        ensure!(
            self.thread_id.is_none_or(|id| !id.is_nil()),
            "thread ID must not be nil"
        );
        for value in [&self.source, &self.event_type] {
            ensure!(
                !value.is_empty()
                    && value.len() <= 128
                    && value
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c)),
                "invalid source or event type"
            );
        }
        ensure!(
            self.delivery_state == DeliveryState::Pending,
            "incoming event must be pending"
        );
        ensure!(
            !self.payload.message.trim().is_empty() && self.payload.message.len() <= 2048,
            "message must contain 1..2048 bytes"
        );
        ensure!(
            !self
                .payload
                .message
                .chars()
                .any(|c| c.is_control() && c != '\n'),
            "message contains control characters"
        );
        Ok(())
    }
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MessageIntent {
    pub text: String,
    pub privacy: Privacy,
    /// Interactive call segments (ADR 015, spec interface 5): spoken text, a
    /// clip, a pause, a digit collect. Only the `speech` driver uses them; every
    /// other driver prints `text`. Omitted when unset, so older requests stay
    /// byte-identical.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub segments: Option<Vec<CallSegment>>,
}
impl MessageIntent {
    /// A plain text intent without call segments.
    pub fn new(text: impl Into<String>, privacy: Privacy) -> Self {
        Self {
            text: text.into(),
            privacy,
            segments: None,
        }
    }
}

/// One step of an interactive call (spec interface 5), serialized as
/// `{"tts":"..."}`, `{"audio":"clips/<file>.wav"}`, `{"pause_ms":800}` or
/// `{"collect":{"max_digits":1,"timeout_s":8,"valid":"12"}}`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum CallSegment {
    Tts(String),
    Audio(String),
    PauseMs(u32),
    Collect(Collect),
}
/// DTMF collection after the preceding segments.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Collect {
    pub max_digits: u8,
    pub timeout_s: u32,
    /// Accepted digits, e.g. `"12"`; anything else is ignored by the daemon.
    pub valid: String,
}
impl CallSegment {
    /// Most segments in one call.
    pub const MAX_SEGMENTS: usize = 16;
    /// Longest pause segment.
    pub const MAX_PAUSE_MS: u32 = 10_000;
    /// Whether `path` is a playable clip: `clips/` + a relative path of
    /// `[A-Za-z0-9._-]` components ending in `.wav`, no `..`, at most 200 bytes.
    pub fn valid_clip_path(path: &str) -> bool {
        let Some(rest) = path.strip_prefix("clips/") else {
            return false;
        };
        path.len() <= 200
            && rest.ends_with(".wav")
            && rest.split('/').all(|c| {
                !c.is_empty()
                    && !c.starts_with('.')
                    && c.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            })
    }
    /// Checks a segment list: 1..=16 segments, at most one collect, at most
    /// 1000 spoken characters in total, no control characters, clip paths
    /// under `clips/`, pauses up to 10 s, collect bounds.
    pub fn validate_all(segments: &[CallSegment]) -> Result<()> {
        ensure!(
            (1..=Self::MAX_SEGMENTS).contains(&segments.len()),
            "call needs 1..=16 segments"
        );
        let mut spoken = 0;
        let mut collects = 0;
        for s in segments {
            match s {
                Self::Tts(t) => {
                    ensure!(!t.trim().is_empty(), "empty tts segment");
                    ensure!(
                        !t.chars().any(char::is_control),
                        "tts segment contains control characters"
                    );
                    spoken += t.chars().count();
                }
                Self::Audio(p) => ensure!(Self::valid_clip_path(p), "invalid clip path"),
                Self::PauseMs(ms) => {
                    ensure!(*ms <= Self::MAX_PAUSE_MS, "pause_ms must be 0..=10000")
                }
                Self::Collect(c) => {
                    collects += 1;
                    ensure!(
                        (1..=8).contains(&c.max_digits),
                        "collect max_digits must be 1..=8"
                    );
                    ensure!(
                        (1..=30).contains(&c.timeout_s),
                        "collect timeout_s must be 1..=30"
                    );
                    ensure!(
                        !c.valid.is_empty()
                            && c.valid.len() <= 12
                            && c.valid
                                .bytes()
                                .all(|b| b.is_ascii_digit() || b"*#".contains(&b)),
                        "collect valid must be 1..=12 DTMF digits"
                    );
                }
            }
        }
        ensure!(collects <= 1, "at most one collect segment");
        ensure!(
            spoken <= CallIntent::MAX_TEXT_CHARS,
            "segments speak more than 1000 characters"
        );
        Ok(())
    }
}
/// Channel-neutral request: instrument selection is stored separately by Core.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DeliveryRequest {
    pub delivery_id: Uuid,
    pub event_id: Uuid,
    pub created_at: DateTime<Utc>,
    pub intent: MessageIntent,
}
/// Device-ready bytes plus a human-readable preview of the same content.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RenderedPayload {
    pub media_type: String,
    pub preview: String,
    #[serde(with = "hex_bytes")]
    pub body: Vec<u8>,
}
/// How far a transport could confirm a delivery. Never claim more than the device reports.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AckLevel {
    /// Durably stored, e.g. a simulator file artifact. M0 receipts said "delivered".
    #[serde(alias = "delivered")]
    Stored,
    /// Bytes accepted by the device or its link; physical output is not confirmed.
    Submitted,
    /// A call was answered and the message was played (ADR 010); printers never say this.
    Answered,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DeliveryReceipt {
    pub event_id: Uuid,
    pub delivery_id: Uuid,
    /// Instrument ID (field name kept for schema-1 receipts).
    pub adapter_id: String,
    pub started_at: DateTime<Utc>,
    pub completed_at: DateTime<Utc>,
    pub result: AckLevel,
    #[serde(default)]
    pub artifact: Option<String>,
    /// Device-reported metadata (e.g. call timings and the audio hash), never content.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<serde_json::Value>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeliveryAttempt {
    pub event_id: Uuid,
    pub delivery_id: Uuid,
    pub adapter_id: String,
    pub started_at: DateTime<Utc>,
    pub completed_at: DateTime<Utc>,
    pub result: String,
    pub error_code: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryRecord {
    pub event_id: Uuid,
    pub observed_at: DateTime<Utc>,
    pub kind: String,
}
/// Semantic channel an instrument serves. Core routes by class, never by device.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum ChannelClass {
    PrintPublic,
    PrintPrivate,
    /// A spoken telephone call (M4/M5, ADR 010). Public content only until M6.
    Call,
}
impl ChannelClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PrintPublic => "print_public",
            Self::PrintPrivate => "print_private",
            Self::Call => "call",
        }
    }
    pub fn accepts(self, privacy: Privacy) -> bool {
        match self {
            Self::PrintPublic | Self::Call => privacy == Privacy::Public,
            Self::PrintPrivate => true,
        }
    }
}

/// What the `speech` driver renders for the `telephony` transport (ADR 010): the
/// text to speak and how to place the call. Serialized as the payload body.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CallIntent {
    pub text: String,
    pub preset: String,
    pub pre_silence_ms: u32,
    pub ring_timeout_s: u32,
    pub max_call_s: u32,
    /// Immersion profile of the call (`none`, `line`, `old-line`, `ominous`; the
    /// daemon decides which exist). Omitted when unset, so older payloads stay
    /// byte-identical (ADR 014).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub atmosphere: Option<String>,
    /// Text-to-speech engine the daemon should try first (e.g. `piper`); unset
    /// leaves the choice to the daemon's configuration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine: Option<String>,
    /// Interactive segments (ADR 015, spec interface 5); the daemon plays them
    /// instead of `text`, which then holds the spoken parts joined for previews.
    /// Omitted when unset, so plain text calls stay byte-identical.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub segments: Option<Vec<CallSegment>>,
}
impl CallIntent {
    pub const MEDIA_TYPE: &'static str = "application/vnd.neith.call+json";
    /// Longest spoken text in Unicode scalar values.
    pub const MAX_TEXT_CHARS: usize = 1000;
    pub const PRE_SILENCE_MS: std::ops::RangeInclusive<u32> = 0..=5_000;
    pub const RING_TIMEOUT_S: std::ops::RangeInclusive<u32> = 5..=120;
    pub const MAX_CALL_S: std::ops::RangeInclusive<u32> = 10..=300;
    /// Whether `preset` is a plausible daemon preset name (the daemon decides
    /// whether it exists): 1..=32 of `a-z`, `0-9`, `-`, `_`.
    pub fn valid_preset(preset: &str) -> bool {
        !preset.is_empty()
            && preset.len() <= 32
            && preset
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"-_".contains(&c))
    }
    pub fn validate(&self) -> Result<()> {
        ensure!(
            !self.text.trim().is_empty() && self.text.chars().count() <= Self::MAX_TEXT_CHARS,
            "call text must contain 1..=1000 characters"
        );
        ensure!(
            !self.text.chars().any(char::is_control),
            "call text contains control characters"
        );
        ensure!(Self::valid_preset(&self.preset), "invalid call preset");
        ensure!(
            self.atmosphere.as_deref().is_none_or(Self::valid_preset),
            "invalid call atmosphere"
        );
        ensure!(
            self.engine.as_deref().is_none_or(Self::valid_preset),
            "invalid call engine"
        );
        ensure!(
            Self::PRE_SILENCE_MS.contains(&self.pre_silence_ms),
            "pre_silence_ms must be 0..=5000"
        );
        ensure!(
            Self::RING_TIMEOUT_S.contains(&self.ring_timeout_s),
            "ring_timeout_s must be 5..=120"
        );
        ensure!(
            Self::MAX_CALL_S.contains(&self.max_call_s),
            "max_call_s must be 10..=300"
        );
        if let Some(segments) = &self.segments {
            CallSegment::validate_all(segments)?;
        }
        Ok(())
    }
}

/// `DeviceError` codes of the `telephony` transport (ADR 010).
pub mod call_codes {
    /// Rang out; nobody answered. Nothing was heard: retryable, not budget-counted.
    pub const NO_ANSWER: &str = "call_no_answer";
    /// The line was busy. Pre-message.
    pub const BUSY: &str = "call_busy";
    /// Congestion or a rejected channel. Pre-message.
    pub const REJECTED: &str = "call_rejected";
    /// The telephony daemon is down, unreachable or reports itself unavailable. Pre-message.
    pub const UNAVAILABLE: &str = "telephony_unavailable";
    /// The daemon reports a failed call. Terminal.
    pub const FAILED: &str = "call_failed";
    /// The daemon or the transport refused the request as invalid. Terminal.
    pub const INVALID: &str = "call_invalid";
    /// No answer from the daemon within the deadline; the call may have happened. Terminal.
    pub const TIMEOUT: &str = "telephony_timeout";
    /// Malformed, mismatched or missing response; the call may have happened. Terminal.
    pub const PROTOCOL: &str = "telephony_protocol";
    /// Codes after which nothing was heard: retried automatically, never budget-counted.
    pub const PRE_MESSAGE: &[&str] = &[NO_ANSWER, BUSY, REJECTED, UNAVAILABLE];
    /// Final codes that leave a `telephone.unanswered` event (the voicemail event).
    pub const UNANSWERED: &[&str] = &[NO_ANSWER, BUSY];
}
/// Converts a channel-neutral request into one device format.
pub trait Driver: Send + Sync {
    fn kind(&self) -> &'static str;
    fn render(&self, request: &DeliveryRequest) -> Result<RenderedPayload>;
}
/// Identifies one delivery so transports can name or deduplicate artifacts.
#[derive(Debug, Clone, Copy)]
pub struct Job<'a> {
    pub instrument_id: &'a str,
    pub request: &'a DeliveryRequest,
}
/// A classified device failure. `code` is recorded on the attempt and shown in status;
/// it must never contain message content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceError(pub &'static str);
impl std::fmt::Display for DeviceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for DeviceError {}
/// A read-only device status report from `Transport::probe`. `code` uses the same
/// vocabulary as `DeviceError`; `detail` holds raw status bytes/bits, never content.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DeviceStatus {
    pub ready: bool,
    pub code: Option<&'static str>,
    pub detail: serde_json::Value,
}
impl DeviceStatus {
    /// `Ok(())` is ready, `Err(code)` is not ready.
    pub fn new(check: std::result::Result<(), &'static str>, detail: serde_json::Value) -> Self {
        Self {
            ready: check.is_ok(),
            code: check.err(),
            detail,
        }
    }
}
/// Moves rendered bytes to a device. Knows nothing about message content.
pub trait Transport: Send + Sync {
    fn kind(&self) -> &'static str;
    fn max_bytes(&self) -> usize;
    fn send(&self, job: Job<'_>, payload: &RenderedPayload) -> Result<DeliveryReceipt>;
    /// Asks the device whether it could print now without sending a payload byte.
    /// Classified device failures are `Ok` with `ready: false`.
    fn probe(&self) -> Result<DeviceStatus> {
        Ok(DeviceStatus::new(
            Err("probe_unsupported"),
            serde_json::Value::Null,
        ))
    }
}

mod hex_bytes {
    use serde::{de::Error, Deserialize, Deserializer, Serializer};
    pub fn serialize<S: Serializer>(bytes: &[u8], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&bytes.iter().map(|b| format!("{b:02x}")).collect::<String>())
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        let s = String::deserialize(d)?;
        if s.len() % 2 != 0 || !s.is_ascii() {
            return Err(D::Error::custom("invalid hex"));
        }
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).map_err(D::Error::custom))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> Event {
        serde_json::from_str(include_str!("../../patterns/manual-observation/event.json")).unwrap()
    }
    #[test]
    fn round_trip() {
        let event = fixture();
        event.validate().unwrap();
        assert_eq!(
            event,
            serde_json::from_str(&serde_json::to_string(&event).unwrap()).unwrap()
        );
    }
    #[test]
    fn rejects_invalid_events() {
        let mut e = fixture();
        e.schema_version = 2;
        assert!(e.validate().is_err());
        e = fixture();
        e.payload.message = "\u{1b}cut".into();
        assert!(e.validate().is_err());
        e = fixture();
        e.payload.message = " ".into();
        assert!(e.validate().is_err());
        e = fixture();
        e.delivery_state = DeliveryState::Delivered;
        assert!(e.validate().is_err());
        e = fixture();
        e.event_id = Uuid::nil();
        assert!(e.validate().is_err());
        e = fixture();
        e.payload.message = "a".repeat(2049);
        assert!(e.validate().is_err());
        assert!(serde_json::from_str::<Event>("{}").is_err());
        assert!(serde_json::from_str::<Event>(
            &serde_json::to_string(&fixture())
                .unwrap()
                .replace("public", "secret")
        )
        .is_err());
    }
    #[test]
    fn payload_bytes_round_trip_as_hex() {
        let payload = RenderedPayload {
            media_type: "application/vnd.escpos".into(),
            preview: "x".into(),
            body: vec![0x1b, 0x40, 0x00, 0xff],
        };
        let json = serde_json::to_string(&payload).unwrap();
        assert!(json.contains("\"1b4000ff\""));
        assert_eq!(
            serde_json::from_str::<RenderedPayload>(&json).unwrap(),
            payload
        );
        assert!(serde_json::from_str::<RenderedPayload>(&json.replace("1b4000ff", "1b4")).is_err());
    }
    #[test]
    fn probe_defaults_to_unsupported() {
        struct Bare;
        impl Transport for Bare {
            fn kind(&self) -> &'static str {
                "bare"
            }
            fn max_bytes(&self) -> usize {
                0
            }
            fn send(&self, _: Job<'_>, _: &RenderedPayload) -> Result<DeliveryReceipt> {
                anyhow::bail!("unused")
            }
        }
        let s = Bare.probe().unwrap();
        assert!(!s.ready);
        assert_eq!(s.code, Some("probe_unsupported"));
        assert!(s.detail.is_null());
        assert!(DeviceStatus::new(Ok(()), serde_json::Value::Null).ready);
    }
    #[test]
    fn channel_classes_guard_privacy() {
        assert!(ChannelClass::PrintPublic.accepts(Privacy::Public));
        assert!(!ChannelClass::PrintPublic.accepts(Privacy::Private));
        assert!(ChannelClass::PrintPrivate.accepts(Privacy::Private));
        assert!(ChannelClass::Call.accepts(Privacy::Public));
        assert!(!ChannelClass::Call.accepts(Privacy::Private));
        assert_eq!(
            serde_json::to_string(&ChannelClass::Call).unwrap(),
            "\"call\""
        );
    }
    #[test]
    fn call_intent_validates_and_answered_receipts_round_trip() {
        let mut intent = CallIntent {
            text: "Merhaba".into(),
            preset: "robot-1".into(),
            pre_silence_ms: 1200,
            ring_timeout_s: 30,
            max_call_s: 90,
            atmosphere: None,
            engine: None,
            segments: None,
        };
        intent.validate().unwrap();
        assert!(!serde_json::to_string(&intent)
            .unwrap()
            .contains("atmosphere"));
        let with = CallIntent {
            atmosphere: Some("old-line".into()),
            engine: Some("piper".into()),
            ..intent.clone()
        };
        with.validate().unwrap();
        assert!(CallIntent {
            atmosphere: Some("Old Line".into()),
            ..intent.clone()
        }
        .validate()
        .is_err());
        for bad in [
            CallIntent {
                text: " ".into(),
                ..intent.clone()
            },
            CallIntent {
                text: "a".repeat(1001),
                ..intent.clone()
            },
            CallIntent {
                text: "a\u{7}".into(),
                ..intent.clone()
            },
            CallIntent {
                preset: "Robot 1".into(),
                ..intent.clone()
            },
            CallIntent {
                ring_timeout_s: 1,
                ..intent.clone()
            },
            CallIntent {
                max_call_s: 301,
                ..intent.clone()
            },
        ] {
            assert!(bad.validate().is_err(), "{bad:?}");
        }
        intent.text = "ş".repeat(1000);
        intent.validate().unwrap();
        let receipt: DeliveryReceipt = serde_json::from_value(serde_json::json!({
            "event_id": Uuid::new_v4(), "delivery_id": Uuid::new_v4(), "adapter_id": "lab-1",
            "started_at": "2026-10-31T10:00:00Z", "completed_at": "2026-10-31T10:00:30Z",
            "result": "answered", "detail": {"talk_ms": 4000}
        }))
        .unwrap();
        assert_eq!(receipt.result, AckLevel::Answered);
        assert_eq!(receipt.detail.as_ref().unwrap()["talk_ms"], 4000);
        let old = serde_json::to_string(&DeliveryReceipt {
            detail: None,
            ..receipt
        })
        .unwrap();
        assert!(!old.contains("detail"));
    }
}
