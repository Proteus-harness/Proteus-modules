//! The accepted vector is also the model request buffer. Only insertions
//! (context, recovery and private drafts) need independent storage.
use super::*;
use crate::history::is_request_only;

#[cfg(test)]
std::thread_local! {
    pub(crate) static MODEL_MATERIALIZATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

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

    fn insertion_slot(&self, position: usize) -> usize {
        // Each previous insertion adds its index to the same accepted gap.
        // Model coordinates therefore increase even across equal gaps.
        let mut first = 0;
        let mut end = self.inserts.len();
        while first < end {
            let mid = first + (end - first) / 2;
            if self.inserts[mid].before + mid < position {
                first = mid + 1;
            } else {
                end = mid;
            }
        }
        first
    }

    pub(super) fn insert(
        &mut self,
        position: usize,
        rows: impl IntoIterator<Item = CanonicalMessage>,
    ) {
        // The public position is in model coordinates, including prior insertions.
        let at = self.insertion_slot(position);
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
        let mut positions = AckPositions::new(accepted);
        let mut next = 0;
        let mut position = accepted.len();
        for entry in &mut self.inserts {
            if next <= entry.before {
                next = entry.before;
                position = loop {
                    let Some(suffix) = previous.get(next..).filter(|rows| !rows.is_empty()) else {
                        break accepted.len();
                    };
                    next += 1;
                    if let Some(position) = positions.find(suffix) {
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
            #[cfg(test)]
            MODEL_MATERIALIZATIONS.with(|count| count.set(count.get() + 1));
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

// Short prefix scans are cheaper than indexing a long ACK. Keep a bound on
// how much searching can happen before indexing makes more sense.
struct AckPositions<'a> {
    accepted: &'a [CanonicalMessage],
    scan_budget: usize,
    index: Option<std::collections::HashMap<MessageId, usize>>,
}

impl<'a> AckPositions<'a> {
    fn new(accepted: &'a [CanonicalMessage]) -> Self {
        Self {
            accepted,
            scan_budget: accepted.len().saturating_mul(4),
            index: None,
        }
    }

    fn find(&mut self, old_suffix: &[CanonicalMessage]) -> Option<usize> {
        let id = old_suffix.first()?.id;
        if self.index.is_none() {
            let scan = self.scan_budget.min(self.accepted.len());
            if let Some(position) = current_user_index(&self.accepted[..scan], id) {
                self.scan_budget -= position + 1;
                return Some(position);
            }
            self.scan_budget -= scan;
            if scan == self.accepted.len() {
                return None;
            }
        }
        let positions = self.index.get_or_insert_with(|| {
            // Rebase only moves forward through the old rows. When only a
            // short suffix can be queried now, index those IDs instead of
            // allocating a full ACK-sized table for a handful of late gaps.
            if old_suffix.len() <= self.accepted.len() / 8 {
                let mut positions = std::collections::HashMap::with_capacity(old_suffix.len());
                for row in old_suffix {
                    positions.insert(row.id, usize::MAX);
                }
                let mut unmatched = positions.len();
                // Scan from the front: repeated ACK IDs still use their
                // first occurrence even if the old gap was near the end.
                for (i, row) in self.accepted.iter().enumerate() {
                    if let Some(slot) = positions.get_mut(&row.id)
                        && *slot == usize::MAX
                    {
                        *slot = i;
                        unmatched -= 1;
                        if unmatched == 0 {
                            break;
                        }
                    }
                }
                positions
            } else {
                let mut positions = std::collections::HashMap::with_capacity(self.accepted.len());
                for (i, row) in self.accepted.iter().enumerate() {
                    positions.entry(row.id).or_insert(i);
                }
                positions
            }
        });
        positions.get(&id).copied().filter(|&i| i != usize::MAX)
    }
}

#[test]
fn rebasing_prefix_groups_does_not_index_a_large_unchanged_ack() {
    use proteus_contracts::model_standard::PartScope;
    let mut accepted: Vec<_> = (0..12_000)
        .map(|i| CanonicalMessage::text(MessageRole::User, format!("accepted {i}")))
        .collect();
    let anchors: Vec<_> = (0..32).map(|i| accepted[i * 2].id).collect();
    let mut positions = AckPositions::new(&accepted);
    for (i, &id) in anchors.iter().enumerate() {
        assert_eq!(positions.find(&accepted[i * 2..]), Some(i * 2));
        assert_eq!(id, accepted[i * 2].id);
    }
    assert!(
        positions.index.is_none(),
        "indexed {} ACK rows for short prefix hits",
        accepted.len()
    );
    // The same lookup must still fall back after exhausting its scan budget.
    positions.scan_budget = 1;
    assert_eq!(positions.find(&accepted[62..]), Some(62));
    assert!(positions.index.is_some());
    assert_eq!(positions.find(&accepted), Some(0));

    let mut previous = accepted.clone();
    for (i, _) in anchors.iter().enumerate().rev() {
        let mut context = CanonicalMessage::text(MessageRole::User, "request context");
        context.parts[0].scope = PartScope::Request;
        previous.insert(i * 2, context);
    }
    let mut delta = ModelDelta::split(&mut previous);
    delta.rebase(&mut previous, &accepted);
    delta.with_messages(&mut accepted, |rows| {
        for (i, &id) in anchors.iter().enumerate() {
            assert!(is_request_only(&rows[3 * i]));
            assert_eq!(rows[3 * i + 1].id, id);
        }
    });
}

#[test]
fn late_rebase_indexes_only_possible_anchors_and_keeps_first_ack_occurrences() {
    use proteus_contracts::model_standard::PartScope;
    let mut accepted: Vec<_> = (0..12_000)
        .map(|i| CanonicalMessage::text(MessageRole::User, format!("accepted {i}")))
        .collect();
    let mut previous = accepted.clone();
    let start = previous.len() - 24;
    // A removed row falls through, a moved row follows its ID, and a
    // duplicate in the ACK uses its first location rather than the tail.
    accepted[start + 14].id = accepted[10].id;
    accepted[8].id = previous[start + 15].id;
    accepted.swap(start + 16, start + 21);

    let mut positions = AckPositions::new(&accepted);
    positions.scan_budget = 1;
    assert_eq!(positions.find(&previous[start + 14..]), None);
    assert_eq!(positions.find(&previous[start + 15..]), Some(8));
    assert_eq!(positions.find(&previous[start + 16..]), Some(start + 21));
    assert_eq!(positions.index.as_ref().unwrap().len(), 10);

    let mut delta = ModelDelta::default();
    let gaps = [
        start,
        start + 2,
        start + 4,
        start + 6,
        start + 8,
        start + 14,
        start + 15,
        start + 16,
        start + 23,
        previous.len(),
    ];
    let mut expected = Vec::new();
    for (ordinal, gap) in gaps.into_iter().enumerate() {
        let mut item = CanonicalMessage::text(MessageRole::User, format!("private {ordinal}"));
        item.parts[0].scope = PartScope::Request;
        expected.push((
            previous[gap..]
                .iter()
                .find_map(|row| current_user_index(&accepted, row.id))
                .unwrap_or(accepted.len()),
            item.id,
        ));
        delta.insert(gap + ordinal, [item]);
    }
    expected.sort_by_key(|&(gap, _)| gap);
    delta.rebase(&mut previous, &accepted);
    let actual: Vec<_> = delta
        .inserts
        .iter()
        .map(|entry| (entry.before, entry.row.as_ref().unwrap().id))
        .collect();
    assert_eq!(actual, expected);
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

    /// Read the current model suffix from newest to oldest without lending or
    /// rotating accepted history. Equal-gap insertions unwind in reverse order.
    pub(crate) fn model_suffix_rev(&self, start: usize) -> impl Iterator<Item = &CanonicalMessage> {
        let len = self.model_len();
        assert!(start <= len);
        let mut base = self.persistent_messages.len();
        let mut extras = self.model_delta.inserts.iter().rev().peekable();
        std::iter::from_fn(move || {
            if extras.peek().is_some_and(|entry| entry.before == base) {
                return Some(extras.next().unwrap().row.as_ref().unwrap());
            }
            base = base.checked_sub(1)?;
            self.persistent_messages.get(base)
        })
        .take(len - start)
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
