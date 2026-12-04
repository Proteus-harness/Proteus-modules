//! Preparation candidates are separate from acknowledged working history.
use super::*;

pub(super) struct HistoryState {
    pub(super) history: Option<WorkflowHistoryUpdate>,
    model_messages: Vec<CanonicalMessage>,
    persistent_messages: Vec<CanonicalMessage>,
    current_user_message_id: MessageId,
    current_turn_messages_start: usize,
    compactions: Vec<HistoryCompactionReport>,
    history_replacement_len: Option<usize>,
}

pub(super) struct PendingPreparation {
    pub(super) previous: HistoryState,
    pub(super) target: Option<ContextPreparationTarget>,
}

impl TurnScaffold {
    pub(super) fn stage_preparation(
        &mut self,
        target: Option<ContextPreparationTarget>,
        repair: &PersistentRepair,
    ) -> Result<(), ProcessModuleError> {
        if self.pending_preparation.is_some() {
            return Err(ProcessModuleError::new(
                "previous context preparation is still pending",
            ));
        }
        let history = self.history_update()?;
        let (model_messages, persistent_messages) = match repair {
            // Rebuild replaces both vectors before inspecting their new contents.
            // Keep the previous owners for rejection instead of copying them.
            PersistentRepair::Rebuild => (
                std::mem::take(&mut self.model_messages),
                std::mem::take(&mut self.persistent_messages),
            ),
            PersistentRepair::ReplaceAfter => (
                self.model_messages.clone(),
                self.persistent_messages.clone(),
            ),
        };
        self.pending_preparation = Some(PendingPreparation {
            target,
            previous: HistoryState {
                history,
                model_messages,
                persistent_messages,
                current_user_message_id: self.current_user_message_id,
                current_turn_messages_start: self.current_turn_messages_start,
                compactions: self.compactions.clone(),
                history_replacement_len: self.history_replacement_len,
            },
        });
        Ok(())
    }

    fn reject_preparation(&mut self) {
        if let Some(pending) = self.pending_preparation.take() {
            let previous = pending.previous;
            self.model_messages = previous.model_messages;
            self.persistent_messages = previous.persistent_messages;
            self.current_user_message_id = previous.current_user_message_id;
            self.current_turn_messages_start = previous.current_turn_messages_start;
            self.compactions = previous.compactions;
            self.history_replacement_len = previous.history_replacement_len;
        }
    }

    pub(super) fn accept_checkpoint(
        &mut self,
        host: &WorkflowModuleHostMut<'_>,
        checkpoint: WorkflowHistoryCheckpoint,
    ) -> Result<(), ProcessModuleError> {
        let result = (|| {
            let ack = host.checkpoint_history(&checkpoint)?;
            if ack.revision.is_some() {
                if current_user_index(&ack.messages, self.current_user_message_id).is_none() {
                    return Err(ProcessModuleError::new(
                        "checkpoint acknowledgement dropped the current user message",
                    ));
                }
                self.retire_acknowledged_results(&ack.messages)?;
                let model = std::mem::take(&mut self.model_messages);
                self.model_messages = merge_request_context(model, &ack.messages);
                self.persistent_messages = ack.messages;
                self.compactions = ack.history.compactions;
                self.history_replacement_len =
                    ack.history.history_replacement.as_ref().map(Vec::len);
                self.current_turn_messages_start =
                    current_user_index(&self.model_messages, self.current_user_message_id).unwrap()
                        + 1;
            }
            // A detached acknowledgement carries a partial projection. Keep the
            // workflow's full initial history rather than substituting ack.messages.
            self.pending_preparation = None;
            Ok(())
        })();
        if result.is_err() {
            self.reject_preparation();
        }
        result
    }
}

/// Keep request-only context at its next retained canonical anchor while
/// adopting the host's accepted history, including newly delivered steering.
fn merge_request_context(
    model: Vec<CanonicalMessage>,
    canonical: &[CanonicalMessage],
) -> Vec<CanonicalMessage> {
    use proteus_contracts::model_standard::PartScope;
    let ephemeral = |message: &CanonicalMessage| {
        !message.parts.is_empty()
            && message
                .parts
                .iter()
                .all(|part| part.scope == PartScope::Request)
    };
    let Some(first_context) = model.iter().position(ephemeral) else {
        return canonical.to_vec();
    };
    // This index belongs to this ACK only: replacements can remove or reorder
    // anchors even when earlier message identities remain unchanged.
    let accepted = canonical
        .iter()
        .map(|message| message.id)
        .collect::<std::collections::HashSet<_>>();
    let mut groups = std::collections::HashMap::<MessageId, Vec<CanonicalMessage>>::new();
    let mut trailing = Vec::new();
    let mut next_anchor = None;
    let mut capacity = canonical.len();
    // Walking backwards finds each context's first retained non-request
    // message without rescanning its suffix or the full canonical history.
    for message in model.into_iter().skip(first_context).rev() {
        if ephemeral(&message) {
            // These are the only messages added alongside the canonical ACK.
            capacity += 1;
            match next_anchor {
                Some(id) => groups.entry(id).or_default().push(message),
                None => trailing.push(message),
            }
        } else if accepted.contains(&message.id) {
            next_anchor = Some(message.id);
        }
    }
    let mut merged = Vec::with_capacity(capacity);
    for message in canonical {
        merged.extend(
            groups
                .remove(&message.id)
                .unwrap_or_default()
                .into_iter()
                .rev(),
        );
        merged.push(message.clone());
    }
    merged.extend(trailing.into_iter().rev());
    merged
}

#[cfg(test)]
mod tests;
