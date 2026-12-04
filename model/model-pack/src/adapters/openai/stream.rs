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
pub(super) fn finalize_completed_event(
    mut parsed: Value,
    fallback_items: Vec<Value>,
    streamed_items: impl FnOnce() -> Vec<Value>,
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
        for streamed in streamed_items() {
            if let Some(existing) = output
                .iter_mut()
                .find(|item| item.get("id").is_some() && item.get("id") == streamed.get("id"))
            {
                *existing = streamed;
            } else {
                output.push(streamed);
            }
        }
    }
    response_value["output"] = Value::Array(output);
    match from_openai_response_with_ids(response_value, ids) {
        Ok(response) => vec![ModelStreamEvent::Response { response }],
        Err(error) => vec![ModelStreamEvent::Error {
            failure: ModelFailure::other(format!("failed to parse final response: {error}")),
        }],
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
                    matches!(
                        content.get("type").and_then(Value::as_str),
                        Some("output_text" | "refusal")
                    ) && content
                        .get(if content["type"] == "refusal" {
                            "refusal"
                        } else {
                            "text"
                        })
                        .and_then(Value::as_str)
                        .is_some_and(|text| !text.trim().is_empty())
                }),
            _ => false,
        })
}
