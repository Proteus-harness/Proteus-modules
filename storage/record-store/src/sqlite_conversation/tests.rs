use crate::private_test_dir;

use super::*;

fn binding() -> ConversationBinding {
    ConversationBinding {
        scope: Uuid::new_v4(),
        log_id: Uuid::new_v4(),
        session_id: Uuid::new_v4(),
        generation: Uuid::new_v4(),
        base_history_revision: 4,
        base_seal_sha256: "a".repeat(64),
    }
}

fn owner() -> AttemptOwner {
    AttemptOwner {
        opened_id: Uuid::new_v4(),
        execution_id: Uuid::new_v4(),
        terminal_operation_id: Uuid::new_v4(),
    }
}

fn boundary(sequence: u64, history_revision: u64) -> Boundary {
    Boundary {
        sequence,
        history_revision,
    }
}

fn request(
    owner: AttemptOwner,
    expected: Boundary,
    history_revision: u64,
    body: &[u8],
) -> TurnAppend<'_> {
    TurnAppend {
        operation_id: owner.terminal_operation_id,
        expected,
        history_revision,
        body,
    }
}

fn admit(writer: &mut SqliteConversationWriter, who: AttemptOwner, at: Boundary) -> AttemptReceipt {
    let OpenOutcome::Opened(receipt) = writer.open_attempt(who, at, b"start").unwrap() else {
        panic!("expected a new durable attempt");
    };
    receipt
}

#[test]
fn exact_terminal_retry_and_cold_body_after_later_turn() {
    let root = private_test_dir();
    let binding = binding();
    let first = owner();
    let second = owner();
    let body = [1; 8192];
    let mut writer = SqliteConversationWriter::create(root.path(), &binding).unwrap();
    let prev = boundary(0, 4);
    admit(&mut writer, first, prev);
    let id = Uuid::new_v4();
    let fact = writer
        .append_attempt_fact(first, id, 0, b"provider recorded reply")
        .unwrap();
    assert_eq!(
        writer
            .append_attempt_fact(first, id, 0, b"provider recorded reply")
            .unwrap(),
        fact
    );
    let receipt = writer
        .finish_attempt(first, 1, request(first, prev, 5, &body))
        .unwrap();
    assert_eq!(receipt.current, boundary(1, 5));
    admit(&mut writer, second, receipt.current);
    // The next pending attempt must not hide or alter a prior terminal ACK.
    assert_eq!(
        writer
            .finish_attempt(first, 1, request(first, prev, 5, &body))
            .unwrap(),
        receipt
    );
    let next = writer
        .finish_attempt(
            second,
            0,
            request(second, receipt.current, 5, b"no history change"),
        )
        .unwrap();
    assert_eq!(next.current, boundary(2, 5));
    drop(writer);
    let recovered = read_conversation_attempt(root.path(), &binding, first.opened_id)
        .unwrap()
        .unwrap();
    assert_eq!(recovered.opened_body, b"start");
    assert_eq!(
        recovered.facts,
        [RecoveredFact {
            receipt: fact,
            body: b"provider recorded reply".to_vec()
        }]
    );
    assert_eq!(
        recovered.status,
        AttemptStatus::Terminal {
            open: AttemptReceipt {
                owner: first,
                previous: prev,
                fact_count: 1
            },
            receipt: receipt.clone(),
        }
    );
    assert_eq!(
        read_conversation_turn(root.path(), &binding, first.terminal_operation_id).unwrap(),
        Some((receipt, body.to_vec()))
    );
}

#[test]
fn pending_open_is_not_absence_success_or_permission_to_admit_again() {
    let root = private_test_dir();
    let binding = binding();
    let first = owner();
    let prev = boundary(0, 4);
    let mut writer = SqliteConversationWriter::create(root.path(), &binding).unwrap();
    admit(&mut writer, first, prev);
    let fact_id = Uuid::new_v4();
    writer
        .append_attempt_fact(first, fact_id, 0, b"recorded, not terminal")
        .unwrap();
    drop(writer);
    assert_eq!(
        read_conversation_status(root.path(), &binding, first.terminal_operation_id).unwrap(),
        None
    );
    let pending = AttemptStatus::Unconfirmed(AttemptReceipt {
        owner: first,
        previous: prev,
        fact_count: 1,
    });
    let recovery = read_conversation_attempt(root.path(), &binding, first.opened_id)
        .unwrap()
        .unwrap();
    assert_eq!(recovery.status, pending);
    assert_eq!(recovery.facts[0].body, b"recorded, not terminal");
    let mut writer = SqliteConversationWriter::open(root.path(), &binding).unwrap();
    assert_eq!(
        writer.open_attempt(first, prev, b"start").unwrap(),
        OpenOutcome::Existing(pending)
    );
    assert!(writer.open_attempt(first, prev, b"altered").is_err());
    assert!(
        writer
            .open_attempt(owner(), prev, b"different attempt")
            .is_err()
    );
    assert!(
        writer
            .append_attempt_fact(
                AttemptOwner {
                    execution_id: Uuid::new_v4(),
                    ..first
                },
                Uuid::new_v4(),
                1,
                b"foreign"
            )
            .is_err()
    );
    assert!(
        writer
            .append_attempt_fact(first, fact_id, 0, b"conflicting")
            .is_err()
    );
    assert!(
        writer
            .append_attempt_fact(first, Uuid::new_v4(), 0, b"stale predecessor")
            .is_err()
    );
    assert!(
        writer
            .finish_attempt(first, 0, request(first, prev, 5, b"missing facts"))
            .is_err()
    );
    assert!(
        writer
            .finish_attempt(first, 1, request(owner(), prev, 5, b"wrong reserved id"))
            .is_err()
    );

    let committed = writer
        .finish_attempt(first, 1, request(first, prev, 5, b"typed terminal payload"))
        .unwrap();
    assert_eq!(committed.current, boundary(1, 5));
    assert!(
        writer
            .append_attempt_fact(first, Uuid::new_v4(), 1, b"late fact")
            .is_err()
    );
    assert!(
        writer
            .finish_attempt(first, 1, request(first, prev, 5, b"changed terminal"))
            .is_err()
    );
}

