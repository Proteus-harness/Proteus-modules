use super::*;
use proteus_contracts::contracts::{
    ContextPreparationInput, ContextPreparationOutput, ExecutionAttribution, HookEvent, HookInput,
    HookTrace, OperationOwner,
};

#[test]
fn stalled_display_replay_allows_foreground_commit_and_cancellation() {
    use std::{
        cell::Cell,
        sync::{
            atomic::{AtomicBool, Ordering},
            mpsc,
        },
        thread,
        time::Duration,
    };

    let mut fixture = Fixture::new(BackendKind::Jsonl);
    fixture.append(vec![text("before display read")]);
    let commit = fixture.append_record(vec![text("foreground commit")]);
    let request = SessionStorageRequest::OpenDisplaySnapshot {
        session: fixture.descriptor.session.clone(),
    };
    let service = &fixture.service;
    let cancelled = AtomicBool::new(false);

    thread::scope(|scope| {
        let (paused, pause_reached) = mpsc::channel();
        let (resume, wait_for_resume) = mpsc::channel();
        let cancelled = &cancelled;
        let replay = scope.spawn(move || {
            crate::diagnostics::reset();
            let notified = Cell::new(false);
            service.execute_with_cancellation(request, &|| {
                if crate::diagnostics::get().decoded > 0 && !notified.replace(true) {
                    paused.send(()).unwrap();
                    let _ = wait_for_resume.recv();
                }
                cancelled.load(Ordering::Acquire)
            })
        });
        pause_reached.recv_timeout(Duration::from_secs(2)).unwrap();

        let (written, result) = mpsc::channel();
        scope.spawn(move || {
            let _ = written.send(service.execute(SessionStorageRequest::Commit { commit }));
        });
        let committed = result.recv_timeout(Duration::from_secs(2));
        cancelled.store(true, Ordering::Release);
        resume.send(()).unwrap();

        assert!(matches!(
            committed
                .expect("writer waited for the display fold")
                .unwrap(),
            SessionStorageResponse::Committed { .. }
        ));
        let error = replay.join().unwrap().unwrap_err();
        assert_eq!(error.to_string(), "display snapshot capture canceled");
    });

    assert_eq!(open(&fixture).state.conversation.messages.len(), 2);
}

fn append_hook(f: &mut Fixture) {
    append_hook_with_history(f, 60_000);
}

