//! Handle completed items while the model pump is still active. Tool results
//! are durable through checkpoints immediately, then drained into the prompt
//! after all model items, including on a failed sampling request.
use std::{borrow::Cow, collections::HashSet};

use proteus_contracts::{
    contracts::{WorkflowModelStreamCursor, WorkflowModelStreamItem},
    domain::{MessageId, ToolCall},
    model_standard::{
        CanonicalMessage, CanonicalModelRequest, CanonicalModelResponse, ContentPart, FinishReason,
        TokenUsage,
    },
    process_module::{ProcessModuleError, WorkflowModuleHostMut, WorkflowModuleInput},
};

use crate::{codex_tools::CodexToolRun, scaffold::TurnScaffold};

mod in_flight;
use in_flight::InFlight;

// Accepted items belong to the turn. Only display text and accounting need
// to survive the terminal checkpoint and outstanding tool joins.
pub(crate) enum Sample {
    FollowUp {
        finish_reason: FinishReason,
        usage: Option<TokenUsage>,
        tool_count: usize,
    },
    Final {
        text: String,
        finish_reason: FinishReason,
        usage: Option<TokenUsage>,
        history_checkpointed: bool,
    },
}

impl Sample {
    pub(crate) fn usage(&self) -> Option<TokenUsage> {
        match self {
            Self::FollowUp { usage, .. } | Self::Final { usage, .. } => usage.clone(),
        }
    }

    pub(crate) fn finish_reason(&self) -> FinishReason {
        match self {
            Self::FollowUp { finish_reason, .. } | Self::Final { finish_reason, .. } => {
                finish_reason.clone()
            }
        }
    }
}

pub(crate) fn sample(
    host: &mut WorkflowModuleHostMut<'_>,
    input: &WorkflowModuleInput,
    turn: &mut TurnScaffold,
    request: &CanonicalModelRequest,
    tools: &mut CodexToolRun,
    cursor: WorkflowModelStreamCursor,
) -> Result<Sample, ProcessModuleError> {
    std::thread::scope(|scope| {
        let host = &*host;
        let mut sample = SampleProgress::default();
        let mut in_flight = InFlight::default();
        let outcome = (|| {
            let mut accept = |sample: &mut SampleProgress, messages: Items<'_>| {
                sample.accept(
                    host,
                    input,
                    turn,
                    request,
                    tools,
                    messages,
                    |batch, parallel| in_flight.start(scope, host, input, batch, parallel),
                )
            };
            loop {
                crate::host::ensure_not_cancelled(host)?;
                let item = host.next_model_stream(&cursor)?;
                match item {
                    WorkflowModelStreamItem::MessageCompleted { message } => {
                        accept(&mut sample, Items::Completed(message))?;
                    }
                    WorkflowModelStreamItem::Response { mut response } => {
                        // Stop can arrive while waiting for this terminal item.
                        // Keep already accepted progress, not a late new result.
                        crate::host::ensure_not_cancelled(host)?;
                        crate::validation::validate_codex_model_response(
                            "codex_loop",
                            request,
                            &response,
                        )?;
                        // The loop consumes only the validated canonical fields.
                        // Don't carry raw provider JSON through checkpoints or tool joins.
                        response.provider_metadata = serde_json::Value::Null;
                        let tool_count = response.tool_calls.len();
                        if (response.finish_reason == FinishReason::ToolCalls && tool_count != 0)
                            || response.end_turn == Some(false)
                        {
                            accept(
                                &mut sample,
                                Items::Validated(response.messages, response.tool_calls),
                            )?;
                            return Ok(Sample::FollowUp {
                                finish_reason: response.finish_reason,
                                usage: response.usage,
                                tool_count,
                            });
                        }
                        // Steering anchors can settle at the terminal response.
                        // A checkpoint for an earlier stream item is insufficient.
                        let text = sample.terminal_text(&mut response)?;
                        let history_checkpointed = accept(
                            &mut sample,
                            Items::Validated(response.messages, response.tool_calls),
                        )?;
                        return Ok(Sample::Final {
                            text,
                            finish_reason: response.finish_reason,
                            usage: response.usage,
                            history_checkpointed,
                        });
                    }
                    WorkflowModelStreamItem::Error { failure } => {
                        accept(&mut sample, Items::Retained(&failure.completed_messages))?;
                        return Err(ProcessModuleError::from_model_failure(failure));
                    }
                }
            }
        })();
        let (results, tool_failure) = in_flight.drain();
        turn.append_tool_results(results)?;
        match tool_failure {
            Some(error) => Err(error),
            None => outcome,
        }
    })
}

