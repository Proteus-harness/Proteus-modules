use proteus_contracts::{
    contracts::{
        ContextPreparationTarget, WorkflowFailure, WorkflowHistoryCheckpoint,
        WorkflowHistoryUpdate, WorkflowToolResultBinding,
    },
    domain::{
        AgentOutput, CONTEXT_MESSAGE_NAME, Event, HistoryCompactionReport, MessageId, ToolResult,
    },
    model_standard::{CanonicalMessage, ContentPart, MessageRole},
    process_module::{
        ProcessModuleError, WorkflowModuleHostMut, WorkflowModuleInput, WorkflowModuleOutput,
    },
};
use serde_json::Value;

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
    compactions: Vec<HistoryCompactionReport>,
    history_replacement_len: Option<usize>,
    pending_preparation: Option<PendingPreparation>,
    result_bindings: std::collections::HashMap<String, WorkflowToolResultBinding>,
}

impl TurnScaffold {
    pub(crate) fn failure(&self, error: ProcessModuleError) -> WorkflowFailure {
        let mut failure = WorkflowFailure::from(error);
        let history = match &self.pending_preparation {
            Some(pending) => Ok(pending.previous.history()),
            None => self.history_update(),
        };
        match history {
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
        let mut execution_calls = Vec::new();
        for call in calls {
            if call.name == crate::dynamic_tools::TOOL_CALL {
                if let crate::dynamic_tools::DeferredCall::Execute(call) =
                    crate::dynamic_tools::prepare_deferred_call(host, input, call, phase)?
                {
                    execution_calls.push(call);
                }
            } else if !crate::dynamic_tools::is_meta_tool(&call.name) {
                execution_calls.push(call.clone());
            }
        }
        self.checkpoint(host, &execution_calls)
    }

    pub(crate) fn begin_without_context(
        host: &mut WorkflowModuleHostMut<'_>,
        input: &mut WorkflowModuleInput,
    ) -> Result<Self, ProcessModuleError> {
        let mut turn = Self::begin_persistent(host, input)?;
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
                (history.compactions.clone(), replacement_len)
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
        let mut turn = Self::begin_without_context(host, input)?;
        crate::history::normalize_missing_tool_outputs(&mut turn.model_messages);
        turn.inject_context(host, input, 0)?;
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
        let bundle = build_context(host, input)?;
        emit_event(
            host,
            &Event::ContextBuilt {
                chunks: bundle.chunks.len(),
                token_estimate: bundle.token_estimate,
            },
        )?;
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
        Ok(())
    }

    pub(crate) fn checkpoint(
        &mut self,
        host: &WorkflowModuleHostMut<'_>,
        calls: &[proteus_contracts::domain::ToolCall],
    ) -> Result<(), ProcessModuleError> {
        let Some(history) = self.history_update()? else {
            return Ok(());
        };
        for call in calls {
            self.result_bindings
                .entry(call.id.clone())
                .or_insert_with(|| WorkflowToolResultBinding::new(call.clone()));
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
        report: Option<&HistoryCompactionReport>,
        target: Option<&ContextPreparationTarget>,
        compacted_messages: &mut Vec<CanonicalMessage>,
        repair: PersistentRepair,
    ) -> Result<bool, ProcessModuleError> {
        let Some(report) = report else {
            return Ok(false);
        };

        if !report.changed {
            self.compactions.push(report.clone());
            return Ok(false);
        }
        self.stage_preparation(target.cloned())?;
        self.compactions.push(report.clone());

        if let Some(replacement) = report
            .user_message_replacements
            .iter()
            .find(|replacement| replacement.source_message_id == self.current_user_message_id)
        {
            self.current_user_message_id = replacement.replacement_message_id;
        }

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
        let event = Event::TurnFinished {
            output: AgentOutput::new(output_text, metadata),
        };
        emit_event(host, &event)?;
        let history = self.history_update_parts()?;
        let Event::TurnFinished { output } = event else {
            unreachable!("just constructed the terminal event");
        };
        Ok(WorkflowModuleOutput {
            output,
            new_messages: history.new_messages,
            history_replacement: history.history_replacement,
            compactions: history.compactions,
        })
    }

    pub(crate) fn history_update(
        &self,
    ) -> Result<Option<WorkflowHistoryUpdate>, ProcessModuleError> {
        Ok(copy_history_update(
            &self.persistent_messages,
            self.history_split_index()?,
            self.history_replacement_len.is_some(),
            &self.compactions,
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

    fn history_update_parts(&mut self) -> Result<WorkflowHistoryUpdate, ProcessModuleError> {
        // Validate before moving anything out of the turn: a failed finish
        // still needs the original accepted history for its error envelope.
        let index = self.history_split_index()?;
        let suffix = if index == 0 {
            let mut suffix = std::mem::take(&mut self.persistent_messages);
            suffix.shrink_to_fit();
            suffix
        } else {
            self.persistent_messages.split_off(index)
        };
        let mut compactions = std::mem::take(&mut self.compactions);
        compactions.shrink_to_fit();
        let history = WorkflowHistoryUpdate::new(suffix).with_compactions(compactions);
        Ok(if self.history_replacement_len.is_some() {
            let mut prefix = std::mem::take(&mut self.persistent_messages);
            prefix.shrink_to_fit();
            history.with_history_replacement(prefix)
        } else {
            history
        })
    }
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
    let history = WorkflowHistoryUpdate::new(suffix.to_vec()).with_compactions(compactions.to_vec());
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