#[test]
fn stable_slot_lease_excludes_competing_and_foreign_generations() {
    let root = private_test_dir();
    let active = binding();
    let mut foreign = active.clone();
    foreign.generation = Uuid::new_v4();
    let writer = SqliteConversationWriter::create(root.path(), &active).unwrap();
    for binding in [&active, &foreign] {
        let error = SqliteConversationWriter::open(root.path(), binding)
            .err()
            .unwrap();
        assert!(
            error
                .to_string()
                .contains("active writer in another process"),
            "{error:#}"
        );
    }
    assert!(read_conversation_status(root.path(), &foreign, Uuid::new_v4()).is_err());
    drop(writer);
    let error = SqliteConversationWriter::open(root.path(), &foreign)
        .err()
        .unwrap();
    assert!(
        error
            .to_string()
            .contains("foreign Conversation binding or generation")
    );
    assert!(SqliteConversationWriter::open(root.path(), &active).is_ok());
}

#[test]
fn invalid_terminal_revisions_do_not_move_the_head() {
    let root = private_test_dir();
    let binding = binding();
    let first = owner();
    let prev = boundary(0, 4);
    let mut writer = SqliteConversationWriter::create(root.path(), &binding).unwrap();
    admit(&mut writer, first, prev);
    assert!(
        writer
            .finish_attempt(first, 0, request(first, prev, 6, b"jump"))
            .is_err()
    );
    assert!(
        writer
            .finish_attempt(first, 0, request(first, prev, 3, b"rollback"))
            .is_err()
    );
    assert!(
        writer
            .finish_attempt(
                first,
                0,
                request(first, boundary(0, 3), 4, b"wrong predecessor")
            )
            .is_err()
    );
    assert_eq!(
        writer
            .finish_attempt(first, 0, request(first, prev, 5, b"valid"))
            .unwrap()
            .current,
        boundary(1, 5)
    );
}

#[test]
fn malformed_owned_suffix_never_yields_an_earlier_terminal_receipt() {
    let root = private_test_dir();
    let binding = binding();
    let first = owner();
    let second = owner();
    let prev = boundary(0, 4);
    assert!(read_conversation_attempt(root.path(), &binding, first.opened_id).is_err());
    let mut writer = SqliteConversationWriter::create(root.path(), &binding).unwrap();
    admit(&mut writer, first, prev);
    let receipt = writer
        .finish_attempt(first, 0, request(first, prev, 5, b"first"))
        .unwrap();
    admit(&mut writer, second, receipt.current);
    writer
        .append_attempt_fact(second, Uuid::new_v4(), 0, b"pending")
        .unwrap();
    drop(writer);
    let (_, slot) = paths(root.path(), &binding).unwrap();
    Connection::open(slot.join(FILE_NAME))
        .unwrap()
        .execute(
            "UPDATE conversation_fact SET payload=x'00' WHERE open_seq=1",
            [],
        )
        .unwrap();
    assert!(read_conversation_status(root.path(), &binding, first.terminal_operation_id).is_err());
    assert!(read_owned_terminal_status(root.path(), &binding, first).is_err());
    assert!(
        SqliteConversationWriter::open_quiescent(root.path(), &binding, tip(first, &receipt))
            .is_err()
    );

    assert!(read_conversation_attempt(root.path(), &binding, Uuid::new_v4()).is_err());
    assert!(SqliteConversationWriter::open(root.path(), &binding).is_err());
}

#[test]
fn extra_schema_object_blocks_reads_and_an_already_open_writer() {
    for statement in [
        "CREATE TABLE unexpected (n INTEGER)",
        "CREATE TRIGGER unexpected AFTER INSERT ON journal BEGIN SELECT 1; END;",
    ] {
        let root = private_test_dir();
        let first = owner();
        let binding = binding();
        let mut writer = SqliteConversationWriter::create(root.path(), &binding).unwrap();
        let prev = boundary(0, 4);
        admit(&mut writer, first, prev);
        let (_, slot) = paths(root.path(), &binding).unwrap();
        let connection = Connection::open(slot.join(FILE_NAME)).unwrap();
        connection.execute_batch(statement).unwrap();
        for error in [
            writer
                .finish_attempt(first, 0, request(first, prev, 5, b"terminal"))
                .unwrap_err(),
            read_conversation_status(root.path(), &binding, first.terminal_operation_id)
                .unwrap_err(),
        ] {
            assert!(
                error
                    .to_string()
                    .contains("unsupported Conversation schema"),
                "{error:#}"
            );
        }
        let count: i64 = connection
            .query_row("SELECT count(*) FROM journal", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 0);
        drop(connection);
        drop(writer);
        let error = SqliteConversationWriter::open(root.path(), &binding)
            .err()
            .unwrap();
        assert!(
            error
                .to_string()
                .contains("unsupported Conversation schema"),
            "{error:#}"
        );
    }
}

