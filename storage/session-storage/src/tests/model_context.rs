use super::*;
use proteus_contracts::domain::{AgentTask, TurnId, new_execution_id, new_turn_id};

fn admit(f: &mut Fixture) -> TurnId {
    let turn = new_turn_id();
    let commit = StorageCommit {
        lease: f.lease.clone(),
        operation_id: new_record_id(),
        expected: f.revision,
        timestamp_ms: 42,
        attribution: StorageRecordAttribution {
            execution_id: Some(new_execution_id()),
            thread_id: Some(f.thread),
            turn_id: Some(turn),
        },
        entry: JournalEntry::TurnOpened(TurnOpened {
            task: AgentTask::new("hot context lookup", f.descriptor.workspace_path.clone()),
            intent: None,
            base_history_revision: f.revision.history_revision,
            module_epoch: 0,
            config_snapshot: serde_json::json!({}),
        }),
    };
    let SessionStorageResponse::Committed { ack } = f
        .service
        .execute(SessionStorageRequest::Commit { commit })
        .unwrap()
    else {
        panic!()
    };
    f.revision = ack.revision;
    turn
}

#[test]
fn verified_display_fold_seeds_writer_and_a_changed_shared_node_forces_replay() {
    let mut fixture = Fixture::new(BackendKind::Jsonl);
    let messages: Vec<_> = (0..64)
        .map(|index| text(&format!("{index} {}", "history ".repeat(100))))
        .collect();
    fixture.append_owned(messages);
    let resume = SessionStorageRequest::Resume {
        lease: fixture.lease.clone(),
    };
    let expected = fixture.service.execute(resume).unwrap();
    fixture
        .service
        .execute(SessionStorageRequest::ReleaseWriter {
            lease: fixture.lease.clone(),
        })
        .unwrap();
    let session = fixture.descriptor.session.clone();
    fixture
        .service
        .execute(SessionStorageRequest::OpenDisplaySnapshot {
            session: session.clone(),
        })
        .unwrap();

    crate::diagnostics::reset();
    let SessionStorageResponse::Writer { lease, .. } = fixture
        .service
        .execute(SessionStorageRequest::AcquireWriter { session })
        .unwrap()
    else {
        panic!("expected a writer");
    };
    let resume = SessionStorageRequest::Resume {
        lease: lease.clone(),
    };
    assert_eq!(fixture.service.execute(resume.clone()).unwrap(), expected);
    assert_eq!(crate::diagnostics::get().decoded, 0);

    fixture
        .service
        .execute(SessionStorageRequest::HibernateWriter { lease })
        .unwrap();
    let blobs = fixture
        .descriptor
        .local_path
        .clone()
        .unwrap()
        .join("blobs/shared");
    let node = std::fs::read_dir(blobs)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let mut bytes = std::fs::read(&node).unwrap();
    bytes[0] ^= 1;
    std::fs::write(node, bytes).unwrap();
    crate::diagnostics::reset();
    let error = fixture.service.execute(resume).unwrap_err();
    assert!(format!("{error:#}").contains("shared journal message node hash mismatch"));
    assert!(crate::diagnostics::get().decoded > 0);
}

