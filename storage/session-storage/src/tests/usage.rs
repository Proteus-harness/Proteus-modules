use super::*;
use proteus_contracts::{
    contracts::{ModelCallOrigin, OperationOwner},
    domain::{
        AgentOutput, AgentTask, ModelRef, ModelUsageStatus, TurnId, new_exchange_id,
        new_execution_id, new_turn_id,
    },
    model_standard::{
        CanonicalModelRequest, CanonicalModelResponse, FinishReason, ModelFailure,
        ModelFailureKind, TokenUsage,
    },
};

fn commit(f: &mut Fixture, attribution: StorageRecordAttribution, entry: JournalEntry) {
    let SessionStorageResponse::Committed { ack } = f
        .service
        .execute(SessionStorageRequest::Commit {
            commit: StorageCommit {
                lease: f.lease.clone(),
                operation_id: new_record_id(),
                expected: f.revision,
                timestamp_ms: 100 + f.revision.session_seq as i64,
                attribution,
                entry,
            },
        })
        .unwrap()
    else {
        panic!("missing commit");
    };
    f.revision = ack.revision;
}

fn add_turn(f: &mut Fixture, failed: bool) -> TurnId {
    add_turn_with_model(f, failed, "usage")
}

fn add_turn_with_model(f: &mut Fixture, failed: bool, name: &str) -> TurnId {
    add_turn_with_model_record(f, failed, name, false)
}

fn add_turn_with_model_record(f: &mut Fixture, failed: bool, name: &str, summary: bool) -> TurnId {
    let turn = new_turn_id();
    let owner = || StorageRecordAttribution {
        execution_id: Some(new_execution_id()),
        thread_id: Some(f.thread),
        turn_id: Some(turn),
    };
    let model_owner = owner();
    let exchange_id = new_exchange_id();
    let path = f.descriptor.workspace_path.clone();
    let revision = f.revision.history_revision;
    commit(
        f,
        model_owner.clone(),
        JournalEntry::TurnOpened(TurnOpened {
            task: AgentTask::new("usage fixture", path),
            intent: None,
            base_history_revision: revision,
            module_epoch: 0,
            config_snapshot: serde_json::json!({}),
        }),
    );
    let mut request = CanonicalModelRequest::new(
        ModelRef::new("synthetic", name),
        vec![text("ordinary model request")],
    );
    let entry = if summary {
        request.reasoning.effort = Some("high".into());
        request.limits.max_output_tokens = Some(321);
        JournalEntry::ModelRequestSummaryRecorded(
            proteus_contracts::storage::journal::ModelRequestSummaryRecorded {
                exchange_id,
                origin: ModelCallOrigin::Direct,
                owner: OperationOwner::Workflow,
                encoded_request_bytes: crate::io::compact_json_len(&request).unwrap(),
                message_count: request.messages.len(),
                tool_count: request.tools.len(),
                model: request.model,
                operation: request.operation,
                limits: request.limits,
                reasoning: request.reasoning,
            },
        )
    } else {
        JournalEntry::ModelRequestRecorded(ModelRequestRecorded {
            exchange_id,
            origin: ModelCallOrigin::Direct,
            owner: OperationOwner::Workflow,
            request,
        })
    };
    commit(f, model_owner.clone(), entry);
    let outcome = if failed {
        ModelResponseOutcome::Error {
            failure: ModelFailure::new(ModelFailureKind::Other, "fixture model unavailable"),
        }
    } else {
        ModelResponseOutcome::Response {
            response: CanonicalModelResponse::new(
                CanonicalMessage::text(MessageRole::Assistant, "ordinary answer"),
                vec![],
                FinishReason::Stop,
            )
            .with_usage(TokenUsage::new(120, 30)),
        }
    };
    commit(
        f,
        model_owner.clone(),
        JournalEntry::ModelResponseRecorded(ModelResponseRecorded {
            exchange_id,
            outcome,
        }),
    );
    commit(
        f,
        StorageRecordAttribution {
            execution_id: None,
            ..model_owner
        },
        JournalEntry::TurnSettled(TurnSettled {
            status: if failed {
                TurnSettlementStatus::Error
            } else {
                TurnSettlementStatus::Success
            },
            output: (!failed).then(|| AgentOutput::text("done")),
            error: failed.then(|| "fixture model unavailable".into()),
        }),
    );
    turn
}

fn read(f: &Fixture, snapshot: &StorageSnapshot) -> SessionStorageResponse {
    let req = SessionStorageRequest::ReadUsage {
        snapshot: snapshot.clone(),
    };
    let out = f.service.execute(req.clone()).unwrap();
    req.validate_response(&out).unwrap();
    out
}

#[cfg(all(unix, feature = "private-conversation"))]
pub(crate) fn mixed_request_fixture() -> (
    Fixture,
    StorageSnapshot,
    proteus_contracts::domain::SessionUsageSnapshot,
) {
    let mut f = Fixture::with_service(StorageService::conversation());
    f.append(vec![text("one visible entry")]);
    add_turn_with_model_record(&mut f, false, "ordinary", false);
    add_turn_with_model_record(&mut f, true, "archived", true);
    let snapshot = f.snapshot();
    let SessionStorageResponse::Usage { usage } = read(&f, &snapshot) else {
        panic!()
    };
    (f, snapshot, usage)
}

