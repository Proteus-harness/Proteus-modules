use super::*;

#[test]
fn record_pages_obey_byte_budget_without_truncating_records() {
    for kind in backends() {
        let mut f = Fixture::new(kind);
        for ch in ['A', 'B', 'C'] {
            f.append_owned(vec![text(&ch.to_string().repeat(2 * 1024 * 1024))]);
        }
        let snapshot = f.snapshot();
        let mut after = 0;
        let mut collected = 0;
        loop {
            let SessionStorageResponse::Records { page } = f
                .service
                .execute(SessionStorageRequest::ReadRecords {
                    snapshot: snapshot.clone(),
                    after_seq: after,
                    limit: 1024,
                })
                .unwrap()
            else {
                panic!()
            };
            assert!(serde_json::to_vec(&page.records).unwrap().len() < 4 * 1024 * 1024);
            collected += page.records.len();
            if let Some(next) = page.next_after_seq {
                assert!(next > after);
                after = next;
            } else {
                break;
            }
        }
        assert_eq!(collected, 3);
    }
}

#[test]
fn lone_snapshot_can_continue_an_oversized_boundary_without_another_decode() {
    for kind in backends() {
        let mut f = Fixture::new(kind);
        f.append(vec![text("head")]);
        f.append_owned(vec![text(&"q".repeat(4 * 1024 * 1024))]);
        let snapshot = f.snapshot();
        let read = |after_seq, limit| {
            let SessionStorageResponse::Records { page } = f
                .service
                .execute(SessionStorageRequest::ReadRecords {
                    snapshot: snapshot.clone(),
                    after_seq,
                    limit,
                })
                .unwrap()
            else {
                panic!("expected page")
            };
            page
        };
        assert_eq!(read(0, 2).next_after_seq, Some(1));
        crate::diagnostics::reset();
        let next = read(1, 1);
        assert_eq!(next.records[0].session_seq, 2);
        let JournalEntry::HistoryMutated(row) = &next.records[0].entry else {
            panic!("expected a history row");
        };
        assert!(row.messages[0].parts.is_cold());
        assert_eq!(
            row.messages[0].display_text().len(),
            SESSION_STORAGE_PAGE_BYTE_BUDGET
        );
        assert!(row.messages[0].parts.is_cold());
        assert_eq!(next.next_after_seq, None);
        assert_eq!(crate::diagnostics::get().decoded, 0);
    }
}

#[test]
fn paged_reads_decode_once_per_monotonic_pass_and_support_retries_and_interleaving() {
    // Keep distinct external records and cross the 4 MiB served-byte threshold.
    const RECORDS: usize = 16;
    for kind in backends() {
        let mut f = Fixture::new(kind);
        for index in 0..RECORDS {
            f.append(vec![text(&format!("{index}:{}", "H".repeat(256 * 1024)))]);
        }
        let snapshot = f.snapshot();
        crate::diagnostics::reset();
        let mut after = 0;
        let mut read = 0;
        loop {
            let SessionStorageResponse::Records { page } = f
                .service
                .execute(SessionStorageRequest::ReadRecords {
                    snapshot: snapshot.clone(),
                    after_seq: after,
                    limit: 2,
                })
                .unwrap()
            else {
                panic!()
            };
            read += page.records.len();
            match page.next_after_seq {
                Some(next) => after = next,
                None => break,
            }
        }
        assert_eq!(read, RECORDS);
        assert_eq!(
            crate::diagnostics::get().decoded,
            RECORDS as u64,
            "one source decode per record, no rescanned tail"
        );
        let request = SessionStorageRequest::ReadRecords {
            snapshot: snapshot.clone(),
            after_seq: 4,
            limit: 2,
        };
        let expected = f.service.execute(request.clone()).unwrap();
        let SessionStorageResponse::Records { page } = &expected else {
            panic!("expected records at the retry cursor")
        };
        let [fifth, sixth] = page.records.as_slice() else {
            panic!("expected a full retry page")
        };
        assert_eq!(
            (fifth.session_seq, sixth.session_seq, page.next_after_seq),
            (5, 6, Some(6))
        );
        assert_eq!(
            f.service.execute(request.clone()).unwrap(),
            expected,
            "lost page ACK retry"
        );
        f.conversation(
            snapshot.clone(),
            StorageHistoryPoint::Revision {
                history_revision: 1,
            },
        );
        assert_eq!(
            f.service.execute(request).unwrap(),
            expected,
            "another read resets the cursor safely"
        );
        let warm = f.snapshot();
        crate::diagnostics::reset();
        let SessionStorageResponse::Records { page } = f
            .service
            .execute(SessionStorageRequest::ReadRecords {
                snapshot: warm,
                after_seq: 0,
                limit: 2,
            })
            .unwrap()
        else {
            panic!()
        };
        assert_eq!(page.records.len(), 2);
        assert_eq!(
            crate::diagnostics::get().decoded,
            RECORDS as u64 + 2,
            "warm canonical exposure validates prefix once then streams first page"
        );
    }
}

