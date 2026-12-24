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
    let ranked = rank_optional_chunks(&chunks, &selected, largest_optional);
    for index in ranked {
        let bytes = chunks[index].content.len();
        if bytes <= max_context_bytes - used {
            used += bytes;
            estimate += super::chunk_token_estimate(bytes);
            selected[index] = true;
        }
    }
    let mut selected = selected.into_iter();
    chunks.retain(|_| selected.next() == Some(true));
    // A heavily filtered vector must not retain all its original slots.
    chunks.shrink_to_fit();
    Ok((chunks, estimate as u32))
}

fn rank_optional_chunks(
    chunks: &[ContextChunk],
    selected: &[bool],
    largest_optional: usize,
) -> Vec<usize> {
    let mut ranked: Vec<_> = selected
        .iter()
        .zip(chunks)
        .enumerate()
        .filter_map(|(index, (&selected, chunk))| {
            (!selected && chunk.content.len() <= largest_optional).then_some(index)
        })
        .collect();
    ranked.sort_by(|&left, &right| {
        #[cfg(test)]
        RANK_COMPARISONS.with(|count| count.set(count.get() + 1));
        chunks[right]
            .score
            .unwrap_or(0.0)
            .partial_cmp(&chunks[left].score.unwrap_or(0.0))
            .unwrap_or(Ordering::Equal)
            .then_with(|| left.cmp(&right))
    });
    ranked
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
    let ranked = rank_optional_chunks(&chunks, &admitted, 8);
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
