//! The accepted vector is also the model request buffer. Only insertions
//! (context, recovery and private drafts) need independent storage.
use super::*;
use crate::history::is_request_only;

#[derive(Default)]
pub(super) struct ModelDelta {
    // Sorted by gap in the accepted vector. Equal gaps retain prompt order.
    inserts: Vec<Insertion>,
}

struct Insertion {
    before: usize,
    // Empty only while the row lives in the contiguous host input.
    row: Option<CanonicalMessage>,
}

impl ModelDelta {
    pub(super) fn len(&self) -> usize {
        self.inserts.len()
    }

    pub(super) fn model_position(&self, base: usize) -> usize {
        base + self.inserts.partition_point(|entry| entry.before <= base)
    }

    pub(super) fn insert(
        &mut self,
        position: usize,
        rows: impl IntoIterator<Item = CanonicalMessage>,
    ) {
        // The public position is in model coordinates, including prior insertions.
        let at = self
            .inserts
            .iter()
            .enumerate()
            .position(|(i, entry)| entry.before + i >= position)
            .unwrap_or(self.len());
        let before = position - at;
        self.inserts.splice(
            at..at,
            rows.into_iter().map(|row| Insertion {
                before,
                row: Some(row),
            }),
        );
    }

    /// Move request-only rows out of a prepared candidate, leaving its
    /// original allocation and all accepted payloads in place.
    pub(super) fn split(messages: &mut Vec<CanonicalMessage>) -> Self {
        let mut delta = Self::default();
        let before = std::cell::Cell::new(0);
        for row in messages.extract_if(.., |row| {
            let private = is_request_only(row);
            before.set(before.get() + usize::from(!private));
            private
        }) {
            delta.inserts.push(Insertion {
                before: before.get(),
                row: Some(row),
            });
        }
        delta
    }

    /// Keep each request-only row before its next surviving canonical anchor.
    /// A removed anchor falls through to its successor; a trailing group
    /// follows even newly delivered steering. Repeated IDs use the first ACK row.
    pub(super) fn rebase(
        &mut self,
        previous: &mut Vec<CanonicalMessage>,
        accepted: &[CanonicalMessage],
    ) {
        // ACKs classify by scope, unlike a loan, which is strictly positional.
        // Handle unusual input request rows and empty private drafts as before.
        if previous.iter().any(is_request_only)
            || self
                .inserts
                .iter()
                .any(|entry| !is_request_only(entry.row.as_ref().unwrap()))
        {
            self.materialize(previous);
            *self = Self::split(previous);
        }
        if self.inserts.is_empty() {
            return;
        }
        // Most turns have one prefix group even when many chunks were
        // injected. Count distinct lookups, not the number of inserted rows.
        let mut scans = 4;
        let mut index = None;
        let mut find = |id| {
            if scans != 0 {
                scans -= 1;
                return current_user_index(accepted, id);
            }
            let positions = index.get_or_insert_with(|| {
                let mut positions = std::collections::HashMap::with_capacity(accepted.len());
                for (i, row) in accepted.iter().enumerate() {
                    positions.entry(row.id).or_insert(i);
                }
                positions
            });
            positions.get(&id).copied()
        };
        let mut next = 0;
        let mut position = accepted.len();
        for entry in &mut self.inserts {
            if next <= entry.before {
                next = entry.before;
                position = loop {
                    let Some(row) = previous.get(next) else {
                        break accepted.len();
                    };
                    next += 1;
                    if let Some(position) = find(row.id) {
                        break position;
                    }
                };
            }
            entry.before = position;
        }
        if !self.inserts.is_sorted_by_key(|entry| entry.before) {
            self.inserts.sort_by_key(|entry| entry.before);
        }
    }

    fn materialize(&mut self, base: &mut Vec<CanonicalMessage>) {
        if !self.inserts.is_empty() {
            base.reserve_exact(self.len());
            base.extend(
                self.inserts
                    .iter_mut()
                    .map(|entry| entry.row.take().unwrap()),
            );
            interleave(base, 0, &self.inserts, false);
        }
    }

