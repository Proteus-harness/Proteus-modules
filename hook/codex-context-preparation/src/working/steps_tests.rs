use super::*;

const READING: Reading = Reading {
    input: 512,
    cached: Some(400),
};

fn row(role: MessageRole) -> CanonicalMessage {
    CanonicalMessage::new(role, Vec::new())
}

#[test]
fn sparse_or_missing_receipts_keep_the_allocated_history() {
    let mut rows = Vec::with_capacity(10_001);
    rows.extend((0..9_999).map(|_| row(MessageRole::User)));
    rows.push(row(MessageRole::Tool));
    let original = rows.as_ptr();
    assert_eq!(
        insert(&mut rows, 10_000, MAX_STEPS, None, |_| None),
        (10_000, 0, 0)
    );
    assert_eq!(rows.as_ptr(), original);
    let receipt = rows.last().unwrap().id;
    let probe = std::cell::Cell::new(0);
    let (boundary, count, bytes) = insert(&mut rows, 10_000, MAX_STEPS, None, |id| {
        assert_eq!(id, receipt);
        probe.update(|n| n + 1);
        Some(READING)
    });
    assert_eq!(rows.as_ptr(), original);
    assert_eq!(probe.get(), 1);
    assert_eq!(
        (boundary, count, bytes),
        (
            10_001,
            1,
            "Previous input=512 tokens, cached=400 (78.1%).".len()
        )
    );
    assert_eq!(rows[9_999].id, receipt);
}

#[test]
fn scattered_receipts_preserve_parallel_groups_and_note_boundaries() {
    let mut rows: Vec<_> = (0..16)
        .flat_map(|_| {
            [
                row(MessageRole::Assistant),
                row(MessageRole::Tool),
                row(MessageRole::Tool),
            ]
        })
        .collect();
    let expected_order: Vec<_> = rows.iter().map(|row| row.id).collect();
    let complete_ids: Vec<_> = expected_order.iter().skip(2).step_by(3).copied().collect();
    let mut visited = Vec::new();
    let (boundary, count, bytes) = insert(&mut rows, 25, MAX_STEPS, None, |id| {
        visited.push(id);
        Some(READING)
    });
    assert_eq!(visited, complete_ids);
    assert_eq!(
        (boundary, count, bytes),
        (
            25 + 8,
            16,
            16 * "Previous input=512 tokens, cached=400 (78.1%).".len()
        )
    );
    assert_eq!(rows.len(), 64);
    for (quad, originals) in rows.chunks_exact(4).zip(expected_order.chunks_exact(3)) {
        assert!(quad[..3].iter().map(|r| r.id).eq(originals.iter().copied()));
        let ContentPart::Context { chunk } = &quad[3].parts[0].payload else {
            panic!("missing usage marker")
        };
        assert_eq!(
            chunk.content,
            "Previous input=512 tokens, cached=400 (78.1%)."
        );
    }
}
