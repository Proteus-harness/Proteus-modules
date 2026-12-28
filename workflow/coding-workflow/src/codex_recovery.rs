use proteus_contracts::{
    contracts::WorkflowHistoryInterruption,
    domain::TurnId,
    model_standard::{CanonicalMessage, MessageRole, PartProvenance, PartScope},
};

const INTERRUPTED_GUIDANCE: &str = "The user interrupted the previous turn on purpose. Any running unified exec processes may still be running in the background. If any tools/commands were aborted, they may have partially executed.";

/// Pinned Codex context/turn_aborted.rs. Core supplies only the cancellation
/// identity and history anchor; this workflow owns the prompt representation.
pub(crate) fn interruption_markers(
    messages: &[CanonicalMessage],
    interruptions: &[WorkflowHistoryInterruption],
) -> Vec<(usize, CanonicalMessage)> {
    if interruptions.is_empty() {
        return Vec::new();
    }
    if let [interruption] = interruptions {
        let mut positions = messages.iter().enumerate();
        let Some((index, first)) = positions.find(|(_, message)| {
            message.id == interruption.turn_id || message.id == interruption.after_message_id
        }) else {
            // A replacement/compaction has removed this conversation boundary.
            return Vec::new();
        };
        // An existing marker takes precedence even if it follows the anchor.
        // Everything preceding the matched anchor was already checked.
        if first.id == interruption.turn_id
            || positions.any(|(_, message)| message.id == interruption.turn_id)
        {
            return Vec::new();
        }
        return vec![(index + 1, marker(interruption.turn_id))];
    }
    insert_many(messages, interruptions)
}

fn marker(id: TurnId) -> CanonicalMessage {
    let mut marker = CanonicalMessage::text(
        MessageRole::User,
        format!("<turn_aborted>\n{INTERRUPTED_GUIDANCE}\n</turn_aborted>"),
    );
    marker.id = id;
    marker.parts[0].part_id = id;
    marker.parts[0].provenance = PartProvenance::Runtime;
    marker.parts[0].scope = PartScope::Request;
    marker
}