fn tip<'a>(owner: AttemptOwner, receipt: &'a TurnReceipt) -> ExpectedTip<'a> {
    ExpectedTip {
        boundary: receipt.current,
        terminal: Some(TerminalPin {
            owner,
            record_sha256: &receipt.record_sha256,
        }),
    }
}

#[test]
fn quiescent_reopen_requires_exact_tip_and_no_pending_owner() {
    let root = private_test_dir();
    let bind = binding();
    let previous = boundary(0, bind.base_history_revision);
    let genesis = ExpectedTip {
        boundary: previous,
        terminal: None,
    };
    let first = owner();
    let second = owner();
    let mut initial = SqliteConversationWriter::create(root.path(), &bind).unwrap();
    assert!(verify_quiescent(root.path(), &bind, genesis).is_ok());
    assert!(SqliteConversationWriter::open_quiescent(root.path(), &bind, genesis).is_err());
    admit(&mut initial, first, previous);
    let first_done = initial
        .finish_attempt(first, 0, request(first, previous, 5, b"first"))
        .unwrap();
    admit(&mut initial, second, first_done.current);
    let pending = verify_quiescent(root.path(), &bind, tip(first, &first_done)).unwrap_err();
    assert_eq!(
        pending.downcast_ref(),
        Some(&ConversationVerificationError::PendingAttempt)
    );
    drop(initial);
    let denied =
        SqliteConversationWriter::open_quiescent(root.path(), &bind, tip(first, &first_done))
            .err()
            .unwrap();
    assert_eq!(
        denied.downcast_ref(),
        Some(&ConversationVerificationError::PendingAttempt)
    );

    // This existing fixture-only open completes the deliberately suspended
    // test attempt. The strict constructor above doesn't authorize it.
    let mut fixture = SqliteConversationWriter::open(root.path(), &bind).unwrap();
    let second_done = fixture
        .finish_attempt(second, 0, request(second, first_done.current, 6, b"second"))
        .unwrap();
    drop(fixture);
    let stale =
        SqliteConversationWriter::open_quiescent(root.path(), &bind, tip(first, &first_done))
            .err()
            .unwrap();
    assert_eq!(
        stale.downcast_ref(),
        Some(&ConversationVerificationError::StaleHead {
            expected: first_done.current,
            actual: second_done.current,
        })
    );
    let wrong_hash = ExpectedTip {
        boundary: second_done.current,
        terminal: Some(TerminalPin {
            owner: second,
            record_sha256: &first_done.record_sha256,
        }),
    };
    assert_eq!(
        SqliteConversationWriter::open_quiescent(root.path(), &bind, wrong_hash)
            .err()
            .unwrap()
            .downcast_ref(),
        Some(&ConversationVerificationError::TerminalPinMismatch)
    );
    let wrong_owner = AttemptOwner {
        execution_id: Uuid::new_v4(),
        ..second
    };
    assert_eq!(
        SqliteConversationWriter::open_quiescent(
            root.path(),
            &bind,
            tip(wrong_owner, &second_done)
        )
        .err()
        .unwrap()
        .downcast_ref(),
        Some(&ConversationVerificationError::ForeignOwner)
    );
    assert!(
        SqliteConversationWriter::open_quiescent(root.path(), &bind, tip(second, &second_done))
            .is_ok()
    );
}

#[test]
fn strict_genesis_reopen_never_prepares_a_missing_slot_or_fence() {
    let root = private_test_dir();
    let bind = binding();
    let genesis = ExpectedTip {
        boundary: boundary(0, bind.base_history_revision),
        terminal: None,
    };
    let (scope, slot) = paths(root.path(), &bind).unwrap();
    fs::create_dir(&scope).unwrap();
    let lock = ownership_path(&slot).unwrap();
    assert!(verify_quiescent(root.path(), &bind, genesis).is_err());
    assert!(SqliteConversationWriter::open_quiescent(root.path(), &bind, genesis).is_err());
    assert!(!slot.exists() && !lock.exists());
    drop(SqliteConversationWriter::create(root.path(), &bind).unwrap());
    fs::write(&lock, b"previous lease diagnostic").unwrap();
    verify_quiescent(root.path(), &bind, genesis).unwrap();
    assert_eq!(fs::read(&lock).unwrap(), b"previous lease diagnostic");
    assert!(SqliteConversationWriter::open_quiescent(root.path(), &bind, genesis).is_ok());
}

