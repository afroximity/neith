use anyhow::{ensure, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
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
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RenderedPayload {
    pub media_type: String,
    pub text: String,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DeliveryReceipt {
    pub event_id: Uuid,
    pub delivery_id: Uuid,
    pub adapter_id: String,
    pub started_at: DateTime<Utc>,
    pub completed_at: DateTime<Utc>,
    pub result: String,
    pub artifact: String,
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
#[derive(Debug, Clone)]
pub struct Capabilities {
    pub modality: &'static str,
    pub persistent: bool,
    pub acknowledgement: bool,
    pub private_suitable: bool,
    pub max_bytes: usize,
}
pub trait Renderer {
    fn render(&self, request: &DeliveryRequest) -> Result<RenderedPayload>;
}
pub trait InstrumentAdapter {
    fn id(&self) -> &'static str;
    fn capabilities(&self) -> Capabilities;
    fn deliver(
        &self,
        request: &DeliveryRequest,
        payload: &RenderedPayload,
    ) -> Result<DeliveryReceipt>;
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
}
