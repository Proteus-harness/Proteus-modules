use serde_json::Value;

use super::response::from_openai_response_with_ids;
use crate::model_standard::{ModelFailure, ModelStreamEvent};

#[cfg(test)]
mod tests;

// A decoded frame is disposable. Move its owned strings into the event.
pub(super) fn take_string(field: &mut Value) -> Option<String> {
    match field.take() {
        Value::String(text) => Some(text),
        _ => None,
    }
}

pub(super) fn translate_tool_call_delta(
    parsed: &mut Value,
    call_ids: &std::collections::HashMap<String, String>,
) -> Option<ModelStreamEvent> {
    let args_delta = take_string(parsed.get_mut("delta")?).filter(|delta| !delta.is_empty())?;
    let item_id = parsed.get_mut("item_id").and_then(take_string);
    // A registered mapping wins. Only an absent call_id permits item_id
    // as fallback; null, invalid and empty explicit IDs are not aliases.
    let call_id = if let Some(id) = item_id.as_ref().and_then(|id| call_ids.get(id)) {
        id.clone()
    } else if let Some(id) = parsed.get_mut("call_id") {
        take_string(id)?
    } else {
        item_id?
    };
    (!call_id.is_empty()).then_some(ModelStreamEvent::ToolCallDelta {
        call_id,
        name: None,
        args_delta,
    })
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
) -> Option<ModelStreamEvent> {
    let mut response_value = parsed
        .get_mut("response")
        .map(Value::take)
        .unwrap_or(parsed);
    let mut output = response_value
        .get_mut("output")
        .and_then(Value::as_array_mut)
        .map(std::mem::take)
        .filter(|items| !items.is_empty())
        .unwrap_or(fallback_items);
    if !has_emittable_text_or_tool_call(&output) {
        // Reconstruct deltas only when terminal output and completed items
        // cannot supply emittable text or a tool call.
        merge_reconstructed(&mut output, streamed_items());
    } else {
        drop(streamed_items);
    }
    response_value["output"] = Value::Array(output);
    match from_openai_response_with_ids(response_value, ids) {
        Ok(response) => Some(ModelStreamEvent::Response { response }),
        Err(error) => Some(ModelStreamEvent::Error {
            failure: ModelFailure::other(format!("failed to parse final response: {error}")),
        }),
    }
}

/// Index string IDs only after repeated long searches. Most repairs need no
/// index. Non-string IDs still use full JSON equality; a missing ID never matches.
fn merge_reconstructed(output: &mut Vec<Value>, streamed: impl IntoIterator<Item = Value>) {
    let mut walked = 0usize;
    let mut positions = None;
    for item in streamed {
        let id = item.get("id");
        let key = id.and_then(Value::as_str);
        if key.is_some()
            && positions.is_none()
            && output.len() >= 16
            && walked >= output.len().saturating_mul(2)
        {
            let mut index = std::collections::HashMap::new();
            for (i, existing) in output.iter().enumerate() {
                if let Some(key) = existing["id"].as_str()
                    && !index.contains_key(key)
                {
                    index.insert(key.to_owned(), i);
                }
            }
            positions = Some(index);
        }
        let pos = match (id, &positions) {
            (None, _) => None,
            (Some(Value::String(key)), Some(index)) => index.get(key).copied(),
            (Some(id), _) => output.iter().position(|row| row.get("id") == Some(id)),
        };
        if key.is_some() && positions.is_none() {
            walked = walked.saturating_add(pos.unwrap_or(output.len()));
        }
        if let Some(i) = pos {
            output[i] = item;
        } else {
            if let (Some(index), Some(key)) = (&mut positions, key) {
                index.insert(key.to_owned(), output.len());
            }
            output.push(item);
        }
    }
}

fn has_emittable_text_or_tool_call(items: &[Value]) -> bool {
    let visible = |part: &Value| {
        let text = match part["type"].as_str() {
            Some("output_text") => &part["text"],
            Some("refusal") => &part["refusal"],
            _ => return false,
        };
        text.as_str().is_some_and(|s| !s.trim().is_empty())
    };
    items.iter().any(|item| match item["type"].as_str() {
        Some("function_call" | "custom_tool_call") => true,
        Some("message") => item["content"]
            .as_array()
            .is_some_and(|parts| parts.iter().any(visible)),
        _ => false,
    })
}