#[test]
fn sqlite_restarts_from_transactional_projection_and_rejects_an_edited_journal() {
    use SessionStorageRequest::*;
    let mut f = Fixture::new(BackendKind::Sqlite);
    f.append(vec![text("one visible entry")]);
    for _ in 0..4 {
        add_turn(&mut f, false);
    }
    let session = f.descriptor.session.clone();
    f.service
        .execute(ReleaseWriter {
            lease: f.lease.clone(),
        })
        .unwrap();
    f.service = StorageService::new(BackendKind::Sqlite);

    crate::diagnostics::reset();
    let head = f.snapshot();
    let SessionStorageResponse::Usage { usage } = read(&f, &head) else {
        panic!("expected usage");
    };
    assert_eq!(usage.requests.len(), 4);
    assert_eq!(crate::diagnostics::get().decoded, 0);
    assert_eq!(crate::diagnostics::get().fingerprint_bytes, 0);

    let tail = |source| {
        f.service
            .execute(ReadDisplayTail {
                session: session.clone(),
                source,
            })
            .unwrap()
    };
    assert_eq!(
        tail(Some(head)),
        SessionStorageResponse::DisplayTail {
            records: vec![],
            source_matches: true
        }
    );
    let SessionStorageResponse::DisplayTail {
        records,
        source_matches: false,
    } = tail(None)
    else {
        panic!("expected indexed tail");
    };
    assert_eq!(records.len(), 13);
    assert!(
        records
            .iter()
            .all(|record| record.entry.kind().is_display_record())
    );

    crate::diagnostics::reset();
    let SessionStorageResponse::Writer { lease, revision } = f
        .service
        .execute(AcquireWriter {
            session: session.clone(),
        })
        .unwrap()
    else {
        panic!("expected restored writer");
    };
    assert_eq!(revision, f.revision);
    assert_eq!(crate::diagnostics::get().decoded, 0);
    f.lease = lease;
    f.append(vec![text("one suffix")]);
    f.service
        .execute(ReleaseWriter {
            lease: f.lease.clone(),
        })
        .unwrap();

    let db = f.descriptor.record_location.as_ref().unwrap();
    let conn = rusqlite::Connection::open(db).unwrap();
    conn.execute(
        "UPDATE storage_checkpoint SET fold=zeroblob(length(fold))",
        [],
    )
    .unwrap();
    f.service = StorageService::new(BackendKind::Sqlite);
    crate::diagnostics::reset();
    let SessionStorageResponse::Writer { lease, revision } = f
        .service
        .execute(AcquireWriter {
            session: session.clone(),
        })
        .unwrap()
    else {
        panic!("expected repaired writer");
    };
    assert_eq!(revision, f.revision);
    assert_eq!(crate::diagnostics::get().decoded, revision.session_seq);
    f.service.execute(ReleaseWriter { lease }).unwrap();
    conn.execute("UPDATE journal SET payload=x'01' WHERE sequence=1", [])
        .unwrap();
    let restarted = StorageService::new(BackendKind::Sqlite);
    assert!(restarted.execute(AcquireWriter { session }).is_err());
}

#[test]
fn canceled_historical_usage_read_releases_its_journal_scan() {
    let mut f = Fixture::new(BackendKind::Jsonl);
    add_turn(&mut f, false);
    add_turn(&mut f, true);
    let pinned = f.snapshot();
    add_turn(&mut f, false);
    let request = SessionStorageRequest::ReadUsage {
        snapshot: pinned.clone(),
    };
    crate::diagnostics::reset();
    let error = f
        .service
        .execute_with_cancellation(request, &|| crate::diagnostics::get().decoded >= 2)
        .unwrap_err();
    assert_eq!(error.to_string(), "storage read canceled");
    assert!(crate::diagnostics::get().decoded < pinned.revision.session_seq);
    let SessionStorageResponse::Usage { usage } = read(&f, &pinned) else {
        panic!("missing usage");
    };
    assert_eq!(usage.requests.len(), 2);
}

#[test]
fn current_conversation_matches_the_full_display_projection_at_the_pinned_revision() {
    for kind in backends() {
        let mut f = Fixture::new(kind);
        f.append(vec![text("current-only usage-rich fixture")]);
        add_turn(&mut f, false);
        add_turn(&mut f, true);
        let SessionStorageResponse::DisplaySnapshot {
            projection: Some(full),
        } = f
            .service
            .execute(SessionStorageRequest::OpenDisplaySnapshot {
                session: f.descriptor.session.clone(),
            })
            .unwrap()
        else {
            panic!("missing display projection");
        };

        let old = full.snapshot;
        let expected = SessionStorageResponse::Conversation {
            conversation: full.state.conversation,
        };
        let SessionStorageResponse::Conversation { conversation } = &expected else {
            unreachable!()
        };
        assert!(!conversation.model_context.is_empty());
        assert_eq!(full.state.usage.requests.len(), 2);
        let expected_usage = SessionStorageResponse::Usage {
            usage: full.state.usage,
        };
        let read_current = |fixture: &Fixture| {
            let req = SessionStorageRequest::ReadConversation {
                snapshot: old.clone(),
                point: StorageHistoryPoint::Current,
            };
            let out = fixture.service.execute(req.clone()).unwrap();
            req.validate_response(&out).unwrap();
            assert_eq!(
                serde_json::to_vec(&out).unwrap(),
                serde_json::to_vec(&expected).unwrap()
            );
        };
        crate::diagnostics::reset();
        read_current(&f);
        assert_eq!(
            crate::diagnostics::get().decoded,
            old.revision.session_seq,
            "the read-only fold still decodes the complete fixed prefix"
        );
        assert_eq!(read(&f, &old), expected_usage);
        // An unrelated later writer suffix is not visible through the old
        // display handle, even though current conversation has another fold.
        add_turn(&mut f, false);
        read_current(&f);
        assert_eq!(read(&f, &old), expected_usage);
    }
}

