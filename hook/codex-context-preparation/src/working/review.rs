//! Review only, never an edit. Based on the payback and newest-first batch
//! selection in Kiwunaka/codex-context-manager 6133fb8, planner.py:383–440.
//! The 20:1 rate is a labelled example, not a provider price or a cache TTL.
use super::*;
use proteus_contracts::domain::MessageId;
use std::collections::HashMap;

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Review {
    blocks: usize,
    saved_tokens: u32,
    replay_tokens: u32,
    payback_requests_at_20x: u64,
    cold_requests_at_20x: u64,
}

fn payback(replay: u32, saved: u32) -> u64 {
    (19 * u64::from(replay)).div_ceil(u64::from(saved)).max(1)
}

struct VisiblePositions<'a> {
    visible: &'a [CanonicalMessage],
    positions: HashMap<MessageId, usize>,
    tail_only: bool,
}

impl<'a> VisiblePositions<'a> {
    fn new(visible: &'a [CanonicalMessage], first: MessageId, last: MessageId) -> Self {
        const RECENT: usize = 256;
        // Review works newest-first. Before allocating a tail map, verify
        // that it answers the first pair; start directly with the full map
        // for an older or absent endpoint.
        let start = if visible.len() >= 8_192 {
            let start = visible.len() - RECENT;
            let (mut first_seen, mut last_seen) = (false, false);
            if visible[start..].iter().rev().any(|message| {
                first_seen |= message.id == first;
                last_seen |= message.id == last;
                first_seen && last_seen
            }) {
                start
            } else {
                0
            }
        } else {
            0
        };
        Self {
            visible,
            positions: Self::index(visible, start),
            tail_only: start != 0,
        }
    }

    fn index(visible: &[CanonicalMessage], start: usize) -> HashMap<MessageId, usize> {
        visible[start..]
            .iter()
            .enumerate()
            .map(|(i, message)| (message.id, start + i))
            .collect()
    }

    fn find(&mut self, first: MessageId, last: MessageId) -> Option<(usize, usize)> {
        let lookup =
            |index: &HashMap<MessageId, usize>| Some((*index.get(&first)?, *index.get(&last)?));
        // Both maps keep the last occurrence of an ID. If it occurs in the
        // tail, no earlier row could have supplied a different answer.
        let found = lookup(&self.positions);
        if found.is_some() || !self.tail_only {
            return found;
        }
        // Release the small map before indexing the complete projection.
        drop(std::mem::take(&mut self.positions));
        self.positions = Self::index(self.visible, 0);
        self.tail_only = false;
        lookup(&self.positions)
    }
}

// Measure the suffix of the actual projection: hidden pages cost nothing,
// retained user turns, non-removable calls and step meters do cost tokens.
pub(super) fn select(
    plan: &mut excerpts::Plan,
    original: &[CanonicalMessage],
    blocks: &[Block],
    visible: &[CanonicalMessage],
    estimate: impl Fn(&[CanonicalMessage]) -> u32,
    budget: &advice::Advice,
    target: u32,
) -> Option<Review> {
    if plan.eligible.is_empty() || budget.projected < target {
        return None;
    }
    let goal = budget.batch.max((target / 2).min(50_000));
    let mut positions = None;
    let mut saved = 0u32;
    let mut batch = HashSet::new();
    for block in blocks
        .iter()
        .rev()
        .filter(|b| plan.eligible.contains(&b.range.start))
    {
        let first = original[block.range.start].id;
        let last = original[block.range.end - 1].id;
        let (start, end) = positions
            .get_or_insert_with(|| VisiblePositions::new(visible, first, last))
            .find(first, last)?;
        let group = visible.get(start..=end)?;
        if group.len() != block.range.len() {
            continue;
        }
        saved = saved.saturating_add(estimate(group));
        batch.insert(block.range.start);
        if saved >= goal {
            let replay = estimate(&visible[start..]).saturating_sub(saved);
            let cold = budget.projected.saturating_sub(saved).max(replay);
            plan.review = batch;
            return Some(Review {
                blocks: plan.review.len(),
                saved_tokens: saved,
                replay_tokens: replay,
                payback_requests_at_20x: payback(replay, saved),
                cold_requests_at_20x: payback(cold, saved),
            });
        }
    }
    None
}

impl Review {
    pub(super) fn reminder(&self) -> String {
        format!(
            "Working budget: one option is {} reviewCandidate reads in index.jsonl (~{} tokens). At 20:1 input/cache cost these need ~{} more requests (~{} if cold) to pay back. You can choose other settled blocks instead. Preserve evidence; skip if finishing.",
            self.blocks, self.saved_tokens, self.payback_requests_at_20x, self.cold_requests_at_20x
        )
    }
}

#[test]
fn reference_payback_rounds_up_without_overflow() {
    assert_eq!(payback(100_000, 50_000), 38);
    assert_eq!(payback(150_000, 20_000), 143);
    assert_eq!(payback(0, 10), 1);
    assert_eq!(payback(u32::MAX, 1), 19 * u64::from(u32::MAX));
}

#[test]
fn visible_positions_preserve_the_last_occurrence_and_promote_once() {
    use proteus_contracts::domain::new_message_id;

    let first = CanonicalMessage::text(MessageRole::User, "earliest");
    let near = CanonicalMessage::text(MessageRole::Assistant, "settled");
    let mut rows = vec![first.clone(); 8_192];
    // Both IDs can appear more than once. The last occurrence wins even
    // if the older occurrence was outside the indexed tail.
    rows[1] = near.clone();
    rows[100] = CanonicalMessage::text(MessageRole::Tool, "old result");
    rows[8_000] = near.clone();
    rows[8_191] = near.clone();
    let old = rows[100].id;
    let mut positions = VisiblePositions::new(&rows, first.id, near.id);
    assert!(positions.tail_only);
    assert_eq!(positions.find(first.id, near.id), Some((8_190, 8_191)));
    assert!(positions.tail_only);
    assert_eq!(positions.find(old, near.id), Some((100, 8_191)));
    assert!(!positions.tail_only);
    assert_eq!(positions.find(new_message_id(), near.id), None);
    assert_eq!(positions.find(near.id, first.id), Some((8_191, 8_190)));
    let mut direct = VisiblePositions::new(&rows, old, near.id);
    assert!(!direct.tail_only);
    assert_eq!(direct.find(old, near.id), Some((100, 8_191)));
}