#[cfg(unix)]
#[test]
fn changed_suspended_writer_checks_missing_blob_before_decoding_checkpoint() {
    let mut fixture = Fixture::new(BackendKind::Jsonl);
    fixture.append_owned(vec![text(&"resumed message ".repeat(150_000))]);
    let resume = SessionStorageRequest::Resume {
        lease: fixture.lease.clone(),
    };
    let expected = fixture.service.execute(resume.clone()).unwrap();
    fixture
        .service
        .execute(SessionStorageRequest::HibernateWriter {
            lease: fixture.lease.clone(),
        })
        .unwrap();
    let dir = fixture.descriptor.local_path.as_ref().unwrap();
    let blob = std::fs::read_dir(dir.join("blobs/shared"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let backup = fixture.root.path().join("offline-attachment-copy");
    std::fs::rename(&blob, &backup).unwrap();
    // Simulate the same journal being touched while the writer was asleep.
    // The accepted bytes remain unchanged and the source identity is stable.
    std::fs::File::open(fixture.descriptor.record_location.as_ref().unwrap())
        .unwrap()
        .set_times(
            std::fs::FileTimes::new().set_modified(
                std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1),
            ),
        )
        .unwrap();
    crate::diagnostics::reset();
    assert!(fixture.service.execute(resume.clone()).is_err());
    let decoded = crate::diagnostics::get().suspended_journal_decodes;
    std::fs::rename(backup, blob).unwrap();
    assert!(
        fixture
            .service
            .execute(resume)
            .is_ok_and(|current| current == expected)
    );
    assert_eq!(decoded, 0);
}

#[cfg(unix)]
#[test]
fn writer_reuses_a_verified_prefix_and_replays_only_the_committed_suffix() {
    let mut first = Fixture::new(BackendKind::Jsonl);
    first.append_owned(
        (0..32)
            .map(|index| text(&format!("{index}: {}", "history ".repeat(128))))
            .collect(),
    );
    first
        .service
        .execute(SessionStorageRequest::HibernateWriter {
            lease: first.lease.clone(),
        })
        .unwrap();
    first
        .service
        .execute(SessionStorageRequest::ReleaseWriter {
            lease: first.lease.clone(),
        })
        .unwrap();

    let session = first.descriptor.session.clone();
    let acquire = SessionStorageRequest::AcquireWriter { session };
    let second = StorageService::new(BackendKind::Jsonl);
    let SessionStorageResponse::Writer { lease, revision } =
        second.execute(acquire.clone()).unwrap()
    else {
        panic!("expected a writer");
    };
    let mut commit = first.append_record(vec![text("committed suffix")]);
    commit.expected = revision;
    commit.lease = lease.clone();
    second
        .execute(SessionStorageRequest::Commit { commit })
        .unwrap();
    let expected = second
        .execute(SessionStorageRequest::Resume {
            lease: lease.clone(),
        })
        .unwrap();
    second
        .execute(SessionStorageRequest::ReleaseWriter { lease })
        .unwrap();

    crate::diagnostics::reset();
    let SessionStorageResponse::Writer { lease, .. } = first.service.execute(acquire).unwrap()
    else {
        panic!("expected a writer");
    };
    assert_eq!(
        first
            .service
            .execute(SessionStorageRequest::Resume { lease })
            .unwrap(),
        expected
    );
    assert_eq!(crate::diagnostics::get().decoded, 1);
}

#[test]
fn exact_verified_resident_context_lookup_avoids_decoding_and_preserves_old_snapshot_semantics() {
    for kind in backends() {
        let mut f = Fixture::new(kind);
        for _ in 0..8 {
            f.append_owned(vec![text(&"H".repeat(256 * 1024))]);
        }
        let first_turn = admit(&mut f);
        let old = f.snapshot();
        let first = SessionStorageRequest::ReadModelContextBeforeTurn {
            snapshot: old.clone(),
            turn_id: first_turn,
        };
        crate::diagnostics::reset();
        let expected = f.service.execute(first.clone()).unwrap();
        assert_eq!(
            expected,
            SessionStorageResponse::ModelContext {
                observations: vec![]
            }
        );
        assert_eq!(
            crate::diagnostics::get().decoded,
            0,
            "exact verified resident revision must not rescan the journal"
        );
        assert_eq!(crate::diagnostics::get().fingerprint_bytes, 0);
        assert_eq!(f.service.execute(first.clone()).unwrap(), expected);
        assert_eq!(crate::diagnostics::get().decoded, 0);

        let second_turn = admit(&mut f);
        crate::diagnostics::reset();
        assert_eq!(
            f.service.execute(first).unwrap(),
            expected,
            "newer resident state cannot replace old snapshot semantics"
        );
        assert_eq!(crate::diagnostics::get().decoded, 9);
        let current = f.snapshot();
        crate::diagnostics::reset();
        f.service
            .execute(SessionStorageRequest::ReadModelContextBeforeTurn {
                snapshot: current.clone(),
                turn_id: second_turn,
            })
            .unwrap();
        assert_eq!(crate::diagnostics::get().decoded, 0);
        assert!(
            f.service
                .execute(SessionStorageRequest::ReadModelContextBeforeTurn {
                    snapshot: current,
                    turn_id: first_turn,
                })
                .is_err(),
            "only the latest admitted turn has a before-turn projection"
        );

        // A warm descriptor is provisional: it must validate the fixed prefix
        // before resident state can serve canonical observations.
        let warm = f.snapshot();
        crate::diagnostics::reset();
        f.service
            .execute(SessionStorageRequest::ReadModelContextBeforeTurn {
                snapshot: warm,
                turn_id: second_turn,
            })
            .unwrap();
        assert_eq!(crate::diagnostics::get().decoded, 10);
        f.service
            .execute(SessionStorageRequest::ReleaseWriter {
                lease: f.lease.clone(),
            })
            .unwrap();
        crate::diagnostics::reset();
        f.service
            .execute(SessionStorageRequest::ReadModelContextBeforeTurn {
                snapshot: old,
                turn_id: first_turn,
            })
            .unwrap();
        assert_eq!(
            crate::diagnostics::get().decoded,
            9,
            "cold/nonresident behavior stays strict"
        );
    }
}

#[test]
fn lease_bound_runtime_context_read_reuses_verified_jsonl_state_after_hibernate() {
    for kind in backends() {
        let mut f = Fixture::new(kind);
        for _ in 0..8 {
            f.append_owned(vec![text(&"H".repeat(256 * 1024))]);
        }
        let turn_id = admit(&mut f);
        let request = SessionStorageRequest::ReadWriterModelContextBeforeTurn {
            lease: f.lease.clone(),
            turn_id,
        };
        crate::diagnostics::reset();
        let expected = f.service.execute(request.clone()).unwrap();
        assert_eq!(
            expected,
            SessionStorageResponse::ModelContext {
                observations: vec![]
            }
        );
        assert_eq!(crate::diagnostics::get().decoded, 0);
        assert_eq!(crate::diagnostics::get().fingerprint_bytes, 0);
        for _ in 0..10 {
            assert_eq!(f.service.execute(request.clone()).unwrap(), expected);
        }
        assert_eq!(
            crate::diagnostics::get().decoded,
            0,
            "ordinary runtime reads must never create/scan snapshots"
        );
        f.service
            .execute(SessionStorageRequest::HibernateWriter {
                lease: f.lease.clone(),
            })
            .unwrap();
        crate::diagnostics::reset();
        assert_eq!(f.service.execute(request.clone()).unwrap(), expected);
        assert_eq!(
            crate::diagnostics::get().decoded,
            if matches!(kind, BackendKind::Jsonl) {
                0
            } else {
                9
            },
            "the suspended JSONL fold is reused without decoding a journal row"
        );
        crate::diagnostics::reset();
        assert_eq!(f.service.execute(request).unwrap(), expected);
        assert_eq!(crate::diagnostics::get().decoded, 0);
        let mut invalid = f.lease;
        invalid.token = uuid::Uuid::new_v4();
        assert_eq!(
            f.service
                .execute(SessionStorageRequest::ReadWriterModelContextBeforeTurn {
                    lease: invalid,
                    turn_id,
                })
                .unwrap_err()
                .downcast_ref::<SessionStorageFailure>(),
            Some(&SessionStorageFailure::InvalidWriterLease)
        );
    }
}

#[test]
fn cold_before_turn_keeps_prior_facts_and_only_the_latest_admitted_turn() {
    use proteus_contracts::contracts::ModelContextObservation;

    for kind in backends() {
        let mut f = Fixture::new(kind);
        f.append(vec![text("original")]);
        let fact = |f: &mut Fixture, turn_id, entry| {
            let request = SessionStorageRequest::Commit {
                commit: StorageCommit {
                    lease: f.lease.clone(),
                    operation_id: new_record_id(),
                    expected: f.revision,
                    timestamp_ms: 42,
                    attribution: StorageRecordAttribution {
                        execution_id: None,
                        thread_id: Some(f.thread),
                        turn_id,
                    },
                    entry,
                },
            };
            let SessionStorageResponse::Committed { ack } = f.service.execute(request).unwrap()
            else {
                panic!("expected commit");
            };
            f.revision = ack.revision;
        };
        let replace = |f: &mut Fixture, message, compaction| {
            let before = f.revision.history_revision;
            fact(
                f,
                None,
                JournalEntry::HistoryMutated(HistoryMutated {
                    previous_revision: before,
                    new_revision: before + 1,
                    mutation: HistoryMutationKind::Replace,
                    messages: vec![text(message)],
                    compaction,
                    tool_results: vec![],
                }),
            );
        };
        let mut report = HistoryCompactionReport::unchanged(1, None);
        report.changed = true;
        replace(&mut f, "compacted", Some(report));
        let before_any_turn = f.snapshot();
        let failed = admit(&mut f);
        fact(
            &mut f,
            Some(failed),
            JournalEntry::TurnSettled(TurnSettled {
                status: TurnSettlementStatus::Error,
                output: None,
                error: Some("fixture failed".into()),
            }),
        );
        // The current context is now empty; the context before the failed
        // turn must still describe the preceding compaction.
        replace(&mut f, "reset", None);
        let after_failed = f.snapshot();
        let no_model_call_yet = admit(&mut f);
        let after_latest = f.snapshot();
        f.service
            .execute(SessionStorageRequest::ReleaseWriter {
                lease: f.lease.clone(),
            })
            .unwrap();

        for (snapshot, turn_id, expected) in [
            (&before_any_turn, failed, None),
            (
                &after_failed,
                failed,
                Some(vec![ModelContextObservation::HistoryCompacted]),
            ),
            (&after_latest, failed, None),
            (&after_latest, no_model_call_yet, Some(vec![])),
            (&after_latest, new_turn_id(), None),
        ] {
            crate::diagnostics::reset();
            let request = SessionStorageRequest::ReadModelContextBeforeTurn {
                snapshot: snapshot.clone(),
                turn_id,
            };
            let response = f.service.execute(request.clone());
            if let Some(observations) = expected {
                let response = response.unwrap();
                request.validate_response(&response).unwrap();
                assert_eq!(
                    response,
                    SessionStorageResponse::ModelContext { observations }
                );
            } else {
                assert_eq!(
                    response.unwrap_err().to_string(),
                    "model context requested outside the latest admitted turn"
                );
            }
            assert_eq!(
                crate::diagnostics::get().decoded,
                snapshot.revision.session_seq
            );
        }
    }
}

#[test]
fn canceled_cold_before_turn_context_stops_replay_and_can_retry() {
    for kind in backends() {
        let mut f = Fixture::new(kind);
        for n in 0..24 {
            f.append(vec![text(&format!("history row {n}"))]);
        }
        let turn_id = admit(&mut f);
        let snapshot = f.snapshot();
        f.service
            .execute(SessionStorageRequest::ReleaseWriter {
                lease: f.lease.clone(),
            })
            .unwrap();
        let request = SessionStorageRequest::ReadModelContextBeforeTurn { snapshot, turn_id };
        let polls = std::cell::Cell::new(0);
        crate::diagnostics::reset();
        let result = f.service.execute_with_cancellation(request.clone(), &|| {
            polls.set(polls.get() + 1);
            polls.get() >= 7
        });
        assert_eq!(result.unwrap_err().to_string(), "storage read canceled");
        let decoded = crate::diagnostics::get().decoded;
        assert!(
            (1..24).contains(&decoded),
            "decoded {decoded} rows before cancel"
        );
        let response = f.service.execute(request.clone()).unwrap();
        request.validate_response(&response).unwrap();
        assert_eq!(
            response,
            SessionStorageResponse::ModelContext {
                observations: vec![]
            }
        );
    }
}
