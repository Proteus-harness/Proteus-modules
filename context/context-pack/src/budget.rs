use proteus_contracts::domain::ContextChunk;
use std::cmp::Ordering;

/// Project rules are admitted before scored evidence, in root-to-cwd order.
/// Their source-file limit is applied by the loader; this aggregate limit must
/// not silently remove a loaded rules file or split its shaped wrapper.
pub(super) fn apply_byte_budget(
    mut chunks: Vec<ContextChunk>,
    max_context_bytes: usize,
) -> anyhow::Result<(Vec<ContextChunk>, u32)> {
    // Ranking only affects admission when a whole chunk must be dropped.
    if let Some((_, estimate)) = chunks
        .iter()
        .try_fold((max_context_bytes, 0usize), |(remaining, estimate), chunk| {
            let bytes = chunk.content.len();
            Some((
                remaining.checked_sub(bytes)?,
                estimate + super::chunk_token_estimate(bytes),
            ))
        })
    {
        return Ok((chunks, estimate as u32));
    }

    // Keep the original vector as the sole owner of the payload. Rank only
    // its indices, then compact it in provider order.
    let mut selected = vec![false; chunks.len()];
    let mut ranked = Vec::new();
    let mut used = 0usize;
    let mut estimate = 0usize;
    for (index, chunk) in chunks.iter().enumerate() {
        if chunk.metadata["provider"] == "project_instructions" {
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
            ranked.push(index);
        }
    }
    ranked.sort_by(|&left, &right| {
        chunks[right]
            .score
            .unwrap_or(0.0)
            .partial_cmp(&chunks[left].score.unwrap_or(0.0))
            .unwrap_or(Ordering::Equal)
            .then_with(|| left.cmp(&right))
    });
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