    pub(super) fn with_messages<T>(
        &mut self,
        base: &mut Vec<CanonicalMessage>,
        use_messages: impl FnOnce(&mut Vec<CanonicalMessage>) -> T,
    ) -> T {
        if self.inserts.is_empty() {
            return use_messages(base);
        }
        self.materialize(base);
        let loan = ProjectionLoan {
            base,
            inserts: &mut self.inserts,
        };
        use_messages(loan.base)
    }
}

// The last `inserts.len()` rows are the additions, already in order. A
// contiguous group (the usual context prefix) takes a single rotation.
// Split scattered recovery markers in half rather than shifting a whole
// suffix per marker or allocating a second history-sized scratch vector.
fn interleave(rows: &mut [CanonicalMessage], offset: usize, inserts: &[Insertion], undo: bool) {
    let first = inserts[0].before;
    if first == inserts.last().unwrap().before {
        if undo {
            rows[first - offset..].rotate_left(inserts.len());
        } else {
            rows[first - offset..].rotate_right(inserts.len());
        }
        return;
    }
    let (left, right) = inserts.split_at(inserts.len() / 2);
    let mid = right[0].before;
    let end = rows.len() - right.len();
    if !undo {
        rows[mid - offset..end].rotate_right(left.len());
    }
    let (prefix, suffix) = rows.split_at_mut(mid - offset + left.len());
    interleave(prefix, offset, left, undo);
    interleave(suffix, mid, right, undo);
    if undo {
        rows[mid - offset..end].rotate_left(left.len());
    }
}

struct ProjectionLoan<'a> {
    base: &'a mut Vec<CanonicalMessage>,
    inserts: &'a mut [Insertion],
}

impl Drop for ProjectionLoan<'_> {
    fn drop(&mut self) {
        // Remove exactly the positions loaned, never classify input or ACK
        // rows by their scope. Even an empty private draft must stay private.
        interleave(self.base, 0, self.inserts, true);
        let start = self.base.len() - self.inserts.len();
        for (slot, row) in self.inserts.iter_mut().zip(self.base.drain(start..)) {
            slot.row = Some(row);
        }
    }
}

impl TurnScaffold {
    pub(crate) fn recover(
        &mut self,
        interruptions: &[proteus_contracts::contracts::WorkflowHistoryInterruption],
    ) {
        // Markers have no tool parts. Compute both sets of gaps on the same
        // base, with synthetic results before interruption markers on ties.
        let mut rows = crate::history::missing_tool_outputs(&self.persistent_messages);
        let markers =
            crate::codex_recovery::interruption_markers(&self.persistent_messages, interruptions);
        if rows.is_empty() {
            rows = markers;
        } else if !markers.is_empty() {
            rows.extend(markers);
            rows.sort_by_key(|(index, _)| *index);
        }
        self.model_delta.inserts = rows
            .into_iter()
            .map(|(before, row)| Insertion {
                before,
                row: Some(row),
            })
            .collect();
    }

    pub(crate) fn model_len(&self) -> usize {
        self.persistent_messages.len() + self.model_delta.len()
    }

    pub(crate) fn model_token_estimate(&self) -> u32 {
        // The byte sum is independent of order. Round only once, as before.
        let extras = self
            .model_delta
            .inserts
            .iter()
            .map(|entry| entry.row.as_ref().unwrap());
        crate::token_accounting::estimate_rows(
            self.persistent_messages.iter().chain(extras),
            self.model_len(),
        )
    }

    pub(crate) fn with_model<T>(&mut self, f: impl FnOnce(&mut Vec<CanonicalMessage>) -> T) -> T {
        self.model_delta
            .with_messages(&mut self.persistent_messages, f)
    }

    pub(crate) fn append_private(&mut self, messages: impl IntoIterator<Item = CanonicalMessage>) {
        self.insert_model_rows(self.model_len(), messages);
    }

    pub(crate) fn insert_model_rows(
        &mut self,
        position: usize,
        messages: impl IntoIterator<Item = CanonicalMessage>,
    ) {
        assert!(position <= self.model_len());
        self.model_delta.insert(position, messages);
    }

    #[cfg(test)]
    pub(crate) fn model_snapshot(&mut self) -> Vec<CanonicalMessage> {
        self.with_model(|rows| rows.clone())
    }
}
