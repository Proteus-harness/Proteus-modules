use proteus_contracts::{
    contracts::{
        ContextPreparationTarget, WorkflowFailure, WorkflowHistoryCheckpoint,
        WorkflowHistoryUpdate, WorkflowToolResultBinding,
    },
    domain::{
        AgentOutput, CONTEXT_MESSAGE_NAME, Event, HistoryCompactionReport, MessageId, ToolResult,
    },
    model_standard::{
        CanonicalMessage, ContentPart, InstructionBlock, MessageRole,
        input_estimates::ModelInputEstimate,
    },
    process_module::{
        ProcessModuleError, WorkflowModuleHostMut, WorkflowModuleInput, WorkflowModuleOutput,
    },
};
use serde_json::Value;
use std::borrow::Cow;

#[cfg(test)]
mod history_tests;
mod preparation;
mod projection;
mod results;
use preparation::PendingPreparation;
#[cfg(test)]
pub(crate) use projection::MODEL_MATERIALIZATIONS;
use projection::ModelDelta;

use crate::history::current_user_index;
use crate::host::{
    PreparedRequest, RequestHistory, RequestStage, build_context, emit_event, request_from_state,
};

pub(crate) enum PersistentRepair {
    Rebuild,
    ReplaceAfter,
}

pub(crate) struct TurnScaffold {
    model_delta: ModelDelta,
    pub(crate) persistent_messages: Vec<CanonicalMessage>,
    // First matching anchor in the accepted vector, not model projection order.
    current_user_position: Option<usize>,
    pub(crate) current_user_message_id: MessageId,
    pub(crate) current_turn_messages_start: usize,
    pub(crate) context_chunks: usize,
    pub(crate) context_token_estimate: Option<u32>,
    pub(crate) instructions: Vec<InstructionBlock>,
    // The resume hint belongs to the original candidate, even after canonical ACKs.
    continuation_estimate: Option<ModelInputEstimate>,
    compactions: Vec<HistoryCompactionReport>,
    history_replacement_len: Option<usize>,
    pending_preparation: Option<PendingPreparation>,
    checkpoint_tail: Vec<CanonicalMessage>,
    result_bindings: std::collections::HashMap<String, WorkflowToolResultBinding>,
}

impl TurnScaffold {
    /// Add accepted messages to both views without copying existing history.
    pub(crate) fn append_shared_messages(
        &mut self,
        messages: impl IntoIterator<Item = CanonicalMessage>,
    ) {
        let messages = messages.into_iter();
        // A decoded ACK may have exactly len slots. Do not double a long
        // history to append one streamed item. Also leave room for the next
        // in-place projection so its insertions don't force another growth.
        let extra = messages.size_hint().0 + self.model_delta.len();
        let base = &mut self.persistent_messages;
        if extra > base.capacity() - base.len() {
            let slack = base.len().clamp(4, 256);
            base.reserve_exact(extra.max(slack));
        }
        base.extend(messages);
    }

    pub(crate) fn failure(mut self, error: ProcessModuleError) -> WorkflowFailure {
        self.reject_preparation();
        let mut failure = WorkflowFailure::from(error);
        match self.history_split_index() {
            Ok(split)
                if self.history_replacement_len.is_none()
                    && split == self.persistent_messages.len() =>
            {
                failure
            }
            Ok(split) => failure.with_history(self.take_history(split)),
            Err(history_error) => {
                failure.message = format!(
                    "{}; failed to collect workflow history: {}",
                    failure.message, history_error.message
                );
                failure
            }
        }
    }

    pub(crate) fn checkpoint_tools(
        &mut self,
        host: &WorkflowModuleHostMut<'_>,
        input: &WorkflowModuleInput,
        calls: &[proteus_contracts::domain::ToolCall],
        phase: &str,
    ) -> Result<(), ProcessModuleError> {
        // Ordinary calls already are their own execution projection. Reuse
        // the slice unless a dynamic meta-tool needs resolution or omission.
        if calls
            .iter()
            .all(|call| !crate::dynamic_tools::is_meta_tool(&call.name))
        {
            return self.checkpoint(host, calls);
        }
        // Resolve the whole batch before reserving any result identities.
        // Only deferred calls need a new owner; ordinary arguments can be borrowed.
        let mut execution_calls = Vec::new();
        for call in calls {
            if call.name == crate::dynamic_tools::TOOL_CALL {
                if let crate::dynamic_tools::DeferredCall::Execute(call) =
                    crate::dynamic_tools::prepare_deferred_call(host, input, call, phase)?
                {
                    execution_calls.push(Cow::Owned(call));
                }
            } else if !crate::dynamic_tools::is_meta_tool(&call.name) {
                execution_calls.push(Cow::Borrowed(call));
            }
        }
        self.checkpoint_projected(host, execution_calls)
    }

