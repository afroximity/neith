use anyhow::{ensure, Result};
use neith_contracts::{DeliveryRequest, Driver, RenderedPayload};
/// UTF-8 text preview wrapped at Unicode scalar columns; not a hardware encoding.
pub struct TextPreview {
    pub columns: usize,
}
impl Default for TextPreview {
    fn default() -> Self {
        Self { columns: 32 }
    }
}
impl Driver for TextPreview {
    fn kind(&self) -> &'static str {
        "text-preview"
    }
    fn render(&self, request: &DeliveryRequest) -> Result<RenderedPayload> {
        ensure!(self.columns > 0, "columns must be positive");
        ensure!(request.intent.text.len() <= 2048, "intent too large");
        ensure!(
            !request
                .intent
                .text
                .chars()
                .any(|c| c.is_control() && c != '\n'),
            "unsafe control character"
        );
        let rule = "-".repeat(self.columns);
        let mut text = format!("NEITH / OBSERVATION\n{rule}\n");
        for line in request.intent.text.lines() {
            let chars: Vec<char> = line.chars().collect();
            if chars.is_empty() {
                text.push('\n');
            }
            for chunk in chars.chunks(self.columns) {
                text.extend(chunk);
                text.push('\n');
            }
        }
        text.push_str(&rule);
        text.push('\n');
        Ok(RenderedPayload {
            media_type: "text/plain; charset=utf-8".into(),
            body: text.clone().into_bytes(),
            preview: text,
        })
    }
}