#[test]
fn owned_status_does_not_confuse_missing_pending_foreign_or_earlier_commits() {
    let root = private_test_dir();
    let bind = binding();
    let previous = boundary(0, bind.base_history_revision);
    let first = owner();
    let second = owner();
    let mut writer = SqliteConversationWriter::create(root.path(), &bind).unwrap();
    assert_eq!(
        writer.owned_terminal_status(first).unwrap(),
        OwnedTerminalStatus::Absent
    );
    let open = admit(&mut writer, first, previous);
    assert_eq!(
        writer.owned_terminal_status(first).unwrap(),
        OwnedTerminalStatus::Unconfirmed(open.clone())
    );
    let changed_exec = AttemptOwner {
        execution_id: Uuid::new_v4(),
        ..first
    };
    let changed_open = AttemptOwner {
        opened_id: Uuid::new_v4(),
        ..first
    };
    for wrong in [changed_exec, changed_open] {
        assert_eq!(
            writer
                .owned_terminal_status(wrong)
                .unwrap_err()
                .downcast_ref(),
            Some(&ConversationVerificationError::ForeignOwner)
        );
    }
    let body = b"original canonical opaque terminal";
    let receipt = writer
        .finish_attempt(first, 0, request(first, previous, 5, body))
        .unwrap();
    let original = OwnedTerminalStatus::Committed {
        open,
        receipt: receipt.clone(),
        body: body.to_vec(),
    };
    admit(&mut writer, second, receipt.current);
    assert_eq!(writer.owned_terminal_status(first).unwrap(), original);
    writer
        .finish_attempt(second, 0, request(second, receipt.current, 5, b"second"))
        .unwrap();
    drop(writer);
    assert_eq!(
        read_owned_terminal_status(root.path(), &bind, first).unwrap(),
        original
    );
    assert_eq!(
        read_owned_terminal_status(root.path(), &bind, changed_open)
            .unwrap_err()
            .downcast_ref(),
        Some(&ConversationVerificationError::ForeignOwner)
    );
}

fn canonical_revision(session_seq: u64, history_revision: u64) -> CanonicalRevision {
    CanonicalRevision {
        session_seq,
        history_revision,
    }
}

#[test]
fn canonical_reservation_fences_attempt_mode_and_requires_matching_empty_genesis() {
    let root = private_test_dir();
    let binding = binding();
    let base = 18;
    assert!(reserve_canonical_genesis(root.path(), &binding, base).is_err());
    let writer = SqliteConversationWriter::create(root.path(), &binding).unwrap();
    assert!(reserve_canonical_genesis(root.path(), &binding, base).is_err());
    drop(writer);

    let writer = reserve_canonical_genesis(root.path(), &binding, base).unwrap();
    assert_eq!(writer.head().unwrap(), canonical_revision(base, 4));
    assert!(CanonicalWriter::open(root.path(), &binding, base).is_err());
    assert!(reserve_canonical_genesis(root.path(), &binding, base).is_err());
    drop(writer);
    assert!(SqliteConversationWriter::open(root.path(), &binding).is_err());
    assert!(read_conversation_attempt(root.path(), &binding, Uuid::new_v4()).is_err());
    assert!(reserve_canonical_genesis(root.path(), &binding, base + 1).is_err());
    assert!(reserve_canonical_genesis(root.path(), &binding, base).is_ok());

    let occupied_root = private_test_dir();
    let mut attempt = SqliteConversationWriter::create(occupied_root.path(), &binding).unwrap();
    let owner = owner();
    admit(&mut attempt, owner, boundary(0, 4));
    drop(attempt);
    assert!(reserve_canonical_genesis(occupied_root.path(), &binding, base).is_err());
    assert!(
        read_conversation_attempt(occupied_root.path(), &binding, owner.opened_id)
            .unwrap()
            .is_some()
    );
}