#[test]
fn read_usage_holds_the_same_prefix_without_losing_conversation_context() {
    for kind in backends() {
        let mut f = Fixture::new(kind);
        let a = text("first retained row");
        f.append(vec![a.clone()]);
        add_turn(&mut f, false);
        add_turn(&mut f, true);
        let older = f.snapshot();
        let old_usage = read(&f, &older);
        let SessionStorageResponse::Usage { usage } = &old_usage else {
            panic!("missing usage")
        };
        assert_eq!(usage.requests.len(), 2);
        assert_eq!(usage.requests[0].status, ModelUsageStatus::Completed);
        assert_eq!(usage.requests[0].usage, Some(TokenUsage::new(120, 30)));
        assert_eq!(usage.requests[1].status, ModelUsageStatus::Error);
        let current_history = f.conversation(older.clone(), StorageHistoryPoint::Current);
        assert_eq!(current_history.messages, [a]);
        assert!(!current_history.model_context.is_empty());

        add_turn(&mut f, false);
        assert_eq!(old_usage, read(&f, &older));
        assert_eq!(
            current_history,
            f.conversation(older.clone(), StorageHistoryPoint::Current)
        );
        let new = f.snapshot();
        let SessionStorageResponse::Usage { usage } = read(&f, &new) else {
            panic!("missing usage")
        };
        assert_eq!(usage.requests.len(), 3);
        assert_eq!(new.revision.session_seq, older.revision.session_seq + 4);

        let terminal = SessionStorageRequest::ReadRecords {
            snapshot: older.clone(),
            after_seq: older.revision.session_seq - 1,
            limit: 2,
        };
        let reply = f.service.execute(terminal.clone()).unwrap();
        terminal.validate_response(&reply).unwrap();
        let SessionStorageResponse::Records { page } = reply else {
            panic!("missing terminal page")
        };
        assert_eq!(page.records.len(), 1);
        assert!(matches!(
            page.records[0].entry,
            JournalEntry::TurnSettled(_)
        ));
        assert!(page.next_after_seq.is_none());
    }
}

#[test]
fn cold_catalog_matches_strict_model_turn_history_and_audit() {
    for kind in backends() {
        let mut f = Fixture::new(kind);
        f.append(vec![text("  первый чат 🦀  ")]);
        add_turn(&mut f, false);
        add_turn(&mut f, true);
        f.append(vec![text("latest history message")]);

        // The full display fold provides an independent, strictly validated
        // reference for the catalog's history, revision and content digest.
        let SessionStorageResponse::DisplaySnapshot {
            projection: Some(full),
        } = f
            .service
            .execute(SessionStorageRequest::OpenDisplaySnapshot {
                session: f.descriptor.session.clone(),
            })
            .unwrap()
        else {
            panic!("missing strict display snapshot");
        };
        assert_eq!(full.state.conversation.messages.len(), 2);
        assert_eq!(full.state.usage.requests.len(), 2);
        assert!(!full.state.conversation.model_context.is_empty());

        // Use a fresh reader and remove only the fixture's disposable index,
        // so a success from either warm layer cannot mask the cold traversal.
        let index_path = f
            .descriptor
            .local_path
            .as_ref()
            .unwrap()
            .join(".storage-catalog-v1.json");
        if index_path.exists() {
            std::fs::remove_file(&index_path).unwrap();
        }
        let catalog = StorageService::new(kind);
        let list = |audit| SessionStorageRequest::List {
            config_root: f.root.path().to_owned(),
            workspace_path: None,
            audit,
        };
        crate::diagnostics::reset();
        let normal = catalog.execute(list(false)).unwrap();
        assert_eq!(
            crate::diagnostics::get().decoded,
            full.snapshot.revision.session_seq
        );
        let SessionStorageResponse::Sessions { sessions } = &normal else {
            panic!("missing catalog sessions");
        };
        let [summary] = sessions.as_slice() else {
            panic!("expected a single catalog entry");
        };
        assert_eq!(summary.descriptor.session, full.snapshot.session);
        assert_eq!(
            summary.message_count,
            full.state.conversation.messages.len()
        );
        assert_eq!(summary.preview.as_deref(), Some("первый чат 🦀"));

        let index: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&index_path).unwrap()).unwrap();
        assert_eq!(
            index["data"]["revision"],
            serde_json::to_value(full.snapshot.revision).unwrap()
        );
        assert_eq!(
            index["data"]["fingerprint"].as_str(),
            Some(full.snapshot.content_sha256.as_str())
        );

        crate::diagnostics::reset();
        assert_eq!(catalog.execute(list(false)).unwrap(), normal);
        assert_eq!(crate::diagnostics::get().decoded, 0);
        assert_eq!(catalog.execute(list(true)).unwrap(), normal);
        assert_eq!(
            crate::diagnostics::get().decoded,
            full.snapshot.revision.session_seq
        );
    }
}

