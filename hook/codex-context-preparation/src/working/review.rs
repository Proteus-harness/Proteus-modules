//! Review only, never an edit. Based on the payback and newest-first batch
//! selection in Kiwunaka/codex-context-manager 6133fb8, planner.py:383–440.
//! The 20:1 rate is a labelled example, not a provider price or a cache TTL.
use super::*;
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
    let positions: HashMap<_, _> = visible.iter().enumerate().map(|(i, m)| (m.id, i)).collect();
    let mut saved = 0u32;
    let mut batch = HashSet::new();
    for block in blocks
        .iter()
        .rev()
        .filter(|b| plan.eligible.contains(&b.range.start))
    {
        let start = *positions.get(&original[block.range.start].id)?;
        let end = *positions.get(&original[block.range.end - 1].id)?;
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
            "Working budget: review the {} reviewCandidate reads in index.jsonl only if settled. One batch saves ~{} tokens; at 20:1 input/cache cost it needs ~{} more requests (~{} if cold) to pay back. Skip if finishing sooner. Leave notes unchanged; preserve evidence.",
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