#[test]
fn canonical_rows_preserve_logical_revisions_exact_retries_and_a_pinned_prefix() {
    let root = private_test_dir();
    let binding = binding();
    let base = 61_000;
    drop(SqliteConversationWriter::create(root.path(), &binding).unwrap());
    let mut writer = reserve_canonical_genesis(root.path(), &binding, base).unwrap();

    let first_id = Uuid::new_v4();
    // Larger than the private attempt wire limit. The logical row preserves
    // the original canonical sequence and UUID.
    let first_body = vec![b'x'; (1 << 20) + 17];
    let first = |body| CanonicalAppend {
        record_id: first_id,
        previous: canonical_revision(base, 4),
        current: canonical_revision(base + 1, 5),
        body,
    };
    let first_receipt = writer.append(first(&first_body)).unwrap();
    let pinned = CanonicalSnapshot::open(root.path(), &binding, base).unwrap();
    assert_eq!(pinned.head(), first_receipt.current);
    let second_id = Uuid::new_v4();
    let second = || CanonicalAppend {
        record_id: second_id,
        previous: first_receipt.current,
        current: canonical_revision(base + 2, 5),
        body: b"fact with canonical sequence only",
    };
    let second_receipt = writer.append(second()).unwrap();
    assert_eq!(writer.append(first(&first_body)).unwrap(), first_receipt);
    assert!(writer.append(first(b"same ID with other bytes")).is_err());
    assert!(
        writer
            .append(CanonicalAppend {
                record_id: Uuid::new_v4(),
                ..second()
            })
            .is_err()
    );
    assert_eq!(writer.head().unwrap(), second_receipt.current);
    let mut observed = Vec::new();
    pinned
        .visit_after(base, |record| {
            assert_eq!(record.body, first_body);
            observed.push(record.receipt);
            Ok(())
        })
        .unwrap();
    assert_eq!(observed, [first_receipt.clone()]);
    // Reclaiming scan pages must retain the original snapshot even after
    // the writer has committed another row.
    pinned.release_read_cache();
    assert_eq!(
        pinned
            .read_bounded(base + 1, first_body.len() - 1, |_| -> Result<()> {
                panic!("oversized canonical body reached the visitor")
            })
            .unwrap(),
        None
    );
    assert_eq!(
        pinned
            .read_bounded(base + 1, first_body.len(), |row| Ok(row.receipt))
            .unwrap(),
        Some(first_receipt.clone())
    );
    assert!(pinned.read_bounded(base, 0, |_| Ok(())).is_err());
    assert!(pinned.read_bounded(base + 2, 0, |_| Ok(())).is_err());
    assert!(pinned.read(base + 2, |_| Ok(())).is_err());
    assert!(pinned.find(second_id, |_| Ok(())).unwrap().is_none());
    drop(writer);

    let cold = CanonicalSnapshot::open(root.path(), &binding, base).unwrap();
    assert_eq!(cold.head(), second_receipt.current);
    assert!(cold.preview_changes_history(base + 1, 5).unwrap());
    assert!(!cold.preview_changes_history(base + 2, 5).unwrap());
    assert!(cold.preview_changes_history(base + 2, 4).is_err());
    assert!(cold.verified_tail().is_err());
    assert_eq!(
        cold.find(first_id, |record| {
            assert_eq!(record.body, first_body);
            Ok(record.receipt)
        })
        .unwrap(),
        Some(first_receipt.clone())
    );
    assert_eq!(
        cold.read(base + 2, |record| Ok(record.receipt)).unwrap(),
        second_receipt
    );
    // Neither callback may publish a proof on a partial scan, even if the
    // last receipt already matched the pinned head.
    assert!(
        cold.visit_owned_rows(|_| anyhow::bail!("project"), |_: ()| Ok(()))
            .is_err()
    );
    assert!(cold.verified_tail().is_err());
    assert!(
        cold.visit_owned_rows(
            |row| Ok(row.receipt.current),
            |revision| {
                ensure!(revision != cold.head(), "stop at head");
                Ok(())
            }
        )
        .is_err()
    );
    assert!(cold.verified_tail().is_err());
    for (snapshot, expected) in [
        (&cold, vec![first_receipt.clone(), second_receipt.clone()]),
        (&pinned, vec![first_receipt.clone()]),
    ] {
        let mut receipts = Vec::new();
        snapshot
            .visit_owned_rows(
                |row| Ok((row.receipt, row.body.to_vec())),
                |(receipt, body)| {
                    let expected = snapshot.read(receipt.current.session_seq, |r| {
                        Ok((r.receipt, r.body.to_vec()))
                    })?;
                    assert_eq!((receipt.clone(), body), expected);
                    receipts.push(receipt);
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(receipts, expected);
        assert!(snapshot.verified_tail().is_ok());
    }
    let mut visited = 0;
    cold.visit_after(base + 1, |record| {
        assert_eq!(record.receipt, second_receipt);
        visited += 1;
        Ok(())
    })
    .unwrap();
    assert_eq!(visited, 1);
    assert!(reserve_canonical_genesis(root.path(), &binding, base).is_err());
    let mut reopened = CanonicalWriter::open(root.path(), &binding, base).unwrap();
    assert_eq!(reopened.append(second()).unwrap(), second_receipt);
}

fn deterministic_bytes(len: usize) -> Vec<u8> {
    let mut state = 0xb742_91cb_ee21_37a1u64;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state as u8
        })
        .collect()
}

#[test]
fn growing_canonical_history_shares_bytes_across_shifted_revisions() {
    let root = private_test_dir();
    let binding = binding();
    let base = 17;
    drop(SqliteConversationWriter::create(root.path(), &binding).unwrap());
    let mut writer = reserve_canonical_genesis(root.path(), &binding, base).unwrap();
    let path = canonical_path(root.path(), &binding).unwrap();
    let page_bytes = || {
        let db = Connection::open(&path).unwrap();
        let pages: i64 = db
            .query_row("PRAGMA page_count", [], |row| row.get(0))
            .unwrap();
        let size: i64 = db
            .query_row("PRAGMA page_size", [], |row| row.get(0))
            .unwrap();
        pages * size
    };
    let empty_bytes = page_bytes();
    let history = deterministic_bytes(768 * 1024);
    let mut halfway = 0;
    let mut previous = canonical_revision(base, 4);
    let mut expected = Vec::new();
    for revision in 0..24 {
        // Prefix offsets change as the envelope grows. The latest history
        // extends the common prefix and carries a different trailing field.
        let mut body = format!("record {revision}: {}", "x".repeat(revision * 3)).into_bytes();
        body.extend_from_slice(&history[..(revision + 1) * 32 * 1024]);
        body.extend_from_slice(format!("end of record {revision}").as_bytes());
        let current = canonical_revision(previous.session_seq + 1, previous.history_revision + 1);
        let receipt = writer
            .append(CanonicalAppend {
                record_id: Uuid::new_v4(),
                previous,
                current,
                body: &body,
            })
            .unwrap();
        if revision == 11 {
            halfway = page_bytes() - empty_bytes;
        }
        expected.push((receipt, body));
        previous = current;
    }
    drop(writer);

    let logical_bytes = expected
        .iter()
        .map(|(_, body)| body.len() as i64)
        .sum::<i64>();
    let growth = page_bytes() - empty_bytes;
    // With full snapshots doubling the step count costs ~3.85x.
    // Allow page splits and partially filled blocks, not a quadratic slope.
    eprintln!("12 steps: {halfway} B, 24 steps: {growth} B");
    assert!(
        growth * 2 < halfway * 5,
        "SQLite growth: {halfway} -> {growth}"
    );
    assert!(
        growth < logical_bytes / 3,
        "SQLite grew by {growth} bytes for {logical_bytes} logical bytes"
    );
    let snapshot = CanonicalSnapshot::open(root.path(), &binding, base).unwrap();
    assert_eq!(snapshot.head(), previous);
    let mut replay = expected.iter();
    snapshot
        .visit_after(base, |record| {
            let (receipt, body) = replay.next().expect("an unexpected extra row");
            assert_eq!(&record.receipt, receipt);
            assert_eq!(record.body, body.as_slice());
            Ok(())
        })
        .unwrap();
    assert!(replay.next().is_none());

    let (receipt, body) = expected.last().unwrap();
    assert!(
        snapshot
            .read_bounded(
                receipt.current.session_seq,
                body.len() - 1,
                |_| -> Result<()> {
                    panic!("physical size must not substitute for the logical body length")
                }
            )
            .unwrap()
            .is_none()
    );
    snapshot
        .read_bounded(receipt.current.session_seq, body.len(), |record| {
            assert_eq!(&record.receipt, receipt);
            assert_eq!(record.body, body.as_slice());
            Ok(())
        })
        .unwrap()
        .expect("the logical body fits the budget exactly");
}

