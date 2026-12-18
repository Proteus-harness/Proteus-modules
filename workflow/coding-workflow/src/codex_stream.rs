//! Handle completed items while the model pump is still active. Tool results
//! are durable through checkpoints immediately, then drained into the prompt
//! after all model items, including on a failed sampling request.
use std::{borrow::Cow, collections::HashSet};

use proteus_contracts::{
    contracts::WorkflowModelStreamItem,
    domain::MessageId,
    model_standard::{
        CanonicalMessage, CanonicalModelRequest, CanonicalModelResponse, ContentPart, FinishReason,
        TokenUsage,
    },
    process_module::{ProcessModuleError, WorkflowModuleHostMut, WorkflowModuleInput},
};

use crate::{codex_tools::CodexToolRun, scaffold::TurnScaffold};

mod in_flight;
use in_flight::InFlight;

// Only a final answer needs its original items for display. Follow-up
// history already belongs to the turn, even while tools are being joined.
pub(crate) enum Sample {
    FollowUp {
        finish_reason: FinishReason,
        usage: Option<TokenUsage>,
        tool_count: usize,
    },
    Final {
        response: CanonicalModelResponse,
        history_checkpointed: bool,
    },
}

impl Sample {
    pub(crate) fn usage(&self) -> Option<TokenUsage> {
        match self {
            Self::FollowUp { usage, .. } => usage.clone(),
            Self::Final { response, .. } => response.usage.clone(),
        }
    }

    pub(crate) fn finish_reason(&self) -> FinishReason {
        match self {
            Self::FollowUp { finish_reason, .. } => finish_reason.clone(),
            Self::Final { response, .. } => response.finish_reason.clone(),
        }
    }
}

pub(crate) fn sample(
    host: &mut WorkflowModuleHostMut<'_>,
    input: &WorkflowModuleInput,
    turn: &mut TurnScaffold,
    request: &mut CanonicalModelRequest,
    tools: &mut CodexToolRun,
) -> Result<Sample, ProcessModuleError> {
    std::thread::scope(|scope| {
        let host = &*host;
        let mut sample = SampleProgress::default();
        let mut in_flight = InFlight::default();
        let outcome = (|| {
            let cursor = host.start_model_stream(request)?;
            // No borrow of input survives start_model_stream. Dispatch and
            // validation only need request.tools. Retries use the turn's
            // accepted history, never this transport copy.
            request.messages.clear();
            let mut accept = |messages: Items<'_>| {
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
                        accept(Items::Completed(message))?;
                    }
                    WorkflowModelStreamItem::Response { mut response } => {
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
                            // Dispatch uses the original message parts, not the
                            // response-level mirror of their arguments.
                            drop(response.tool_calls);
                            accept(Items::FollowUp(response.messages))?;
                            return Ok(Sample::FollowUp {
                                finish_reason: response.finish_reason,
                                usage: response.usage,
                                tool_count,
                            });
                        }
                        // Steering anchors can settle at the terminal response.
                        // A checkpoint for an earlier stream item is insufficient.
                        let history_checkpointed = accept(Items::Retained(&response.messages))?;
                        return Ok(Sample::Final {
                            response,
                            history_checkpointed,
                        });
                    }
                    WorkflowModelStreamItem::Error { failure } => {
                        accept(Items::Retained(&failure.completed_messages))?;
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

// Final responses and failures must keep their original items. All other
// items can move straight into the persistent history after ID admission.
enum Items<'a> {
    Completed(CanonicalMessage),
    FollowUp(Vec<CanonicalMessage>),
    Retained(&'a [CanonicalMessage]),
}

#[derive(Default)]
struct SampleProgress {
    messages: HashSet<MessageId>,
    had_tools: bool,
}

impl SampleProgress {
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
        let mut calls = Vec::new();
        let mut changed = false;
        let mut record = |message: Cow<'_, CanonicalMessage>| {
            if !self.messages.insert(message.id) {
                return;
            }
            changed = true;
            let mut message = message.into_owned();
            // A detached checkpoint keeps this item rather than replacing it
            // with an ACK. Don't retain spare stream text or part capacity.
            message.parts.shrink_to_fit();
            for part in &mut message.parts {
                match &mut part.payload {
                    ContentPart::ToolCall { call } => calls.push(call.clone()),
                    ContentPart::Text { text } => text.shrink_to_fit(),
                    _ => {}
                }
            }
            turn.model_messages.push(message.clone());
            turn.persistent_messages.push(message);
        };
        match messages {
            Items::Completed(message) => record(Cow::Owned(message)),
            Items::FollowUp(items) => items.into_iter().for_each(|item| record(Cow::Owned(item))),
            Items::Retained(items) => items.iter().for_each(|item| record(Cow::Borrowed(item))),
        }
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