fn append_hook_with_history(f: &mut Fixture, repeats: usize) {
    let execution = proteus_contracts::domain::new_execution_id();
    let messages = vec![CanonicalMessage::text(
        MessageRole::User,
        "diagnostic history ".repeat(repeats),
    )];
    let event = HookEvent::BeforeContext {
        input: ContextPreparationInput::new(messages.clone(), None),
        output: ContextPreparationOutput::unchanged(messages),
        model_capabilities: None,
        target: None,
    };
    let commit = StorageCommit {
        lease: f.lease.clone(),
        operation_id: new_record_id(),
        expected: f.revision,
        timestamp_ms: 1234,
        attribution: StorageRecordAttribution {
            execution_id: Some(execution),
            thread_id: None,
            turn_id: None,
        },
        entry: JournalEntry::HookInvoked(HookTrace {
            owner: OperationOwner::Workflow,
            input: HookInput {
                event: event.clone(),
                attribution: ExecutionAttribution::detached(execution),
                cwd: f.descriptor.workspace_path.clone(),
                conversation: None,
            },
            steps: Vec::new(),
            output: Some(event),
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
}

#[cfg(unix)]
#[test]
fn display_checkpoint_survives_worker_restart_and_does_not_authorize_writes() {
    use SessionStorageRequest::*;

    let mut f = Fixture::new(BackendKind::Jsonl);
    f.append(vec![text("initial text")]);
    append_hook(&mut f);
    f.service
        .execute(ReleaseWriter {
            lease: f.lease.clone(),
        })
        .unwrap();
    let dir = f.descriptor.local_path.as_ref().unwrap();
    let journal = dir.join("journal.jsonl");
    let checkpoint = dir.join(".storage-display-v1");
    let mut bytes = std::fs::read(&journal).unwrap();
    let line_end = bytes.iter().position(|&byte| byte == b'\n').unwrap();
    // Keep the fixture quick while crossing the physical journal threshold.
    bytes.splice(line_end..line_end, std::iter::repeat_n(b' ', 1024 * 1024));
    std::fs::write(&journal, &bytes).unwrap();
    let hook: serde_json::Value =
        serde_json::from_slice(bytes.split(|byte| *byte == b'\n').nth(1).unwrap()).unwrap();
    let hook_blob = dir.join(hook["payload"]["relative_path"].as_str().unwrap());
    let session = f.descriptor.session.clone();
    let open = |service: &StorageService| {
        let request = OpenDisplaySnapshot {
            session: session.clone(),
        };
        let response = service.execute(request.clone()).unwrap();
        request.validate_response(&response).unwrap();
        let SessionStorageResponse::DisplaySnapshot {
            projection: Some(projection),
        } = response
        else {
            panic!("display projection expected");
        };
        projection
    };
    let old = open(&StorageService::new(BackendKind::Jsonl));
    assert!(checkpoint.is_file());
    assert_eq!(old.state.conversation.messages.len(), 1);

    // Use a different worker for the first actual writer admission. A display
    // checkpoint cannot replace validation of the hidden hook.
    crate::diagnostics::reset();
    let SessionStorageResponse::Writer { lease, .. } = f
        .service
        .execute(AcquireWriter {
            session: session.clone(),
        })
        .unwrap()
    else {
        panic!("writer expected");
    };
    assert_eq!(crate::diagnostics::get().decoded, 2);
    f.lease = lease;
    f.append(vec![text("text committed after the checkpoint")]);
    // Simulate a torn display checkpoint with the *current* journal's identity.
    // Hibernate must restore it before a new worker tries the display fast path.
    let fingerprint = crate::io::sha256_hex(&std::fs::read(&journal).unwrap());
    std::fs::write(&checkpoint, fingerprint.as_bytes()).unwrap();
    f.service
        .execute(HibernateWriter {
            lease: f.lease.clone(),
        })
        .unwrap();

    let reopened = StorageService::new(BackendKind::Jsonl);
    crate::diagnostics::reset();
    let fresh = open(&reopened);
    assert_eq!(fresh.snapshot.revision, f.revision);
    assert_eq!(fresh.state.conversation.messages.len(), 2);
    let SessionStorageResponse::Records { page } = reopened
        .execute(ReadDisplayRecords {
            snapshot: fresh.snapshot.clone(),
            after_seq: 0,
            limit: 20,
        })
        .unwrap()
    else {
        panic!("display records expected");
    };
    assert_eq!(
        page.records
            .iter()
            .map(|record| record.session_seq)
            .collect::<Vec<_>>(),
        [1, 3]
    );
    assert_eq!(crate::diagnostics::get().decoded, 2);

    // Damaging the checkpoint makes it a miss. The canonical read restores it.
    let original_checkpoint = std::fs::read(&checkpoint).unwrap();
    // The digest covers the fingerprint followed by the JSON payload.
    let payload = serde_json::to_vec(&(&session, &fresh.state)).unwrap();
    let mut expected = ring::digest::Context::new(&ring::digest::SHA256);
    expected.update(fingerprint.as_bytes());
    expected.update(&payload);
    assert_eq!(&original_checkpoint[..64], fingerprint.as_bytes());
    assert_eq!(&original_checkpoint[64..96], expected.finish().as_ref());
    assert_eq!(&original_checkpoint[96..], payload);
    let mut corrupt_checkpoint = original_checkpoint.clone();
    *corrupt_checkpoint.last_mut().unwrap() ^= 1;
    std::fs::write(&checkpoint, corrupt_checkpoint).unwrap();
    crate::diagnostics::reset();
    let repaired = open(&StorageService::new(BackendKind::Jsonl));
    assert_eq!(crate::diagnostics::get().decoded, 3);
    assert_eq!(
        serde_json::to_value(repaired.state).unwrap(),
        serde_json::to_value(fresh.state).unwrap()
    );

    // A hidden blob affects source validity even though it is never rendered.
    std::fs::remove_file(hook_blob).unwrap();
    assert!(
        StorageService::new(BackendKind::Jsonl)
            .execute(OpenDisplaySnapshot { session })
            .is_err()
    );
}

fn open(f: &Fixture) -> StorageDisplaySnapshot {
    let SessionStorageResponse::DisplaySnapshot {
        projection: Some(projection),
    } = f
        .service
        .execute(SessionStorageRequest::OpenDisplaySnapshot {
            session: f.descriptor.session.clone(),
        })
        .unwrap()
    else {
        panic!()
    };
    projection
}

fn page(f: &Fixture, snapshot: &StorageSnapshot, after_seq: u64) -> StorageRecordPage {
    let request = SessionStorageRequest::ReadDisplayRecords {
        snapshot: snapshot.clone(),
        after_seq,
        limit: 1,
    };
    let response = f.service.execute(request.clone()).unwrap();
    request.validate_response(&response).unwrap();
    let SessionStorageResponse::Records { page } = response else {
        panic!()
    };
    page
}

#[cfg(all(unix, feature = "private-conversation"))]
#[test]
fn conversation_prefix_checks_the_authenticated_cut_without_decoding_old_messages() {
    let mut f = Fixture::with_service(StorageService::conversation());
    f.append(vec![text(&"q".repeat(128 * 1024))]);
    let prefix = f.snapshot();
    f.append(vec![text("after cut")]);
    let snapshot = f.snapshot();
    crate::diagnostics::reset();
    let check = |prefix| {
        let SessionStorageResponse::SnapshotPrefix { matches } = f
            .service
            .execute(SessionStorageRequest::CompareSnapshots {
                snapshot: snapshot.clone(),
                prefix,
            })
            .unwrap()
        else {
            panic!()
        };
        matches
    };
    let mut wrong = prefix.clone();
    wrong.revision.history_revision = 0;
    assert!(!check(wrong));
    let mut changed = prefix.clone();
    changed.content_sha256 = "0".repeat(64);
    assert!(!check(changed));
    assert!(check(prefix));
    assert_eq!(crate::diagnostics::get().decoded, 0);
    assert_eq!(crate::diagnostics::get().fingerprint_bytes, 0);
}

#[cfg(all(unix, feature = "private-conversation"))]
#[test]
fn oversized_conversation_preview_keeps_complete_recent_messages_only() {
    let mut f = Fixture::with_service(StorageService::conversation());
    let messages: Vec<_> = (0..128)
        .map(|i| text(&format!("{i}:{}", "z".repeat(36 * 1024))))
        .collect();
    f.append(messages.clone());
    let SessionStorageResponse::DisplayTail {
        records,
        source_matches,
    } = f
        .service
        .execute(SessionStorageRequest::ReadDisplayTail {
            session: f.descriptor.session.clone(),
            source: None,
        })
        .unwrap()
    else {
        panic!()
    };
    assert!(!source_matches);
    assert!(serde_json::to_vec(&records).unwrap().len() < SESSION_STORAGE_PAGE_BYTE_BUDGET);
    let JournalEntry::HistoryMutated(change) = &records[0].entry else {
        panic!()
    };
    assert_eq!(change.messages, messages[64..]);
    let snapshot = f.snapshot();
    assert_eq!(snapshot.revision.session_seq, 1);
}

#[cfg(all(unix, feature = "private-conversation"))]
#[test]
fn cold_preview_keeps_a_single_large_message_only_when_needed_and_within_budget() {
    let mut f = Fixture::with_service(StorageService::conversation());
    f.append(vec![text("older")]);
    let reply = CanonicalMessage::text(MessageRole::Assistant, "fn x() {}\n".repeat(60_000));
    f.append(vec![reply.clone()]);
    let request = SessionStorageRequest::ReadDisplayTail {
        session: f.descriptor.session.clone(),
        source: None,
    };
    let preview = || {
        crate::diagnostics::reset();
        let response = StorageService::conversation()
            .execute(request.clone())
            .unwrap();
        request.validate_response(&response).unwrap();
        let SessionStorageResponse::DisplayTail {
            records,
            source_matches: false,
        } = response
        else {
            panic!("expected an unconfirmed tail")
        };
        records
    };
    let records = preview();
    assert_eq!(crate::diagnostics::get().decoded, 1);
    assert_eq!(records.len(), 1);
    let JournalEntry::HistoryMutated(change) = &records[0].entry else {
        panic!()
    };
    assert_eq!(change.messages, [reply]);

    // A shorter reply is already visible. Do not add the older oversized row.
    f.append(vec![text("newest")]);
    let records = preview();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].session_seq, 3);

    // Both rows individually fit the scan window. A later, hidden diagnostic
    // must not crowd the only user message out of the preview.
    let prompt = text(&"x".repeat(240 * 1024));
    f.append(vec![prompt.clone()]);
    append_hook_with_history(&mut f, 4_300);
    let records = preview();
    assert_eq!(crate::diagnostics::get().decoded, 2);
    assert_eq!(records.len(), 1);
    let JournalEntry::HistoryMutated(change) = &records[0].entry else {
        panic!()
    };
    assert_eq!(change.messages, [prompt]);

    // Never split a message or show a previous one in its place.
    f.append_owned(vec![CanonicalMessage::text(
        MessageRole::Assistant,
        "x".repeat(SESSION_STORAGE_PAGE_BYTE_BUDGET),
    )]);
    assert!(preview().is_empty());
    assert_eq!(crate::diagnostics::get().decoded, 1);
}

#[cfg(all(unix, feature = "private-conversation"))]
#[test]
fn cold_preview_skips_large_diagnostics_and_reads_one_large_history_batch() {
    let mut f = Fixture::with_service(StorageService::conversation());
    f.append(vec![text("older")]);
    let messages: Vec<_> = (0..128)
        .map(|i| text(&format!("{i}:{}", "x".repeat(72 * 1024))))
        .collect();
    f.append(messages.clone());
    append_hook(&mut f);
    append_hook(&mut f);
    let latest = text("newest");
    f.append(vec![latest.clone()]);
    let request = SessionStorageRequest::ReadDisplayTail {
        session: f.descriptor.session.clone(),
        source: None,
    };
    crate::diagnostics::reset();
    let response = StorageService::conversation()
        .execute(request.clone())
        .unwrap();
    request.validate_response(&response).unwrap();
    let SessionStorageResponse::DisplayTail {
        records,
        source_matches: false,
    } = response
    else {
        panic!("preview must not confirm a snapshot")
    };
    assert_eq!(crate::diagnostics::get().decoded, 2);
    assert_eq!(records.len(), 2);
    assert_eq!((records[0].session_seq, records[1].session_seq), (2, 5));
    assert!(serde_json::to_vec(&records).unwrap().len() < SESSION_STORAGE_PAGE_BYTE_BUDGET);
    let JournalEntry::HistoryMutated(batch) = &records[0].entry else {
        panic!()
    };
    assert_eq!(batch.messages, messages[96..]);
    let JournalEntry::HistoryMutated(last) = &records[1].entry else {
        panic!()
    };
    assert_eq!(last.messages, [latest]);
}

#[cfg(all(unix, feature = "private-conversation"))]
#[test]
fn cold_preview_never_shows_messages_before_a_large_replacement() {
    let mut f = Fixture::with_service(StorageService::conversation());
    f.append(vec![text("obsolete")]);
    let replacement = vec![text(&"b".repeat(300 * 1024)), text(&"c".repeat(300 * 1024))];
    let mut commit = f.append_record(replacement.clone());
    let JournalEntry::HistoryMutated(change) = &mut commit.entry else {
        panic!()
    };
    change.mutation = HistoryMutationKind::Replace;
    f.submit_append(commit);
    append_hook(&mut f);
    let SessionStorageResponse::DisplayTail {
        records,
        source_matches: false,
    } = f
        .service
        .execute(SessionStorageRequest::ReadDisplayTail {
            session: f.descriptor.session.clone(),
            source: None,
        })
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(records.len(), 1);
    let JournalEntry::HistoryMutated(change) = &records[0].entry else {
        panic!()
    };
    assert_eq!(change.messages, replacement);
}

#[test]
fn display_tail_only_confirms_a_cache_matching_the_current_durable_source() {
    let mut f = Fixture::new(BackendKind::Jsonl);
    f.append(vec![text("first display row")]);
    let source = open(&f).snapshot;
    let service = StorageService::new(BackendKind::Jsonl);
    let request = |source| SessionStorageRequest::ReadDisplayTail {
        session: f.descriptor.session.clone(),
        source: Some(source),
    };

    crate::diagnostics::reset();
    assert_eq!(
        service.execute(request(source.clone())).unwrap(),
        SessionStorageResponse::DisplayTail {
            records: vec![],
            source_matches: true,
        }
    );
    assert_eq!(crate::diagnostics::get().decoded, 0);

    let mut mismatching = source.clone();
    mismatching.content_sha256 = "a".repeat(64);
    assert!(matches!(
        service.execute(request(mismatching)).unwrap(),
        SessionStorageResponse::DisplayTail { records, source_matches: false }
            if records.len() == 1
    ));

    let stale_request = request(source);
    f.append(vec![text("new row after the cached source")]);
    assert!(matches!(
        service.execute(stale_request).unwrap(),
        SessionStorageResponse::DisplayTail { records, source_matches: false }
            if records.len() == 2 && records[1].session_seq == 2
    ));
}

#[test]
fn display_checkpoint_prefix_is_omitted_only_from_display_pages() {
    use proteus_contracts::domain::{AgentTask, new_execution_id, new_turn_id};

    for kind in backends() {
        let mut f = Fixture::new(kind);
        let turn_id = Some(new_turn_id());
        let thread_id = Some(f.thread);
        let workspace = f.descriptor.workspace_path.clone();
        let mut commit = |entry, execution_id| {
            f.submit_append(StorageCommit {
                lease: f.lease.clone(),
                operation_id: new_record_id(),
                expected: f.revision,
                timestamp_ms: 1234,
                attribution: StorageRecordAttribution {
                    execution_id,
                    thread_id,
                    turn_id,
                },
                entry,
            });
        };
        commit(
            JournalEntry::TurnOpened(TurnOpened {
                task: AgentTask::new("display checkpoint", workspace),
                intent: None,
                base_history_revision: 0,
                module_epoch: 0,
                config_snapshot: serde_json::json!({}),
            }),
            Some(new_execution_id()),
        );
        let first = text("original prefix");
        let extra = text("new suffix");
        let checkpoints = [vec![first.clone()], vec![first, extra.clone()]]
            .into_iter()
            .enumerate()
            .map(|(index, messages)| HistoryMutated {
                previous_revision: index as u64,
                new_revision: index as u64 + 1,
                mutation: HistoryMutationKind::Checkpoint,
                messages,
                compaction: None,
                tool_results: vec![],
            })
            .collect::<Vec<_>>();
        for checkpoint in &checkpoints {
            commit(JournalEntry::HistoryMutated(checkpoint.clone()), None);
        }

        let projection = open(&f);
        assert_eq!(
            projection.state.conversation.messages,
            checkpoints[1].messages
        );
        let first_page = page(&f, &projection.snapshot, 1);
        assert_eq!(
            first_page.records[0].entry,
            JournalEntry::HistoryMutated(checkpoints[0].clone())
        );
        let last_page = page(&f, &projection.snapshot, 2);
        assert_eq!(last_page.records[0].session_seq, 3);
        assert_eq!(
            last_page.records[0].entry,
            JournalEntry::HistoryMutated(HistoryMutated {
                messages: vec![extra],
                ..checkpoints[1].clone()
            })
        );

        let request = SessionStorageRequest::ReadRecords {
            snapshot: f.snapshot(),
            after_seq: 1,
            limit: 2,
        };
        let response = f.service.execute(request.clone()).unwrap();
        request.validate_response(&response).unwrap();
        let SessionStorageResponse::Records { page } = response else {
            panic!()
        };
        assert_eq!(
            page.records[1].entry,
            JournalEntry::HistoryMutated(checkpoints[1].clone())
        );

        let SessionStorageResponse::Resumed { state } = f
            .service
            .execute(SessionStorageRequest::Resume {
                lease: f.lease.clone(),
            })
            .unwrap()
        else {
            panic!()
        };
        assert_eq!(state.conversation.messages, checkpoints[1].messages);

        if matches!(kind, BackendKind::Jsonl) {
            append_hook(&mut f);
            let latest = text("input after the latest checkpoint");
            f.append(vec![latest.clone()]);
            let path = f
                .descriptor
                .local_path
                .as_ref()
                .unwrap()
                .join("journal.jsonl");
            let journal = std::fs::read(&path).unwrap();
            let hook_line = journal.split(|&byte| byte == b'\n').nth(3).unwrap();
            let hook: serde_json::Value = serde_json::from_slice(hook_line).unwrap();
            let blob = hook["payload"]["relative_path"].as_str().unwrap();
            std::fs::remove_file(path.parent().unwrap().join(blob)).unwrap();
            let mut torn = journal;
            torn.extend_from_slice(br#"{"incomplete": "#);
            std::fs::write(&path, &torn).unwrap();

            let request = SessionStorageRequest::ReadDisplayTail {
                session: f.descriptor.session.clone(),
                source: None,
            };
            crate::diagnostics::reset();
            let response = f.service.execute(request.clone()).unwrap();
            request.validate_response(&response).unwrap();
            let SessionStorageResponse::DisplayTail {
                records,
                source_matches: false,
            } = response
            else {
                panic!("expected display tail");
            };
            assert_eq!(
                records
                    .iter()
                    .map(|record| record.session_seq)
                    .collect::<Vec<_>>(),
                [1, 3, 5]
            );
            assert_eq!(crate::diagnostics::get().decoded, 3);
            assert_eq!(
                records[1].entry,
                JournalEntry::HistoryMutated(checkpoints[1].clone())
            );
            let JournalEntry::HistoryMutated(append) = &records[2].entry else {
                panic!("expected history append");
            };
            assert_eq!(append.messages, [latest]);
            assert_eq!(std::fs::read(&path).unwrap(), torn);
            assert!(
                f.service
                    .execute(SessionStorageRequest::OpenDisplaySnapshot {
                        session: f.descriptor.session.clone(),
                    })
                    .is_err()
            );
        }
    }
}

#[test]
fn one_large_history_mutation_uses_canonical_paging_without_duplicating_the_payload() {
    for kind in backends() {
        let mut f = Fixture::new(kind);
        let entry = f
            .append(vec![CanonicalMessage::text(
                MessageRole::User,
                "x".repeat(SESSION_STORAGE_PAGE_BYTE_BUDGET),
            )])
            .entry;
        let request = SessionStorageRequest::OpenDisplaySnapshot {
            session: f.descriptor.session.clone(),
        };
        let response = f.service.execute(request.clone()).unwrap();
        request.validate_response(&response).unwrap();
        assert!(matches!(
            response,
            SessionStorageResponse::DisplaySnapshot { projection: None }
        ));
        let snapshot = f.snapshot();
        let request = SessionStorageRequest::ReadRecords {
            snapshot: snapshot.clone(),
            after_seq: 0,
            limit: 64,
        };
        let response = f.service.execute(request.clone()).unwrap();
        request.validate_response(&response).unwrap();
        let SessionStorageResponse::Records { page } = response else {
            panic!("expected canonical page")
        };
        assert_eq!(page.records.len(), 1);
        assert_eq!(page.records[0].entry, entry);
        assert!(page.next_after_seq.is_none());
        f.service
            .execute(SessionStorageRequest::ReleaseSnapshot { snapshot })
            .unwrap();
        f.append(vec![text("subsequent append")]);
        append_hook(&mut f);
        assert_eq!(open(&f).state.conversation.messages.len(), 2);
    }
}

#[test]
fn large_append_only_journal_uses_bounded_canonical_pages() {
    for kind in backends() {
        let mut f = Fixture::new(kind);
        let mut expected = Vec::new();
        for index in 0..5 {
            let mut text = "x".repeat(1 + 1024 * 1024);
            text.replace_range(..1, &index.to_string());
            let message = CanonicalMessage::text(MessageRole::User, text);
            expected.push(f.append(vec![message]).entry);
        }
        let request = SessionStorageRequest::OpenDisplaySnapshot {
            session: f.descriptor.session.clone(),
        };
        let response = f.service.execute(request.clone()).unwrap();
        request.validate_response(&response).unwrap();
        assert!(matches!(
            response,
            SessionStorageResponse::DisplaySnapshot { projection: None }
        ));
        let snapshot = f.snapshot();
        let mut after_seq = 0;
        let mut received = Vec::new();
        loop {
            let request = SessionStorageRequest::ReadRecords {
                snapshot: snapshot.clone(),
                after_seq,
                limit: 2,
            };
            let response = f.service.execute(request.clone()).unwrap();
            request.validate_response(&response).unwrap();
            let SessionStorageResponse::Records { page } = response else {
                panic!("expected canonical page")
            };
            received.extend(page.records.into_iter().map(|r| r.entry));
            let Some(next) = page.next_after_seq else {
                break;
            };
            assert!(next > after_seq);
            after_seq = next;
        }
        assert_eq!(received, expected);
        assert!(after_seq > 0);
        f.service
            .execute(SessionStorageRequest::ReleaseSnapshot { snapshot })
            .unwrap();
    }
}

#[test]
fn jsonl_display_fold_reuses_bounded_fallback_scratch() {
    use crate::backend::{JournalBackend, Jsonl};

    let mut f = Fixture::new(BackendKind::Jsonl);
    let entries: Vec<_> = [
        42_000, 47_000, 51_000, 45_000, 43_000, 180_000, 42_000, 43_000, 44_000, 45_000,
    ]
    .into_iter()
    .map(|n| f.append(vec![text(&"x".repeat(n))]).entry)
    .collect();
    let dir = f.descriptor.local_path.clone().unwrap();
    let id = f.descriptor.session.session_id;
    let raw = std::fs::read(f.descriptor.record_location.as_ref().unwrap()).unwrap();
    let mut source = Jsonl::new().snapshot(&dir, id).unwrap();
    let mut regular = Jsonl::new().snapshot(&dir, id).unwrap();
    let mut scratch = Vec::new();
    let mut consumed = 0;
    let mut reused = false;
    for (i, raw_line) in raw.split_inclusive(|&b| b == b'\n').enumerate() {
        let old = (scratch.as_ptr(), scratch.capacity());
        let record = source.next_with_scratch(&mut scratch).unwrap().unwrap();
        assert_eq!(record, regular.next().unwrap().unwrap());
        assert_eq!(record.entry, entries[i]);
        let crosses_buffer =
            consumed / (64 * 1024) != (consumed + raw_line.len() - 1) / (64 * 1024);
        consumed += raw_line.len();
        assert_eq!(
            source.consumed_fingerprint(),
            crate::io::sha256_hex(&raw[..consumed])
        );
        if i == 5 {
            assert_eq!(scratch.capacity(), 0, "do not retain an oversized line");
        } else {
            assert!(scratch.capacity() <= 128 * 1024);
            if crosses_buffer {
                assert!(scratch == raw_line || scratch == &raw_line[..raw_line.len() - 1]);
                reused |= old.1 != 0 && old == (scratch.as_ptr(), scratch.capacity());
            }
        }
    }
    assert!(reused, "ordinary fallback records reused the allocation");
    assert_eq!(consumed, raw.len());
    assert!(source.next_with_scratch(&mut scratch).unwrap().is_none());
    assert!(regular.next().unwrap().is_none());
    assert_eq!(source.fingerprint(), regular.fingerprint());
    assert!(source.confirm_verified_data().unwrap());
    source.reset().unwrap();
    assert_eq!(
        source
            .next_with_scratch(&mut scratch)
            .unwrap()
            .unwrap()
            .entry,
        entries[0]
    );

    // Exercise actual display publication and an ordinary append while an older
    // projection is held. The old handle still exposes exactly its fixed prefix.
    let projection = open(&f);
    f.append(vec![text("later append")]);
    let command = SessionStorageRequest::ReadDisplayRecords {
        snapshot: projection.snapshot.clone(),
        after_seq: 0,
        limit: 64,
    };
    let result = f.service.execute(command.clone()).unwrap();
    command.validate_response(&result).unwrap();
    let SessionStorageResponse::Records { page } = result else {
        panic!("missing display page");
    };
    assert_eq!(page.next_after_seq, None);
    assert_eq!(
        page.records
            .into_iter()
            .map(|r| r.entry)
            .collect::<Vec<_>>(),
        entries
    );

    // Ordinary external payloads retain the stricter blob-bearing proof rule.
    let external = f.append(vec![text(&"blob".repeat(80_000))]);
    let mut blob_source = Jsonl::new().snapshot(&dir, id).unwrap();
    let mut last = None;
    while let Some(row) = blob_source.next_with_scratch(&mut scratch).unwrap() {
        last = Some(row);
    }
    assert_eq!(last.unwrap().entry, external.entry);
    assert!(!blob_source.confirm_verified_data().unwrap());
}

#[test]
fn display_capture_validates_once_and_pages_without_expanding_diagnostics_again() {
    for kind in backends() {
        let mut f = Fixture::new(kind);
        let first = text("first");
        let second = text("second");
        f.append(vec![first.clone()]);
        append_hook(&mut f);
        f.append(vec![second.clone()]);
        append_hook(&mut f);
        crate::diagnostics::reset();
        let projection = open(&f);
        assert_eq!(crate::diagnostics::get().decoded, 4);
        assert_eq!(projection.state.conversation.messages, [first, second]);
        assert_eq!(projection.state.conversation.revision, f.revision);

        crate::diagnostics::reset();
        let first_page = page(&f, &projection.snapshot, 0);
        assert_eq!(first_page.records[0].session_seq, 1);
        assert_eq!(first_page.next_after_seq, Some(1));
        let second_page = page(&f, &projection.snapshot, 1);
        assert_eq!(second_page.records[0].session_seq, 3);
        assert_eq!(second_page.next_after_seq, None);
        let empty_tail = page(&f, &projection.snapshot, 3);
        assert!(empty_tail.records.is_empty());
        assert!(empty_tail.next_after_seq.is_none());
        assert_eq!(page(&f, &projection.snapshot, 0), first_page);
        assert_eq!(crate::diagnostics::get().decoded, 0);
        assert!(serde_json::to_vec(&first_page).unwrap().len() < 2048);

        let conversation =
            f.conversation(projection.snapshot.clone(), StorageHistoryPoint::Current);
        assert_eq!(conversation, projection.state.conversation);
        crate::diagnostics::reset();
        assert_eq!(page(&f, &projection.snapshot, 1), second_page);
        assert_eq!(crate::diagnostics::get().decoded, 0);

        f.append(vec![text("new suffix")]);
        assert_eq!(page(&f, &projection.snapshot, 0), first_page);
        f.service
            .execute(SessionStorageRequest::ReleaseSnapshot {
                snapshot: projection.snapshot.clone(),
            })
            .unwrap();
        assert!(
            f.service
                .execute(SessionStorageRequest::ReadDisplayRecords {
                    snapshot: projection.snapshot,
                    after_seq: 0,
                    limit: 1,
                })
                .is_err()
        );
    }
}

#[test]
fn display_capture_rejects_corrupt_replay_only_payload() {
    let mut f = Fixture::new(BackendKind::Jsonl);
    f.append(vec![text("visible")]);
    append_hook(&mut f);
    let dir = f.descriptor.local_path.as_ref().unwrap();
    let journal = std::fs::read_to_string(dir.join("journal.jsonl")).unwrap();
    let hook: serde_json::Value = serde_json::from_str(journal.lines().nth(1).unwrap()).unwrap();
    assert_eq!(hook["payload"]["storage"], "blob");
    std::fs::remove_file(dir.join(hook["payload"]["relative_path"].as_str().unwrap())).unwrap();
    assert!(
        f.service
            .execute(SessionStorageRequest::OpenDisplaySnapshot {
                session: f.descriptor.session,
            })
            .is_err()
    );
}

#[test]
fn usage_at_the_writer_tip_reuses_its_fold_and_checks_external_payloads() {
    let mut f = Fixture::new(BackendKind::Jsonl);
    f.append(vec![text("visible")]);
    append_hook(&mut f);
    let mut last = None;
    for _ in 0..2 {
        let snapshot = f.snapshot();
        let request = SessionStorageRequest::ReadUsage { snapshot };
        crate::diagnostics::reset();
        let response = f.service.execute(request.clone()).unwrap();
        request.validate_response(&response).unwrap();
        assert_eq!(crate::diagnostics::get().decoded, 0);
        last = Some(request);
    }

    let dir = f.descriptor.local_path.as_ref().unwrap();
    let journal = std::fs::read_to_string(dir.join("journal.jsonl")).unwrap();
    let hook: serde_json::Value = serde_json::from_str(journal.lines().nth(1).unwrap()).unwrap();
    assert_eq!(hook["payload"]["storage"], "blob");
    std::fs::remove_file(dir.join(hook["payload"]["relative_path"].as_str().unwrap())).unwrap();
    assert!(f.service.execute(last.unwrap()).is_err());
}

#[test]
fn display_pages_reject_rewritten_fixed_prefix() {
    let mut f = Fixture::new(BackendKind::Jsonl);
    f.append(vec![text("visible")]);
    let projection = open(&f);
    let journal = f.descriptor.record_location.as_ref().unwrap();
    let mut bytes = std::fs::read(journal).unwrap();
    bytes[0] = b'[';
    std::fs::write(journal, bytes).unwrap();
    assert!(
        f.service
            .execute(SessionStorageRequest::ReadDisplayRecords {
                snapshot: projection.snapshot,
                after_seq: 0,
                limit: 1,
            })
            .is_err()
    );
}

#[test]
fn display_reuses_page_scratch_without_reordering_pending_rows() {
    for kind in backends() {
        let mut f = Fixture::new(kind);
        f.append(vec![text("first small row")]);
        for letter in ['А', 'Б', 'В'] {
            f.append_owned(vec![text(&letter.to_string().repeat(1024 * 1024))]);
        }
        f.append(vec![text("last small row")]);
        append_hook(&mut f);
        let projection = open(&f);
        let read = |after_seq| {
            let req = SessionStorageRequest::ReadDisplayRecords {
                snapshot: projection.snapshot.clone(),
                after_seq,
                limit: 64,
            };
            let response = f.service.execute(req.clone()).unwrap();
            req.validate_response(&response).unwrap();
            let SessionStorageResponse::Records { page } = response else {
                panic!()
            };
            page
        };
        let seqs = |page: &StorageRecordPage| {
            page.records
                .iter()
                .map(|r| r.session_seq)
                .collect::<Vec<_>>()
        };
        let first = read(0);
        assert_eq!(seqs(&first), [1, 2]);
        assert_eq!(first.next_after_seq, Some(2));
        let second = read(2);
        assert_eq!(seqs(&second), [3]);
        assert_eq!(second.next_after_seq, Some(3));
        let final_page = read(3);
        assert_eq!(seqs(&final_page), [4, 5]);
        assert_eq!(final_page.next_after_seq, None);
        assert_eq!(read(0), first);
        assert_eq!(read(2), second);
    }
}

#[test]
fn display_page_reuses_only_the_exact_live_request_snapshot() {
    for kind in backends() {
        let mut f = Fixture::new(kind);
        f.append(vec![text("ordinary first record")]);
        let projection = open(&f);
        let expected = &projection.snapshot;

        let mut wrong = expected.clone();
        wrong.session.key.push('x');
        let error = f
            .service
            .execute(SessionStorageRequest::ReadDisplayRecords {
                snapshot: wrong,
                after_seq: 0,
                limit: 1,
            })
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "snapshot identity/revision/fingerprint mismatch"
        );

        let supplied = expected.clone();
        let owned = (
            supplied.snapshot_id.as_ptr(),
            supplied.session.key.as_ptr(),
            supplied.content_sha256.as_ptr(),
        );
        let read_page = |snapshot| {
            let SessionStorageResponse::Records { page } = f
                .service
                .execute(SessionStorageRequest::ReadDisplayRecords {
                    snapshot,
                    after_seq: 0,
                    limit: 1,
                })
                .unwrap()
            else {
                panic!("expected a display page");
            };
            page
        };
        let page = read_page(supplied);
        assert_eq!(&page.snapshot, expected);
        assert_eq!(
            (
                page.snapshot.snapshot_id.as_ptr(),
                page.snapshot.session.key.as_ptr(),
                page.snapshot.content_sha256.as_ptr(),
            ),
            owned,
        );
        assert_eq!(page.records.len(), 1);
        assert_eq!(page.records[0].session_seq, 1);
        assert_eq!(page.next_after_seq, None);

        let mut with_spare = expected.clone();
        with_spare.session.key.reserve_exact(4096);
        let spare = with_spare.session.key.as_ptr();
        let compact = read_page(with_spare);
        assert_eq!(compact, page);
        assert_ne!(compact.snapshot.session.key.as_ptr(), spare);
    }
}

#[cfg(all(unix, feature = "private-conversation"))]
#[test]
fn migrated_display_does_not_confuse_one_sealed_row_with_the_whole_snapshot() {
    use SessionStorageRequest::*;
    let mut f = Fixture::new(BackendKind::Jsonl);
    f.append_owned(vec![CanonicalMessage::text(
        MessageRole::User,
        "x".repeat(SESSION_STORAGE_PAGE_BYTE_BUDGET),
    )]);
    f.service
        .execute(ReleaseWriter {
            lease: f.lease.clone(),
        })
        .unwrap();
    let path = f.descriptor.local_path.clone().unwrap();
    activate_conversation(&path, f.descriptor.session.session_id).unwrap();
    let SessionStorageResponse::Session { descriptor } = f.service.execute(Open { path }).unwrap()
    else {
        panic!("missing migrated locator")
    };
    f.descriptor = descriptor;
    let display = || OpenDisplaySnapshot {
        session: f.descriptor.session.clone(),
    };
    assert!(matches!(
        f.service.execute(display()).unwrap(),
        SessionStorageResponse::DisplaySnapshot { projection: None }
    ));
    let SessionStorageResponse::Writer { lease, .. } = f
        .service
        .execute(AcquireWriter {
            session: f.descriptor.session.clone(),
        })
        .unwrap()
    else {
        panic!("missing lease")
    };
    f.lease = lease;
    let latest = text("replacement in canonical tail");
    let mut commit = f.append_record(vec![latest.clone()]);
    let JournalEntry::HistoryMutated(mutation) = &mut commit.entry else {
        unreachable!()
    };
    mutation.mutation = HistoryMutationKind::Replace;
    f.submit_append(commit);
    let SessionStorageResponse::DisplaySnapshot {
        projection: Some(display),
    } = f
        .service
        .execute(OpenDisplaySnapshot {
            session: f.descriptor.session.clone(),
        })
        .unwrap()
    else {
        panic!("the tail must remain visible")
    };
    assert_eq!(display.state.conversation.messages, [latest]);
    // A cold reader validates the sealed batch and the replacement without
    // retaining the text of earlier batches. Its handle must still serve both.
    f.service
        .execute(ReleaseWriter {
            lease: f.lease.clone(),
        })
        .unwrap();
    let cold = f.snapshot();
    assert_eq!(cold.revision, display.snapshot.revision);
    assert_eq!(cold.content_sha256, display.snapshot.content_sha256);
    assert_eq!(
        f.conversation(cold.clone(), StorageHistoryPoint::Current)
            .messages,
        display.state.conversation.messages
    );
    let SessionStorageResponse::Records { page } = f
        .service
        .execute(ReadRecords {
            snapshot: cold,
            after_seq: 0,
            limit: 1,
        })
        .unwrap()
    else {
        panic!("missing pinned base")
    };
    assert_eq!(page.records[0].session_seq, 1);
    let SessionStorageResponse::Records { page } = f
        .service
        .execute(ReadDisplayRecords {
            snapshot: display.snapshot,
            after_seq: 0,
            limit: 1,
        })
        .unwrap()
    else {
        panic!("missing staged base")
    };
    assert_eq!(page.records[0].session_seq, 1);
}

#[cfg(all(unix, feature = "private-conversation"))]
#[test]
fn trimmed_conversation_preview_releases_the_full_mutation_buffer() {
    use SessionStorageRequest::*;
    use SessionStorageResponse::*;
    let mut f = Fixture::with_service(StorageService::conversation());
    let rows: Vec<_> = (0..4096)
        .map(|index| text(&format!("row {index} {}", "x".repeat(1024))))
        .collect();
    let expected = rows[rows.len() - 100..].to_vec();
    f.append_owned(rows);

    let request = ReadDisplayTail {
        session: f.descriptor.session.clone(),
        source: None,
    };
    let response = f.service.execute(request.clone()).unwrap();
    request.validate_response(&response).unwrap();
    let DisplayTail {
        records,
        source_matches: false,
    } = response
    else {
        panic!("expected an unverified preview");
    };
    let [last] = records.as_slice() else {
        panic!("expected exactly the last mutation");
    };
    let JournalEntry::HistoryMutated(change) = &last.entry else {
        panic!("expected trimmed history");
    };
    assert_eq!(last.session_seq, 1);
    assert_eq!(change.messages, expected);
    assert_eq!(change.messages.capacity(), 100);
    assert_eq!(
        f.conversation(f.snapshot(), StorageHistoryPoint::Current)
            .messages
            .len(),
        4096
    );
}