#[test]
fn tail_sizing_counts_logical_bytes_at_the_pinned_head_without_certifying_it() {
    let root = private_test_dir();
    let binding = binding();
    let base = 8;
    drop(SqliteConversationWriter::create(root.path(), &binding).unwrap());
    let mut writer = reserve_canonical_genesis(root.path(), &binding, base).unwrap();
    let open = || CanonicalSnapshot::open(root.path(), &binding, base).unwrap();
    let mut previous = canonical_revision(base, 4);
    let mut append = |body: &[u8]| {
        let current = canonical_revision(previous.session_seq + 1, previous.history_revision + 1);
        writer
            .append(CanonicalAppend {
                record_id: Uuid::new_v4(),
                previous,
                current,
                body,
            })
            .unwrap();
        previous = current;
    };
    let big = 256 * 1024;
    append(&deterministic_bytes(big));
    let pinned = open();
    append(&[0xff; chunks::ROOT]);
    let latest = open();
    assert!(!latest.tail_bytes_at_least(1, 0).unwrap());
    assert!(latest.tail_bytes_at_least(chunks::ROOT, 1).unwrap());
    assert!(!latest.tail_bytes_at_least(chunks::ROOT + 1, 1).unwrap());
    assert!(latest.tail_bytes_at_least(big + chunks::ROOT, 2).unwrap());
    assert!(
        !latest
            .tail_bytes_at_least(big + chunks::ROOT + 1, 2)
            .unwrap()
    );
    assert!(pinned.tail_bytes_at_least(big, 2).unwrap());
    assert!(!pinned.tail_bytes_at_least(big + 1, 2).unwrap());
    assert!(pinned.verified_tail().is_err());
    assert!(latest.verified_tail().is_err());
}

#[test]
fn canonical_chunk_corruption_blocks_read_and_cold_writer_admission() {
    let root = private_test_dir();
    let binding = binding();
    let base = 8;
    drop(SqliteConversationWriter::create(root.path(), &binding).unwrap());
    let mut writer = reserve_canonical_genesis(root.path(), &binding, base).unwrap();
    writer
        .append(CanonicalAppend {
            record_id: Uuid::new_v4(),
            previous: canonical_revision(base, 4),
            current: canonical_revision(base + 1, 5),
            body: &deterministic_bytes(256 * 1024),
        })
        .unwrap();
    drop(writer);

    let snapshot = CanonicalSnapshot::open(root.path(), &binding, base).unwrap();
    assert!(snapshot.verified_tail().is_err());
    snapshot.visit_after(base, |_| Ok(())).unwrap();
    let proof = snapshot.verified_tail().unwrap();
    drop(snapshot);
    assert!(
        CanonicalWriter::open_reusing(root.path(), &binding, base, Some(&proof))
            .unwrap()
            .1
    );
    let path = canonical_path(root.path(), &binding).unwrap();
    let db = Connection::open(&path).unwrap();
    assert_eq!(
        db.execute(
            "UPDATE conversation_chunks SET body=zeroblob(length(body))
             WHERE key=(SELECT key FROM conversation_chunks LIMIT 1)",
            [],
        )
        .unwrap(),
        1
    );
    drop(db);

    let snapshot = CanonicalSnapshot::open(root.path(), &binding, base).unwrap();
    let point_error = snapshot.read(base + 1, |_| Ok(())).unwrap_err();
    let sweep_error = snapshot
        .visit_owned_rows(
            |_| panic!("invalid payload reached the decoder"),
            |_: ()| Ok(()),
        )
        .unwrap_err();
    assert_eq!(format!("{point_error:#}"), format!("{sweep_error:#}"));
    assert!(snapshot.verified_tail().is_err());
    assert!(snapshot.visit_after(base, |_| Ok(())).is_err());
    assert!(CanonicalWriter::open_reusing(root.path(), &binding, base, Some(&proof)).is_err());
    assert!(CanonicalWriter::open(root.path(), &binding, base).is_err());
}