    pub(crate) fn prepare_request(
        &mut self,
        input: &WorkflowModuleInput,
        host: &WorkflowModuleHostMut<'_>,
        stage: RequestStage<'_>,
    ) -> Result<PreparedRequest, ProcessModuleError> {
        let continuation_estimate = self.continuation_estimate.as_ref();
        let instructions = std::mem::take(&mut self.instructions);
        self.model_delta
            .with_messages(&mut self.persistent_messages, |messages| {
                request_from_state(
                    input,
                    host,
                    RequestHistory {
                        messages,
                        continuation_estimate,
                        instructions,
                    },
                    stage,
                )
            })
    }

    pub(crate) fn begin_without_context(
        host: &mut WorkflowModuleHostMut<'_>,
        input: &mut WorkflowModuleInput,
    ) -> Result<Self, ProcessModuleError> {
        let mut turn = Self::begin_persistent(host, input)?;
        turn.continuation_estimate = turn
            .compactions
            .iter()
            .rev()
            .find_map(|report| ModelInputEstimate::from_metadata(&report.metadata));
        turn.current_turn_messages_start = turn.persistent_messages.len();
        Ok(turn)
    }

    /// Controllers that build independent requests need only the accepted history.
    pub(crate) fn begin_persistent(
        host: &mut WorkflowModuleHostMut<'_>,
        input: &mut WorkflowModuleInput,
    ) -> Result<Self, ProcessModuleError> {
        emit_event(
            host,
            &Event::TaskReceived {
                task: input.task.clone(),
            },
        )?;

        let current_user_position = match &input.runtime.continuation {
            Some(continuation) => {
                current_user_index(&input.history, continuation.current_user_message_id)
            }
            None => input.history.len().checked_sub(1),
        }
        .ok_or_else(|| ProcessModuleError::new("workflow input has no current user anchor"))?;
        let current_user_message = &input.history[current_user_position];
        if current_user_message.role != MessageRole::User
            || (input.runtime.continuation.is_none()
                && !message_text_matches(current_user_message, &input.task.text))
        {
            return Err(ProcessModuleError::new(
                "workflow input has no current task user message",
            ));
        }
        let current_user_message_id = current_user_message.id;
        // A fresh turn validates its last row, but split semantics still use
        // the first matching identity if a legacy history repeats that ID.
        let current_user_position = if input.runtime.continuation.is_some() {
            current_user_position
        } else {
            current_user_index(&input.history, current_user_message_id)
                .unwrap_or(current_user_position)
        };

        // The host has already composed the candidate into input.history.
        // Keep its split point and compaction evidence, not the second payload.
        let (compactions, history_replacement_len) = input
            .runtime
            .continuation
            .as_mut()
            .map(|continuation| {
                let history = &mut continuation.history;
                history.new_messages = Vec::new();
                let replacement_len = history
                    .history_replacement
                    .take()
                    .map(|messages| messages.len());
                (std::mem::take(&mut history.compactions), replacement_len)
            })
            .unwrap_or_default();

        let persistent_messages = std::mem::take(&mut input.history);

        Ok(Self {
            model_delta: ModelDelta::default(),
            persistent_messages,
            current_user_message_id,
            current_user_position: Some(current_user_position),
            current_turn_messages_start: 0,
            context_chunks: 0,
            context_token_estimate: None,
            instructions: std::mem::take(&mut input.runtime.instructions),
            continuation_estimate: None,
            compactions,
            history_replacement_len,
            pending_preparation: None,
            checkpoint_tail: Vec::new(),
            result_bindings: Default::default(),
        })
    }

