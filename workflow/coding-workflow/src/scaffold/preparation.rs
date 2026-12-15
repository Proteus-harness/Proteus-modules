//! Preparation candidates are separate from acknowledged working history.
use super::*;

pub(super) struct PendingPreparation {
    pub(super) target: Option<ContextPreparationTarget>,
    // Accepted state to restore if the candidate is rejected.
    history_split: usize,
    model_messages: Vec<CanonicalMessage>,
    persistent_messages: Vec<CanonicalMessage>,
    current_user_message_id: MessageId,
    current_turn_messages_start: usize,
    // Reports are append-only until all fallible ACK checks pass.
    accepted_reports: usize,
    history_replacement_len: Option<usize>,
}

impl TurnScaffold {
    pub(super) fn failure_history(
        &self,
    ) -> Result<Option<WorkflowHistoryUpdate>, ProcessModuleError> {
        let Some(previous) = &self.pending_preparation else {
            return self.history_update();
        };
        Ok(copy_history_update(
            &previous.persistent_messages,
            previous.history_split,
            previous.history_replacement_len.is_some(),
            &self.compactions[..previous.accepted_reports],
        ))
    }

    pub(super) fn stage_preparation(
        &mut self,
        target: Option<ContextPreparationTarget>,
    ) -> Result<(), ProcessModuleError> {
        if self.pending_preparation.is_some() {
            return Err(ProcessModuleError::new(
                "previous context preparation is still pending",
            ));
        }
        // Validate before moving any owners. Only a pending failure needs an envelope.
        let history_split = self.history_split_index()?;
        // Both repair modes read the candidate, not the old vectors. Keep
        // the accepted owners here for rollback and pre-ACK failures.
        self.pending_preparation = Some(PendingPreparation {
            target,
            history_split,
            model_messages: std::mem::take(&mut self.model_messages),
            persistent_messages: std::mem::take(&mut self.persistent_messages),
            current_user_message_id: self.current_user_message_id,
            current_turn_messages_start: self.current_turn_messages_start,
            accepted_reports: self.compactions.len(),
            history_replacement_len: self.history_replacement_len,
        });
        Ok(())
    }

    fn reject_preparation(&mut self) {
        if let Some(previous) = self.pending_preparation.take() {
            self.model_messages = previous.model_messages;
            self.persistent_messages = previous.persistent_messages;
            self.current_user_message_id = previous.current_user_message_id;
            self.current_turn_messages_start = previous.current_turn_messages_start;
            self.compactions.truncate(previous.accepted_reports);
            self.history_replacement_len = previous.history_replacement_len;
        }
    }

