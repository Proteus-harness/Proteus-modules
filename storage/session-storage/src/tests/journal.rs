use super::*;

#[test]
fn idempotent_tool_result_and_settlement_use_the_revision_before_the_record() {
    use proteus_contracts::{
        contracts::{OperationOwner, WorkflowToolResultBinding},
        domain::{
            AgentTask, ToolCall, ToolCallResolution, ToolResult, new_execution_id, new_turn_id,
        },
        storage::journal::{ToolCallRecordPhase, ToolCallRecorded, ToolResultRecorded},
    };

    let fixtures = backends().into_iter().map(|kind| (Fixture::new(kind), 2));
    #[cfg(all(unix, feature = "private-conversation"))]
    // The canonical receiver allows at most one history revision per row.
    // Keep the legacy two-effect settlement case as its own coverage.
    let fixtures = fixtures.chain([(Fixture::with_service(StorageService::conversation()), 1)]);

    for (mut f, pending_results) in fixtures {
        let execution = new_execution_id();
        let turn = new_turn_id();
        let submit = |f: &mut Fixture, entry: JournalEntry| {
            let execution_id = match &entry {
                JournalEntry::HistoryMutated(_) | JournalEntry::TurnSettled(_) => None,
                _ => Some(execution),
            };
            let commit = StorageCommit {
                lease: f.lease.clone(),
                operation_id: new_record_id(),
                expected: f.revision,
                timestamp_ms: 1234,
                attribution: StorageRecordAttribution {
                    execution_id,
                    thread_id: Some(f.thread),
                    turn_id: Some(turn),
                },
                entry,
            };
            f.submit_append(commit.clone());
            (commit, f.revision)
        };
        let calls: Vec<_> = ["one", "two", "three"]
            .into_iter()
            .take(1 + pending_results)
            .map(|name| ToolCall::new(name, "read_file", serde_json::json!({"path":"fixture"})))
            .collect();
        let workspace = f.descriptor.workspace_path.clone();
        submit(
            &mut f,
            JournalEntry::TurnOpened(TurnOpened {
                task: AgentTask::new("capture effects", workspace),
                intent: None,
                base_history_revision: 0,
                module_epoch: 0,
                config_snapshot: serde_json::json!({}),
            }),
        );
        submit(
            &mut f,
            JournalEntry::HistoryMutated(HistoryMutated {
                previous_revision: 0,
                new_revision: 1,
                mutation: HistoryMutationKind::Checkpoint,
                messages: vec![
                    text("read"),
                    CanonicalMessage::new(
                        MessageRole::Assistant,
                        calls
                            .iter()
                            .cloned()
                            .map(|call| ContentPart::ToolCall { call })
                            .collect(),
                    ),
                ],
                compaction: None,
                tool_results: calls
                    .iter()
                    .cloned()
                    .map(WorkflowToolResultBinding::new)
                    .collect(),
            }),
        );
        let checkpoint = f.conversation(f.snapshot(), StorageHistoryPoint::Current);
        for call in &calls {
            submit(
                &mut f,
                JournalEntry::ToolCallRecorded(ToolCallRecorded {
                    call: call.clone(),
                    phase: ToolCallRecordPhase::Requested {
                        owner: OperationOwner::Workflow,
                    },
                }),
            );
            submit(
                &mut f,
                JournalEntry::ToolCallRecorded(ToolCallRecorded {
                    call: call.clone(),
                    phase: ToolCallRecordPhase::Resolved {
                        resolution: ToolCallResolution::Allowed,
                    },
                }),
            );
        }
        let (recorded, recorded_revision) = submit(
            &mut f,
            JournalEntry::ToolResultRecorded(ToolResultRecorded {
                result: ToolResult::ok(calls[0].id.clone(), "delivered result"),
            }),
        );
        assert_eq!(recorded_revision.history_revision, 2);
        let delivered = f.conversation(f.snapshot(), StorageHistoryPoint::Current);
        for call in &calls[1..] {
            submit(
                &mut f,
                JournalEntry::ToolEffectRecorded(ToolResultRecorded {
                    result: ToolResult::ok(call.id.clone(), "pending result"),
                }),
            );
        }
        let (settlement, settled_revision) = submit(
            &mut f,
            JournalEntry::TurnSettled(TurnSettled {
                status: TurnSettlementStatus::Canceled,
                output: None,
                error: None,
            }),
        );
        assert_eq!(
            settled_revision.history_revision,
            2 + pending_results as u64
        );

        // Captured results may be inserted inside the checkpoint. Later
        // delivery and settlement must not change either earlier revision.
        let snapshot = f.snapshot();
        for prior in [checkpoint, delivered] {
            let point = StorageHistoryPoint::Revision {
                history_revision: prior.revision.history_revision,
            };
            assert_eq!(f.conversation(snapshot.clone(), point), prior);
        }

        for (commit, revision) in [
            (recorded, recorded_revision),
            (settlement, settled_revision),
        ] {
            let mut wrong = commit.clone();
            wrong.expected.history_revision = revision.history_revision;
            assert!(
                f.service
                    .execute(SessionStorageRequest::Commit { commit: wrong })
                    .is_err()
            );
            let id = commit.operation_id;
            let SessionStorageResponse::Committed { ack } = f
                .service
                .execute(SessionStorageRequest::Commit { commit })
                .unwrap()
            else {
                panic!("operation retry lost the original ACK");
            };
            assert_eq!((ack.operation_id, ack.revision), (id, revision));
        }
        assert_eq!(f.snapshot().revision, settled_revision);
    }
}