#[test]
fn canonical_body_corruption_blocks_read_prefix_and_cold_writer_admission() {
    let root = private_test_dir();
    let binding = binding();
    let base = 8;
    drop(SqliteConversationWriter::create(root.path(), &binding).unwrap());
    let mut writer = reserve_canonical_genesis(root.path(), &binding, base).unwrap();
    for session_seq in (base + 1)..=(base + 2) {
        writer
            .append(CanonicalAppend {
                record_id: Uuid::new_v4(),
                previous: canonical_revision(session_seq - 1, 4),
                current: canonical_revision(session_seq, 4),
                body: b"exact audited bytes",
            })
            .unwrap();
    }
    drop(writer);

    let snapshot = CanonicalSnapshot::open(root.path(), &binding, base).unwrap();
    assert!(snapshot.verified_tail().is_err());
    snapshot.visit_after(base, |_| Ok(())).unwrap();
    let proof = snapshot.verified_tail().unwrap();
    drop(snapshot);
    assert!(
        CanonicalWriter::open_reusing(root.path(), &binding, base, Some(&proof))
            .unwrap()
            .1
    );
    let path = canonical_path(root.path(), &binding).unwrap();
    let db = Connection::open(&path).unwrap();
    let mut bytes = db
        .query_row("SELECT payload FROM journal WHERE sequence=2", [], |r| {
            r.get::<_, Vec<u8>>(0)
        })
        .unwrap();
    *bytes.last_mut().unwrap() ^= 1;
    db.execute("UPDATE journal SET payload=?1 WHERE sequence=2", [&bytes])
        .unwrap();
    drop(db);

    let cold = CanonicalSnapshot::open(root.path(), &binding, base).unwrap();
    assert!(cold.read(base + 2, |_| Ok(())).is_err());
    assert!(cold.find(Uuid::new_v4(), |_| Ok(())).is_err());
    assert!(cold.visit_after(base, |_| Ok(())).is_err());
    assert!(CanonicalWriter::open_reusing(root.path(), &binding, base, Some(&proof)).is_err());
    assert!(CanonicalWriter::open(root.path(), &binding, base).is_err());
}

#[test]
fn active_chunk_reuse_rechecks_external_changes_and_equal_prefixes() {
    let root = private_test_dir();
    let binding = binding();
    drop(SqliteConversationWriter::create(root.path(), &binding).unwrap());
    let mut writer = reserve_canonical_genesis(root.path(), &binding, 0).unwrap();
    let bytes = deterministic_bytes(384 * 1024);
    let mut edited = bytes.clone();
    edited[128] ^= 1;
    let append = |writer: &mut CanonicalWriter, n, body: &[u8]| {
        writer.append(CanonicalAppend {
            record_id: Uuid::new_v4(),
            previous: canonical_revision(n, 4),
            current: canonical_revision(n + 1, 4),
            body,
        })
    };
    append(&mut writer, 0, &bytes).unwrap();
    append(&mut writer, 1, &edited).unwrap();
    let snapshot = CanonicalSnapshot::open(root.path(), &binding, 0).unwrap();
    snapshot
        .read(2, |r| {
            assert_eq!(r.body, edited);
            Ok(())
        })
        .unwrap();
    drop(snapshot);
    let db = Connection::open(canonical_path(root.path(), &binding).unwrap()).unwrap();
    let key = ring::digest::digest(&SHA256, &bytes[..chunks::boundary(&bytes)]);
    assert_eq!(
        db.execute(
            "UPDATE conversation_chunks SET body=zeroblob(length(body)) WHERE key=?1",
            [key.as_ref()]
        )
        .unwrap(),
        1
    );
    assert!(append(&mut writer, 2, &bytes).is_err());
    assert_eq!(writer.head().unwrap().session_seq, 2);
}

#[test]
fn materialized_state_commits_with_its_anchor_and_replays_only_the_suffix() {
    let root = private_test_dir();
    let binding = binding();
    let base = 500;
    drop(SqliteConversationWriter::create(root.path(), &binding).unwrap());
    let mut writer = reserve_canonical_genesis(root.path(), &binding, base).unwrap();
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, b"local fixture");
    let row = |i| CanonicalAppend {
        record_id: Uuid::new_v4(),
        previous: canonical_revision(base + i - 1, 4),
        current: canonical_revision(base + i, 4),
        body: b"event",
    };
    assert!(writer.append_with_state(row(1), Some((&key, &[]))).is_err());
    assert_eq!(writer.head().unwrap(), canonical_revision(base, 4));
    let state = vec![42; 140_000];
    writer
        .append_with_state(row(1), Some((&key, &state)))
        .unwrap();
    let pinned = CanonicalSnapshot::open(root.path(), &binding, base).unwrap();
    writer.append(row(2)).unwrap();
    let restored = CanonicalSnapshot::open(root.path(), &binding, base).unwrap();
    let load = |s: &CanonicalSnapshot| {
        s.working_state(
            &key,
            state.len(),
            |at, bytes| {
                assert_eq!(at, canonical_revision(base + 1, 4));
                assert_eq!(bytes, state);
                Ok(Vec::new())
            },
            |seen, row| {
                seen.push(row.receipt.current.session_seq);
                Ok(())
            },
        )
    };
    assert!(load(&pinned).unwrap().0.is_empty());
    let (seen, proof) = load(&restored).unwrap();
    assert_eq!(seen, [base + 2]);
    assert!(
        restored.verified_tail().is_err(),
        "restoring a suffix must not certify a complete audit"
    );
    drop(writer);
    let (mut writer, reused) =
        CanonicalWriter::open_reusing(root.path(), &binding, base, Some(&proof)).unwrap();
    assert!(reused);
    writer
        .append_with_state(row(3), Some((&key, b"smaller")))
        .unwrap();
    assert_eq!(load(&restored).unwrap().0, [base + 2]);
    drop(writer);
    let db = Connection::open(canonical_path(root.path(), &binding).unwrap()).unwrap();
    assert_eq!(
        db.query_row("SELECT count(*) FROM conversation_working", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        2
    );
    db.execute(
        "UPDATE conversation_working SET body=zeroblob(length(body)) WHERE page=1",
        [],
    )
    .unwrap();
    let corrupt = CanonicalSnapshot::open(root.path(), &binding, base).unwrap();
    assert!(
        corrupt
            .working_state(&key, state.len(), |_, _| Ok(()), |_, _| Ok(()))
            .is_err()
    );
    corrupt.visit_after(base, |_| Ok(())).unwrap();
    assert!(corrupt.verified_tail().is_ok());
}

