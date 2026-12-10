use serde_json::Value;

use super::errors::{failure_from_sse_error, failure_from_sse_failed};
use super::response::from_openai_response_with_ids;
use crate::model_standard::{ModelFailure, ModelStreamEvent};

#[cfg(test)]
mod tests;

pub(super) fn translate_tool_call_delta(
    parsed: &mut Value,
    call_ids: &std::collections::HashMap<String, String>,
) -> Vec<ModelStreamEvent> {
    let Some(Value::String(delta)) = parsed.get_mut("delta") else {
        return Vec::new();
    };
    if delta.is_empty() {
        return Vec::new();
    }
    let args_delta = std::mem::take(delta);
    let mapped = parsed
        .get("item_id")
        .and_then(Value::as_str)
        .and_then(|id| call_ids.get(id));
    let call_id = match mapped {
        Some(id) => id.clone(),
        None => {
            // An explicit null or invalid call_id must not fall back to item_id.
            let field = if parsed.get("call_id").is_some() {
                "call_id"
            } else {
                "item_id"
            };
            let Some(Value::String(id)) = parsed.get_mut(field) else {
                return Vec::new();
            };
            std::mem::take(id)
        }
    };
    if call_id.is_empty() {
        return Vec::new();
    }
    vec![ModelStreamEvent::ToolCallDelta {
        call_id,
        name: None,
        args_delta,
    }]
}

/// Остальные SSE events OpenAI Responses API после stateful dispatch.
/// `response.completed` обрабатывает OpenAiStreamState через
/// finalize_completed_event; неизвестные events здесь игнорируются.
pub(super) fn translate_non_message_event(
    event_type: &str,
    parsed: &Value,
) -> Vec<ModelStreamEvent> {
    match event_type {
        "response.incomplete" => {
            let response = parsed.get("response").unwrap_or(parsed);
            let reason = response
                .get("incomplete_details")
                .and_then(|details| details.get("reason"))
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            vec![ModelStreamEvent::Error {
                failure: ModelFailure::other(format!(
                    "Incomplete response returned, reason: {reason}"
                )),
            }]
        }
        "response.error" | "error" => {
            vec![ModelStreamEvent::Error {
                failure: failure_from_sse_error(parsed, "unknown openai error"),
            }]
        }
        "response.failed" => {
            vec![ModelStreamEvent::Error {
                failure: failure_from_sse_failed(parsed, "response.failed event received"),
            }]
        }
        _ => Vec::new(),
    }
}

/// Строит финальный Response из события response.completed. Пустой или
/// неполный `output` дополняется завершёнными output item-ами, затем уже
/// полученными text deltas. Provider-specific repair остаётся в adapter-е,
/// поэтому generic ModelService получает полный canonical Response.
pub(super) fn finalize_completed_event<I: IntoIterator<Item = Value>>(
    mut parsed: Value,
    fallback_items: Vec<Value>,
    streamed_items: impl FnOnce() -> I,
    ids: &std::collections::HashMap<String, crate::domain::MessageId>,
) -> Vec<ModelStreamEvent> {
    let mut response_value = parsed
        .get_mut("response")
        .map(Value::take)
        .unwrap_or(parsed);
    let mut output = response_value
        .get_mut("output")
        .and_then(Value::as_array_mut)
        .map(std::mem::take)
        .unwrap_or_default();
    if output.is_empty() {
        output = fallback_items;
    } else {
        drop(fallback_items);
    }
    if !has_emittable_text_or_tool_call(&output) {
        // Reconstruct deltas only when terminal output and completed items
        // cannot supply emittable text or a tool call.
        merge_reconstructed(&mut output, streamed_items());
    }
    response_value["output"] = Value::Array(output);
    match from_openai_response_with_ids(response_value, ids) {
        Ok(response) => vec![ModelStreamEvent::Response { response }],
        Err(error) => vec![ModelStreamEvent::Error {
            failure: ModelFailure::other(format!("failed to parse final response: {error}")),
        }],
    }
}

/// Index string IDs only after repeated long searches. Most repairs need no
/// index. Non-string IDs still use full JSON equality; a missing ID never matches.
fn merge_reconstructed(output: &mut Vec<Value>, streamed: impl IntoIterator<Item = Value>) {
    let mut walked = 0usize;
    let mut positions = None;
    for item in streamed {
        let Some(id) = item.get("id") else {
            output.push(item);
            continue;
        };
        if let Some(key) = id.as_str() {
            if positions.is_none() && output.len() >= 16 && walked >= output.len().saturating_mul(2)
            {
                let mut index = std::collections::HashMap::new();
                for (i, existing) in output.iter().enumerate() {
                    if let Some(key) = existing.get("id").and_then(Value::as_str)
                        && !index.contains_key(key)
                    {
                        index.insert(key.to_owned(), i);
                    }
                }
                positions = Some(index);
            }
            if let Some(index) = &mut positions {
                if let Some(&i) = index.get(key) {
                    output[i] = item;
                } else {
                    index.insert(key.to_owned(), output.len());
                    output.push(item);
                }
                continue;
            }
        }
        let pos = output
            .iter()
            .position(|existing| existing.get("id") == Some(id));
        if id.is_string() {
            walked = walked.saturating_add(pos.unwrap_or(output.len()));
        }
        if let Some(i) = pos {
            output[i] = item;
        } else {
            output.push(item);
        }
    }
}

fn has_emittable_text_or_tool_call(items: &[Value]) -> bool {
    items
        .iter()
        .any(|item| match item.get("type").and_then(Value::as_str) {
            Some("function_call" | "custom_tool_call") => true,
            Some("message") => item
                .get("content")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .any(|content| {
                    let field = match content.get("type").and_then(Value::as_str) {
                        Some("output_text") => "text",
                        Some("refusal") => "refusal",
                        _ => return false,
                    };
                    content
                        .get(field)
                        .and_then(Value::as_str)
                        .is_some_and(|text| !text.trim().is_empty())
                }),
            _ => false,
        })
}