#[test]
fn canceled_commit_status_leaves_the_journal_readable() {
    let mut f = Fixture::new(BackendKind::Jsonl);
    let mut operation_id = new_record_id();
    for _ in 0..8 {
        operation_id = f.append(vec![text("lookup fixture")]).operation_id;
    }
    let request = SessionStorageRequest::CommitStatus {
        session: f.descriptor.session.clone(),
        operation_id,
    };
    crate::diagnostics::reset();
    let error = f
        .service
        .execute_with_cancellation(request.clone(), &|| crate::diagnostics::get().decoded >= 2)
        .unwrap_err();
    assert_eq!(error.to_string(), "storage read canceled");
    assert!(crate::diagnostics::get().decoded < 8);
    assert!(matches!(
        f.service.execute(request).unwrap(),
        SessionStorageResponse::CommitStatus { ack: Some(_) }
    ));
}

#[test]
fn independent_backends_commit_reopen_and_reconcile_lost_ack_without_duplicate() {
    for kind in backends() {
        let mut f = Fixture::new(kind);
        let message = text("one durable effect");
        let commit = f.append(vec![message.clone()]);
        let initial = f
            .service
            .execute(SessionStorageRequest::CommitStatus {
                session: f.descriptor.session.clone(),
                operation_id: commit.operation_id,
            })
            .unwrap();
        let repeated = f
            .service
            .execute(SessionStorageRequest::Commit {
                commit: commit.clone(),
            })
            .unwrap();
        let SessionStorageResponse::CommitStatus { ack: Some(initial) } = initial else {
            panic!()
        };
        assert_eq!(
            repeated,
            SessionStorageResponse::Committed {
                ack: initial.clone()
            }
        );
        let session = f.descriptor.session.clone();
        let expected_revision = f.revision;
        drop(f.service);
        let service = StorageService::new(kind);
        let SessionStorageResponse::Writer { lease, revision } = service
            .execute(SessionStorageRequest::AcquireWriter {
                session: session.clone(),
            })
            .unwrap()
        else {
            panic!()
        };
        assert_eq!(revision, expected_revision);
        let mut commit = commit;
        commit.lease = lease;
        assert_eq!(
            service
                .execute(SessionStorageRequest::Commit { commit })
                .unwrap(),
            SessionStorageResponse::Committed { ack: initial }
        );
        let SessionStorageResponse::Snapshot { snapshot } = service
            .execute(SessionStorageRequest::OpenSnapshot { session })
            .unwrap()
        else {
            panic!()
        };
        let SessionStorageResponse::Records { page } = service
            .execute(SessionStorageRequest::ReadRecords {
                snapshot,
                after_seq: 0,
                limit: 10,
            })
            .unwrap()
        else {
            panic!()
        };
        assert_eq!(page.records.len(), 1);
        let exists = f.descriptor.local_path.clone().unwrap();
        match kind {
            BackendKind::Jsonl => assert!(
                exists.join("journal.jsonl").is_file() && !exists.join("journal.sqlite").exists()
            ),
            BackendKind::Sqlite => assert!(
                exists.join("journal.sqlite").is_file() && !exists.join("journal.jsonl").exists()
            ),
        }
    }
}