// Only the failure envelope must keep its original completed items.
enum Items<'a> {
    Completed(CanonicalMessage),
    Validated(Vec<CanonicalMessage>, Vec<ToolCall>),
    Retained(&'a [CanonicalMessage]),
}

#[derive(Default)]
struct SampleProgress {
    messages: HashSet<MessageId>,
    had_tools: bool,
}

impl SampleProgress {
    fn terminal_text(
        &self,
        response: &mut CanonicalModelResponse,
    ) -> Result<String, ProcessModuleError> {
        let index = crate::validation::response_output_index("codex_loop", response)?;
        let row = &mut response.messages[index];
        // A terminal copy of a streamed item is already excluded from the
        // durable history. Its display text can still differ from the earlier
        // item: move the terminal buffer, not the checkpointed copy.
        if self.messages.contains(&row.id)
            && let [part] = row.parts.as_slice()
            && matches!(&part.payload, ContentPart::Text { text } if !text.is_empty())
            && let ContentPart::Text { text } = &mut row.parts[0].payload
        {
            return Ok(std::mem::take(text).into_boxed_str().into_string());
        }
        Ok(crate::output_text::message_text(row))
    }

    /// Validation proved that the mirrors match the message parts in order.
    /// Reuse their argument buffers, skipping calls on items already accepted
    /// from this stream. No ID set allocation for a single terminal item.
    fn append_validated(
        &mut self,
        turn: &mut TurnScaffold,
        messages: Vec<CanonicalMessage>,
        mut calls: Vec<ToolCall>,
    ) -> Vec<ToolCall> {
        if let [only] = messages.as_slice() {
            if self.messages.contains(&only.id) {
                return Vec::new();
            }
            turn.append_shared_messages(messages);
            return calls;
        }
        let mut read = 0;
        let mut kept = 0;
        for message in messages {
            let fresh = self.messages.insert(message.id);
            if read < calls.len() {
                for part in &message.parts {
                    if matches!(part.payload, ContentPart::ToolCall { .. }) {
                        if fresh {
                            calls.swap(kept, read);
                            kept += 1;
                        }
                        read += 1;
                    }
                }
            }
            if fresh {
                turn.append_shared_messages([message]);
            }
        }
        calls.truncate(kept);
        calls
    }

    fn append_streamed<'a>(
        &mut self,
        turn: &mut TurnScaffold,
        items: impl Iterator<Item = Cow<'a, CanonicalMessage>>,
    ) -> Vec<ToolCall> {
        let mut calls = Vec::new();
        for message in items {
            if !self.messages.insert(message.id) {
                continue;
            }
            // Keep shared pages read-only, especially on failure when the
            // caller retains another view of the same item.
            for part in &message.parts {
                if let ContentPart::ToolCall { call } = &part.payload {
                    calls.push(call.clone());
                }
            }
            turn.append_shared_messages([message.into_owned()]);
        }
        calls
    }

    fn accept(
        &mut self,
        host: &WorkflowModuleHostMut<'_>,
        input: &WorkflowModuleInput,
        turn: &mut TurnScaffold,
        request: &CanonicalModelRequest,
        tools: &mut CodexToolRun,
        messages: Items<'_>,
        mut start: impl FnMut(
            crate::codex_tools::CodexToolBatch,
            bool,
        ) -> Result<(), ProcessModuleError>,
    ) -> Result<bool, ProcessModuleError> {
        let before = turn.persistent_messages.len();
        let calls = match messages {
            Items::Validated(messages, calls) => self.append_validated(turn, messages, calls),
            Items::Completed(message) => {
                self.append_streamed(turn, std::iter::once(Cow::Owned(message)))
            }
            Items::Retained(items) => self.append_streamed(turn, items.iter().map(Cow::Borrowed)),
        };
        let changed = turn.persistent_messages.len() != before;
        if !calls.is_empty() {
            if !self.had_tools {
                tools.tool_rounds += 1;
                self.had_tools = true;
            }
            let batch = tools.prepare(host, input, turn, calls, &request.tools)?;
            let parallel = batch.permits_parallel(&request.tools);
            start(batch, parallel)?;
        } else if changed {
            turn.checkpoint(host, &[])?;
        }
        // A new item requires a checkpoint. Tools may still add results when
        // the stream drains, so their history needs a checkpoint afterwards.
        Ok(changed && !self.had_tools)
    }
}