#[test]
fn historical_conversation_keeps_its_boundary_with_trailing_model_records() {
    for kind in backends() {
        let mut f = Fixture::new(kind);
        add_turn(&mut f, false);
        f.append(vec![text("message at the selected revision")]);
        let earlier = f.snapshot();
        let read = |f: &Fixture, snapshot, point| {
            let SessionStorageResponse::Conversation { conversation } = f
                .service
                .execute(SessionStorageRequest::ReadConversation { snapshot, point })
                .unwrap()
            else {
                panic!("expected a conversation");
            };
            conversation
        };
        let prior = read(&f, earlier, StorageHistoryPoint::Current);
        assert!(!prior.model_context.is_empty());
        add_turn(&mut f, false); // Adds model and lifecycle records, not history.
        let later = f.snapshot();
        let historical = read(
            &f,
            later.clone(),
            StorageHistoryPoint::Revision {
                history_revision: prior.revision.history_revision,
            },
        );
        let current = read(&f, later.clone(), StorageHistoryPoint::Current);
        assert_ne!(current.model_context, prior.model_context);
        assert_eq!(historical, prior);
        assert_eq!(current.messages, prior.messages);
        assert_eq!(current.revision, later.revision);
        assert!(current.revision.session_seq > historical.revision.session_seq);
        assert_eq!(
            current.revision.history_revision,
            historical.revision.history_revision
        );
    }
}

#[test]
fn earlier_revision_stops_at_its_own_append_and_keeps_its_model_context() {
    for kind in backends() {
        let mut f = Fixture::new(kind);
        add_turn(&mut f, false);
        f.append_owned(vec![text("first"), text("second")]);
        let prior = f.conversation(f.snapshot(), StorageHistoryPoint::Current);
        let point = StorageHistoryPoint::Revision {
            history_revision: prior.revision.history_revision,
        };
        f.append_owned(vec![text("later")]);
        assert_eq!(f.conversation(f.snapshot(), point.clone()), prior);
        add_turn(&mut f, false);
        f.append_owned(vec![text("last")]);
        assert_eq!(f.conversation(f.snapshot(), point), prior);
    }
}

#[cfg(all(unix, feature = "private-conversation"))]
#[test]
fn live_conversation_reads_reuse_only_the_exact_writer_revision() {
    let mut f = Fixture::with_service(StorageService::conversation());
    f.append(vec![text("first")]);
    add_turn(&mut f, false);
    let old = f.snapshot();
    crate::diagnostics::reset();
    let first = read(&f, &old);
    let prior = f.conversation(old.clone(), StorageHistoryPoint::Current);
    assert_eq!(crate::diagnostics::get().decoded, 0);

    let later_message = text("second");
    f.append(vec![later_message.clone()]);
    add_turn(&mut f, false);
    let new = f.snapshot();
    crate::diagnostics::reset();
    for _ in 0..5 {
        let SessionStorageResponse::Usage { usage } = read(&f, &new) else {
            panic!()
        };
        assert_eq!(usage.requests.len(), 2);
    }
    let current = f.conversation(new.clone(), StorageHistoryPoint::Current);
    assert_eq!(current.revision, new.revision);
    assert_eq!(current.messages.last(), Some(&later_message));
    assert_ne!(current.model_context, prior.model_context);
    assert_eq!(crate::diagnostics::get().decoded, 0);

    assert_eq!(read(&f, &old), first);
    assert!(crate::diagnostics::get().decoded > 0);
    crate::diagnostics::reset();
    assert_eq!(f.conversation(old, StorageHistoryPoint::Current), prior);
    assert!(crate::diagnostics::get().decoded > 0);
}

#[cfg(all(unix, feature = "private-conversation"))]
#[test]
fn cold_conversation_reads_reuse_the_verified_working_state() {
    let mut f = Fixture::with_service(StorageService::conversation());
    f.append(vec![text("settled working state")]);
    let first_turn = add_turn(&mut f, false);
    let latest_turn = add_turn(&mut f, true);
    let SessionStorageResponse::Resumed { state } = f
        .service
        .execute(SessionStorageRequest::Resume {
            lease: f.lease.clone(),
        })
        .unwrap()
    else {
        panic!("expected resumed state");
    };
    let expected_context = f
        .service
        .execute(SessionStorageRequest::ReadWriterModelContextBeforeTurn {
            lease: f.lease.clone(),
            turn_id: latest_turn,
        })
        .unwrap();
    let writer_snapshot = f.snapshot();
    f.service = StorageService::conversation();

    crate::diagnostics::reset();
    let cold = f.snapshot();
    assert_eq!(cold.revision, writer_snapshot.revision);
    assert_eq!(cold.content_sha256, writer_snapshot.content_sha256);
    assert_eq!(
        read(&f, &cold),
        SessionStorageResponse::Usage { usage: state.usage }
    );
    assert_eq!(
        f.conversation(cold.clone(), StorageHistoryPoint::Current),
        state.conversation
    );
    let read_context = |turn_id| {
        f.service
            .execute(SessionStorageRequest::ReadModelContextBeforeTurn {
                snapshot: cold.clone(),
                turn_id,
            })
    };
    assert_eq!(read_context(latest_turn).unwrap(), expected_context);
    assert_eq!(
        read_context(first_turn).unwrap_err().to_string(),
        "model context requested outside the latest admitted turn"
    );
    assert_eq!(crate::diagnostics::get().decoded, 0);
}

