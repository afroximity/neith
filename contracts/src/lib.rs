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
}
impl ChannelClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PrintPublic => "print_public",
            Self::PrintPrivate => "print_private",
        }
    }
    pub fn accepts(self, privacy: Privacy) -> bool {
        match self {
            Self::PrintPublic => privacy == Privacy::Public,
            Self::PrintPrivate => true,
        }
    }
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
    }
}
