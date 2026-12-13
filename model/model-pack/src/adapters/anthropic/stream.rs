use serde_json::Value;

use super::sanitize::{DsmlStreamFilter, sanitize_provider_text};
use super::stop::StopReason;
use super::thinking::{RedactedThinking, thinking_part};
use super::usage::AnthropicUsage;
use crate::{
    domain::ToolCall,
    model_standard::{
        CanonicalMessage, CanonicalModelResponse, ContentPart, FinishReason, MessageRole,
        ModelFailure, ModelStreamEvent,
    },
};

/// Stateful аккумулятор для Anthropic SSE-потока: копит text parts и
/// tool_use блоки по мере прихода, на `message_stop` отдаёт финальный
/// CanonicalModelResponse или typed context-window failure.
pub(super) struct AnthropicStreamState {
    http_status: reqwest::StatusCode,
    message_id: crate::domain::MessageId,
    blocks: Vec<AnthropicBlock>,
    usage: AnthropicUsage,
    stop_reason: StopReason,
    // Anthropic SSE референсит блоки по index, так что нужен index → block mapping.
}

impl Default for AnthropicStreamState {
    fn default() -> Self {
        Self {
            http_status: reqwest::StatusCode::OK,
            message_id: crate::domain::new_message_id(),
            blocks: Vec::new(),
            usage: AnthropicUsage::default(),
            stop_reason: StopReason::Unknown,
        }
    }
}

#[derive(Debug)]
enum AnthropicBlock {
    Thinking {
        text: String,
        signature: Option<String>,
    },
    Redacted(RedactedThinking),
    Text {
        text: String,
        filter: DsmlStreamFilter,
    },
    ToolUse {
        id: String,
        name: String,
        initial_input: Value,
        input_json: String,
    },
}

impl AnthropicStreamState {
    pub(super) fn new(http_status: reqwest::StatusCode) -> Self {
        Self {
            http_status,
            ..Self::default()
        }
    }

    #[cfg(test)]
    pub(super) fn translate(&mut self, event_type: &str, data: &str) -> Option<ModelStreamEvent> {
        self.translate_frame(event_type, data.to_owned())
    }

    pub(super) fn translate_frame(
        &mut self,
        event_type: &str,
        data: String,
    ) -> Option<ModelStreamEvent> {
        let Ok(mut parsed) = serde_json::from_str::<Value>(&data) else {
            return Some(ModelStreamEvent::Error {
                failure: ModelFailure::other("malformed Anthropic SSE JSON"),
            });
        };
        // Parsed strings are owned. Release the frame before growing text,
        // thinking or tool buffers; routing still uses the SSE event name.
        drop(data);
        match event_type {
            "message_start" => {
                self.usage.merge_from(&parsed["message"]);
                None
            }
            "content_block_start" => {
                self.start_block(block_index(&parsed), parsed.get_mut("content_block")?)
            }
            "content_block_delta" => self.delta(block_index(&parsed), parsed.get_mut("delta")?),
            "content_block_stop" => {
                self.update_text(block_index(&parsed), DsmlStreamFilter::finish)
            }
            "message_delta" => {
                if let Some(stop) = parsed
                    .get("delta")
                    .and_then(|d| d.get("stop_reason"))
                    .and_then(Value::as_str)
                {
                    self.stop_reason = StopReason::parse(stop);
                }
                self.usage.merge_from(&parsed);
                None
            }
            "message_stop" => Some(self.finalise()),
            "error" => Some(ModelStreamEvent::Error {
                failure: super::errors::stream_failure(parsed.get("error")),
            }),
            _ => None,
        }
    }

    fn start_block(&mut self, index: usize, block: &mut Value) -> Option<ModelStreamEvent> {
        let mut initial = None;
        let new_block = match block.get("type")?.as_str()? {
            "thinking" => AnthropicBlock::Thinking {
                text: take_string(block, "thinking").unwrap_or_default(),
                signature: take_string(block, "signature"),
            },
            "redacted_thinking" => {
                match RedactedThinking::parse(std::borrow::Cow::Owned(block.take())) {
                    Ok(block) => AnthropicBlock::Redacted(block),
                    Err(message) => {
                        return Some(ModelStreamEvent::Error {
                            failure: ModelFailure::other(message),
                        });
                    }
                }
            }
            "text" => {
                initial = take_string(block, "text").filter(|text| !text.is_empty());
                empty_text()
            }
            "tool_use" => AnthropicBlock::ToolUse {
                id: take_string(block, "id").unwrap_or_default(),
                name: take_string(block, "name").unwrap_or_default(),
                initial_input: block.get_mut("input").map_or(Value::Null, Value::take),
                input_json: String::new(),
            },
            _ => return None,
        };
        if index > self.blocks.len() {
            // Leave room for the actual block when filling a gap.
            self.blocks.reserve(index + 1 - self.blocks.len());
            self.blocks.resize_with(index, empty_text);
        }
        match self.blocks.get_mut(index) {
            Some(slot) => *slot = new_block,
            None => self.blocks.push(new_block),
        }
        let text = initial?;
        self.update_text(index, |filter| filter.filter(text))
    }