    pub(super) fn accept_checkpoint(
        &mut self,
        host: &WorkflowModuleHostMut<'_>,
        checkpoint: WorkflowHistoryCheckpoint,
    ) -> Result<(), ProcessModuleError> {
        let result = (|| {
            // Restore before propagating errors or validating a canonical ACK.
            let ack = {
                let mut loan = CheckpointLoan {
                    checkpoint,
                    reports: &mut self.compactions,
                    messages: &mut self.persistent_messages,
                };
                loan.swap_owners();
                host.checkpoint_history(&loan.checkpoint)
            }?;
            if ack.revision.is_some() {
                if current_user_index(&ack.messages, self.current_user_message_id).is_none() {
                    return Err(ProcessModuleError::new(
                        "checkpoint acknowledgement dropped the current user message",
                    ));
                }
                self.retire_acknowledged_results(&ack.messages)?;
                // The validated ACK already contains the full canonical history.
                // Keep the reports and split, not a second payload during projection.
                self.compactions = ack.history.compactions;
                self.history_replacement_len =
                    ack.history.history_replacement.map(|prefix| prefix.len());
                drop(ack.history.new_messages);
                let model = std::mem::take(&mut self.model_messages);
                self.persistent_messages = ack.messages;
                self.model_messages = merge_request_context(model, &self.persistent_messages);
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

// The host borrows synchronously. Return the same buffers even on unwind.
struct CheckpointLoan<'a> {
    checkpoint: WorkflowHistoryCheckpoint,
    reports: &'a mut Vec<HistoryCompactionReport>,
    messages: &'a mut Vec<CanonicalMessage>,
}

impl CheckpointLoan<'_> {
    fn swap_owners(&mut self) {
        let history = &mut self.checkpoint.history;
        std::mem::swap(self.reports, &mut history.compactions);
        // A replacement with no appended messages covers the entire vector.
        // Split projections already own their two slices and must stay separate.
        if history.new_messages.is_empty()
            && let Some(replacement) = &mut history.history_replacement
        {
            std::mem::swap(self.messages, replacement);
        }
    }
}

impl Drop for CheckpointLoan<'_> {
    fn drop(&mut self) {
        self.swap_owners();
    }
}

/// Keep request-only context at its next retained canonical anchor while
/// adopting the host's accepted history, including newly delivered steering.
fn merge_request_context(
    model: Vec<CanonicalMessage>,
    canonical: &[CanonicalMessage],
) -> Vec<CanonicalMessage> {
    use crate::history::is_request_only;

    // Keep accepted rows in place when request-only context already sits
    // at the right anchors. Trailing context must follow any new suffix.
    let mut accepted = canonical.iter();
    if model
        .iter()
        .filter(|row| !is_request_only(row))
        .all(|row| accepted.next() == Some(row))
        && (accepted.len() == 0 || !model.last().is_some_and(is_request_only))
        // The normal merge groups repeated anchors at their first occurrence.
        && {
            let mut ids=std::collections::HashSet::with_capacity(canonical.len());
            canonical.iter().all(|row| ids.insert(row.id))
        }
    {
        let mut merged = model;
        merged.extend_from_slice(accepted.as_slice());
        return merged;
    }

    let Some(first_context) = model.iter().position(is_request_only) else {
        drop(model);
        return canonical.to_vec();
    };
    // Ordinary turns inject request-only context ahead of the first canonical anchor.
    // If that entire prefix is still anchored there, no history-wide ID index is needed.
    if first_context == 0 {
        let prefix = model
            .iter()
            .take_while(|message| is_request_only(message))
            .count();
        if let (Some(anchor), Some(first)) = (model.get(prefix), canonical.first())
            && anchor.id == first.id
            && !model[prefix + 1..].iter().any(is_request_only)
        {
            let mut merged = model;
            merged.truncate(prefix);
            // Keep the prefix storage, but not excess capacity after a large history reduction.
            merged.shrink_to(prefix + canonical.len());
            merged.reserve_exact(canonical.len());
            merged.extend_from_slice(canonical);
            return merged;
        }
    }
    // Most ACKs keep the anchors in order, possibly adding steering between
    // them. A single reverse cursor proves membership without indexing the
    // history. Once exhausted, use the full ACK for removed or reordered IDs.
    let mut remaining = canonical.iter().rev();
    let mut index: Option<std::collections::HashSet<_>> = None;
    let mut accepted = |id| {
        remaining.any(|anchor| anchor.id == id)
            || index
                .get_or_insert_with(|| canonical.iter().map(|anchor| anchor.id).collect())
                .contains(&id)
    };
    let mut groups = std::collections::HashMap::<MessageId, Vec<CanonicalMessage>>::new();
    let mut trailing = Vec::new();
    let mut next_anchor = None;
    let mut capacity = canonical.len();
    // Walking backwards finds each context's first retained non-request
    // message without rescanning its suffix or the full canonical history.
    for message in model.into_iter().skip(first_context).rev() {
        if is_request_only(&message) {
            // These are the only messages added alongside the canonical ACK.
            capacity += 1;
            match next_anchor {
                Some(id) => groups.entry(id).or_default().push(message),
                None => trailing.push(message),
            }
        } else if accepted(message.id) {
            next_anchor = Some(message.id);
        }
    }
    drop(index);
    let mut merged = Vec::with_capacity(capacity);
    for message in canonical {
        if !groups.is_empty()
            && let Some(group) = groups.remove(&message.id)
        {
            merged.extend(group.into_iter().rev());
        }
        merged.push(message.clone());
    }
    merged.extend(trailing.into_iter().rev());
    merged
}

#[cfg(test)]
mod tests;
