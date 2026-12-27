use serde_json::Value;

use super::response::from_openai_response;
use crate::adapters::sse::take_string;
use crate::model_standard::{ModelFailure, ModelStreamEvent};

#[cfg(test)]
mod tests;

pub(super) fn translate_tool_call_delta(
    parsed: &mut Value,
    call_ids: &std::collections::HashMap<String, String>,
) -> Option<ModelStreamEvent> {
    let args_delta = take_string(parsed, "delta").filter(|delta| !delta.is_empty())?;
    let item_id = take_string(parsed, "item_id");
    // A registered mapping wins. Only an absent call_id permits item_id
    // as fallback; null, invalid and empty explicit IDs are not aliases.
    let call_id = if let Some(id) = item_id.as_ref().and_then(|id| call_ids.get(id)) {
        id.clone()
    } else {
        match parsed.get_mut("call_id").map(Value::take) {
            None => item_id?,
            Some(Value::String(id)) => id,
            Some(_) => return None,
        }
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
pub(super) fn finalize_completed_event<I: Iterator<Item = Value>>(
    mut parsed: Value,
    mut fallback_items: Vec<Value>,
    repair: impl FnOnce(Vec<Value>) -> I,
    ids: &std::collections::HashMap<String, crate::domain::MessageId>,
) -> ModelStreamEvent {
    let mut response_value = parsed
        .get_mut("response")
        .map(Value::take)
        .unwrap_or(parsed);
    let mut output = response_value
        .get_mut("output")
        .and_then(Value::as_array_mut)
        .map(std::mem::take)
        .filter(|items| !items.is_empty())
        .unwrap_or_else(|| std::mem::take(&mut fallback_items));
    if !has_emittable_text_or_tool_call(&output) {
        // Reconstruct deltas only when terminal output and completed items
        // cannot supply emittable text or a tool call.
        merge_reconstructed(&mut output, repair(fallback_items));
    } else {
        drop(fallback_items);
        drop(repair);
    }
    response_value["output"] = Value::Array(output);
    terminal_response(response_value, ids)
}

// A finished compact response already has one authoritative checkpoint.
pub(super) fn terminal_response(
    response: Value,
    ids: &std::collections::HashMap<String, crate::domain::MessageId>,
) -> ModelStreamEvent {
    match from_openai_response(response, Some(ids)) {
        Ok(response) => ModelStreamEvent::Response { response },
        Err(error) => ModelStreamEvent::Error {
            failure: ModelFailure::other(format!("failed to parse final response: {error}")),
        },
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
        Some("video_read_call" | "video_metadata_call") => item["execution"] == "client",
        Some("message") => item["content"]
            .as_array()
            .is_some_and(|parts| parts.iter().any(visible)),
        _ => false,
    })
}