    fn delta(&mut self, index: usize, delta: &mut Value) -> Option<ModelStreamEvent> {
        let kind = delta.get("type")?.as_str()?;
        if kind == "text_delta" {
            let text = take_string(delta, "text").unwrap_or_default();
            return self.update_text(index, |filter| filter.filter(text));
        }
        match (kind, self.blocks.get_mut(index)?) {
            ("thinking_delta", AnthropicBlock::Thinking { text: buf, .. }) => {
                let text = take_string(delta, "thinking").filter(|text| !text.is_empty())?;
                buf.push_str(&text);
                Some(ModelStreamEvent::ReasoningSummaryDelta { text })
            }
            ("signature_delta", AnthropicBlock::Thinking { signature, .. }) => {
                let part = take_string(delta, "signature").filter(|part| !part.is_empty())?;
                match signature {
                    Some(sig) => sig.push_str(&part),
                    None => *signature = Some(part),
                }
                None
            }
            (
                "input_json_delta",
                AnthropicBlock::ToolUse {
                    id,
                    initial_input,
                    input_json,
                    ..
                },
            ) => {
                let partial = take_string(delta, "partial_json").filter(|part| !part.is_empty())?;
                // Only a nonempty JSON fragment replaces the start input.
                *initial_input = Value::Null;
                input_json.push_str(&partial);
                Some(ModelStreamEvent::ToolCallDelta {
                    call_id: id.clone(),
                    name: None,
                    args_delta: partial,
                })
            }
            _ => None,
        }
    }

    // Start, delta and stop must advance the same block's filter and buffer.
    fn update_text(
        &mut self,
        index: usize,
        update: impl FnOnce(&mut DsmlStreamFilter) -> String,
    ) -> Option<ModelStreamEvent> {
        let AnthropicBlock::Text { text: buf, filter } = self.blocks.get_mut(index)? else {
            return None;
        };
        let text = update(filter);
        if text.is_empty() {
            return None;
        }
        buf.push_str(&text);
        Some(ModelStreamEvent::TextDelta {
            message_id: self.message_id,
            phase: None,
            text,
        })
    }

    fn finalise(&mut self) -> ModelStreamEvent {
        if let Some(failure) = self.stop_reason.context_window_failure(self.http_status) {
            return ModelStreamEvent::Error { failure };
        }

        let mut parts = Vec::new();
        let mut tool_calls = Vec::new();
        let accept_tool_calls = self.stop_reason == StopReason::ToolUse;
        for block in self.blocks.drain(..) {
            match block {
                AnthropicBlock::Redacted(block) => parts.push(block.into_part()),
                AnthropicBlock::Thinking { text, signature } => {
                    parts.extend(thinking_part(text, signature));
                }
                AnthropicBlock::Text {
                    mut text,
                    mut filter,
                } => {
                    // Tolerate a missing block_stop without moving its suffix to another block.
                    text.push_str(&filter.finish());
                    let text = sanitize_provider_text(text);
                    if text.is_empty() {
                        continue;
                    }
                    parts.push(ContentPart::Text { text });
                }
                AnthropicBlock::ToolUse {
                    id,
                    name,
                    initial_input,
                    input_json,
                } => {
                    if !accept_tool_calls {
                        continue;
                    }
                    let args = if input_json.is_empty() {
                        initial_input
                    } else {
                        match serde_json::from_str(&input_json) {
                            Ok(args) => args,
                            Err(error) => {
                                return ModelStreamEvent::Error {
                                    failure: ModelFailure::other(format!(
                                        "invalid Anthropic tool arguments: {error}"
                                    )),
                                };
                            }
                        }
                    };
                    // Parsed arguments now own the data; do not keep their wire copy
                    // while cloning the required canonical tool-call representation.
                    drop(input_json);
                    let call = ToolCall::new(id, name, args);
                    parts.push(ContentPart::ToolCall { call: call.clone() });
                    tool_calls.push(call);
                }
            }
        }

        // ToolCall parts and tool_calls are populated together, only for tool_use.
        let finish_reason = if accept_tool_calls && tool_calls.is_empty() {
            FinishReason::Unknown
        } else {
            self.stop_reason.finish_reason()
        };
        let mut message = CanonicalMessage::new(MessageRole::Assistant, parts);
        message.id = self.message_id;
        let mut resp = CanonicalModelResponse::new(message, tool_calls, finish_reason);
        resp.usage = std::mem::take(&mut self.usage).into_token_usage();
        ModelStreamEvent::Response { response: resp }
    }
}

fn block_index(frame: &Value) -> usize {
    frame.get("index").and_then(Value::as_u64).unwrap_or(0) as usize
}

fn empty_text() -> AnthropicBlock {
    AnthropicBlock::Text {
        text: String::new(),
        filter: DsmlStreamFilter::default(),
    }
}

// The parsed event is local to translate_frame(); these fields have no second owner.
fn take_string(value: &mut Value, key: &str) -> Option<String> {
    match value.get_mut(key)?.take() {
        Value::String(text) => Some(text),
        _ => None,
    }
}

#[cfg(test)]
mod start_tests;

#[cfg(test)]
mod block_tests;
