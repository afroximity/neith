use anyhow::{ensure, Result};
use neith_contracts::{DeliveryRequest, RenderedPayload, Renderer};
/// Text preview, 32 Unicode scalar columns; not a hardware encoding or width profile.
pub struct ThermalRenderer;
impl Renderer for ThermalRenderer {
    fn render(&self, request: &DeliveryRequest) -> Result<RenderedPayload> {
        ensure!(request.intent.text.len() <= 2048, "intent too large");
        ensure!(
            !request
                .intent
                .text
                .chars()
                .any(|c| c.is_control() && c != '\n'),
            "unsafe control character"
        );
        let mut text = String::from("NEITH / OBSERVATION\n--------------------------------\n");
        for line in request.intent.text.lines() {
            let chars: Vec<char> = line.chars().collect();
            if chars.is_empty() {
                text.push('\n');
            }
            for chunk in chars.chunks(32) {
                text.extend(chunk);
                text.push('\n');
            }
        }
        text.push_str("--------------------------------\n");
        Ok(RenderedPayload {
            media_type: "text/plain; charset=utf-8".into(),
            text,
        })
    }
}
