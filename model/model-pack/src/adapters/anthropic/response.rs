use anyhow::{Result, anyhow};
use serde_json::Value;

use super::sanitize::sanitize_provider_text;
use super::stop::StopReason;
use super::thinking::{RedactedThinking, thinking_part};
use super::usage::AnthropicUsage;
use crate::{
    domain::ToolCall,
    model_standard::{
        CanonicalMessage, CanonicalModelResponse, ContentPart, FinishReason, MessageRole,
    },
};

#[cfg(test)]
pub(super) fn from_anthropic_response(response: Value) -> Result<CanonicalModelResponse> {
    decode_response(reqwest::StatusCode::OK, response)
}

pub(super) fn decode_response(
    status: reqwest::StatusCode,
    response: Value,
) -> Result<CanonicalModelResponse> {
    if let Some(error) = response.get("error").filter(|error| !error.is_null()) {
        return Err(anyhow!("Anthropic API error: {error}"));
    }

    let stop = StopReason::parse(response["stop_reason"].as_str().unwrap_or_default());
    let content = response["content"]
        .as_array()
        .ok_or_else(|| anyhow!("Anthropic response did not contain content array"))?;

    // Invalid opaque blocks outrank recovery. No other content survives a context stop.
    if let Some(failure) = stop.context_window_failure(status) {
        for item in content {
            if item["type"] == "redacted_thinking" {
                RedactedThinking::validate(item).map_err(anyhow::Error::msg)?;
            }
        }
        return Err(failure.into());
    }

    let finish_reason = stop.finish_reason();
    let mut parts = Vec::new();
    let mut tool_calls = Vec::new();
    for item in content {
        let field = |key: &str| item[key].as_str();
        match field("type") {
            Some("thinking") => {
                if let Some(text) = field("thinking") {
                    parts.extend(thinking_part(text, field("signature")));
                }
            }
            Some("redacted_thinking") => {
                let block = RedactedThinking::parse(std::borrow::Cow::Borrowed(item))
                    .map_err(anyhow::Error::msg)?;
                parts.push(block.into_part());
            }
            Some("text") => {
                if let Some(text) = field("text").map(sanitize_provider_text)
                    && !text.is_empty()
                {
                    parts.push(ContentPart::Text { text });
                }
            }
            Some("tool_use") if finish_reason == FinishReason::ToolCalls => {
                let required = |key| field(key).ok_or_else(|| anyhow!("tool_use missing {key}"));
                let call = ToolCall::new(required("id")?, required("name")?, item["input"].clone());
                parts.push(ContentPart::ToolCall { call: call.clone() });
                tool_calls.push(call);
            }
            _ => {}
        }
    }

    let message = CanonicalMessage::new(MessageRole::Assistant, parts);
    let mut usage = AnthropicUsage::default();
    usage.merge_from(&response);
    let mut resp = CanonicalModelResponse::new(message, tool_calls, finish_reason);
    resp.usage = usage.into_token_usage();
    Ok(resp.with_provider_metadata(response))
}