#[test]
fn materialization_is_atomic_and_never_advances_the_journal() {
    let root = private_test_dir();
    let binding = binding();
    let base = 12;
    drop(SqliteConversationWriter::create(root.path(), &binding).unwrap());
    let mut writer = reserve_canonical_genesis(root.path(), &binding, base).unwrap();
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, b"fixture");
    let first = canonical_revision(base, 4);
    let tip = canonical_revision(base + 1, 5);
    assert!(
        writer
            .materialize_working_state(first, &key, b"no anchor")
            .is_err()
    );
    let receipt = writer
        .append(CanonicalAppend {
            record_id: Uuid::new_v4(),
            previous: first,
            current: tip,
            body: b"only row",
        })
        .unwrap();
    let open = || CanonicalSnapshot::open(root.path(), &binding, base).unwrap();
    let before = open();
    writer
        .materialize_working_state(tip, &key, b"verified")
        .unwrap();
    assert!(!before.has_working_state());
    assert!(writer.materialize_working_state(tip, &key, b"").is_err());
    assert!(
        writer
            .materialize_working_state(canonical_revision(base + 1, 6), &key, b"stale")
            .is_err()
    );
    let after = open();
    assert_eq!(after.head(), tip);
    assert_eq!(
        after.read(tip.session_seq, |r| Ok(r.receipt)).unwrap(),
        receipt
    );
    after
        .working_state(
            &key,
            1024,
            |at, bytes| {
                assert_eq!(at, tip);
                assert_eq!(bytes, b"verified");
                Ok(())
            },
            |_, _| panic!("unexpected tail"),
        )
        .unwrap();
}

#[test]
fn detached_state_checks_the_anchor_and_every_suffix_record_under_the_lease() {
    let root = private_test_dir();
    let binding = binding();
    let base = 12;
    drop(SqliteConversationWriter::create(root.path(), &binding).unwrap());
    let mut writer = reserve_canonical_genesis(root.path(), &binding, base).unwrap();
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, b"fixture");
    let state = vec![4; 150_000];
    let row = |i| CanonicalAppend {
        record_id: Uuid::new_v4(),
        previous: canonical_revision(base + i - 1, 4),
        current: canonical_revision(base + i, 4),
        body: b"event",
    };
    writer.append(row(1)).unwrap();
    writer
        .append_with_state(row(2), Some((&key, &state)))
        .unwrap();
    writer.append(row(3)).unwrap();
    writer.append(row(4)).unwrap();
    let mut copy = Vec::new();
    writer.copy_working_state(160_000, &mut copy).unwrap();
    assert!(writer.copy_working_state(100_000, std::io::sink()).is_err());
    drop(writer);
    let db = Connection::open(canonical_path(root.path(), &binding).unwrap()).unwrap();
    db.execute("DROP TABLE conversation_working", []).unwrap();
    let load = |snapshot: &CanonicalSnapshot, key, copy: &[u8]| {
        snapshot.restore_working_state(
            key,
            state.len(),
            Some(copy.to_vec()),
            |at, bytes| {
                assert_eq!(at, canonical_revision(base + 2, 4));
                assert_eq!(bytes, state);
                Ok(Vec::new())
            },
            |seen, row| {
                seen.push(row.receipt.current.session_seq);
                Ok(())
            },
        )
    };
    let open = || CanonicalSnapshot::open(root.path(), &binding, base).unwrap();
    let snapshot = open();
    let (seen, proof) = load(&snapshot, &key, &copy).unwrap();
    assert_eq!(seen, [base + 3, base + 4]);
    assert!(snapshot.verified_tail().is_err());
    let wrong = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, b"other");
    assert!(load(&snapshot, &wrong, &copy).is_err());
    assert!(load(&snapshot, &key, &copy[1..]).is_err());
    let admit = || CanonicalWriter::open_reusing(root.path(), &binding, base, Some(&proof));
    assert!(admit().unwrap().1);

    // Mutate a non-terminal suffix row after admission was staged. The head
    // and signed boundary alone cannot detect this change.
    let corrupt = |seq| {
        db.execute(
            "UPDATE journal SET payload=zeroblob(length(payload)) WHERE sequence=?1",
            [seq],
        )
        .unwrap()
    };
    let original: Vec<u8> = db
        .query_row("SELECT payload FROM journal WHERE sequence=3", [], |r| {
            r.get(0)
        })
        .unwrap();
    corrupt(3);
    assert!(admit().is_err());
    assert!(load(&open(), &key, &copy).is_err());
    db.execute("UPDATE journal SET payload=?1 WHERE sequence=3", [original])
        .unwrap();
    assert!(load(&open(), &key, &copy).is_ok());
    corrupt(2);
    assert!(load(&open(), &key, &copy).is_err());
}
