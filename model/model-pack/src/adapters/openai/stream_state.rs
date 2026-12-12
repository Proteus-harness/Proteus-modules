use std::collections::{BTreeMap, HashMap};

use serde_json::{Value, json};

use super::{
    compaction::Checkpoint,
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

enum Completed {
    Response(Vec<Value>),
    Compact(Checkpoint),
}

impl Default for Completed {
    fn default() -> Self {
        Self::Response(Vec::new())
    }
}

#[derive(Default)]
pub(super) struct OpenAiStreamState {
    call_ids: HashMap<String, String>,
    ids: HashMap<String, MessageId>,
    text_positions: HashMap<String, TextPosition>,
    completed: Completed,
    streamed_items: BTreeMap<usize, (String, BTreeMap<u64, (String, bool)>)>,
    take_terminal_items: bool,
}

impl OpenAiStreamState {
    pub(super) fn for_http_stream(compact: bool) -> Self {
        // HTTP stops at the first terminal frame, so it can move the repair
        // strings into the response before canonical parsing.
        Self {
            take_terminal_items: true,
            ..Self::for_compaction(compact)
        }
    }

    pub(super) fn for_compaction(compact: bool) -> Self {
        Self {
            completed: if compact {
                Completed::Compact(Checkpoint::default())
            } else {
                Completed::default()
            },
            ..Self::default()
        }
    }

    #[cfg(test)]
    pub(super) fn translate(&mut self, data: &str) -> Option<ModelStreamEvent> {
        self.translate_frame(data.to_owned())
    }

    pub(super) fn translate_frame(&mut self, data: String) -> Option<ModelStreamEvent> {
        let mut parsed = serde_json::from_str::<Value>(&data).ok()?;
        // The JSON tree owns its strings. Don't keep the wire copy while
        // building canonical messages or repairing the terminal response.
        drop(data);
        // Responses dispatches on the JSON envelope. The SSE event-name field
        // may be absent or unrelated; it is never a second protocol reader.
        let event_type = parsed.get("type")?.as_str()?;
        let index = parsed
            .get("output_index")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize;
        match event_type {
            "response.output_item.added" | "response.output_item.done" => {
                let done = event_type == "response.output_item.done";
                let item = parsed.get_mut("item")?;
                let item: &Value = match &mut self.completed {
                    Completed::Response(items) if done => items.push_mut(item.take()),
                    Completed::Compact(checkpoint)
                        if done && super::compaction::is_checkpoint(item) =>
                    {
                        checkpoint.record(item.take());
                        return None;
                    }
                    _ => item,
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
                    return None;
                }
                if let (Some(id), Some(call_id)) = (
                    item.get("id").and_then(Value::as_str),
                    item.get("call_id").and_then(Value::as_str),
                ) {
                    self.call_ids.insert(id.to_owned(), call_id.to_owned());
                }
                let key = item_key(item, index);
                let message_id = stream_message_id(&mut self.ids, &key);
                match parse_message_phase(item) {
                    Ok(phase) => {
                        // An update or reset must preserve visible part boundaries.
                        if let Some(position) = self.text_positions.get_mut(key.as_ref()) {
                            position.phase = phase;
                        } else if phase.is_some() {
                            self.text_positions
                                .entry(key.into_owned())
                                .or_default()
                                .phase = phase;
                        }
                    }
                    Err(error) => {
                        return Some(ModelStreamEvent::Error {
                            failure: crate::model_standard::ModelFailure::other(error.to_string()),
                        });
                    }
                }
                if !done {
                    return None;
                }
                match parse_output_item(item, None) {
                    Ok(Some(mut message)) => {
                        message.id = message_id;
                        Some(ModelStreamEvent::MessageCompleted { message })
                    }
                    Ok(None) => None,
                    Err(error) => Some(ModelStreamEvent::Error {
                        failure: crate::model_standard::ModelFailure::other(error.to_string()),
                    }),
                }
            }
            "response.output_text.delta" | "response.refusal.delta" | "response.refusal.done" => {
                let refusal = event_type.starts_with("response.refusal.");
                let done = event_type == "response.refusal.done";
                let field = if done { "refusal" } else { "delta" };
                let Some(Value::String(text)) = parsed.get_mut(field).map(Value::take) else {
                    return None;
                };
                let key = match parsed.get_mut("item_id").map(Value::take) {
                    Some(Value::String(key)) => key,
                    _ => super::response::indexed_item_key(index),
                };
                if matches!(self.completed, Completed::Compact(_)) {
                    // Compact exposes only terminal responses/errors, and uses the
                    // completed checkpoint, never text/refusal deltas, as output.
                    // Keep the ID in case the terminal item resolves to this key.
                    self.ids.entry(key).or_insert_with(new_message_id);
                    return None;
                }
                let message_id = stream_message_id(&mut self.ids, &key);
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
                    return None;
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
                Some(ModelStreamEvent::TextDelta {
                    message_id,
                    phase,
                    text,
                })
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_summary.delta" => {
                if let Some(Value::String(delta)) = parsed.get_mut("delta") {
                    return Some(ModelStreamEvent::ReasoningSummaryDelta {
                        text: std::mem::take(delta),
                    });
                }
                None
            }
            "response.completed" => {
                let completed_items = match &mut self.completed {
                    Completed::Response(items) => std::mem::take(items),
                    Completed::Compact(checkpoint) => {
                        if let Err(error) = checkpoint.finish(&mut parsed) {
                            return Some(ModelStreamEvent::Error {
                                failure: crate::model_standard::ModelFailure::other(
                                    error.to_string(),
                                ),
                            });
                        }
                        return finalize_completed_event(parsed, Vec::new(), Vec::new, &self.ids);
                    }
                };
                if self.take_terminal_items {
                    // No more tool deltas. Text positions belong only to repair,
                    // not to the subsequent canonical response parse.
                    self.call_ids = HashMap::new();
                    let positions = std::mem::take(&mut self.text_positions);
                    let rows = std::mem::take(&mut self.streamed_items);
                    let streamed_items = || {
                        rows.into_values().map(move |(key, parts)| {
                            let phase = positions.get(&key).and_then(|position| position.phase);
                            reconstruct_item(key, phase, parts.into_values())
                        })
                    };
                    finalize_completed_event(parsed, completed_items, streamed_items, &self.ids)
                } else {
                    let positions = &self.text_positions;
                    let streamed_items = || {
                        self.streamed_items.values().map(|(key, parts)| {
                            let phase = positions.get(key).and_then(|position| position.phase);
                            reconstruct_item(key.clone(), phase, parts.values().cloned())
                        })
                    };
                    finalize_completed_event(parsed, completed_items, streamed_items, &self.ids)
                }
            }
            "response.function_call_arguments.delta" | "response.custom_tool_call_input.delta" => {
                translate_tool_call_delta(&mut parsed, &self.call_ids)
            }
            _ => translate_non_message_event(event_type, &parsed),
        }
    }
}

fn stream_message_id(ids: &mut HashMap<String, MessageId>, key: &str) -> MessageId {
    ids.get(key).copied().unwrap_or_else(|| {
        let id = new_message_id();
        ids.insert(key.to_owned(), id);
        id
    })
}

fn reconstruct_item(
    key: String,
    phase: Option<MessagePhase>,
    parts: impl Iterator<Item = (String, bool)>,
) -> Value {
    let mut item = json!({
        "id": null, "type": "message", "role": "assistant", "phase": phase,
        "content": [],
    });
    item["id"] = Value::String(key);
    item["content"] = Value::Array(
        parts
            .map(|(text, refusal)| {
                let (kind, field) = if refusal {
                    ("refusal", "refusal")
                } else {
                    ("output_text", "text")
                };
                let mut part = json!({"type": kind});
                part[field] = Value::String(text);
                part
            })
            .collect(),
    );
    item
}

#[cfg(test)]
pub(super) fn translate_sse_event(data: &str) -> Option<ModelStreamEvent> {
    OpenAiStreamState::default().translate(data)
}
