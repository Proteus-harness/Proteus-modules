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
        TokenUsage,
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

    let mut parts = Vec::new();
    let mut tool_calls = Vec::new();
    let stop = StopReason::parse(
        response
            .get("stop_reason")
            .and_then(Value::as_str)
            .unwrap_or_default(),
    );
    let finish_reason = stop.finish_reason();
    let accept_tool_calls = finish_reason == FinishReason::ToolCalls;
    // On a context stop we never emit a partial message. Still validate the
    // envelope and opaque blocks so malformed responses win over recovery.
    let context_failure = stop.context_window_failure(status);

    for item in response
        .get("content")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("Anthropic response did not contain content array"))?
    {
        match item.get("type").and_then(Value::as_str) {
            Some("thinking") if context_failure.is_none() => {
                if let Some(text) = item.get("thinking").and_then(Value::as_str) {
                    let signature = item.get("signature").and_then(Value::as_str);
                    parts.extend(thinking_part(text, signature));
                }
            }
            Some("redacted_thinking") if context_failure.is_some() => {
                RedactedThinking::validate(item).map_err(anyhow::Error::msg)?;
            }
            Some("redacted_thinking") => {
                let block = RedactedThinking::parse(std::borrow::Cow::Borrowed(item))
                    .map_err(anyhow::Error::msg)?;
                parts.push(block.into_part());
            }
            Some("text") if context_failure.is_none() => {
                if let Some(text) = item.get("text").and_then(Value::as_str) {
                    let text = sanitize_provider_text(text);
                    if !text.is_empty() {
                        parts.push(ContentPart::Text { text });
                    }
                }
            }
            Some("tool_use") if accept_tool_calls => {
                let id = item
                    .get("id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow!("tool_use missing id"))?
                    .to_owned();
                let name = item
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow!("tool_use missing name"))?
                    .to_owned();
                let args = item.get("input").cloned().unwrap_or(Value::Null);
                let call = ToolCall::new(id, name, args);
                parts.push(ContentPart::ToolCall { call: call.clone() });
                tool_calls.push(call);
            }
            Some("tool_use") => {}
            _ => {}
        }
    }

    if let Some(failure) = context_failure {
        return Err(failure.into());
    }

    let message = CanonicalMessage::new(MessageRole::Assistant, parts);
    let usage = parse_usage(&response);
    let mut resp = CanonicalModelResponse::new(message, tool_calls, finish_reason);
    if let Some(u) = usage {
        resp = resp.with_usage(u);
    }
    resp = resp.with_provider_metadata(response);
    Ok(resp)
}

fn parse_usage(response: &Value) -> Option<TokenUsage> {
    let mut usage = AnthropicUsage::default();
    usage.merge(response.get("usage")?);
    usage.into_token_usage()
}