#[test]
fn same_operation_id_with_different_content_is_conflict() {
    for kind in backends() {
        let mut f = Fixture::new(kind);
        let mut commit = f.append(vec![text("original")]);
        let JournalEntry::HistoryMutated(change) = &mut commit.entry else {
            panic!()
        };
        change.messages = vec![text("different")];
        assert!(
            f.service
                .execute(SessionStorageRequest::Commit { commit })
                .is_err()
        );
        assert_eq!(
            f.conversation(f.snapshot(), StorageHistoryPoint::Current)
                .messages
                .len(),
            1
        );
    }
}

#[test]
fn commit_status_checks_complete_suffix_even_after_matching_a_record() {
    use std::io::Write;

    for kind in backends() {
        let mut f = Fixture::new(kind);
        let operation = f.append(vec![text("first committed record")]).operation_id;
        f.append(vec![text("later committed record")]);
        let request = |operation_id| SessionStorageRequest::CommitStatus {
            session: f.descriptor.session.clone(),
            operation_id,
        };
        assert!(matches!(
            f.service.execute(request(operation)).unwrap(),
            SessionStorageResponse::CommitStatus { ack: Some(_) }
        ));
        f.service
            .execute(SessionStorageRequest::ReleaseWriter {
                lease: f.lease.clone(),
            })
            .unwrap();

        let path = f.descriptor.record_location.clone().unwrap();
        match kind {
            BackendKind::Jsonl => {
                std::fs::OpenOptions::new()
                    .append(true)
                    .open(&path)
                    .unwrap()
                    .write_all(b"invalid complete record\n")
                    .unwrap();
            }
            BackendKind::Sqlite => {
                let db = rusqlite::Connection::open(&path).unwrap();
                assert_eq!(
                    db.execute(
                        "UPDATE journal SET payload=?1 WHERE sequence=2",
                        [b"invalid record".as_slice()],
                    )
                    .unwrap(),
                    1
                );
            }
        }
        let stored = std::fs::read(&path).unwrap();
        assert!(f.service.execute(request(operation)).is_err());
        assert!(f.service.execute(request(new_record_id())).is_err());
        assert_eq!(std::fs::read(path).unwrap(), stored);
    }
}

#[test]
fn snapshots_are_immutable_prefixes_and_released_prefix_can_be_compared() {
    for kind in backends() {
        let mut f = Fixture::new(kind);
        let a = text("A");
        let b = text("B");
        f.append(vec![a.clone()]);
        let old = f.snapshot();
        f.append(vec![b.clone()]);
        let current = f.snapshot();
        assert_eq!(
            f.conversation(old.clone(), StorageHistoryPoint::Current)
                .messages,
            [a.clone()]
        );
        assert_eq!(
            f.conversation(current.clone(), StorageHistoryPoint::Current)
                .messages,
            [a, b]
        );
        f.service
            .execute(SessionStorageRequest::ReleaseSnapshot {
                snapshot: old.clone(),
            })
            .unwrap();
        assert_eq!(
            f.service
                .execute(SessionStorageRequest::CompareSnapshots {
                    snapshot: current,
                    prefix: old
                })
                .unwrap(),
            SessionStorageResponse::SnapshotPrefix { matches: true }
        );
    }
}

