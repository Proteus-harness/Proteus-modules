use std::collections::{BTreeMap, HashMap};

use serde_json::{Value, json};

use super::{
    response::{item_key, parse_message_phase, parse_output_item},
    stream::{finalize_completed_event, translate_non_message_event, translate_tool_call_delta},
};
use crate::{
    domain::{MessageId, new_message_id},
    model_standard::{MessagePhase, ModelStreamEvent},
};

#[cfg(test)]
mod tests;

#[derive(Default)]
struct TextPosition {
    phase: Option<MessagePhase>,
    last_visible_part: Option<u64>,
}

#[derive(Default)]
pub(super) struct OpenAiStreamState {
    compact: bool,
    call_ids: HashMap<String, String>,
    ids: HashMap<String, MessageId>,
    text_positions: HashMap<String, TextPosition>,
    completed_items: Vec<Value>,
    streamed_items: BTreeMap<usize, (String, BTreeMap<u64, (String, bool)>)>,
}

impl OpenAiStreamState {
    pub(super) fn for_compaction(compact: bool) -> Self {
        Self {
            compact,
            ..Self::default()
        }
    }

    pub(super) fn translate(&mut self, data: &str) -> Vec<ModelStreamEvent> {
        let Ok(mut parsed) = serde_json::from_str::<Value>(data) else {
            return Vec::new();
        };
        // Responses dispatches on the JSON envelope. The SSE event-name field
        // may be absent or unrelated; it is never a second protocol reader.
        let Some(event_type) = parsed.get("type").and_then(Value::as_str) else {
            return Vec::new();
        };
        let index = parsed
            .get("output_index")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize;
        match event_type {
            "response.output_item.added" | "response.output_item.done" => {
                let done = event_type == "response.output_item.done";
                let Some(item) = parsed.get_mut("item") else {
                    return Vec::new();
                };
                // Ordinary responses can recover any item; compaction recovers only checkpoints.
                let item: &Value =
                    if done && (!self.compact || super::compaction::is_checkpoint(item)) {
                        self.completed_items.push_mut(item.take())
                    } else {
                        item
                    };
                if !matches!(
                    item.get("type").and_then(Value::as_str),
                    Some(
                        "message"
                            | "function_call"
                            | "custom_tool_call"
                            | "reasoning"
                            | "web_search_call"
                            | "file_search_call"
                    )
                ) {
                    return Vec::new();
                }
                if let (Some(id), Some(call_id)) = (
                    item.get("id").and_then(Value::as_str),
                    item.get("call_id").and_then(Value::as_str),
                ) {
                    self.call_ids.insert(id.to_owned(), call_id.to_owned());
                }
                let key = item_key(item, index);
                let message_id = *self.ids.entry(key.clone()).or_insert_with(new_message_id);
                match parse_message_phase(item) {
                    Ok(phase) => {
                        // A phase can arrive after the first visible delta.
                        self.text_positions.entry(key).or_default().phase = phase;
                    }
                    Err(error) => {
                        return vec![ModelStreamEvent::Error {
                            failure: crate::model_standard::ModelFailure::other(error.to_string()),
                        }];
                    }
                }
                if done {
                    match parse_output_item(item, None) {
                        Ok(Some(mut message)) => {
                            message.id = message_id;
                            return vec![ModelStreamEvent::MessageCompleted { message }];
                        }
                        Ok(None) => return Vec::new(),
                        Err(error) => {
                            return vec![ModelStreamEvent::Error {
                                failure: crate::model_standard::ModelFailure::other(
                                    error.to_string(),
                                ),
                            }];
                        }
                    }
                }
                Vec::new()
            }
            "response.output_text.delta" | "response.refusal.delta" | "response.refusal.done" => {
                let refusal = event_type.starts_with("response.refusal.");
                let done = event_type == "response.refusal.done";
                let field = if done { "refusal" } else { "delta" };
                let Some(Value::String(text)) = parsed.get_mut(field).map(Value::take) else {
                    return Vec::new();
                };
                let key = match parsed.get_mut("item_id").map(Value::take) {
                    Some(Value::String(key)) => key,
                    _ => format!("output:{index}"),
                };
                if self.compact {
                    // Compact exposes only terminal responses/errors, and uses the
                    // completed checkpoint, never text/refusal deltas, as output.
                    // Keep the ID in case the terminal item resolves to this key.
                    self.ids.entry(key).or_insert_with(new_message_id);
                    return Vec::new();
                }
                let message_id = self.ids.get(key.as_str()).copied().unwrap_or_else(|| {
                    let id = new_message_id();
                    self.ids.insert(key.clone(), id);
                    id
                });
                let part = parsed
                    .get("content_index")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let (_, parts) = self
                    .streamed_items
                    .entry(index)
                    .or_insert_with(|| (key.clone(), BTreeMap::new()));
                let (buffer, is_refusal) = parts.entry(part).or_default();
                *is_refusal = refusal;
                let emitted = if done {
                    let suffix = text
                        .strip_prefix(buffer.as_str())
                        .unwrap_or(text.as_str())
                        .to_owned();
                    *buffer = text;
                    suffix
                } else {
                    buffer.push_str(&text);
                    text
                };
                if emitted.is_empty() {
                    return Vec::new();
                }
                let text = emitted;
                let position = self.text_positions.entry(key).or_default();
                let phase = position.phase;
                let previous = position.last_visible_part.replace(part);
                let text = if previous.is_some_and(|previous| previous != part) {
                    format!("\n{text}")
                } else {
                    text
                };
                vec![ModelStreamEvent::TextDelta {
                    message_id,
                    phase,
                    text,
                }]
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_summary.delta" => {
                if let Some(Value::String(delta)) = parsed.get_mut("delta") {
                    return vec![ModelStreamEvent::ReasoningSummaryDelta {
                        text: std::mem::take(delta),
                    }];
                }
                Vec::new()
            }
            "response.completed" => {
                if self.compact {
                    let checkpoint =
                        match super::compaction::completed_checkpoint(&mut self.completed_items) {
                            Ok(checkpoint) => checkpoint,
                            Err(error) => {
                                return vec![ModelStreamEvent::Error {
                                    failure: crate::model_standard::ModelFailure::other(
                                        error.to_string(),
                                    ),
                                }];
                            }
                        };
                    let Some(response) = parsed
                        .get_mut("response")
                        .filter(|response| response.is_object())
                    else {
                        return vec![ModelStreamEvent::Error {
                            failure: crate::model_standard::ModelFailure::other(
                                "OpenAI compaction terminal response is missing",
                            ),
                        }];
                    };
                    if response
                        .get("status")
                        .and_then(Value::as_str)
                        .is_some_and(|status| status != "completed")
                    {
                        return vec![ModelStreamEvent::Error {
                            failure: crate::model_standard::ModelFailure::other(
                                "OpenAI compaction terminal response was not completed",
                            ),
                        }];
                    }
                    response["output"] = Value::Array(vec![checkpoint]);
                    return finalize_completed_event(parsed, Vec::new(), Vec::new, &self.ids);
                }
                let streamed_items = || {
                    self.streamed_items
                        .values()
                        .map(|(key, parts)| {
                            let mut item = json!({
                                "id": key, "type": "message", "role": "assistant",
                                "phase": self.text_positions.get(key).and_then(|position| position.phase),
                                "content": [],
                            });
                            item["content"] = Value::Array(
                                parts
                                    .values()
                                    .map(|(text, refusal)| {
                                        if *refusal {
                                            json!({"type": "refusal", "refusal": text})
                                        } else {
                                            json!({"type": "output_text", "text": text})
                                        }
                                    })
                                    .collect(),
                            );
                            item
                        })
                };
                let completed_items = std::mem::take(&mut self.completed_items);
                finalize_completed_event(parsed, completed_items, streamed_items, &self.ids)
            }
            "response.function_call_arguments.delta" | "response.custom_tool_call_input.delta" => {
                translate_tool_call_delta(&mut parsed, &self.call_ids)
            }
            _ => translate_non_message_event(event_type, &parsed),
        }
    }
}

#[cfg(test)]
pub(super) fn translate_sse_event(data: &str) -> Vec<ModelStreamEvent> {
    OpenAiStreamState::default().translate(data)
}