#[test]
fn jsonl_paging_reverifies_after_fixed_file_changes_before_exposing_next_page() {
    let mut f = Fixture::new(BackendKind::Jsonl);
    f.append(vec![text("first")]);
    f.append(vec![text("second")]);
    let snapshot = f.snapshot();
    f.service
        .execute(SessionStorageRequest::ReadRecords {
            snapshot: snapshot.clone(),
            after_seq: 0,
            limit: 1,
        })
        .unwrap();
    let path = f.descriptor.record_location.as_ref().unwrap();
    let mut bytes = std::fs::read(path).unwrap();
    let index = bytes.iter().position(|b| *b == b'{').unwrap();
    bytes[index] = b'[';
    std::fs::write(path, bytes).unwrap();
    assert!(
        f.service
            .execute(SessionStorageRequest::ReadRecords {
                snapshot,
                after_seq: 1,
                limit: 1
            })
            .is_err()
    );
}

#[test]
fn jsonl_suffix_appends_during_validation_and_between_pages_preserve_fixed_prefix() {
    use crate::backend::JournalBackend;
    let mut f = Fixture::new(BackendKind::Jsonl);
    f.append(vec![text("first pinned record")]);
    f.append(vec![text("second pinned record")]);
    let path = f.descriptor.local_path.clone().unwrap();
    let mut backend = crate::backend::Jsonl::new();
    let mut source = backend
        .snapshot(&path, f.descriptor.session.session_id)
        .unwrap();
    let before = source.source_version().unwrap();
    assert_eq!(source.next().unwrap().unwrap().session_seq, 1);
    std::thread::scope(|scope| {
        let append = scope.spawn(|| f.append(vec![text("concurrent suffix")]));
        assert_eq!(source.next().unwrap().unwrap().session_seq, 2);
        append.join().unwrap();
    });
    assert!(
        source.next().unwrap().is_none(),
        "snapshot ends before appended suffix"
    );
    assert!(source.source_version().unwrap() != before);
    source.verify_fixed_prefix().unwrap();
    source.reset().unwrap();
    assert_eq!(source.next().unwrap().unwrap().session_seq, 1);
    source.verify_fixed_prefix().unwrap();
    assert_eq!(
        source.next().unwrap().unwrap().session_seq,
        2,
        "same-FD prefix verification must preserve the streaming cursor"
    );
    assert!(source.next().unwrap().is_none());

    let snapshot = f.snapshot();
    let SessionStorageResponse::Records { page: first } = f
        .service
        .execute(SessionStorageRequest::ReadRecords {
            snapshot: snapshot.clone(),
            after_seq: 0,
            limit: 1,
        })
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(first.records[0].session_seq, 1);
    f.append(vec![text("another suffix after page one")]);
    let SessionStorageResponse::Records { page: rest } = f
        .service
        .execute(SessionStorageRequest::ReadRecords {
            snapshot,
            after_seq: 1,
            limit: 100,
        })
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(
        rest.records
            .iter()
            .map(|r| r.session_seq)
            .collect::<Vec<_>>(),
        [2, 3]
    );
    assert!(rest.next_after_seq.is_none());
}

