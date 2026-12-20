use proteus_contracts::{
    contracts::{
        ContextPreparationTarget, WorkflowFailure, WorkflowHistoryCheckpoint,
        WorkflowHistoryUpdate, WorkflowToolResultBinding,
    },
    domain::{
        AgentOutput, CONTEXT_MESSAGE_NAME, Event, HistoryCompactionReport, MessageId, ToolResult,
    },
    model_standard::{
        CanonicalMessage, ContentPart, MessageRole, input_estimates::ModelInputEstimate,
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
mod results;
use preparation::PendingPreparation;

use crate::history::{current_user_index, persistent_messages_from_model_messages};
use crate::host::{build_context, emit_event};

pub(crate) enum PersistentRepair {
    Rebuild,
    ReplaceAfter,
}

pub(crate) struct TurnScaffold {
    pub(crate) model_messages: Vec<CanonicalMessage>,
    pub(crate) persistent_messages: Vec<CanonicalMessage>,
    pub(crate) current_user_message_id: MessageId,
    pub(crate) current_turn_messages_start: usize,
    pub(crate) context_chunks: usize,
    pub(crate) context_token_estimate: Option<u32>,
    // The resume hint belongs to the original candidate, even after canonical ACKs.
    continuation_estimate: Option<ModelInputEstimate>,
    compactions: Vec<HistoryCompactionReport>,
    history_replacement_len: Option<usize>,
    pending_preparation: Option<PendingPreparation>,
    result_bindings: std::collections::HashMap<String, WorkflowToolResultBinding>,
}

impl TurnScaffold {
    /// Add accepted messages to both views without copying existing history.
    pub(crate) fn append_shared_messages(
        &mut self,
        messages: impl IntoIterator<Item = CanonicalMessage>,
    ) {
        let start = self.persistent_messages.len();
        self.persistent_messages.extend(messages);
        self.model_messages
            .extend_from_slice(&self.persistent_messages[start..]);
    }

    pub(crate) fn failure(&self, error: ProcessModuleError) -> WorkflowFailure {
        let mut failure = WorkflowFailure::from(error);
        match self.failure_history() {
            Ok(Some(history)) => failure.with_history(history),
            Ok(None) => failure,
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

    pub(crate) fn request_history(&mut self) -> crate::host::RequestHistory<'_> {
        crate::host::RequestHistory {
            messages: &mut self.model_messages,
            continuation_estimate: self.continuation_estimate.as_ref(),
        }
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
        turn.model_messages = turn.persistent_messages.clone();
        turn.current_turn_messages_start = turn.model_messages.len();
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

        let current_user_message = match &input.runtime.continuation {
            Some(continuation) => input
                .history
                .iter()
                .find(|message| message.id == continuation.current_user_message_id),
            None => input.history.last(),
        }
        .ok_or_else(|| ProcessModuleError::new("workflow input has no current user anchor"))?;
        if current_user_message.role != MessageRole::User
            || (input.runtime.continuation.is_none()
                && !message_text_matches(current_user_message, &input.task.text))
        {
            return Err(ProcessModuleError::new(
                "workflow input has no current task user message",
            ));
        }
        let current_user_message_id = current_user_message.id;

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
            model_messages: Vec::new(),
            persistent_messages,
            current_user_message_id,
            current_turn_messages_start: 0,
            context_chunks: 0,
            context_token_estimate: None,
            continuation_estimate: None,
            compactions,
            history_replacement_len,
            pending_preparation: None,
            result_bindings: Default::default(),
        })
    }

    pub(crate) fn begin(
        host: &mut WorkflowModuleHostMut<'_>,
        input: &mut WorkflowModuleInput,
    ) -> Result<Self, ProcessModuleError> {
        let mut turn = Self::begin_persistent(host, input)?;
        // Context callbacks need only the task. Do not keep a second history
        // while waiting for them, or build it at all on a rejected turn.
        let bundle = Self::request_context(host, input)?;
        turn.model_messages = turn.persistent_messages.clone();
        crate::history::normalize_missing_tool_outputs(&mut turn.model_messages);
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
        self.model_messages.splice(
            position..position,
            bundle.chunks.into_iter().map(|chunk| {
                CanonicalMessage::new(MessageRole::User, vec![ContentPart::Context { chunk }])
                    .with_name(CONTEXT_MESSAGE_NAME)
            }),
        );
        self.current_turn_messages_start = self.model_messages.len();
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
        let history = if self.history_replacement_len == Some(self.persistent_messages.len()) {
            // No appended tail: lend the entire replacement after collecting tool bindings.
            WorkflowHistoryUpdate::new(Vec::new()).with_history_replacement(Vec::new())
        } else if let Some(history) = self.history_update_with(&[])? {
            history
        } else {
            return Ok(());
        };
        for call in calls {
            self.result_bindings
                .entry(call.id.clone())
                .or_insert_with(|| WorkflowToolResultBinding::new(call.into_owned()));
        }
        // Conversation order, independent of HashMap iteration and completion order.
        let bindings = if self.result_bindings.is_empty() {
            Vec::new()
        } else {
            self.persistent_messages
                .iter()
                .flat_map(|message| &message.parts)
                .filter_map(|part| match &part.payload {
                    proteus_contracts::model_standard::ContentPart::ToolCall { call } => {
                        self.result_bindings.get(&call.id).cloned()
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let checkpoint = WorkflowHistoryCheckpoint {
            history,
            tool_results: bindings,
            preparation_target: self
                .pending_preparation
                .as_ref()
                .and_then(|pending| pending.target.clone()),
        };
        self.accept_checkpoint(host, checkpoint)?;
        Ok(())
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
            self.model_messages = std::mem::take(compacted_messages);
            self.persistent_messages =
                persistent_messages_from_model_messages(&self.model_messages);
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
        self.model_messages = Vec::new();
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
        let new_messages = if index == 0 {
            take_shrunk(&mut self.persistent_messages)
        } else {
            self.persistent_messages.split_off(index)
        };
        let compactions = take_shrunk(&mut self.compactions);
        let history_replacement = self
            .history_replacement_len
            .map(|_| take_shrunk(&mut self.persistent_messages));
        Ok(WorkflowModuleOutput {
            output,
            new_messages,
            history_replacement,
            compactions,
        })
    }

    pub(crate) fn history_update(
        &self,
    ) -> Result<Option<WorkflowHistoryUpdate>, ProcessModuleError> {
        self.history_update_with(&self.compactions)
    }

    fn history_update_with(
        &self,
        reports: &[HistoryCompactionReport],
    ) -> Result<Option<WorkflowHistoryUpdate>, ProcessModuleError> {
        Ok(copy_history_update(
            &self.persistent_messages,
            self.history_split_index()?,
            self.history_replacement_len.is_some(),
            reports,
        ))
    }

    fn history_split_index(&self) -> Result<usize, ProcessModuleError> {
        match self.history_replacement_len {
            Some(boundary) if boundary <= self.persistent_messages.len() => Ok(boundary),
            Some(_) => Err(ProcessModuleError::new(
                "workflow history replacement boundary is beyond persistent history",
            )),
            None => current_user_index(&self.persistent_messages, self.current_user_message_id)
                .map(|position| position + 1)
                .ok_or_else(|| {
                    ProcessModuleError::new(
                        "workflow persistent history dropped the current user message",
                    )
                }),
        }
    }
}

fn take_shrunk<T>(source: &mut Vec<T>) -> Vec<T> {
    let mut items = std::mem::take(source);
    items.shrink_to_fit();
    items
}

fn copy_history_update(
    messages: &[CanonicalMessage],
    split: usize,
    replace_prefix: bool,
    compactions: &[HistoryCompactionReport],
) -> Option<WorkflowHistoryUpdate> {
    let (prefix, suffix) = messages.split_at(split);
    if suffix.is_empty() && !replace_prefix {
        return None;
    }
    let history =
        WorkflowHistoryUpdate::new(suffix.to_vec()).with_compactions(compactions.to_vec());
    Some(if replace_prefix {
        history.with_history_replacement(prefix.to_vec())
    } else {
        history
    })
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