    pub(crate) fn begin(
        host: &mut WorkflowModuleHostMut<'_>,
        input: &mut WorkflowModuleInput,
    ) -> Result<Self, ProcessModuleError> {
        let mut turn = Self::begin_persistent(host, input)?;
        let bundle = Self::request_context(host, input)?;
        turn.recover(&[]);
        turn.insert_context(0, bundle);
        Ok(turn)
    }

    /// Fresh context is built only after a pre-turn compaction has completed.
    /// On ordinary turns it remains the cacheable prefix; after compaction it
    /// follows the handoff history and precedes the newly admitted user.
    pub(crate) fn inject_context(
        &mut self,
        host: &mut WorkflowModuleHostMut<'_>,
        input: &WorkflowModuleInput,
        position: usize,
    ) -> Result<(), ProcessModuleError> {
        let bundle = Self::request_context(host, input)?;
        self.insert_context(position, bundle);
        Ok(())
    }

    fn request_context(
        host: &WorkflowModuleHostMut<'_>,
        input: &WorkflowModuleInput,
    ) -> Result<proteus_contracts::domain::ContextBundle, ProcessModuleError> {
        let bundle = build_context(host, input)?;
        emit_event(
            host,
            &Event::ContextBuilt {
                chunks: bundle.chunks.len(),
                token_estimate: bundle.token_estimate,
            },
        )?;
        Ok(bundle)
    }

    fn insert_context(
        &mut self,
        position: usize,
        bundle: proteus_contracts::domain::ContextBundle,
    ) {
        self.context_chunks = bundle.chunks.len();
        self.context_token_estimate = bundle.token_estimate;
        self.insert_model_rows(
            position,
            bundle.chunks.into_iter().map(|chunk| {
                CanonicalMessage::new(MessageRole::User, vec![ContentPart::Context { chunk }])
                    .with_name(CONTEXT_MESSAGE_NAME)
            }),
        );
        self.current_turn_messages_start = self.model_len();
    }

    pub(crate) fn checkpoint(
        &mut self,
        host: &WorkflowModuleHostMut<'_>,
        calls: &[proteus_contracts::domain::ToolCall],
    ) -> Result<(), ProcessModuleError> {
        self.checkpoint_projected(host, calls.iter().map(Cow::Borrowed))
    }

