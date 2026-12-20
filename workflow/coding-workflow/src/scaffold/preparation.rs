//! Preparation candidates are separate from acknowledged working history.
use super::*;

pub(super) struct PendingPreparation {
    target: Option<ContextPreparationTarget>,
    persistent_messages: Vec<CanonicalMessage>,
    model_delta: ModelDelta,
    current_user_message_id: MessageId,
    current_turn_messages_start: usize,
    // Reports are append-only until all fallible ACK checks pass.
    accepted_reports: usize,
    history_replacement_len: Option<usize>,
}

impl TurnScaffold {
    pub(super) fn stage_preparation(
        &mut self,
        target: Option<ContextPreparationTarget>,
    ) -> Result<(), ProcessModuleError> {
        if self.pending_preparation.is_some() {
            return Err(ProcessModuleError::new(
                "previous context preparation is still pending",
            ));
        }
        self.history_split_index()?;
        self.pending_preparation = Some(PendingPreparation {
            target,
            persistent_messages: std::mem::take(&mut self.persistent_messages),
            model_delta: std::mem::take(&mut self.model_delta),
            current_user_message_id: self.current_user_message_id,
            current_turn_messages_start: self.current_turn_messages_start,
            accepted_reports: self.compactions.len(),
            history_replacement_len: self.history_replacement_len,
        });
        Ok(())
    }

    pub(super) fn reject_preparation(&mut self) {
        if let Some(previous) = self.pending_preparation.take() {
            self.persistent_messages = previous.persistent_messages;
            self.model_delta = previous.model_delta;
            self.current_user_message_id = previous.current_user_message_id;
            self.current_turn_messages_start = previous.current_turn_messages_start;
            self.compactions.truncate(previous.accepted_reports);
            self.history_replacement_len = previous.history_replacement_len;
        }
    }

    pub(super) fn accept_checkpoint(
        &mut self,
        host: &WorkflowModuleHostMut<'_>,
        split: usize,
    ) -> Result<(), ProcessModuleError> {
        // Restore all borrowed fields before validating the ACK, including on
        // host errors. A detached ACK contains only a partial projection.
        let ack = {
            let loan = CheckpointLoan::new(self, split);
            host.checkpoint_history(&loan.checkpoint)
        };
        let result = ack.and_then(|ack| {
            if ack.revision.is_some() {
                let position = current_user_index(&ack.messages, self.current_user_message_id)
                    .ok_or_else(|| {
                        ProcessModuleError::new(
                            "checkpoint acknowledgement dropped the current user message",
                        )
                    })?;
                let replacement_len = ack.history.history_replacement.map(|prefix| prefix.len());
                drop(ack.history.new_messages);
                self.retire_acknowledged_results(&ack.messages)?;
                self.compactions = ack.history.compactions;
                self.history_replacement_len = replacement_len;
                self.model_delta
                    .rebase(&mut self.persistent_messages, &ack.messages);
                self.persistent_messages = ack.messages;
                self.current_turn_messages_start = self.model_delta.model_position(position) + 1;
            }
            self.pending_preparation = None;
            Ok(())
        });
        if result.is_err() {
            self.reject_preparation();
        }
        result
    }

    #[cfg(test)]
    pub(crate) fn history_update(
        &mut self,
    ) -> Result<Option<WorkflowHistoryUpdate>, ProcessModuleError> {
        let split = self.history_split_index()?;
        if self.history_replacement_len.is_none() && split == self.persistent_messages.len() {
            return Ok(None);
        }
        Ok(Some(
            CheckpointLoan::new(self, split).checkpoint.history.clone(),
        ))
    }
}

/// A split checkpoint needs two contiguous slices. Move the suffix into the
/// host DTO and leave room for it in the base. Never clone the cumulative
/// results, replacement, reports or outstanding execution arguments.
struct CheckpointLoan<'a> {
    turn: &'a mut TurnScaffold,
    checkpoint: WorkflowHistoryCheckpoint,
    split: usize,
}

impl<'a> CheckpointLoan<'a> {
    fn new(turn: &'a mut TurnScaffold, split: usize) -> Self {
        let mut tool_results: Vec<WorkflowToolResultBinding> =
            Vec::with_capacity(turn.result_bindings.len());
        if !turn.result_bindings.is_empty() {
            // Conversation order, independent of completion order. If a call
            // ID is repeated the host must still see both declarations.
            for part in turn.persistent_messages.iter().flat_map(|row| &row.parts) {
                if let ContentPart::ToolCall { call } = &part.payload {
                    if let Some(binding) = turn.result_bindings.remove(&call.id) {
                        tool_results.push(binding);
                    } else if let Some(repeated) =
                        tool_results.iter().find(|b| b.call_id == call.id)
                    {
                        tool_results.push(repeated.clone());
                    }
                }
            }
        }
        let messages = &mut turn.persistent_messages;
        let new_messages = if split == 0 {
            std::mem::take(messages)
        } else {
            let mut tail = std::mem::take(&mut turn.checkpoint_tail);
            tail.extend(messages.drain(split..));
            tail
        };
        let checkpoint = WorkflowHistoryCheckpoint {
            history: WorkflowHistoryUpdate {
                new_messages,
                history_replacement: turn
                    .history_replacement_len
                    .map(|_| std::mem::take(messages)),
                compactions: std::mem::take(&mut turn.compactions),
            },
            tool_results,
            preparation_target: turn
                .pending_preparation
                .as_ref()
                .and_then(|pending| pending.target.clone()),
        };
        Self {
            turn,
            checkpoint,
            split,
        }
    }
}

impl Drop for CheckpointLoan<'_> {
    fn drop(&mut self) {
        let history = &mut self.checkpoint.history;
        self.turn.compactions = std::mem::take(&mut history.compactions);
        let messages = &mut self.turn.persistent_messages;
        if self.split == 0 {
            *messages = std::mem::take(&mut history.new_messages);
        } else {
            if let Some(prefix) = history.history_replacement.take() {
                *messages = prefix;
            }
            messages.append(&mut history.new_messages);
            // Only reuse small empty buffers between streaming checkpoints.
            if history.new_messages.capacity() * size_of::<CanonicalMessage>() <= 64 * 1024 {
                self.turn.checkpoint_tail = std::mem::take(&mut history.new_messages);
            }
        }
        for binding in self.checkpoint.tool_results.drain(..) {
            self.turn
                .result_bindings
                .insert(binding.call_id.clone(), binding);
        }
    }
}

#[cfg(test)]
mod tests;