#[test]
fn opaque_checkpoint_can_read_original_history_without_interpreting_provider_data() {
    for kind in backends() {
        let mut f = Fixture::new(kind);
        let user = text("preserve original");
        f.append(vec![user.clone()]);
        let checkpoint = CanonicalMessage::from_parts(
            MessageRole::Assistant,
            vec![CanonicalPart::new(
                PartProvenance::Compactor,
                PartScope::Conversation,
                ContentPart::Opaque {
                    format: "example.opaque/v1".into(),
                    data: serde_json::json!({"cipher":"untouched"}),
                },
            )],
        );
        let mut report = HistoryCompactionReport::unchanged(1, None);
        report.changed = true;
        let commit = StorageCommit {
            lease: f.lease.clone(),
            operation_id: new_record_id(),
            expected: f.revision,
            timestamp_ms: 2,
            attribution: StorageRecordAttribution {
                execution_id: None,
                thread_id: Some(f.thread),
                turn_id: None,
            },
            entry: JournalEntry::HistoryMutated(HistoryMutated {
                previous_revision: 1,
                new_revision: 2,
                mutation: HistoryMutationKind::Replace,
                messages: vec![user.clone(), checkpoint.clone()],
                compaction: Some(report),
                tool_results: vec![],
            }),
        };
        f.service
            .execute(SessionStorageRequest::Commit { commit })
            .unwrap();
        let current = f.snapshot();
        assert_eq!(
            f.conversation(current.clone(), StorageHistoryPoint::Current)
                .messages,
            [user.clone(), checkpoint.clone()]
        );
        assert_eq!(
            f.conversation(
                current,
                StorageHistoryPoint::BeforeReplacement {
                    part_id: checkpoint.parts[0].part_id
                }
            )
            .messages,
            [user]
        );
    }
}

#[test]
fn historical_reads_keep_replaced_rows_without_later_suffixes_or_resets() {
    for kind in backends() {
        let mut f = Fixture::new(kind);
        let original = text("earlier revision");
        let later = CanonicalMessage::text(MessageRole::Assistant, "later reply");
        f.append_owned(vec![original.clone()]);
        let earlier_revision = f.revision.history_revision;
        f.append_owned(vec![later.clone()]);
        let before_replacement = f.revision;
        let checkpoint = CanonicalMessage::text(MessageRole::Assistant, "compacted checkpoint");
        let part = checkpoint.parts[0].part_id;

        let replace = |f: &Fixture, messages, compaction| StorageCommit {
            lease: f.lease.clone(),
            operation_id: new_record_id(),
            expected: f.revision,
            timestamp_ms: 4567,
            attribution: StorageRecordAttribution {
                execution_id: None,
                thread_id: Some(f.thread),
                turn_id: None,
            },
            entry: JournalEntry::HistoryMutated(HistoryMutated {
                previous_revision: f.revision.history_revision,
                new_revision: f.revision.history_revision + 1,
                mutation: HistoryMutationKind::Replace,
                messages,
                compaction,
                tool_results: vec![],
            }),
        };
        let mut report = HistoryCompactionReport::unchanged(2, None);
        report.changed = true;
        let compact = replace(&f, vec![original.clone(), checkpoint.clone()], Some(report));
        f.submit_append(compact);
        let after = text("message after compaction");
        f.append_owned(vec![after.clone()]);
        let snapshot = f.snapshot();
        let prior = StorageHistoryPoint::Revision {
            history_revision: earlier_revision,
        };
        let before = StorageHistoryPoint::BeforeReplacement { part_id: part };
        let older = f.conversation(snapshot.clone(), prior.clone());
        assert_eq!(older.revision.history_revision, earlier_revision);
        assert_eq!(older.messages, [original.clone()]);
        let retired = f.conversation(snapshot.clone(), before.clone());
        assert_eq!(retired.revision, before_replacement);
        assert_eq!(retired.messages, [original.clone(), later]);
        assert_eq!(
            f.conversation(snapshot.clone(), StorageHistoryPoint::Current)
                .messages,
            [original.clone(), checkpoint, after],
        );

        let clean = text("fresh branch");
        let reset = replace(&f, vec![clean.clone()], None);
        f.submit_append(reset);
        let after_reset = f.snapshot();
        for point in [prior.clone(), before] {
            let error = f
                .service
                .execute(SessionStorageRequest::ReadConversation {
                    snapshot: after_reset.clone(),
                    point,
                })
                .unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("unavailable after the latest reset")
            );
        }
        assert_eq!(
            f.conversation(after_reset, StorageHistoryPoint::Current)
                .messages,
            [clean],
        );
        assert_eq!(f.conversation(snapshot, prior).messages, [original]);
    }
}