    fn checkpoint_projected<'a>(
        &mut self,
        host: &WorkflowModuleHostMut<'_>,
        calls: impl IntoIterator<Item = Cow<'a, proteus_contracts::domain::ToolCall>>,
    ) -> Result<(), ProcessModuleError> {
        let split = self.history_split_index()?;
        if self.history_replacement_len.is_none() && split == self.persistent_messages.len() {
            return Ok(());
        }
        for call in calls {
            self.result_bindings
                .entry(call.id.clone())
                .or_insert_with(|| WorkflowToolResultBinding::new(call.into_owned()));
        }
        self.accept_checkpoint(host, split)
    }

    pub(crate) fn apply_compaction_report(
        &mut self,
        report: Option<HistoryCompactionReport>,
        target: Option<ContextPreparationTarget>,
        compacted_messages: &mut Vec<CanonicalMessage>,
        repair: PersistentRepair,
    ) -> Result<bool, ProcessModuleError> {
        let Some(report) = report else {
            return Ok(false);
        };

        if !report.changed {
            self.compactions.push(report);
            return Ok(false);
        }
        self.stage_preparation(target)?;

        if let Some(replacement) = report
            .user_message_replacements
            .iter()
            .find(|replacement| replacement.source_message_id == self.current_user_message_id)
        {
            self.current_user_message_id = replacement.replacement_message_id;
        }

        self.compactions.push(report);

        let require_persistent_anchor = match repair {
            PersistentRepair::Rebuild => false,
            PersistentRepair::ReplaceAfter => true,
        };
        let position = current_user_index(compacted_messages, self.current_user_message_id);
        // Rebuild always consumes the candidate. ReplaceAfter leaves it with the
        // caller if the user is missing and also requires a durable user anchor.
        if position.is_some() || !require_persistent_anchor {
            self.persistent_messages = std::mem::take(compacted_messages);
            self.model_delta = ModelDelta::split(&mut self.persistent_messages);
            // The candidate may remove request rows, changing durable indices.
            // Until committed this branch splits by its replacement boundary.
            self.current_user_position = None;
        }
        let position = position.ok_or_else(|| {
            ProcessModuleError::new(
                "compaction changed history but dropped the current user message",
            )
        })?;
        if require_persistent_anchor
            && current_user_index(&self.persistent_messages, self.current_user_message_id).is_none()
        {
            return Err(ProcessModuleError::new(
                "compaction changed persistent history but dropped the current user message",
            ));
        }
        self.current_turn_messages_start = position + 1;
        self.history_replacement_len = Some(self.persistent_messages.len());
        Ok(true)
    }

    pub(crate) fn finish(
        &mut self,
        host: &mut WorkflowModuleHostMut<'_>,
        output_text: String,
        metadata: Value,
    ) -> Result<WorkflowModuleOutput, ProcessModuleError> {
        if self.pending_preparation.is_some() {
            return Err(ProcessModuleError::new(
                "context preparation has not been acknowledged",
            ));
        }
        // No more model or tool calls. Only accepted history is needed if
        // the terminal callback fails, and it may block on the host.
        self.model_delta = ModelDelta::default();
        self.instructions = Vec::new();
        self.result_bindings = Default::default();
        let event = Event::TurnFinished {
            output: AgentOutput::new(output_text, metadata),
        };
        emit_event(host, &event)?;
        let Event::TurnFinished { output } = event else {
            unreachable!("just constructed the terminal event");
        };
        // Validate before moving anything out of the turn: a failed finish
        // still needs the original accepted history for its error envelope.
        let index = self.history_split_index()?;
        let history = self.take_history(index);
        Ok(WorkflowModuleOutput {
            output,
            new_messages: history.new_messages,
            history_replacement: history.history_replacement,
            compactions: history.compactions,
        })
    }

    fn take_history(&mut self, index: usize) -> WorkflowHistoryUpdate {
        let new_messages = if index == 0 {
            take_shrunk(&mut self.persistent_messages)
        } else if self.checkpoint_tail.capacity() >= self.persistent_messages.len() - index {
            self.checkpoint_tail
                .extend(self.persistent_messages.drain(index..));
            take_shrunk(&mut self.checkpoint_tail)
        } else {
            self.persistent_messages.split_off(index)
        };
        let compactions = take_shrunk(&mut self.compactions);
        let history_replacement = self
            .history_replacement_len
            .map(|_| take_shrunk(&mut self.persistent_messages));
        WorkflowHistoryUpdate {
            new_messages,
            history_replacement,
            compactions,
        }
    }

    fn history_split_index(&self) -> Result<usize, ProcessModuleError> {
        let split = match self.history_replacement_len {
            Some(boundary) if boundary <= self.persistent_messages.len() => Ok(boundary),
            Some(_) => Err(ProcessModuleError::new(
                "workflow history replacement boundary is beyond persistent history",
            )),
            None => self
                .current_user_position
                .filter(|&position| {
                    self.persistent_messages
                        .get(position)
                        .is_some_and(|row| row.id == self.current_user_message_id)
                })
                .or_else(|| {
                    current_user_index(&self.persistent_messages, self.current_user_message_id)
                })
                .map(|position| position + 1)
                .ok_or_else(|| {
                    ProcessModuleError::new(
                        "workflow persistent history dropped the current user message",
                    )
                }),
        }?;
        // Host-owned references are valid only in the opening prefix. Reject
        // a malformed boundary instead of emitting them as new durable rows.
        let start = if self.history_replacement_len.is_some() {
            0
        } else {
            split
        };
        if self.persistent_messages[start..]
            .iter()
            .any(crate::history::is_history_ref)
        {
            return Err(ProcessModuleError::new(
                "history reference in workflow update",
            ));
        }
        Ok(split)
    }
}

fn take_shrunk<T>(source: &mut Vec<T>) -> Vec<T> {
    let mut items = std::mem::take(source);
    items.shrink_to_fit();
    items
}

fn message_text_matches(message: &CanonicalMessage, mut expected: &str) -> bool {
    let mut first = true;
    for part in &message.parts {
        let ContentPart::Text { text } = &part.payload else {
            continue;
        };
        if !first {
            let Some(rest) = expected.strip_prefix("\n\n") else {
                return false;
            };
            expected = rest;
        }
        let Some(rest) = expected.strip_prefix(text.as_str()) else {
            return false;
        };
        expected = rest;
        first = false;
    }
    expected.is_empty()
}