#[cfg(all(unix, feature = "private-conversation"))]
#[test]
fn plain_snapshot_seeds_the_writer_with_full_usage_after_a_cold_miss() {
    use SessionStorageRequest::*;
    use SessionStorageResponse::*;
    let mut f = Fixture::with_service(StorageService::conversation());
    for i in 0..128 {
        f.append_owned(vec![text(&i.to_string())]);
    }
    add_turn(&mut f, false);
    let before = f
        .service
        .execute(Resume {
            lease: f.lease.clone(),
        })
        .unwrap();
    drop(std::mem::replace(
        &mut f.service,
        StorageService::conversation(),
    ));
    // Force a complete cold miss, including the detached recovery copy.
    std::fs::remove_file(
        f.descriptor
            .local_path
            .as_ref()
            .unwrap()
            .join(".storage-recovery-v1"),
    )
    .unwrap();
    let Session { descriptor } = f
        .service
        .execute(Describe {
            session: f.descriptor.session.clone(),
        })
        .unwrap()
    else {
        panic!()
    };
    rusqlite::Connection::open(descriptor.record_location.unwrap())
        .unwrap()
        .execute(
            "UPDATE conversation_working SET body=zeroblob(length(body)) WHERE page=1",
            [],
        )
        .unwrap();
    crate::diagnostics::reset();
    let source = f.snapshot();
    assert_eq!(
        crate::diagnostics::get().decoded,
        source.revision.session_seq
    );
    let Writer { lease, .. } = f
        .service
        .execute(AcquireWriter {
            session: f.descriptor.session.clone(),
        })
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(f.service.execute(Resume { lease }).unwrap(), before);
    assert_eq!(
        crate::diagnostics::get().decoded,
        source.revision.session_seq
    );
}

#[cfg(all(unix, feature = "private-conversation"))]
#[test]
fn recovery_copy_is_seeded_once_and_repairs_a_lost_working_table_from_the_suffix() {
    use SessionStorageRequest::*;
    use SessionStorageResponse::*;
    use std::fs;

    let mut f = Fixture::with_service(StorageService::conversation());
    for i in 0..128 {
        f.append_owned(vec![text(&format!("row {i}"))]);
    }
    add_turn(&mut f, false);
    let session = f.descriptor.session.clone();
    let dir = f.descriptor.local_path.clone().unwrap();
    let backup = dir.join(".storage-recovery-v1");
    let Session { descriptor } = f
        .service
        .execute(Describe {
            session: session.clone(),
        })
        .unwrap()
    else {
        panic!()
    };
    let path = descriptor.record_location.unwrap();
    let restart = |f: &mut Fixture, decoded| {
        f.service = StorageService::conversation();
        crate::diagnostics::reset();
        let Writer { lease, revision } = f
            .service
            .execute(AcquireWriter {
                session: session.clone(),
            })
            .unwrap()
        else {
            panic!()
        };
        assert_eq!(revision, f.revision);
        assert_eq!(crate::diagnostics::get().decoded, decoded);
        f.lease = lease;
    };

    // Simulate an older SQLite working state without either sidecar.
    fs::remove_file(&backup).unwrap();
    assert!(!dir.join(".storage-writer-v1").exists());
    restart(&mut f, 0);
    let first = fs::read(&backup).unwrap();
    let anchor = f.revision.session_seq;
    add_turn(&mut f, true);
    f.append_owned(vec![text("after settlement")]);
    assert_eq!(fs::read(&backup).unwrap(), first);
    let expected = f
        .service
        .execute(Resume {
            lease: f.lease.clone(),
        })
        .unwrap();
    let hash = f.snapshot().content_sha256;
    f.service = StorageService::conversation();
    let execute = |sql| {
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute_batch(sql)
            .unwrap()
    };
    execute("DROP TABLE conversation_working");
    let suffix = f.revision.session_seq - anchor;
    restart(&mut f, suffix);
    assert_eq!(
        f.service
            .execute(Resume {
                lease: f.lease.clone()
            })
            .unwrap(),
        expected
    );
    assert_eq!(f.snapshot().content_sha256, hash);
    assert!(!dir.join(".storage-writer-v1").exists());

    // The next open has a repaired SQLite boundary and no suffix.
    let mut damaged = fs::read(&backup).unwrap();
    assert_eq!(damaged, first, "repair must not rewrite a recent backup");
    *damaged.last_mut().unwrap() ^= 1;
    fs::write(&backup, damaged).unwrap();
    restart(&mut f, 0);
    f.service = StorageService::conversation();
    execute("UPDATE conversation_working SET body=zeroblob(length(body)) WHERE page=1");
    let full = f.revision.session_seq;
    restart(&mut f, full);
    assert_eq!(f.snapshot().content_sha256, hash);
    assert_eq!(
        f.service
            .execute(Resume {
                lease: f.lease.clone()
            })
            .unwrap(),
        expected
    );
    restart(&mut f, 0);

    let fresh = fs::read(&backup).unwrap();
    assert_ne!(fresh, first, "strict replay must replace the rejected copy");
    for _ in 0..508 {
        f.append_owned(vec![text("more")]);
    }
    assert_eq!(fs::read(&backup).unwrap(), fresh);
    add_turn(&mut f, false);
    assert_eq!(f.revision.session_seq, full + 512);
    let rotated = fs::read(&backup).unwrap();
    assert_eq!(
        u64::from_be_bytes(rotated[..8].try_into().unwrap()),
        f.revision.session_seq
    );
}