#[cfg(test)]
std::thread_local! {
    static RECOVERY_ROWS_VISITED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static EMISSION_ANCHORS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn insert_many(
    messages: &[CanonicalMessage],
    interruptions: &[WorkflowHistoryInterruption],
) -> Vec<(usize, CanonicalMessage)> {
    // Only track IDs named in the interruption log. A new marker may anchor
    // a later interruption, but cannot retroactively anchor an earlier one.
    #[derive(Default)]
    struct Anchor {
        present: bool,
        is_marker: bool,
        children: Vec<TurnId>,
    }
    let mut anchors = std::collections::HashMap::new();
    let mut missing_markers = 0;
    for fact in interruptions {
        let marker = anchors.entry(fact.turn_id).or_insert_with(Anchor::default);
        if !marker.is_marker {
            marker.is_marker = true;
            missing_markers += 1;
        }
        anchors
            .entry(fact.after_message_id)
            .or_insert_with(Anchor::default);
    }
    // Remember the first canonical position of only the relevant IDs.
    // Emission can then skip unrelated history and keeps first-duplicate order.
    let mut canonical = Vec::new();
    let mut rows = messages.iter().enumerate().inspect(|_| {
        #[cfg(test)]
        RECOVERY_ROWS_VISITED.update(|count| count + 1);
    });
    let mut remember = |(position, row): (usize, &CanonicalMessage)| {
        if let Some(anchor) = anchors.get_mut(&row.id)
            && !anchor.present
        {
            anchor.present = true;
            if anchor.is_marker {
                missing_markers -= 1;
                // Every interruption already has its marker. Missing anchors
                // and remaining history cannot change the empty result.
                if missing_markers == 0 {
                    return true;
                }
            }
            canonical.push((position, row.id));
        }
        false
    };
    let all_present = if messages.len() >= 4_096 && interruptions.len() <= 32 {
        const EARLY_ROWS: usize = 64;
        // Warm sessions may already contain all markers near the front.
        // Leave their early exit intact before building a sparse filter.
        if rows.by_ref().take(EARLY_ROWS).any(&mut remember) {
            return Vec::new();
        }
        if let Some(mask) = sparse_anchor_bytes(&messages[EARLY_ROWS..], interruptions) {
            rows.filter(|(_, row)| mask.contains(&row.id)).any(remember)
        } else {
            rows.any(remember)
        }
    } else {
        rows.any(remember)
    };
    if all_present {
        return Vec::new();
    }
    let mut added = 0;
    for fact in interruptions {
        if anchors[&fact.after_message_id].present && !anchors[&fact.turn_id].present {
            anchors.get_mut(&fact.turn_id).unwrap().present = true;
            anchors
                .get_mut(&fact.after_message_id)
                .unwrap()
                .children
                .push(fact.turn_id);
            added += 1;
        }
    }
    if added == 0 {
        return Vec::new();
    }
    // Each marker is inserted immediately after its anchor. A stack emits
    // siblings newest first and also handles chains without recursion.
    let mut inserts = Vec::with_capacity(added);
    let mut pending = Vec::new();
    for (index, id) in canonical {
        #[cfg(test)]
        EMISSION_ANCHORS.with(|count| count.set(count.get() + 1));
        // A canonical anchor could not have been created as a synthetic child.
        let anchor = anchors.remove(&id).unwrap();
        pending.extend(anchor.children);
        while let Some(id) = pending.pop() {
            inserts.push((index + 1, marker(id)));
            pending.extend(anchors.remove(&id).unwrap().children);
        }
        if inserts.len() == added {
            break;
        }
    }
    inserts
}

// This is only a negative filter for nominated IDs; every positive
// still goes through the original full equality lookup.
#[derive(Default)]
struct AnchorBytes([u64; 4]);

impl AnchorBytes {
    fn lane(id: &TurnId) -> (usize, u64) {
        let byte = id.as_bytes()[15] as usize;
        (byte >> 6, 1 << (byte & 63))
    }

    fn insert(&mut self, id: &TurnId) {
        let (word, bit) = Self::lane(id);
        self.0[word] |= bit;
    }

    fn contains(&self, id: &TurnId) -> bool {
        let (word, bit) = Self::lane(id);
        self.0[word] & bit != 0
    }
}

fn sparse_anchor_bytes(
    rows: &[CanonicalMessage],
    interruptions: &[WorkflowHistoryInterruption],
) -> Option<AnchorBytes> {
    let mut mask = AnchorBytes::default();
    for fact in interruptions {
        mask.insert(&fact.turn_id);
        mask.insert(&fact.after_message_id);
    }
    // Imported IDs can share the same final byte. If the cheap test
    // does not reject most of a small sample, leave the original scan alone.
    let possible = rows
        .iter()
        .step_by(rows.len().div_ceil(32))
        .filter(|row| mask.contains(&row.id))
        .take(8)
        .count();
    (possible < 8).then_some(mask)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proteus_contracts::domain::new_turn_id;

    fn prepare_interrupted_turns(
        messages: &mut Vec<CanonicalMessage>,
        facts: &[WorkflowHistoryInterruption],
    ) {
        for (index, row) in interruption_markers(messages, facts).into_iter().rev() {
            messages.insert(index, row);
        }
    }

    #[test]
    fn interruption_marker_has_stable_identity_and_requires_retained_anchor() {
        let anchor = CanonicalMessage::text(MessageRole::Assistant, "partial progress");
        let current = CanonicalMessage::text(MessageRole::User, "continue");
        let fact = WorkflowHistoryInterruption {
            turn_id: new_turn_id(),
            after_message_id: anchor.id,
        };
        let mut messages = vec![anchor.clone(), current.clone()];
        prepare_interrupted_turns(&mut messages, &[fact]);
        prepare_interrupted_turns(&mut messages, &[fact]);
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[1].id, fact.turn_id);
        assert_eq!(messages[1].role, MessageRole::User);
        assert_eq!(messages[1].parts[0].scope, PartScope::Request);
        assert_eq!(messages[1].parts[0].part_id, fact.turn_id);
        assert_eq!(messages[2], current);

        let mut replayed = vec![anchor, current.clone()];
        prepare_interrupted_turns(&mut replayed, &[fact]);
        assert_eq!(
            replayed, messages,
            "cold/replay marker identity must be stable"
        );

        let mut compacted = vec![current.clone()];
        prepare_interrupted_turns(&mut compacted, &[fact]);
        assert_eq!(compacted, vec![current]);
    }

    #[test]
    fn existing_late_marker_wins_and_new_markers_can_anchor_later_interruptions() {
        let anchor = CanonicalMessage::text(MessageRole::Assistant, "partial progress");
        let current = CanonicalMessage::text(MessageRole::User, "continue");
        let late = CanonicalMessage::text(MessageRole::User, "already supplied");
        let existing = WorkflowHistoryInterruption {
            turn_id: late.id,
            after_message_id: anchor.id,
        };
        let first = WorkflowHistoryInterruption {
            turn_id: new_turn_id(),
            after_message_id: anchor.id,
        };
        let second = WorkflowHistoryInterruption {
            turn_id: new_turn_id(),
            after_message_id: first.turn_id,
        };
        let mut messages = vec![
            anchor.clone(),
            anchor.clone(),
            current.clone(),
            late.clone(),
        ];
        prepare_interrupted_turns(&mut messages, &[existing, first, second]);
        assert_eq!(messages[0], anchor);
        assert_eq!(messages[1].id, first.turn_id);
        assert_eq!(messages[2].id, second.turn_id);
        assert_eq!(messages[3..], [anchor, current, late]);
    }

    #[test]
    fn batched_markers_match_sequential_replay_with_repeated_and_late_anchors() {
        let mut original: Vec<_> = (0..10)
            .map(|_| CanonicalMessage::text(MessageRole::User, "a"))
            .collect();
        original.push(original[0].clone());
        let ids: Vec<_> = original
            .iter()
            .map(|row| row.id)
            .chain((0..20).map(|_| new_turn_id()))
            .collect();
        let facts: Vec<_> = [
            (11, 0),
            (12, 11),
            (13, 12),
            (14, 0),
            (15, 7),
            (16, 19),
            (17, 7),
            (19, 17),
            (13, 6),
            (1, 4),
            (20, 14),
            (21, 0),
            (22, 8),
            (23, 10),
        ]
        .into_iter()
        .map(|(turn, anchor)| WorkflowHistoryInterruption {
            turn_id: ids[turn],
            after_message_id: ids[anchor],
        })
        .collect();
        let mut expected = original.clone();
        for fact in &facts {
            prepare_interrupted_turns(&mut expected, std::slice::from_ref(fact));
        }
        prepare_interrupted_turns(&mut original, &facts);
        assert_eq!(original, expected);
        prepare_interrupted_turns(&mut original, &facts);
        prepare_interrupted_turns(&mut expected, &facts[..4]);
        for fact in &facts[4..] {
            prepare_interrupted_turns(&mut expected, std::slice::from_ref(fact));
        }
        assert_eq!(original, expected);
    }

    #[test]
    fn sparse_markers_emit_from_recorded_roots_in_conversation_order() {
        let mut messages: Vec<_> = (0..12_000)
            .map(|_| CanonicalMessage::text(MessageRole::Assistant, "old"))
            .collect();
        let first_root = messages[11_996].id;
        let last_root = messages[11_999].id;
        messages[11_998].id = first_root;
        let last = WorkflowHistoryInterruption {
            turn_id: new_turn_id(),
            after_message_id: last_root,
        };
        let earlier = WorkflowHistoryInterruption {
            turn_id: new_turn_id(),
            after_message_id: first_root,
        };
        let later = WorkflowHistoryInterruption {
            turn_id: new_turn_id(),
            after_message_id: first_root,
        };
        let child = WorkflowHistoryInterruption {
            turn_id: new_turn_id(),
            after_message_id: later.turn_id,
        };
        EMISSION_ANCHORS.with(|count| count.set(0));
        let inserts = interruption_markers(&messages, &[last, earlier, later, child]);
        assert_eq!(
            inserts
                .iter()
                .map(|(gap, row)| (*gap, row.id))
                .collect::<Vec<_>>(),
            [
                (11_997, later.turn_id),
                (11_997, child.turn_id),
                (11_997, earlier.turn_id),
                (12_000, last.turn_id)
            ]
        );
        EMISSION_ANCHORS.with(|count| assert_eq!(count.get(), 2));
    }

    #[test]
    fn sparse_anchor_filter_preserves_exact_missing_and_colliding_ids() {
        for clustered in [false, true] {
            let id = |i: u128| TurnId::from_u128((i << 8) | if clustered { 1 } else { i & 255 });
            let mut messages: Vec<_> = (0..5_000)
                .map(|i| {
                    let mut row = CanonicalMessage::text(MessageRole::Assistant, "fixture");
                    row.id = id(i + 1);
                    row
                })
                .collect();
            messages[4_899].id = messages[4_800].id;
            let facts = [
                WorkflowHistoryInterruption {
                    turn_id: id(15_000),
                    after_message_id: messages[4_800].id,
                },
                WorkflowHistoryInterruption {
                    turn_id: id(15_001),
                    after_message_id: id(15_000),
                },
                WorkflowHistoryInterruption {
                    turn_id: id(15_002),
                    after_message_id: id(40_000),
                },
                WorkflowHistoryInterruption {
                    turn_id: messages[4_999].id,
                    after_message_id: messages[4_800].id,
                },
            ];
            assert_eq!(sparse_anchor_bytes(&messages, &facts).is_some(), !clustered);
            let mut expected = messages.clone();
            for fact in &facts {
                prepare_interrupted_turns(&mut expected, std::slice::from_ref(fact));
            }
            prepare_interrupted_turns(&mut messages, &facts);
            assert_eq!(messages, expected);
        }
    }

    #[test]
    fn warm_interruptions_stop_when_all_distinct_markers_are_present() {
        let messages: Vec<_> = (0..50_000)
            .map(|_| CanonicalMessage::text(MessageRole::Assistant, "a"))
            .collect();
        // Projected or compacted history may no longer carry an anchor.
        let anchor = new_turn_id();
        let first = WorkflowHistoryInterruption {
            turn_id: messages[0].id,
            after_message_id: anchor,
        };
        let second = WorkflowHistoryInterruption {
            turn_id: messages[1].id,
            after_message_id: first.turn_id,
        };
        RECOVERY_ROWS_VISITED.set(0);
        assert!(
            interruption_markers(
                &messages,
                &[
                    WorkflowHistoryInterruption {
                        turn_id: first.turn_id,
                        after_message_id: anchor
                    },
                    first,
                    second
                ]
            )
            .is_empty()
        );
        assert_eq!(RECOVERY_ROWS_VISITED.get(), 2);
    }
}
