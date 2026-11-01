//! Structured model output for the phone disposition (spec interface 4), on top of
//! `neith-providers`' `Output::Json`. Connector-neutral: any configured connector that
//! returns a schema-valid object works; core still re-checks every field it uses.
use neith_providers::{ComposeRequest, ErrorKind, Output, Provider, ProviderError, Usage};
use serde_json::Value;

/// Asks `provider` for a JSON object matching `schema`.
pub fn compose_json(
    provider: &dyn Provider,
    req: &ComposeRequest,
    schema: &Value,
) -> Result<(Value, Usage), ProviderError> {
    let mut req = req.clone();
    req.output = Output::Json {
        schema: schema.clone(),
    };
    req.validate()?;
    let composed = provider.compose(&req)?;
    match composed.json {
        Some(value) => Ok((value, composed.usage)),
        None => Err(ProviderError::new(ErrorKind::Protocol, "no_json").with_usage(composed.usage)),
    }
}
