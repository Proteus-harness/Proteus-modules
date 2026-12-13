use std::{borrow::Cow, collections::HashMap};

use anyhow::{Result, anyhow};
use serde_json::Value;

use super::errors::incomplete_response_message;
use crate::{
    adapters::token_counter,
    model_standard::{
        CanonicalMessage, CanonicalModelResponse, FinishReason, MessageRole, TokenUsage,
    },
};

#[path = "response/item.rs"]
mod item;
pub(super) use item::{parse_message_phase, parse_output_item};

pub(super) fn from_openai_response(response: Value) -> Result<CanonicalModelResponse> {
    from_openai_response_with_ids(response, &HashMap::new())
}

pub(super) fn indexed_item_key(index: usize) -> String {
    format!("output:{index}")
}

pub(super) fn item_key(item: &Value, index: usize) -> Cow<'_, str> {
    item.get("id")
        .and_then(Value::as_str)
        .map_or_else(|| Cow::Owned(indexed_item_key(index)), Cow::Borrowed)
}

pub(super) fn from_openai_response_with_ids(
    response: Value,
    ids: &HashMap<String, crate::domain::MessageId>,
) -> Result<CanonicalModelResponse> {
    if let Some(error) = response.get("error").filter(|error| !error.is_null()) {
        return Err(anyhow!("OpenAI API error: {error}"));
    }
    if response.get("status").and_then(Value::as_str) == Some("incomplete") {
        return Err(anyhow!(incomplete_response_message(&response)));
    }

    let mut messages = Vec::new();
    let mut tool_calls = Vec::new();

    for (index, item) in response
        .get("output")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("OpenAI response did not contain output array"))?
        .iter()
        .enumerate()
    {
        if let Some(mut message) = parse_output_item(item, Some(&mut tool_calls))? {
            if !ids.is_empty()
                && let Some(id) = ids.get(item_key(item, index).as_ref())
            {
                message.id = *id;
            }
            messages.push(message);
        }
    }

    let finish_reason = if tool_calls.is_empty() {
        FinishReason::Stop
    } else {
        FinishReason::ToolCalls
    };
    if messages.is_empty() {
        messages.push(CanonicalMessage::new(MessageRole::Assistant, Vec::new()));
    }
    let mut resp = CanonicalModelResponse::from_messages(messages, tool_calls, finish_reason);
    resp.usage = response.get("usage").and_then(parse_usage);
    resp.end_turn = response.get("end_turn").and_then(Value::as_bool);
    Ok(resp.with_provider_metadata(response))
}

fn parse_usage(usage: &Value) -> Option<TokenUsage> {
    let input_tokens = token_counter(usage.get("input_tokens"))?;
    let output_tokens = token_counter(usage.get("output_tokens"))?;
    // Responses already counts cached input in its total, unlike Messages.
    let input = &usage["input_tokens_details"];
    let output = &usage["output_tokens_details"];
    Some(
        TokenUsage::new(input_tokens, output_tokens)
            .with_cached_input_tokens(token_counter(input.get("cached_tokens")))
            .with_cache_creation_input_tokens(token_counter(input.get("cache_write_tokens")))
            .with_reasoning_output_tokens(token_counter(output.get("reasoning_tokens"))),
    )
}