#[test]
fn canceled_history_pages_stop_mid_read_and_retry_the_same_cursor() {
    use std::cell::Cell;

    for kind in backends() {
        let mut f = Fixture::new(kind);
        for index in 0..32 {
            f.append(vec![text(&format!("ordinary history row {index}"))]);
        }
        let canonical = f.snapshot();
        let SessionStorageResponse::DisplaySnapshot {
            projection: Some(display),
        } = f
            .service
            .execute(SessionStorageRequest::OpenDisplaySnapshot {
                session: f.descriptor.session.clone(),
            })
            .unwrap()
        else {
            panic!("expected display stage");
        };
        for (snapshot, derived) in [(canonical, false), (display.snapshot, true)] {
            let request = |after_seq, limit| {
                if derived {
                    SessionStorageRequest::ReadDisplayRecords {
                        snapshot: snapshot.clone(),
                        after_seq,
                        limit,
                    }
                } else {
                    SessionStorageRequest::ReadRecords {
                        snapshot: snapshot.clone(),
                        after_seq,
                        limit,
                    }
                }
            };
            let SessionStorageResponse::Records { page } =
                f.service.execute(request(0, 1)).unwrap()
            else {
                panic!("expected first page");
            };
            let after = page.next_after_seq.unwrap();
            assert_eq!(after, 1);

            let polls = Cell::new(0);
            crate::diagnostics::reset();
            let error = f
                .service
                .execute_with_cancellation(request(after, 12), &|| {
                    polls.set(polls.get() + 1);
                    polls.get() >= 5
                })
                .unwrap_err();
            assert_eq!(error.to_string(), "storage read canceled");
            assert_eq!(polls.get(), 5);
            if !derived {
                let decoded = crate::diagnostics::get().decoded;
                assert!(
                    (1..12).contains(&decoded),
                    "canceled after {decoded} decoded records"
                );
            }
            let SessionStorageResponse::Records { page } =
                f.service.execute(request(after, 12)).unwrap()
            else {
                panic!("expected retry page");
            };
            assert_eq!(
                page.records
                    .iter()
                    .map(|record| record.session_seq)
                    .collect::<Vec<_>>(),
                (2..=13).collect::<Vec<_>>()
            );
            assert_eq!(page.next_after_seq, Some(13));
        }
    }
}

#[test]
fn canceled_cold_open_abandons_replay_and_can_retry() {
    let mut f = Fixture::new(BackendKind::Jsonl);
    for n in 0..20 {
        f.append(vec![text(&format!("history entry {n}"))]);
    }
    let pinned = f.snapshot();
    let cold = StorageService::new(BackendKind::Jsonl);
    let sidecar = f
        .descriptor
        .local_path
        .as_ref()
        .unwrap()
        .join(".storage-catalog-v1.json");
    if sidecar.exists() {
        std::fs::remove_file(sidecar).unwrap();
    }
    let request = SessionStorageRequest::OpenSnapshot {
        session: pinned.session.clone(),
    };
    crate::diagnostics::reset();
    let result =
        cold.execute_with_cancellation(request.clone(), &|| crate::diagnostics::get().decoded >= 3);
    assert_eq!(result.unwrap_err().to_string(), "storage read canceled");
    assert_eq!(crate::diagnostics::get().decoded, 3);
    let SessionStorageResponse::Snapshot { snapshot } = cold.execute(request).unwrap() else {
        panic!("expected snapshot on retry");
    };
    assert_eq!(snapshot.revision, pinned.revision);
    assert_eq!(snapshot.content_sha256, pinned.content_sha256);
}

#[test]
fn verified_inline_jsonl_tip_probe_preserves_an_interior_cursor() {
    let mut f = Fixture::new(BackendKind::Jsonl);
    for row in 0..64 {
        f.append_owned(vec![text(&format!("inline row {row}"))]);
    }
    let snapshot = f.snapshot();
    let read = |after_seq, limit| {
        let SessionStorageResponse::Records { page } = f
            .service
            .execute(SessionStorageRequest::ReadRecords {
                snapshot: snapshot.clone(),
                after_seq,
                limit,
            })
            .unwrap()
        else {
            panic!("expected records");
        };
        page
    };
    assert_eq!(read(0, 65).records.len(), 64);
    assert_eq!(read(0, 1).next_after_seq, Some(1));
    crate::diagnostics::reset();
    let empty = read(64, 1);
    assert!(empty.records.is_empty());
    assert_eq!(empty.next_after_seq, None);
    assert_eq!(crate::diagnostics::get().decoded, 0);
    let second = read(1, 1);
    assert_eq!(second.records[0].session_seq, 2);
    assert_eq!(second.next_after_seq, Some(2));
    assert_eq!(crate::diagnostics::get().decoded, 1);
}