#[test]
fn jsonl_writer_reopen_reuses_the_bounded_spill_for_multi_buffer_lines() {
    use crate::backend::{JournalBackend, Jsonl};

    let mut f = Fixture::new(BackendKind::Jsonl);
    let expected: Vec<_> = (0..6)
        .map(|i| {
            text(&format!(
                "ordinary paragraph {i}: {}",
                "x".repeat(72 * 1024)
            ))
        })
        .collect();
    for message in &expected {
        f.append(vec![message.clone()]);
    }
    let session = f.descriptor.session.clone();
    let path = f.descriptor.local_path.clone().unwrap();
    let journal = path.join("journal.jsonl");
    let raw = std::fs::read(&journal).unwrap();
    let lengths: Vec<_> = raw
        .split_inclusive(|&byte| byte == b'\n')
        .map(<[u8]>::len)
        .collect();
    assert_eq!(lengths.len(), expected.len());
    assert!(!path.join("blobs").exists());
    assert!(
        lengths
            .iter()
            .all(|&len| len > 64 * 1024 && len < 128 * 1024),
        "ordinary inline rows must need a temporary spill"
    );

    // The production recovery uses the same borrowed scratch entry point.
    // Verify a real producer's complete >buffer lines stay in that one Vec.
    let mut source = Jsonl::new().snapshot(&path, session.session_id).unwrap();
    let mut scratch = Vec::new();
    for (index, &length) in lengths.iter().enumerate() {
        let allocation = scratch.as_ptr();
        let had_capacity = scratch.capacity() >= length;
        let record = source.next_with_scratch(&mut scratch).unwrap().unwrap();
        assert_eq!(record.session_seq, index as u64 + 1);
        assert_eq!(scratch.len(), length);
        assert!(scratch.capacity() <= 128 * 1024);
        if index > 0 {
            assert!(
                had_capacity,
                "ordinary full-sized first fill retains the spill"
            );
            assert_eq!(scratch.as_ptr(), allocation);
        }
    }
    assert_eq!(source.next_with_scratch(&mut scratch).unwrap(), None);
    let fingerprint = source.consumed_fingerprint();
    assert_eq!(fingerprint, crate::io::sha256_hex(&raw));
    drop(source);

    // Actual writer first-open, resident history and head readback unchanged.
    let want = f.revision;
    f.service
        .execute(SessionStorageRequest::ReleaseWriter {
            lease: f.lease.clone(),
        })
        .unwrap();
    let fresh = StorageService::new(BackendKind::Jsonl);
    let SessionStorageResponse::Writer { lease, revision } = fresh
        .execute(SessionStorageRequest::AcquireWriter {
            session: session.clone(),
        })
        .unwrap()
    else {
        panic!("reopened writer");
    };
    assert_eq!(revision, want);
    let SessionStorageResponse::Resumed { state } = fresh
        .execute(SessionStorageRequest::Resume { lease })
        .unwrap()
    else {
        panic!("reopened state");
    };
    assert_eq!(state.conversation.revision, revision);
    assert_eq!(state.conversation.messages, expected);
    let SessionStorageResponse::Snapshot { snapshot } = fresh
        .execute(SessionStorageRequest::OpenSnapshot { session })
        .unwrap()
    else {
        panic!("reopened snapshot");
    };
    assert_eq!(snapshot.revision, revision);
    assert_eq!(snapshot.content_sha256, fingerprint);
    assert_eq!(std::fs::read(&journal).unwrap(), raw);
}