#[cfg(all(unix, feature = "private-conversation"))]
#[test]
fn working_state_restores_only_unsettled_suffix_after_restart() {
    use SessionStorageRequest::*;
    use SessionStorageResponse::*;
    let mut f = Fixture::with_service(StorageService::conversation());
    for i in 0..130 {
        f.append_owned(vec![text(&format!("{i} {}", "a".repeat(512)))]);
    }
    add_turn(&mut f, false);
    let session = f.descriptor.session.clone();
    let lease = f.lease.clone();
    let at_settlement = f.snapshot();
    let before = read(&f, &at_settlement);
    f.append_owned(vec![text("unsettled input")]);
    let expected = f.service.execute(Resume { lease }).unwrap();
    let expected_hash = f.snapshot().content_sha256;
    drop(std::mem::replace(
        &mut f.service,
        StorageService::conversation(),
    ));
    crate::diagnostics::reset();
    let Writer { lease, revision } = f
        .service
        .execute(AcquireWriter {
            session: session.clone(),
        })
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(revision, f.revision);
    assert_eq!(
        f.service
            .execute(Resume {
                lease: lease.clone()
            })
            .unwrap(),
        expected
    );
    assert_eq!(crate::diagnostics::get().decoded, 1);
    let current = f.snapshot();
    assert_eq!(current.content_sha256, expected_hash);
    let Usage { usage: previous } = before else {
        panic!()
    };
    let Usage { usage: resumed } = read(&f, &current) else {
        panic!()
    };
    assert_eq!(resumed.requests, previous.requests);
    f.lease = lease;
    f.append_owned(vec![text("still writable")]);
    add_turn(&mut f, true);
    drop(std::mem::replace(
        &mut f.service,
        StorageService::conversation(),
    ));
    crate::diagnostics::reset();
    let Writer { revision, .. } = f.service.execute(AcquireWriter { session }).unwrap() else {
        panic!()
    };
    assert_eq!(revision, f.revision);
    assert_eq!(crate::diagnostics::get().decoded, 0);
}

#[cfg(all(unix, feature = "private-conversation"))]
#[test]
fn ordinary_catalog_uses_working_state_but_audit_checks_the_archive() {
    let mut f = Fixture::with_service(StorageService::conversation());
    f.append(vec![text("before")]);
    add_turn(&mut f, false);
    let list = |audit| SessionStorageRequest::List {
        config_root: f.root.path().to_owned(),
        workspace_path: None,
        audit,
    };
    let service = StorageService::conversation();
    crate::diagnostics::reset();
    let summary = service.execute(list(false)).unwrap();
    assert_eq!(crate::diagnostics::get().decoded, 0);
    assert_eq!(service.execute(list(true)).unwrap(), summary);
    assert_eq!(crate::diagnostics::get().decoded, f.revision.session_seq);
}

#[cfg(all(unix, feature = "private-conversation"))]
#[test]
fn writer_runs_while_archive_display_is_paused() {
    use SessionStorageRequest::*;
    use std::{sync::mpsc, time::Duration};
    let mut f = Fixture::with_service(StorageService::conversation());
    f.append(vec![text("before")]);
    add_turn(&mut f, false);
    let session = f.descriptor.session.clone();
    drop(f.service);
    let service = &StorageService::conversation();
    let (ready, wait) = mpsc::channel();
    let (resume, paused) = mpsc::channel();
    std::thread::scope(|scope| {
        let requested = session.clone();
        let reader = scope.spawn(move || {
            crate::diagnostics::reset();
            let entered = std::cell::Cell::new(false);
            service.execute_with_cancellation(OpenDisplaySnapshot { session: requested }, &|| {
                if crate::diagnostics::get().decoded > 0 && !entered.replace(true) {
                    ready.send(()).unwrap();
                    paused.recv_timeout(Duration::from_secs(8)).unwrap();
                }
                false
            })
        });
        wait.recv_timeout(Duration::from_secs(5)).unwrap();
        let (tx, rx) = mpsc::channel();
        scope.spawn(move || {
            let writer = service.execute(AcquireWriter { session });
            let _ = tx.send(writer);
        });
        let result = rx.recv_timeout(Duration::from_secs(3));
        resume.send(()).unwrap();
        let SessionStorageResponse::Writer { revision, .. } =
            result.expect("writer blocked on archive").unwrap()
        else {
            panic!()
        };
        assert_eq!(revision, f.revision);
        reader.join().unwrap().unwrap();
    });
}

