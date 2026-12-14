//! Opaque Responses checkpoints and strict V2 compaction output collection.
use anyhow::{Result, anyhow, bail, ensure};
use serde_json::Value;

pub(crate) const FORMAT: &str = "openai.responses.compaction.v1";

pub(crate) fn default_support(config: &Value) -> bool {
    let base = config
        .get("base_url")
        .and_then(Value::as_str)
        .unwrap_or(super::OPENAI_BASE_URL);
    reqwest::Url::parse(base).is_ok_and(|url| {
        url.scheme() == "https"
            && url.host_str() == Some("api.openai.com")
            && url.path().trim_end_matches('/') == "/v1"
    })
}

pub(super) fn is_checkpoint(item: &Value) -> bool {
    matches!(
        item.get("type").and_then(Value::as_str),
        Some("compaction" | "compaction_summary")
    )
}

/// Keep the exact provider item, rather than reducing the ciphertext to text.
/// Unknown fields remain owned by this provider format; the discriminator and
/// ciphertext are checked again before replay so another opaque item cannot
/// be smuggled through this encoder.
pub(super) fn validate_item(item: &Value) -> Result<&str> {
    validate_checkpoint(item, false)
}

fn validate_checkpoint(item: &Value, accept_alias: bool) -> Result<&str> {
    let kind = item.get("type").and_then(Value::as_str);
    if kind != Some("compaction") && !(accept_alias && kind == Some("compaction_summary")) {
        bail!("OpenAI compaction checkpoint has an invalid type");
    }
    let Some(ciphertext) = item
        .get("encrypted_content")
        .and_then(Value::as_str)
        .filter(|content| !content.trim().is_empty())
    else {
        bail!("OpenAI compaction checkpoint requires non-empty encrypted_content");
    };
    if item
        .get("id")
        .is_some_and(|id| !id.is_null() && id.as_str().is_none_or(str::is_empty))
    {
        bail!("OpenAI compaction checkpoint id must be a non-empty string or null");
    }
    Ok(ciphertext)
}

pub(super) fn canonical_item(item: &Value) -> Result<Value> {
    // Reject malformed provider items before copying their opaque payload.
    validate_checkpoint(item, true)?;
    Ok(normalize_checkpoint(item.clone()))
}

fn normalize_checkpoint(mut item: Value) -> Value {
    // Native Codex accepts this upstream alias while deserializing, then
    // serializes its single canonical Compaction variant back as compaction.
    if let Some(Value::String(kind)) = item.get_mut("type")
        && kind == "compaction_summary"
    {
        *kind = "compaction".to_owned();
    }
    item
}

/// Match Codex's V2 collector: count completed output items, not an optional
/// duplicate output array on response.completed. Nothing is published before
/// that terminal event, and a terminal output array cannot repair a missing
/// output_item.done checkpoint.
#[derive(Default)]
pub(super) enum Checkpoint {
    #[default]
    Missing,
    One(Value),
    Multiple,
}

impl Checkpoint {
    pub(super) fn record(&mut self, item: Value) {
        *self = match self {
            Self::Missing => Self::One(item),
            _ => Self::Multiple,
        };
    }

    pub(super) fn finish(&mut self, mut envelope: Value) -> Result<Value> {
        let item = match self {
            Self::Missing => {
                bail!("OpenAI compaction expected exactly one completed checkpoint, got 0")
            }
            Self::Multiple => {
                bail!("OpenAI compaction expected exactly one completed checkpoint, got multiple")
            }
            Self::One(item) => item.take(),
        };
        *self = Self::Missing;
        validate_checkpoint(&item, true)?;
        let response = envelope
            .get_mut("response")
            .filter(|v| v.is_object())
            .ok_or_else(|| anyhow!("OpenAI compaction terminal response is missing"))?;
        ensure!(
            response
                .get("status")
                .and_then(Value::as_str)
                .is_none_or(|s| s == "completed"),
            "OpenAI compaction terminal response was not completed"
        );
        response["output"] = Value::Array(vec![normalize_checkpoint(item)]);
        Ok(response.take())
    }
}