#[test]
fn jsonl_torn_tail_is_read_only_until_writer_recovery() {
    use std::io::Write;
    let mut f = Fixture::new(BackendKind::Jsonl);
    let message = text("committed");
    f.append(vec![message.clone()]);
    f.service
        .execute(SessionStorageRequest::ReleaseWriter {
            lease: f.lease.clone(),
        })
        .unwrap();
    let path = f
        .descriptor
        .local_path
        .clone()
        .unwrap()
        .join("journal.jsonl");
    let valid = std::fs::read(&path).unwrap();
    std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(b"{\"interrupted\":")
        .unwrap();
    let broken = std::fs::read(&path).unwrap();
    assert_eq!(
        f.conversation(f.snapshot(), StorageHistoryPoint::Current)
            .messages,
        [message]
    );
    assert_eq!(
        std::fs::read(&path).unwrap(),
        broken,
        "read-only inspection must not repair tail"
    );
    let SessionStorageResponse::Writer { lease, .. } = f
        .service
        .execute(SessionStorageRequest::AcquireWriter {
            session: f.descriptor.session.clone(),
        })
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(std::fs::read(&path).unwrap(), valid);
    f.lease = lease;
    f.append(vec![text("after recovery")]);
}

#[test]
fn corrupted_complete_record_is_not_treated_as_torn_tail() {
    use std::io::Write;
    let mut f = Fixture::new(BackendKind::Jsonl);
    f.append(vec![text("committed")]);
    f.service
        .execute(SessionStorageRequest::ReleaseWriter {
            lease: f.lease.clone(),
        })
        .unwrap();
    let path = f
        .descriptor
        .local_path
        .clone()
        .unwrap()
        .join("journal.jsonl");
    std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(b"corruption\n")
        .unwrap();
    let original = std::fs::read(&path).unwrap();
    assert!(
        f.service
            .execute(SessionStorageRequest::OpenSnapshot {
                session: f.descriptor.session.clone()
            })
            .is_err()
    );
    assert!(
        f.service
            .execute(SessionStorageRequest::AcquireWriter {
                session: f.descriptor.session
            })
            .is_err()
    );
    assert_eq!(std::fs::read(path).unwrap(), original);
}

#[test]
fn explicit_reset_bounds_old_history_lookups() {
    for kind in backends() {
        let mut f = Fixture::new(kind);
        f.append(vec![text("discarded branch")]);
        let commit = StorageCommit {
            lease: f.lease.clone(),
            operation_id: new_record_id(),
            expected: f.revision,
            timestamp_ms: 2,
            attribution: StorageRecordAttribution {
                execution_id: None,
                thread_id: Some(f.thread),
                turn_id: None,
            },
            entry: JournalEntry::HistoryMutated(HistoryMutated {
                previous_revision: 1,
                new_revision: 2,
                mutation: HistoryMutationKind::Replace,
                messages: vec![],
                compaction: None,
                tool_results: vec![],
            }),
        };
        f.service
            .execute(SessionStorageRequest::Commit { commit })
            .unwrap();
        let snapshot = f.snapshot();
        assert!(
            f.service
                .execute(SessionStorageRequest::ReadConversation {
                    snapshot,
                    point: StorageHistoryPoint::Revision {
                        history_revision: 1
                    }
                })
                .is_err()
        );
    }
}