#[cfg(all(unix, feature = "private-conversation"))]
#[test]
fn repack_replays_only_the_changed_suffix_without_a_working_state() {
    use SessionStorageRequest::*;
    use SessionStorageResponse::*;
    let mut f = Fixture::with_service(StorageService::conversation());
    let dir = f.descriptor.local_path.clone().unwrap();
    let session = f.descriptor.session.clone();
    let turn = new_turn_id();
    let mut owner = StorageRecordAttribution {
        execution_id: Some(new_execution_id()),
        thread_id: Some(f.thread),
        turn_id: Some(turn),
    };
    let workspace = f.descriptor.workspace_path.clone();
    commit(
        &mut f,
        owner.clone(),
        JournalEntry::TurnOpened(TurnOpened {
            task: AgentTask::new("repack", workspace),
            intent: None,
            base_history_revision: 0,
            module_epoch: 0,
            config_snapshot: serde_json::json!({}),
        }),
    );
    owner.execution_id = None;
    let mut messages = vec![text(&"original message".repeat(8192))];
    for i in 0..16 {
        messages.push(text(&format!("append {i}")));
        commit(
            &mut f,
            owner.clone(),
            JournalEntry::HistoryMutated(HistoryMutated {
                previous_revision: i,
                new_revision: i + 1,
                mutation: HistoryMutationKind::Checkpoint,
                messages: messages.clone(),
                compaction: None,
                tool_results: vec![],
            }),
        );
    }
    commit(
        &mut f,
        owner,
        JournalEntry::TurnSettled(TurnSettled {
            status: TurnSettlementStatus::Success,
            output: Some(AgentOutput::text("done")),
            error: None,
        }),
    );
    add_turn(&mut f, false);
    let before = f
        .service
        .execute(Resume {
            lease: f.lease.clone(),
        })
        .unwrap();
    let Session { descriptor } = f
        .service
        .execute(Describe {
            session: session.clone(),
        })
        .unwrap()
    else {
        panic!()
    };
    let db = descriptor.record_location.unwrap();
    let out = tempfile::tempdir().unwrap();
    let file = out.path().join("packed");
    assert!(crate::export_repacked(&dir, &file).is_err());
    assert!(!file.exists());
    f.service = StorageService::conversation();
    let report = crate::export_repacked(&dir, &file).unwrap();
    assert_eq!(report.suffixes, 15);
    assert_eq!(report.requests, 1);
    assert_eq!(report.records, f.revision.session_seq);
    assert!(report.logical_bytes < 180_000);
    assert!(crate::export_repacked(&dir, &file).is_err());
    assert!(!dir.join(".storage-recovery-v1").exists());
    assert!(!dir.join(".storage-writer-v1").exists());
    std::fs::rename(file, db).unwrap();
    let Writer { lease, revision } = f.service.execute(AcquireWriter { session }).unwrap() else {
        panic!()
    };
    assert_eq!(revision, f.revision);
    assert_eq!(
        f.service
            .execute(Resume {
                lease: lease.clone()
            })
            .unwrap(),
        before
    );
    f.lease = lease;
    f.append(vec![text("still writable")]);
}

#[cfg(all(unix, feature = "private-conversation"))]
#[test]
fn cold_conversation_usage_reuses_only_a_bounded_verified_projection() {
    use SessionStorageRequest::*;
    let oversized = "й".repeat(10_000);
    for (model, expect_scan) in [("meter", false), (oversized.as_str(), true)] {
        let mut f = Fixture::with_service(StorageService::conversation());
        f.append(vec![text("ordinary history")]);
        add_turn(&mut f, false);
        add_turn_with_model(&mut f, true, model);
        let live = f.snapshot();
        let expected = read(&f, &live);
        f.service
            .execute(ReleaseWriter {
                lease: f.lease.clone(),
            })
            .unwrap();
        f.service = StorageService::conversation();

        // Force a cold validation rather than the independent fast path
        // for sessions with a verified working set or recovery sidecar.
        let SessionStorageResponse::Session { descriptor } = f
            .service
            .execute(Describe {
                session: f.descriptor.session.clone(),
            })
            .unwrap()
        else {
            panic!()
        };
        let backup = f
            .descriptor
            .local_path
            .as_ref()
            .unwrap()
            .join(".storage-recovery-v1");
        if backup.exists() {
            std::fs::remove_file(backup).unwrap();
        }
        rusqlite::Connection::open(descriptor.record_location.unwrap())
            .unwrap()
            .execute("DROP TABLE conversation_working", [])
            .unwrap();

        crate::diagnostics::reset();
        let pinned = f.snapshot();
        assert_eq!(pinned.revision, live.revision);
        assert_eq!(pinned.content_sha256, live.content_sha256);
        assert_eq!(
            crate::diagnostics::get().decoded,
            pinned.revision.session_seq
        );
        let page = |after_seq| {
            f.service
                .execute(ReadRecords {
                    snapshot: pinned.clone(),
                    after_seq,
                    limit: 1,
                })
                .unwrap()
        };
        let first = page(0);
        crate::diagnostics::reset();
        assert_eq!(read(&f, &pinned), expected);
        assert_eq!(crate::diagnostics::get().decoded > 0, expect_scan);
        assert_eq!(page(0), first);
        let SessionStorageResponse::Records { page: tail } = page(pinned.revision.session_seq - 1)
        else {
            panic!("missing final page");
        };
        assert_eq!(tail.records.len(), 1);
        assert!(tail.next_after_seq.is_none());

        let bad_source = StorageSnapshot {
            content_sha256: "0".repeat(64),
            ..pinned.clone()
        };
        assert!(
            f.service
                .execute(ReadUsage {
                    snapshot: bad_source
                })
                .is_err()
        );
        f.service
            .execute(ReleaseSnapshot {
                snapshot: pinned.clone(),
            })
            .unwrap();
        assert!(f.service.execute(ReadUsage { snapshot: pinned }).is_err());
    }
}

#[test]
fn usage_summary_tracks_the_exact_pin_even_after_writer_advances() {
    use proteus_contracts::contracts::UsageSummaryQuery;
    let check = |mut f: Fixture| {
        let query = UsageSummaryQuery {
            window: 2,
            split: 100,
            models: vec!["usage".into()],
        };
        add_turn(&mut f, false);
        let pinned = f.snapshot();
        let original = f.service.usage_summary(&pinned, &query, &|| false).unwrap();
        add_turn(&mut f, true);
        add_turn(&mut f, false);
        let latest = f.snapshot();
        for pin in [&pinned, &latest] {
            let SessionStorageResponse::Usage { usage } = read(&f, pin) else {
                panic!("missing usage")
            };
            let totals = f.service.usage_summary(pin, &query, &|| false).unwrap();
            assert_eq!(totals, query.summarize(&usage.requests));
            assert_eq!(totals == original, pin == &pinned);
            assert!(f.service.usage_summary(pin, &query, &|| true).is_err());
            let mut altered = pin.clone();
            altered.revision.session_seq += 1;
            assert!(
                f.service
                    .usage_summary(&altered, &query, &|| false)
                    .is_err()
            );
        }
        f.service
            .execute(SessionStorageRequest::ReleaseSnapshot {
                snapshot: pinned.clone(),
            })
            .unwrap();
        assert!(f.service.usage_summary(&pinned, &query, &|| false).is_err());
    };
    for kind in backends() {
        check(Fixture::new(kind));
    }
    #[cfg(all(unix, feature = "private-conversation"))]
    check(Fixture::with_service(StorageService::conversation()));
}

