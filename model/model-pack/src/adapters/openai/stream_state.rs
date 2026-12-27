use std::collections::{BTreeMap, HashMap};

use serde_json::{Value, json};

use super::{
    compaction::Checkpoint,
    errors::{failure_from_sse_error, failure_from_sse_failed, incomplete_response_message},
    response::{ItemPhase, item_key, parse_message_phase, parse_output_item},
    stream::{finalize_completed_event, translate_tool_call_delta},
};
use crate::{
    adapters::sse::take_string,
    domain::{MessageId, new_message_id},
    model_standard::{MessagePhase, ModelFailure, ModelStreamEvent},
};

#[cfg(test)]
mod tests;

#[derive(Default)]
struct TextPosition {
    phase: Option<MessagePhase>,
    last_visible_part: Option<u64>,
    last_summary_part: Option<u64>,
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
    text_positions: HashMap<MessageId, TextPosition>,
    completed: Completed,
    streamed_items: BTreeMap<usize, (Box<str>, BTreeMap<u64, (String, bool)>)>,
    // Only closed, exactly matching plain-text parts use a completed-item
    // ordinal. This keeps one buffer until a late delta forks the values.
    closed_text: BTreeMap<(usize, u64), usize>,
}

impl OpenAiStreamState {
    pub(super) fn for_http_stream(compact: bool) -> Self {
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
        let parsed = serde_json::from_str::<Value>(&data).ok()?;
        // The JSON tree owns its strings. Don't keep the wire copy while
        // building canonical messages or repairing the terminal response.
        drop(data);
        self.translate_parsed(parsed)
    }