#[test]
fn warm_snapshot_open_uses_only_prefix_metadata_while_execution_recovery_stays_strict() {
    for kind in backends() {
        let mut f = Fixture::new(kind);
        f.append(vec![text(&"large history".repeat(40_000))]);
        let initial = f.snapshot();
        crate::diagnostics::reset();
        let warm = f.snapshot();
        let cost = crate::diagnostics::get();
        assert_eq!(cost.decoded, 0);
        assert_eq!(cost.fingerprint_bytes, 0);
        assert_eq!(initial.revision, warm.revision);
        assert_eq!(initial.content_sha256, warm.content_sha256);
        for page in 0..3 {
            f.service
                .execute(SessionStorageRequest::WriteCache {
                    session: f.descriptor.session.clone(),
                    key: format!("warm-page-{page}"),
                    source: warm.clone(),
                    value: serde_json::json!({"rows": ["display cache"]}),
                })
                .unwrap();
        }
        assert_eq!(crate::diagnostics::get().decoded, 0);
        assert_eq!(crate::diagnostics::get().fingerprint_bytes, 0);
        f.conversation(warm, StorageHistoryPoint::Current);
        assert!(
            crate::diagnostics::get().decoded > 0,
            "canonical history reads still validate their pinned prefix"
        );
        f.service
            .execute(SessionStorageRequest::ReleaseWriter {
                lease: f.lease.clone(),
            })
            .unwrap();
        crate::diagnostics::reset();
        let SessionStorageResponse::Writer { lease, .. } = f
            .service
            .execute(SessionStorageRequest::AcquireWriter {
                session: f.descriptor.session.clone(),
            })
            .unwrap()
        else {
            panic!()
        };
        f.lease = lease;
        assert!(
            crate::diagnostics::get().decoded > 0,
            "writer recovery must not trust the read-only prefix cache"
        );
        crate::diagnostics::reset();
        f.append(vec![text("new history invalidates the prefix cache")]);
        let new = f.snapshot();
        assert_eq!(crate::diagnostics::get().decoded, 0);
        assert_eq!(crate::diagnostics::get().fingerprint_bytes, 0);
        assert_eq!(new.revision.session_seq, 2);
    }
}

#[test]
fn rejected_prospective_validation_reloads_canonical_state_before_next_commit() {
    for kind in backends() {
        let mut f = Fixture::new(kind);
        let previous = f.append(vec![text("durable first message")]);
        let mut invalid = previous;
        invalid.operation_id = new_record_id();
        invalid.expected = f.revision;
        // Structurally valid, but the previous history revision is stale.
        assert!(
            f.service
                .execute(SessionStorageRequest::Commit { commit: invalid })
                .is_err()
        );
        f.append(vec![text("valid next message")]);
        let snapshot = f.snapshot();
        let history = f.conversation(snapshot, StorageHistoryPoint::Current);
        assert_eq!(history.revision.session_seq, 2);
        assert_eq!(history.revision.history_revision, 2);
        assert_eq!(history.messages.len(), 2);
    }
}

#[test]
fn compact_ack_can_reuse_only_a_fresh_unchanged_entry() {
    for kind in backends() {
        let f = Fixture::new(kind);
        let request = SessionStorageRequest::Commit {
            commit: f.append_record(vec![text("unchanged")]),
        };
        let (ack, exact) = f.service.commit_with_identity(request.clone()).unwrap();
        assert!(exact);
        let (retry, exact) = f.service.commit_with_identity(request).unwrap();
        assert_eq!(ack, retry);
        assert!(!exact);

        let f = Fixture::new(kind);
        let mut message = text("sensitive");
        message.metadata = serde_json::json!({"api_key":"do not persist"}).into();
        let request = SessionStorageRequest::Commit {
            commit: f.append_record(vec![message]),
        };
        let (ack, exact) = f.service.commit_with_identity(request).unwrap();
        assert!(!exact);
        let encoded = serde_json::to_string(&ack).unwrap();
        assert!(encoded.contains("[REDACTED]"));
        assert!(!encoded.contains("do not persist"));
    }
}
