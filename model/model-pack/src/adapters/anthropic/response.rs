use anyhow::{Result, anyhow};
use serde_json::Value;

use super::sanitize::sanitize_provider_text;
use super::stop::StopReason;
use super::usage::AnthropicUsage;
use crate::{
    domain::ToolCall,
    model_standard::{
        CanonicalMessage, CanonicalModelResponse, ContentPart, FinishReason, MessageRole,
        TokenUsage,
    },
};

pub(super) fn from_anthropic_response(response: Value) -> Result<CanonicalModelResponse> {
    if let Some(error) = response.get("error").filter(|error| !error.is_null()) {
        return Err(anyhow!("Anthropic API error: {error}"));
    }

    let mut parts = Vec::new();
    let mut tool_calls = Vec::new();
    let finish_reason = StopReason::parse(
        response
            .get("stop_reason")
            .and_then(Value::as_str)
            .unwrap_or_default(),
    )
    .finish_reason();
    let accept_tool_calls = finish_reason == FinishReason::ToolCalls;

    for item in response
        .get("content")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("Anthropic response did not contain content array"))?
    {
        match item.get("type").and_then(Value::as_str) {
            Some("thinking") => {
                if let Some(text) = item.get("thinking").and_then(Value::as_str) {
                    let signature = item.get("signature").and_then(Value::as_str);
                    parts.extend(thinking_part(text, signature));
                }
            }
            Some("redacted_thinking") => {
                if item.get("data").and_then(Value::as_str).is_none() {
                    return Err(anyhow!("redacted_thinking missing opaque data"));
                }
                parts.push(ContentPart::Opaque {
                    format: super::REDACTED_THINKING_FORMAT.into(),
                    data: item.clone(),
                });
            }
            Some("text") => {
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

    let message = CanonicalMessage::new(MessageRole::Assistant, parts);
    let usage = parse_usage(&response);
    let mut resp = CanonicalModelResponse::new(message, tool_calls, finish_reason);
    if let Some(u) = usage {
        resp = resp.with_usage(u);
    }
    resp = resp.with_provider_metadata(response);
    Ok(resp)
}

// A signature, even an empty one, preserves the block independently of its text.
// The JSON response borrows its fields; the streaming collector hands them over.
pub(super) fn thinking_part<S: AsRef<str> + Into<String>>(
    text: S,
    signature: Option<S>,
) -> Option<ContentPart> {
    if signature.is_none() && text.as_ref().trim_start().is_empty() {
        return None;
    }
    Some(ContentPart::Reasoning {
        text: text.into(),
        signature: signature.map(Into::into),
    })
}

fn parse_usage(response: &Value) -> Option<TokenUsage> {
    let mut usage = AnthropicUsage::default();
    usage.merge(response.get("usage")?);
    usage.into_token_usage()
}
