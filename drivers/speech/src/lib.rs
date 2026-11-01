//! `speech` driver (M4, ADR 010): turns a channel-neutral request into a
//! `CallIntent` JSON payload for the `telephony` transport. The audio itself is
//! rendered by the telephony daemon; this side only fixes the words and the
//! call parameters. The preview is the spoken text.
use anyhow::{ensure, Result};
use neith_contracts::{CallIntent, DeliveryRequest, Driver, RenderedPayload};

pub struct Speech {
    pub preset: String,
    pub pre_silence_ms: u32,
    pub ring_timeout_s: u32,
    pub max_call_s: u32,
    /// Immersion profile passed to the daemon (`line`, `old-line`, ...; ADR 014).
    pub atmosphere: Option<String>,
    /// Preferred text-to-speech engine passed to the daemon.
    pub engine: Option<String>,
}
impl Default for Speech {
    fn default() -> Self {
        Self {
            preset: "robot-1".into(),
            pre_silence_ms: 1200,
            ring_timeout_s: 30,
            max_call_s: 90,
            atmosphere: None,
            engine: None,
        }
    }
}
impl Speech {
    /// Validates the configured call parameters (with a placeholder text).
    pub fn new(
        preset: &str,
        pre_silence_ms: u32,
        ring_timeout_s: u32,
        max_call_s: u32,
    ) -> Result<Self> {
        let speech = Self {
            preset: preset.into(),
            pre_silence_ms,
            ring_timeout_s,
            max_call_s,
            atmosphere: None,
            engine: None,
        };
        speech.intent("x".into()).validate()?;
        Ok(speech)
    }
    /// Sets the atmosphere profile and the preferred engine (validated lexically;
    /// the daemon decides whether they exist).
    pub fn with_voice(mut self, atmosphere: Option<&str>, engine: Option<&str>) -> Result<Self> {
        self.atmosphere = atmosphere.map(str::to_owned);
        self.engine = engine.map(str::to_owned);
        self.intent("x".into()).validate()?;
        Ok(self)
    }
    fn intent(&self, text: String) -> CallIntent {
        CallIntent {
            text,
            preset: self.preset.clone(),
            pre_silence_ms: self.pre_silence_ms,
            ring_timeout_s: self.ring_timeout_s,
            max_call_s: self.max_call_s,
            atmosphere: self.atmosphere.clone(),
            engine: self.engine.clone(),
        }
    }
}
/// Whitespace (including newlines) collapsed to single spaces, trimmed.
pub fn normalize(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}
impl Driver for Speech {
    fn kind(&self) -> &'static str {
        "speech"
    }
    fn render(&self, request: &DeliveryRequest) -> Result<RenderedPayload> {
        let raw = &request.intent.text;
        ensure!(
            !raw.chars().any(|c| c.is_control() && c != '\n'),
            "unsafe control character"
        );
        let text = normalize(raw);
        ensure!(!text.is_empty(), "call text is empty");
        ensure!(
            text.chars().count() <= CallIntent::MAX_TEXT_CHARS,
            "call text longer than 1000 characters"
        );
        let intent = self.intent(text);
        intent.validate()?;
        Ok(RenderedPayload {
            media_type: CallIntent::MEDIA_TYPE.into(),
            body: serde_json::to_vec(&intent)?,
            preview: intent.text,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use neith_contracts::{MessageIntent, Privacy};
    fn request(text: &str) -> DeliveryRequest {
        DeliveryRequest {
            delivery_id: uuid::Uuid::nil(),
            event_id: uuid::Uuid::nil(),
            created_at: "2026-10-31T12:00:00Z".parse().unwrap(),
            intent: MessageIntent {
                text: text.into(),
                privacy: Privacy::Public,
            },
        }
    }
    #[test]
    fn golden_call_payload() {
        let payload = Speech::default()
            .render(&request("  Merhaba,\n kapı   açıldı. "))
            .unwrap();
        assert_eq!(payload.media_type, "application/vnd.neith.call+json");
        assert_eq!(payload.preview, "Merhaba, kapı açıldı.");
        assert_eq!(
            String::from_utf8(payload.body.clone()).unwrap(),
            r#"{"text":"Merhaba, kapı açıldı.","preset":"robot-1","pre_silence_ms":1200,"ring_timeout_s":30,"max_call_s":90}"#
        );
        let intent: CallIntent = serde_json::from_slice(&payload.body).unwrap();
        intent.validate().unwrap();
    }
    #[test]
    fn rejects_empty_long_and_control_text_and_bad_parameters() {
        let d = Speech::default();
        assert!(d.render(&request(" \n ")).is_err());
        assert!(d.render(&request(&"a".repeat(1001))).is_err());
        assert!(d.render(&request("a\u{1b}b")).is_err());
        assert!(d.render(&request(&"ğ".repeat(1000))).is_ok());
        assert!(Speech::new("robot-1", 1200, 30, 90).is_ok());
        assert!(Speech::new("Robot!", 1200, 30, 90).is_err());
        assert!(Speech::new("plain", 6000, 30, 90).is_err());
        assert!(Speech::new("plain", 0, 4, 90).is_err());
        assert!(Speech::new("plain", 0, 30, 301).is_err());
        assert!(Speech::default()
            .with_voice(Some("Old Line"), None)
            .is_err());
    }
    #[test]
    fn atmosphere_and_engine_pass_through() {
        let d = Speech::default()
            .with_voice(Some("old-line"), Some("piper"))
            .unwrap();
        let payload = d.render(&request("Merhaba")).unwrap();
        assert_eq!(
            String::from_utf8(payload.body).unwrap(),
            r#"{"text":"Merhaba","preset":"robot-1","pre_silence_ms":1200,"ring_timeout_s":30,"max_call_s":90,"atmosphere":"old-line","engine":"piper"}"#
        );
    }
}