#[cfg(all(unix, feature = "private-conversation"))]
#[test]
fn split_checkpoint_keeps_its_own_pages_across_idle_reads_and_writes() {
    use SessionStorageRequest::*;
    use SessionStorageResponse::*;
    let mut f = Fixture::with_service(StorageService::conversation());
    f.append_owned(vec![text(&"p".repeat(1024))]);
    for _ in 0..8 {
        f.append_owned(vec![text(&"x".repeat(SESSION_STORAGE_PAGE_BYTE_BUDGET))]);
    }
    add_turn(&mut f, false); // publish the working state with a separate history prefix
    f.service = StorageService::conversation();
    crate::diagnostics::reset();
    let Writer { lease, revision } = f
        .service
        .execute(AcquireWriter {
            session: f.descriptor.session.clone(),
        })
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(revision, f.revision);
    f.lease = lease;
    let first = |f: &Fixture| {
        f.service
            .with_writer_history_reply(
                &Resume {
                    lease: f.lease.clone(),
                },
                |_, rows| Ok(rows[0].parts.clone()),
            )
            .unwrap()
    };
    let original = first(&f);
    assert!(original.is_cold());
    // Stay below the threshold for creating a local page file in this writer.
    f.append_owned(vec![text("small suffix")]);
    let sleep = HibernateWriter {
        lease: f.lease.clone(),
    };
    f.service.execute(sleep.clone()).unwrap();
    let snapshot = f.snapshot();
    assert_eq!(snapshot.revision, f.revision);
    let Usage { usage } = read(&f, &snapshot) else {
        panic!()
    };
    assert_eq!(usage.requests.len(), 1);
    f.service.execute(ReleaseSnapshot { snapshot }).unwrap();
    let after_read = first(&f);
    f.service.execute(sleep).unwrap();
    f.append_owned(vec![text("next")]);
    let after_write = first(&f);
    // A fresh checkpoint decode can also report zero journal reads. Verify
    // the same immutable page survived both wakes, not just equivalent text.
    assert_eq!(crate::diagnostics::get().decoded, 0);
    assert!(std::ptr::eq(original.as_slice(), after_read.as_slice()));
    assert!(std::ptr::eq(original.as_slice(), after_write.as_slice()));
}

#[cfg(all(unix, feature = "private-conversation"))]
#[test]
fn cold_oversized_display_reuses_verified_working_state_for_canonical_pages() {
    use SessionStorageRequest::*;
    use SessionStorageResponse::*;
    let mut f = Fixture::with_service(StorageService::conversation());
    let session = f.descriptor.session.clone();
    for i in 0..8 {
        f.append_owned(vec![text(&format!(
            "{i}:{}",
            "x".repeat(SESSION_STORAGE_PAGE_BYTE_BUDGET)
        ))]);
    }
    add_turn(&mut f, false);
    // The checkpoint is not the head: recovery still has to apply this suffix.
    f.append_owned(vec![text("verified suffix")]);
    let expected = f.snapshot();
    let usage = read(&f, &expected);
    f.service = StorageService::conversation();
    let request = OpenDisplaySnapshot {
        session: session.clone(),
    };
    crate::diagnostics::reset();
    assert!(matches!(
        f.service.execute(request.clone()).unwrap(),
        DisplaySnapshot { projection: None }
    ));
    assert_eq!(
        crate::diagnostics::get().decoded,
        1,
        "only the suffix needs decoding"
    );
    crate::diagnostics::reset();
    let snapshot = f.snapshot();
    assert_eq!(snapshot.content_sha256, expected.content_sha256);
    assert_eq!(snapshot.revision, expected.revision);
    assert_eq!(read(&f, &snapshot), usage);
    let current = f.conversation(snapshot, StorageHistoryPoint::Current);
    assert_eq!(current.messages.len(), 9);
    assert!(current.messages[..8].iter().all(|m| m.parts.is_cold()));
    assert_eq!(current.messages[8].display_text(), "verified suffix");
    let Writer { lease, revision } = f.service.execute(AcquireWriter { session }).unwrap() else {
        panic!()
    };
    assert_eq!(revision, f.revision);
    f.lease = lease;
    assert_eq!(crate::diagnostics::get().decoded, 0);
    // A large physical tail is only a hint. Replacing history after a
    // checkpoint must make the now-small display available again.
    let mut replace = f.append_record(vec![text("new history")]);
    let JournalEntry::HistoryMutated(change) = &mut replace.entry else {
        unreachable!()
    };
    change.mutation = HistoryMutationKind::Replace;
    f.submit_append(replace);
    f.service = StorageService::conversation();
    let DisplaySnapshot {
        projection: Some(projected),
    } = f.service.execute(request).unwrap()
    else {
        panic!("large journal with small current state must still project")
    };
    assert_eq!(projected.snapshot.revision, f.revision);
    let rows = projected.state.conversation.messages;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].display_text(), "new history");
}