    pub(super) fn translate_parsed(&mut self, mut parsed: Value) -> Option<ModelStreamEvent> {
        // Responses dispatches on the JSON envelope. The SSE event-name field
        // may be absent or unrelated; it is never a second protocol reader.
        let event_type = parsed.get("type")?.as_str()?;
        let index = parsed
            .get("output_index")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize;
        let failed = |failure| Some(ModelStreamEvent::Error { failure });
        let invalid = |error: anyhow::Error| failed(ModelFailure::other(error.to_string()));
        match event_type {
            "response.output_item.added" | "response.output_item.done" => {
                let done = event_type == "response.output_item.done";
                let item = parsed.get_mut("item")?;
                let mut ordinal = None;
                let item: &Value = match &mut self.completed {
                    Completed::Response(items) if done => {
                        ordinal = Some(items.len());
                        items.push_mut(item.take())
                    }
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
                            | "video_read_call"
                            | "video_metadata_call"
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
                let phase = match parse_message_phase(item) {
                    Ok(phase) => phase,
                    Err(error) => return invalid(error),
                };
                // An update or reset must preserve visible part boundaries.
                if let Some(position) = self.text_positions.get_mut(&message_id) {
                    position.phase = phase;
                } else if phase.is_some() {
                    self.text_positions.entry(message_id).or_default().phase = phase;
                }
                if !done {
                    return None;
                }
                // Some gateways finish the item without a separate text.done.
                // The streamed text is still needed if the terminal omits it,
                // but its append headroom need not overlap the completed item.
                if item["type"] == "message"
                    && let Some((streamed_key, parts)) = self.streamed_items.get_mut(&index)
                    && streamed_key.as_ref() == key.as_ref()
                {
                    for (&part, (text, refusal)) in parts.iter_mut() {
                        if *refusal {
                            continue;
                        }
                        if let Some(ordinal) = ordinal
                            && text.len() >= 64 * 1024
                            && item["role"] == "assistant"
                            && completed_text(item, part).is_some_and(|saved| saved == text.as_str())
                            // A shared part would make completed fallback
                            // output emittable, so terminal repair will need
                            // the saved body only when it still owns this item.
                            && !text.trim().is_empty()
                        {
                            *text = String::new();
                            self.closed_text.insert((index, part), ordinal);
                        } else {
                            compact_closed_text(text);
                        }
                    }
                }
                let mut message = match parse_output_item(item, None, ItemPhase::Parsed(phase)) {
                    Ok(message) => message?,
                    Err(error) => return invalid(error),
                };
                message.id = message_id;
                Some(ModelStreamEvent::MessageCompleted { message })
            }
            "response.output_text.done" => {
                let part = parsed
                    .get("content_index")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                if let Some((key, parts)) = self.streamed_items.get_mut(&index)
                    && parsed.get("item_id").and_then(Value::as_str) == Some(key.as_ref())
                    && let Some((text, refusal)) = parts.get_mut(&part)
                    && !*refusal
                {
                    compact_closed_text(text);
                }
                // This event was never authoritative for output or deltas.
                None
            }
            "response.output_text.delta" | "response.refusal.delta" | "response.refusal.done" => {
                let refusal = event_type.starts_with("response.refusal.");
                let done = event_type == "response.refusal.done";
                let field = if done { "refusal" } else { "delta" };
                let text = take_string(&mut parsed, field)?;
                let key = take_string(&mut parsed, "item_id")
                    .unwrap_or_else(|| super::response::indexed_item_key(index));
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
                    .or_insert_with(|| (key.into_boxed_str(), BTreeMap::new()));
                let (buffer, is_refusal) = parts.entry(part).or_default();
                let closed = self.closed_text.remove(&(index, part)).map(|ordinal| {
                    let Completed::Response(items) = &self.completed else {
                        unreachable!("only ordinary response items own closed text")
                    };
                    completed_text(&items[ordinal], part).expect("completed text is immutable")
                });
                *is_refusal = refusal;
                let emitted = if done {
                    let suffix = text
                        .strip_prefix(closed.unwrap_or(buffer.as_str()))
                        .unwrap_or(text.as_str())
                        .to_owned();
                    *buffer = text;
                    suffix
                } else {
                    if let Some(prior) = closed {
                        buffer.reserve_exact(prior.len().saturating_add(text.len()));
                        buffer.push_str(prior);
                    }
                    buffer.push_str(&text);
                    text
                };
                if emitted.is_empty() {
                    return None;
                }
                let text = emitted;
                let position = self.text_positions.entry(message_id).or_default();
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
                let text = take_string(&mut parsed, "delta")?;
                // Only public summary_text belongs to the transcript. Without
                // an item ID, report progress rather than guessing a row.
                let Some(key) = parsed["item_id"].as_str().filter(|id| !id.is_empty()) else {
                    return Some(ModelStreamEvent::ReasoningSummaryDelta { text });
                };
                if text.is_empty() {
                    return None;
                }
                let message_id = stream_message_id(&mut self.ids, key);
                let part = parsed["summary_index"].as_u64().unwrap_or(0);
                let position = self.text_positions.entry(message_id).or_default();
                // Match response::item::reasoning_summary on completion.
                let text = match position.last_summary_part.replace(part) {
                    Some(previous) if previous != part => format!("\n\n{text}"),
                    _ => text,
                };
                Some(ModelStreamEvent::ReasoningDelta { message_id, text })
            }
            "response.completed" => {
                let completed = match &mut self.completed {
                    Completed::Response(items) => std::mem::take(items),
                    Completed::Compact(checkpoint) => {
                        return match checkpoint.finish(parsed) {
                            Ok(response) => {
                                Some(super::stream::terminal_response(response, &self.ids))
                            }
                            Err(error) => invalid(error),
                        };
                    }
                };
                // HTTP ends at this terminal event. Release call ids now;
                // the lazy map rebuilds rows only when the terminal needs repair.
                self.call_ids = HashMap::new();
                let positions = std::mem::take(&mut self.text_positions);
                let mut rows = std::mem::take(&mut self.streamed_items);
                let closed = std::mem::take(&mut self.closed_text);
                let ids = &self.ids;
                let repairs = move |mut fallback: Vec<Value>| {
                    for ((index, part), ordinal) in closed {
                        // A nonemittable terminal displaced the fallback.
                        // Move text out of those now-disposable items.
                        let Value::String(text) = completed_text_mut(&mut fallback[ordinal], part)
                            .expect("completed text is immutable")
                            .take()
                        else {
                            unreachable!("only string bodies are shared");
                        };
                        rows.get_mut(&index).unwrap().1.get_mut(&part).unwrap().0 = text;
                    }
                    drop(fallback);
                    rows.into_values().map(move |(key, parts)| {
                        let phase = ids
                            .get(key.as_ref())
                            .and_then(|id| positions.get(id)?.phase);
                        reconstruct_item(key.into_string(), phase, parts.into_values())
                    })
                };
                Some(finalize_completed_event(parsed, completed, repairs, ids))
            }
            "response.function_call_arguments.delta" | "response.custom_tool_call_input.delta" => {
                translate_tool_call_delta(&mut parsed, &self.call_ids)
            }
            "response.incomplete" => {
                let response = parsed.get("response").unwrap_or(&parsed);
                failed(ModelFailure::other(incomplete_response_message(response)))
            }
            "response.error" | "error" => {
                failed(failure_from_sse_error(&parsed, "unknown openai error"))
            }
            "response.failed" => failed(failure_from_sse_failed(
                &parsed,
                "response.failed event received",
            )),
            _ => None,
        }
    }
}

fn completed_text(item: &Value, part: u64) -> Option<&str> {
    let part = item
        .get("content")?
        .as_array()?
        .get(usize::try_from(part).ok()?)?;
    (part["type"] == "output_text")
        .then(|| part.get("text")?.as_str())
        .flatten()
}

fn completed_text_mut(item: &mut Value, part: u64) -> Option<&mut Value> {
    item.get_mut("content")?
        .as_array_mut()?
        .get_mut(usize::try_from(part).ok()?)?
        .get_mut("text")
}

fn compact_closed_text(text: &mut String) {
    let slack = text.capacity() - text.len();
    // Do not ask the allocator to repack short or already tight strings.
    if slack >= 32 * 1024 && slack >= text.len() / 4 {
        text.shrink_to_fit();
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
    let blocks = parts
        .map(|(text, refusal)| {
            if !refusal {
                return crate::adapters::context_render::text_block("output_text", text);
            }
            let mut part = json!({"type": "refusal"});
            part["refusal"] = Value::String(text);
            part
        })
        .collect();
    super::message_item("assistant", blocks, phase, Some(key))
}

#[cfg(test)]
pub(super) fn translate_sse_event(data: &str) -> Option<ModelStreamEvent> {
    OpenAiStreamState::default().translate(data)
}
