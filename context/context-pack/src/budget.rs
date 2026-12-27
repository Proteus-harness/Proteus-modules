use proteus_contracts::domain::ContextChunk;
use std::cmp::Ordering;

#[cfg(test)]
thread_local! {
    static RANK_COMPARISONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Admit only evidence that could fit the complete budget in isolation.
pub(super) struct ContextCandidates {
    pub(super) chunks: Vec<ContextChunk>,
    max_bytes: usize,
}

impl ContextCandidates {
    pub(super) fn new(max_bytes: usize) -> Self {
        Self {
            chunks: Vec::new(),
            max_bytes,
        }
    }

    pub(super) fn push(&mut self, chunk: ContextChunk) {
        if chunk.content.len() <= self.max_bytes || is_project_instruction(&chunk) {
            self.chunks.push(chunk);
        }
    }

    pub(super) fn extend(&mut self, chunks: impl IntoIterator<Item = ContextChunk>) {
        // Release oversized provider payloads before polling another provider.
        // Required instructions must reach finish even when they cannot fit.
        for chunk in chunks {
            self.push(chunk);
        }
    }

    pub(super) fn finish(self) -> anyhow::Result<(Vec<ContextChunk>, u32)> {
        apply_byte_budget(self.chunks, self.max_bytes)
    }
}

fn is_project_instruction(chunk: &ContextChunk) -> bool {
    chunk.metadata["provider"] == "project_instructions"
}

/// Project rules are admitted before scored evidence, in root-to-cwd order.
/// Their source-file limit is applied by the loader; this aggregate limit must
/// not silently remove a loaded rules file or split its shaped wrapper.
pub(super) fn apply_byte_budget(
    mut chunks: Vec<ContextChunk>,
    max_context_bytes: usize,
) -> anyhow::Result<(Vec<ContextChunk>, u32)> {
    // Ranking only affects admission when a whole chunk must be dropped.
    if let Some((_, estimate)) = chunks.iter().try_fold(
        (max_context_bytes, 0usize),
        |(remaining, estimate), chunk| {
            let bytes = chunk.content.len();
            Some((
                remaining.checked_sub(bytes)?,
                estimate + super::chunk_token_estimate(bytes),
            ))
        },
    ) {
        return Ok((chunks, estimate as u32));
    }

    // Keep the original vector as the sole owner of the payload. Rank only
    // its indices, then compact it in provider order.
    let mut selected = vec![false; chunks.len()];
    let mut used = 0usize;
    let mut estimate = 0usize;
    let mut has_unordered_score = false;
    for (index, chunk) in chunks.iter().enumerate() {
        if is_project_instruction(chunk) {
            used = used
                .checked_add(chunk.content.len())
                .ok_or_else(|| anyhow::anyhow!("project instruction byte count overflow"))?;
            anyhow::ensure!(
                used <= max_context_bytes,
                "max_context_bytes ({max_context_bytes}) cannot fit loaded project instructions ({used} bytes)"
            );
            estimate += super::chunk_token_estimate(chunk.content.len());
            selected[index] = true;
        } else {
            has_unordered_score |= chunk.score.is_some_and(f32::is_nan);
        }
    }
    // Drop impossible ranking candidates once the mandatory byte count is
    // known. Preserve the legacy comparator input for unordered scores.
    let largest_optional = if has_unordered_score {
        usize::MAX
    } else {
        max_context_bytes - used
    };
    // Skipping an individually impossible chunk can leave enough room for
    // every other candidate. Scores cannot affect admission in that case.
    if !has_unordered_score
        && let Some((_, estimate)) = chunks.iter().zip(&selected).try_fold(
            (largest_optional, estimate),
            |(left, estimate), (chunk, selected)| {
                let bytes = chunk.content.len();
                if *selected || bytes > largest_optional {
                    Some((left, estimate))
                } else {
                    Some((
                        left.checked_sub(bytes)?,
                        estimate + super::chunk_token_estimate(bytes),
                    ))
                }
            },
        )
    {
        let mut required = selected.into_iter();
        chunks.retain(|chunk| {
            required.next() == Some(true) || chunk.content.len() <= largest_optional
        });
        chunks.shrink_to_fit();
        return Ok((chunks, estimate as u32));
    }
    estimate += admit_optional_chunks(
        &chunks,
        &mut selected,
        largest_optional,
        max_context_bytes - used,
        has_unordered_score,
    );
    let mut selected = selected.into_iter();
    chunks.retain(|_| selected.next() == Some(true));
    // A heavily filtered vector must not retain all its original slots.
    chunks.shrink_to_fit();
    Ok((chunks, estimate as u32))
}

fn optional_chunk_indices(
    chunks: &[ContextChunk],
    selected: &[bool],
    largest_optional: usize,
) -> Vec<usize> {
    selected
        .iter()
        .zip(chunks)
        .enumerate()
        .filter_map(|(index, (&selected, chunk))| {
            (!selected && chunk.content.len() <= largest_optional).then_some(index)
        })
        .collect()
}

fn rank_order(chunks: &[ContextChunk], left: usize, right: usize) -> Ordering {
    #[cfg(test)]
    RANK_COMPARISONS.with(|count| count.set(count.get() + 1));
    chunks[right]
        .score
        .unwrap_or(0.0)
        .partial_cmp(&chunks[left].score.unwrap_or(0.0))
        .unwrap_or(Ordering::Equal)
        .then_with(|| left.cmp(&right))
}

fn admit_optional_chunks(
    chunks: &[ContextChunk],
    selected: &mut [bool],
    largest_optional: usize,
    mut remaining: usize,
    has_unordered_score: bool,
) -> usize {
    let mut ranked = optional_chunk_indices(chunks, selected, largest_optional);
    let cmp = |&left: &usize, &right: &usize| rank_order(chunks, left, right);
    if !has_unordered_score && ranked.len() >= 256 {
        let cutoff = remaining / ranked.len().div_ceil(4);
        let cheapest = ranked
            .iter()
            .map(|&i| chunks[i].content.len())
            .filter(|&len| len != 0)
            .try_fold(usize::MAX, |min, len| {
                (len > cutoff).then_some(min.min(len))
            });
        if let Some(cheapest) = cheapest.filter(|&len| len != usize::MAX) {
            // A tight budget can admit only a few rows. Partition off the
            // best candidates once, then finish in the same total order as
            // a full sort. Keep monotone inputs on a linear path.
            if ranked.is_sorted_by(|l, r| cmp(l, r) != Ordering::Greater) {
                return take_ranked(chunks, selected, &ranked, &mut remaining);
            }
            if ranked.is_sorted_by(|l, r| cmp(l, r) != Ordering::Less) {
                ranked.reverse();
                return take_ranked(chunks, selected, &ranked, &mut remaining);
            }
            let prefix = (remaining / cheapest).saturating_mul(2).max(16);
            ranked.select_nth_unstable_by(prefix, cmp);
            let (first, tail) = ranked.split_at_mut(prefix);
            first.sort_unstable_by(cmp);
            let mut estimate = take_ranked(chunks, selected, first, &mut remaining);
            if remaining < cheapest {
                // A zero-length candidate can always fit, regardless
                // of its score or where the partition left it.
                for &index in tail.iter() {
                    if chunks[index].content.is_empty() {
                        selected[index] = true;
                        estimate += super::chunk_token_estimate(0);
                    }
                }
            } else {
                // Variable costs can leave useful items deeper in the
                // ranking. The budget only shrinks, so filter stale
                // candidates once against the new limit before sorting.
                let mut possible = 0;
                for index in 0..tail.len() {
                    if chunks[tail[index]].content.len() <= remaining {
                        tail.swap(possible, index);
                        possible += 1;
                    }
                }
                let tail = &mut tail[..possible];
                tail.sort_unstable_by(cmp);
                estimate += take_ranked(chunks, selected, tail, &mut remaining);
            }
            return estimate;
        }
    }
    // This is the full-ranking fallback, not the tight-budget partition
    // above. Keep the stable path for NaN and nearly ordered evidence.
    if has_unordered_score
        || usize::BITS < 64
        || ranked.len() < 256
        || !sort_mixed_scores(chunks, &mut ranked)
    {
        ranked.sort_by(cmp);
    }
    take_ranked(chunks, selected, &ranked, &mut remaining)
}

#[inline(never)]
fn sort_mixed_scores(chunks: &[ContextChunk], ranked: &mut [usize]) -> bool {
    if u32::try_from(chunks.len()).is_err() {
        return false;
    }
    // Check several small runs, so a mostly ordered provider does not
    // lose the natural-run optimization of the stock stable sort.
    let mixed = |sample: &[usize]| {
        let grades = |i: usize| chunks[i].score.unwrap_or_default();
        let (mut rises, mut falls) = (false, false);
        for pair in sample.windows(2) {
            let (left, right) = (grades(pair[0]), grades(pair[1]));
            rises |= right > left;
            falls |= right < left;
            if rises && falls {
                return true;
            }
        }
        false
    };
    let middle = ranked.len() / 2;
    if !(mixed(&ranked[..8])
        && mixed(&ranked[middle..middle + 8])
        && mixed(&ranked[ranked.len() - 8..]))
    {
        return false;
    }

    // Reuse the index buffer. Load each score once, and include the
    // original index so ties have precisely the previous priority.
    for index in &mut *ranked {
        *index = packed_rank(chunks[*index].score.unwrap_or_default(), *index);
    }
    ranked.sort_unstable();
    for index in ranked {
        *index = (*index as u32) as usize;
    }
    true
}

fn packed_rank(score: f32, index: usize) -> usize {
    // NaN never takes this route. Signed zero compares equal in the stock
    // comparator; normalize both encodings before using float bit order.
    let bits = if score == 0.0 { 0 } else { score.to_bits() };
    let ascending = if bits & (1 << 31) == 0 {
        bits ^ (1 << 31)
    } else {
        !bits
    };
    ((u64::from(!ascending) << 32) | index as u64) as usize
}

fn take_ranked(
    chunks: &[ContextChunk],
    selected: &mut [bool],
    ranked: &[usize],
    remaining: &mut usize,
) -> usize {
    let mut estimate = 0usize;
    for &index in ranked {
        let bytes = chunks[index].content.len();
        if let Some(left) = remaining.checked_sub(bytes) {
            *remaining = left;
            estimate += super::chunk_token_estimate(bytes);
            selected[index] = true;
        }
    }
    estimate
}

#[cfg(target_pointer_width = "64")]
#[test]
fn packed_ranking_agrees_with_legacy_float_priority_and_index_ties() {
    let edges = [
        None,
        Some(f32::NEG_INFINITY),
        Some(-f32::MAX),
        Some(-0.0),
        Some(0.0),
        Some(-f32::from_bits(1)),
        Some(f32::from_bits(1)),
        Some(f32::MAX),
        Some(f32::INFINITY),
    ];
    for seed in 0..8 {
        let size = 320 + seed * 137;
        let mut chunks = (0..size)
            .map(|i| {
                let mut item = ContextChunk::new(i.to_string(), "fixture");
                item.score = if i % 4 == 0 {
                    edges[(i * 23 + seed) % edges.len()]
                } else {
                    Some(((i * 1213 + i / 13 + seed * 211) % size) as f32 - 512.0)
                };
                item
            })
            .collect::<Vec<_>>();
        // Keep each probe run disordered even if a seed's modulo sequence
        // happens to be monotone there.
        for offset in [0, size / 2, size - 8] {
            for (i, score) in [3.0, -3.0, 6.0, -6.0].into_iter().enumerate() {
                chunks[offset + i].score = Some(score);
            }
        }
        let mut expected: Vec<_> = (0..size).collect();
        let mut actual = expected.clone();
        expected.sort_by(|&l, &r| rank_order(&chunks, l, r));
        assert!(sort_mixed_scores(&chunks, &mut actual));
        assert_eq!(actual, expected, "seed {seed}");
        assert!(!sort_mixed_scores(&chunks, &mut actual), "already ranked");
    }
}

#[test]
fn ranking_ignores_evidence_larger_than_post_instruction_budget() {
    use serde_json::json;
    let mut chunks = vec![
        ContextChunk::new("instructions", "r".repeat(1000))
            .with_metadata(json!({"provider": "project_instructions"})),
    ];
    // These fit the original 1008-byte budget alone, but never fit next
    // to mandatory instructions. Score alone cannot make them admissible.
    chunks.extend(
        (0..8192).map(|i| ContextChunk::new(i.to_string(), "x".repeat(64)).with_score(0.9)),
    );
    let first = chunks.len();
    chunks.extend([
        ContextChunk::new("first", "abcd").with_score(0.0),
        ContextChunk::new("empty", "").with_score(0.5),
        ContextChunk::new("second", "efgh").with_score(0.7),
        ContextChunk::new("does-not-fit-after", "zz").with_score(-1.0),
    ]);
    let mut admitted = vec![false; chunks.len()];
    admitted[0] = true;
    let mut ranked = optional_chunk_indices(&chunks, &admitted, 8);
    ranked.sort_by(|&l, &r| rank_order(&chunks, l, r));
    assert_eq!(ranked.len(), 4);
    assert_eq!(ranked, [first + 2, first + 1, first, first + 3]);
    let (retained, estimate) = apply_byte_budget(chunks, 1008).unwrap();
    assert_eq!(
        retained
            .iter()
            .map(|row| row.source.as_str())
            .collect::<Vec<_>>(),
        ["instructions", "first", "empty", "second"],
    );
    assert_eq!(estimate, super::token_estimate(&retained));
}

#[test]
fn ranking_is_unneeded_when_all_individually_eligible_chunks_fit() {
    use serde_json::json;
    let count = 8192;
    let bytes = count * 3;
    let mut chunks = vec![
        ContextChunk::new("instructions", "rule")
            .with_metadata(json!({"provider": "project_instructions"})),
        ContextChunk::new("oversized", "x".repeat(bytes + 1)).with_score(1.0),
    ];
    chunks
        .extend((0..count).map(|i| {
            ContextChunk::new(i.to_string(), "cat").with_score(((i * 31) % count) as f32)
        }));
    RANK_COMPARISONS.with(|count| count.set(0));
    let (selected, estimate) = apply_byte_budget(chunks, bytes + 4).unwrap();
    let comparisons = RANK_COMPARISONS.with(std::cell::Cell::get);
    eprintln!("optional score comparisons: {comparisons}");
    assert_eq!(selected.len(), count + 1);
    assert_eq!(selected[0].source, "instructions");
    for (i, chunk) in selected[1..].iter().enumerate() {
        assert_eq!(chunk.source, i.to_string());
    }
    assert_eq!(estimate, super::token_estimate(&selected));
    assert_eq!(comparisons, 0);
}

#[test]
fn partial_ranking_matches_full_admission_for_tight_and_loose_budgets() {
    // Independent reference for the prior exact stable full-sort admission.
    for sample in 0..360usize {
        let n = [31, 257, 390, 1536][sample % 4];
        let chunks: Vec<_> = (0..n)
            .map(|i| {
                let rank = (i * 293 + i / 17 + sample * 19) % 137;
                let bytes = match sample % 5 {
                    0 if i % 7 == 0 => 0,
                    1 if i == n - 1 => 1,
                    _ => 24 + (i * 29 + sample) % 73,
                };
                let score = match (sample % 12, i % 11) {
                    (1, 1) => f32::NAN,
                    (1, _) => 0.0,
                    (3, 2) => f32::INFINITY,
                    (4, 2) => f32::NEG_INFINITY,
                    (5, 3) => -0.0,
                    _ => rank as f32,
                };
                ContextChunk::new(i.to_string(), "x".repeat(bytes)).with_score(score)
            })
            .collect();
        let budget = [0usize, 31, 117, 899, 6008, 31_169][sample % 6];
        let required: Vec<_> = (0..n).map(|i| (i + sample) % 117 == 0).collect();
        let unordered = chunks
            .iter()
            .zip(&required)
            .any(|(chunk, required)| !required && chunk.score.is_some_and(f32::is_nan));
        let maximum = if unordered { usize::MAX } else { budget };
        let mut control = required.clone();
        let mut left = budget;
        let mut expectation = 0;
        let mut choices: Vec<_> = (0..n)
            .filter(|&i| !required[i] && chunks[i].content.len() <= maximum)
            .collect();
        choices.sort_by(|&left, &right| {
            chunks[right]
                .score
                .unwrap_or_default()
                .partial_cmp(&chunks[left].score.unwrap_or_default())
                .unwrap_or(Ordering::Equal)
                .then_with(|| left.cmp(&right))
        });
        for i in choices {
            let len = chunks[i].content.len();
            if len <= left {
                control[i] = true;
                left -= len;
                expectation += super::chunk_token_estimate(len);
            }
        }
        let mut actual = required;
        let estimate = admit_optional_chunks(&chunks, &mut actual, maximum, budget, unordered);
        assert_eq!(actual, control, "fixture {sample}");
        assert_eq!(estimate, expectation, "fixture {sample}");
    }
}

#[test]
fn tight_budget_ranks_only_a_prefix_and_keeps_late_empty_chunks() {
    let count = 16_384;
    let mut chunks: Vec<_> = (0..count)
        .map(|i| {
            ContextChunk::new(i.to_string(), "x".repeat(64 + i % 16))
                .with_score(((i * 6637) % count) as f32)
        })
        .collect();
    chunks.push(ContextChunk::new("empty", "").with_score(-1.0));
    RANK_COMPARISONS.with(|count| count.set(0));
    let mut admitted = vec![false; chunks.len()];
    let _ = admit_optional_chunks(&chunks, &mut admitted, 3380, 3380, false);
    let comparisons = RANK_COMPARISONS.with(std::cell::Cell::get);
    assert!(admitted[chunks.len() - 1], "an empty row can always fit");
    assert!(admitted.iter().filter(|&&x| x).count() >= 40);
    eprintln!("tight optional ranking comparisons: {comparisons}");
    assert!(comparisons < 4 * count);
}
