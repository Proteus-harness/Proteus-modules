use super::*;

fn read(
    f: &Fixture,
    head: &StorageSnapshot,
    after: u64,
    limit: u32,
) -> anyhow::Result<StorageRecordPage> {
    let SessionStorageResponse::Records { page } =
        f.service.execute(SessionStorageRequest::ReadRecords {
            snapshot: head.clone(),
            after_seq: after,
            limit,
        })?
    else {
        panic!("unexpected response");
    };
    Ok(page)
}

fn cold_sqlite_session(f: &Fixture) -> SessionStorageRequest {
    // Do not let a durable writer head hide the cold reader path.
    let index = f
        .descriptor
        .local_path
        .as_ref()
        .unwrap()
        .join(".storage-catalog-v1.json");
    match std::fs::remove_file(index) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => panic!("{error}"),
    }
    SessionStorageRequest::OpenSnapshot {
        session: f.descriptor.session.clone(),
    }
}

#[test]
fn sqlite_prefix_replay_pins_the_head_with_stock_and_legacy_schema() {
    for stock in [true, false] {
        let mut f = Fixture::new(BackendKind::Sqlite);
        for n in 0..12 {
            f.append_owned(vec![text(&format!("prefix row {n}"))]);
        }
        let prefix = f.snapshot();
        for n in 0..12 {
            f.append_owned(vec![text(&format!("suffix row {n}"))]);
        }
        if !stock {
            let conn =
                rusqlite::Connection::open(f.descriptor.record_location.as_ref().unwrap()).unwrap();
            conn.execute_batch(
                "BEGIN;
                 ALTER TABLE journal RENAME TO legacy;
                 CREATE TABLE journal(sequence INTEGER PRIMARY KEY, record_id TEXT UNIQUE NOT NULL, payload BLOB NOT NULL);
                 INSERT INTO journal SELECT * FROM legacy;
                 DROP TABLE legacy;
                 COMMIT;",
            ).unwrap();
        }
        let cold = StorageService::new(BackendKind::Sqlite);
        let SessionStorageResponse::Snapshot { snapshot } =
            cold.execute(cold_sqlite_session(&f)).unwrap()
        else {
            panic!("missing pinned snapshot");
        };
        assert_eq!(snapshot.revision.session_seq, 24);
        let compare = |prefix| {
            cold.execute(SessionStorageRequest::CompareSnapshots {
                snapshot: snapshot.clone(),
                prefix,
            })
            .unwrap()
        };
        if stock {
            f.append_owned(vec![text("later transaction")]);
        }
        let mut wrong = prefix.clone();
        wrong.content_sha256 = "0".repeat(64);
        crate::diagnostics::reset();
        assert_eq!(
            compare(wrong),
            SessionStorageResponse::SnapshotPrefix { matches: false }
        );
        assert_eq!(crate::diagnostics::get().decoded, 0);
        assert_eq!(
            compare(prefix.clone()),
            SessionStorageResponse::SnapshotPrefix { matches: true }
        );
        assert_eq!(crate::diagnostics::get().decoded, 24);
        crate::diagnostics::reset();
        assert_eq!(
            compare(prefix),
            SessionStorageResponse::SnapshotPrefix { matches: true }
        );
        assert_eq!(crate::diagnostics::get().decoded, 0);
    }
}

#[test]
fn sqlite_prefix_replay_keeps_late_decode_and_early_gap_errors() {
    use crate::{
        backend::{JournalBackend, Sqlite},
        snapshot::SnapshotState,
    };
    let mut f = Fixture::new(BackendKind::Sqlite);
    for n in 0..2 {
        f.append_owned(vec![text(&format!("prefix row {n}"))]);
    }
    let prefix = f.snapshot();
    for n in 0..2 {
        f.append_owned(vec![text(&format!("suffix row {n}"))]);
    }
    let conn = rusqlite::Connection::open(f.descriptor.record_location.as_ref().unwrap()).unwrap();
    conn.execute("UPDATE journal SET payload = x'00' WHERE sequence = 4", [])
        .unwrap();
    let open = || {
        Sqlite::default()
            .snapshot(
                f.descriptor.local_path.as_ref().unwrap(),
                f.descriptor.session.session_id,
            )
            .unwrap()
    };
    let raw_snapshot = || {
        let source = open();
        let mut identity = prefix.clone();
        identity.revision = f.revision;
        identity.content_sha256 = source.fingerprint().to_owned();
        SnapshotState::new(identity, source, false, None).unwrap()
    };
    let mut oracle = open();
    for _ in 0..3 {
        oracle.next().unwrap().unwrap();
    }
    let error = oracle.next().unwrap_err().to_string();
    drop(oracle);
    crate::diagnostics::reset();
    assert_eq!(
        raw_snapshot()
            .matches_prefix(&prefix)
            .unwrap_err()
            .to_string(),
        error
    );
    assert_eq!(crate::diagnostics::get().decoded, 4);
    conn.execute("DELETE FROM journal WHERE sequence = 1", [])
        .unwrap();
    crate::diagnostics::reset();
    assert_eq!(
        raw_snapshot()
            .matches_prefix(&prefix)
            .unwrap_err()
            .to_string(),
        "SQLite journal prefix has a sequence gap"
    );
    assert_eq!(crate::diagnostics::get().decoded, 0);
}

#[test]
fn cold_sqlite_snapshot_uses_the_committed_head_and_pins_the_same_pages() {
    use crate::backend::{JournalBackend, Sqlite};

    for stock in [true, false] {
        let mut f = Fixture::new(BackendKind::Sqlite);
        let tail = "x".repeat(1024);
        for n in 0..96 {
            f.append(vec![text(&format!("{n}: {tail}"))]);
        }
        let path = f.descriptor.record_location.as_ref().unwrap();
        if !stock {
            let conn = rusqlite::Connection::open(path).unwrap();
            conn.execute_batch(
                "BEGIN;
                 ALTER TABLE journal RENAME TO legacy;
                 CREATE TABLE journal(sequence INTEGER PRIMARY KEY, record_id TEXT UNIQUE NOT NULL, payload BLOB NOT NULL);
                 INSERT INTO journal SELECT * FROM legacy;
                 DROP TABLE legacy;
                 COMMIT;",
            ).unwrap();
        }

        let dir = f.descriptor.local_path.as_ref().unwrap();
        let session = f.descriptor.session.session_id;
        crate::diagnostics::reset();
        let mut oracle = Sqlite::default().snapshot(dir, session).unwrap();
        let bytes = crate::diagnostics::get().fingerprint_bytes;
        assert!(bytes > 96 * 1024);
        let expected_hash = oracle.fingerprint().to_owned();
        let mut expected = Vec::new();
        while let Some(record) = oracle.next().unwrap() {
            expected.push(record);
        }
        drop(oracle);
        let request = cold_sqlite_session(&f);
        let cold = StorageService::new(BackendKind::Sqlite);
        crate::diagnostics::reset();
        let response = cold.execute(request.clone()).unwrap();
        request.validate_response(&response).unwrap();
        let SessionStorageResponse::Snapshot { snapshot } = response else {
            panic!("missing snapshot");
        };
        assert_eq!(snapshot.revision, f.revision);
        assert_eq!(snapshot.content_sha256, expected_hash);
        assert_eq!(
            crate::diagnostics::get().decoded,
            if stock { 0 } else { 96 }
        );
        assert_eq!(
            crate::diagnostics::get().fingerprint_bytes,
            if stock { 0 } else { bytes }
        );

        if stock {
            f.append(vec![text("new suffix after the pinned transaction")]);
        }
        for (after_seq, limit, next, records) in [
            (0, 64, Some(64), &expected[..64]),
            (64, 64, None, &expected[64..]),
            (0, 1, Some(1), &expected[..1]),
        ] {
            let request = SessionStorageRequest::ReadRecords {
                snapshot: snapshot.clone(),
                after_seq,
                limit,
            };
            let response = cold.execute(request.clone()).unwrap();
            request.validate_response(&response).unwrap();
            let SessionStorageResponse::Records { page } = response else {
                panic!("missing page");
            };
            assert_eq!(page.records, records);
            assert_eq!(page.next_after_seq, next);
        }
    }
}

#[test]
fn cold_sqlite_snapshot_keeps_fingerprint_error_priority_on_stock_corruption() {
    use crate::backend::{JournalBackend, Sqlite};

    let mut f = Fixture::new(BackendKind::Sqlite);
    f.append(vec![text("first")]);
    f.append(vec![text("second")]);
    let conn = rusqlite::Connection::open(f.descriptor.record_location.as_ref().unwrap()).unwrap();
    conn.execute_batch(
        "UPDATE journal SET payload=x'00' WHERE sequence=1;
         UPDATE journal SET payload='not a blob' WHERE sequence=2;",
    )
    .unwrap();
    let dir = f.descriptor.local_path.as_ref().unwrap();
    let session = f.descriptor.session.session_id;
    let expected = Sqlite::default()
        .snapshot(dir, session)
        .err()
        .unwrap()
        .to_string();
    assert!(expected.contains("payload"));
    let actual = StorageService::new(BackendKind::Sqlite)
        .execute(cold_sqlite_session(&f))
        .unwrap_err()
        .to_string();
    assert_eq!(actual, expected);
}

#[test]
fn known_jsonl_boundary_resumes_line_hash_but_unknown_and_warm_cuts_replay() {
    let mut f = Fixture::new(BackendKind::Jsonl);
    let body = "a".repeat(45_000);
    for _ in 0..3 {
        f.append(vec![text(&body)]);
    }
    let old = f.snapshot();
    f.service
        .execute(SessionStorageRequest::ReleaseSnapshot { snapshot: old })
        .unwrap();
    f.append(vec![text("first tail")]);
    f.append(vec![text("second tail")]);
    let head = strict_snapshot(&f);
    let bytes = std::fs::metadata(f.descriptor.record_location.as_ref().unwrap())
        .unwrap()
        .len();
    crate::diagnostics::reset();
    let first = read(&f, &head, 3, 1).unwrap();
    assert_eq!(first.records[0].session_seq, 4);
    assert_eq!(first.next_after_seq, Some(4));
    assert_eq!(crate::diagnostics::get().decoded, 1);
    assert_eq!(crate::diagnostics::get().fingerprint_bytes, bytes);
    let rest = read(&f, &head, 4, 10).unwrap();
    assert_eq!(rest.records[0].session_seq, 5);
    assert_eq!(rest.next_after_seq, None);
    assert_eq!(crate::diagnostics::get().decoded, 2);
    assert_eq!(crate::diagnostics::get().fingerprint_bytes, bytes);
    assert_eq!(read(&f, &head, 3, 1).unwrap(), first, "rewind/retry");
    crate::diagnostics::reset();
    assert_eq!(read(&f, &head, 2, 1).unwrap().records[0].session_seq, 3);
    assert_eq!(crate::diagnostics::get().decoded, 3);
    let warm = f.snapshot();
    crate::diagnostics::reset();
    assert_eq!(read(&f, &warm, 3, 1).unwrap().records, first.records);
    assert_eq!(crate::diagnostics::get().decoded, 5 + 4);
}

#[test]
fn corrupted_skipped_blob_is_not_hidden_by_a_seek() {
    let mut f = Fixture::new(BackendKind::Jsonl);
    f.append(vec![text(&"B".repeat(300_000))]);
    let old = f.snapshot();
    f.append(vec![text("tail")]);
    let head = strict_snapshot(&f);
    let path = std::fs::read_dir(f.descriptor.local_path.as_ref().unwrap().join("blobs"))
        .unwrap()
        .filter_map(Result::ok)
        .find(|entry| entry.file_type().unwrap().is_file())
        .unwrap()
        .path();
    let original = std::fs::read(&path).unwrap();
    let mut damaged = original.clone();
    damaged[0] ^= 1;
    std::fs::write(&path, damaged).unwrap();
    assert!(read(&f, &head, old.revision.session_seq, 1).is_err());
    std::fs::remove_file(&path).unwrap();
    assert!(read(&f, &head, old.revision.session_seq, 1).is_err());
    std::fs::write(path, original).unwrap();
    assert_eq!(
        read(&f, &head, old.revision.session_seq, 1)
            .unwrap()
            .records[0]
            .session_seq,
        2
    );
}

#[test]
fn large_deferred_row_uses_pinned_source_and_retries_after_external_blob_repair() {
    let mut f = Fixture::new(BackendKind::Jsonl);
    f.append(vec![text("small")]);
    f.append(vec![text(&"x".repeat(4 * 1024 * 1024))]);
    f.append(vec![text("tail")]);
    let head = f.snapshot();
    let _other_reader = f.snapshot();
    let first = read(&f, &head, 0, 10).unwrap();
    assert_eq!(first.next_after_seq, Some(1));
    let blobs = f.descriptor.local_path.as_ref().unwrap().join("blobs");
    let path = std::fs::read_dir(blobs)
        .unwrap()
        .map(Result::unwrap)
        .find(|entry| entry.file_type().unwrap().is_file())
        .unwrap()
        .path();
    let payload = std::fs::read(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    assert!(read(&f, &head, 1, 10).is_err());
    std::fs::write(path, payload).unwrap();
    let next = read(&f, &head, 1, 10).unwrap();
    assert_eq!(next.records.len(), 1);
    assert_eq!(next.records[0].session_seq, 2);
    assert_eq!(next.next_after_seq, Some(2));
    assert_eq!(first, read(&f, &head, 0, 10).unwrap());
}

#[test]
fn seeking_authenticates_both_sides_of_the_cut_without_trusting_source_stamps() {
    use crate::backend::JournalBackend;
    let mut f = Fixture::new(BackendKind::Jsonl);
    f.append(vec![text("head-marker")]);
    f.append(vec![text("tail-marker")]);
    let mut source = crate::backend::Jsonl::new()
        .snapshot(
            f.descriptor.local_path.as_ref().unwrap(),
            f.descriptor.session.session_id,
        )
        .unwrap();
    let first = source.next().unwrap().unwrap();
    source.remember_page_boundary(first.session_seq);
    let second = source.next().unwrap().unwrap();
    assert!(source.next().unwrap().is_none());
    let path = f.descriptor.record_location.as_ref().unwrap();
    let original = std::fs::read_to_string(path).unwrap();
    for marker in ["head-marker", "tail-marker"] {
        std::fs::write(path, original.replace(marker, "fake-marker")).unwrap();
        assert!(source.reset_for_page(1).is_err());
        std::fs::write(path, &original).unwrap();
    }
    source.reset_for_page(1).unwrap();
    assert_eq!(source.next().unwrap().unwrap(), second);
    assert!(source.next().unwrap().is_none());
}

fn strict_snapshot(f: &Fixture) -> StorageSnapshot {
    let SessionStorageResponse::DisplaySnapshot {
        projection: Some(projection),
    } = f
        .service
        .execute(SessionStorageRequest::OpenDisplaySnapshot {
            session: f.descriptor.session.clone(),
        })
        .unwrap()
    else {
        panic!("expected strict display snapshot")
    };
    projection.snapshot
}

#[test]
fn small_old_cut_before_large_new_tail_keeps_the_short_scan() {
    let mut f = Fixture::new(BackendKind::Jsonl);
    f.append(vec![text("old")]);
    let old = f.snapshot();
    f.append(vec![text("first new page")]);
    f.append(vec![text(&"n".repeat(100_000))]);
    let head = strict_snapshot(&f);
    crate::diagnostics::reset();
    let page = read(&f, &head, old.revision.session_seq, 1).unwrap();
    assert_eq!(page.records[0].session_seq, 2);
    assert_eq!(crate::diagnostics::get().decoded, 2);
    assert_eq!(crate::diagnostics::get().fingerprint_bytes, 0);
}

#[test]
fn freshly_validated_terminal_page_decodes_each_pinned_record_once() {
    for kind in backends() {
        let mut f = Fixture::new(kind);
        for i in 0..8 {
            f.append(vec![text(&format!("record {i}"))]);
        }
        let oracle = f.snapshot();
        let expected = read(&f, &oracle, 7, 1).unwrap().records;
        for limit in [1, 32] {
            let warm = f.snapshot();
            crate::diagnostics::reset();
            let page = read(&f, &warm, 7, limit).unwrap();
            assert_eq!(page.snapshot, warm);
            assert_eq!(page.records, expected);
            assert!(page.next_after_seq.is_none());
            assert_eq!(crate::diagnostics::get().decoded, 8);
            if matches!(kind, BackendKind::Jsonl) {
                let bytes = std::fs::metadata(f.descriptor.record_location.as_ref().unwrap())
                    .unwrap()
                    .len();
                assert_eq!(crate::diagnostics::get().fingerprint_bytes, bytes);
            }
            assert!(read(&f, &warm, 8, limit).unwrap().records.is_empty());
            assert_eq!(read(&f, &warm, 7, limit).unwrap(), page);
            assert_eq!(read(&f, &warm, 0, 1).unwrap().records[0].session_seq, 1);
        }
    }
}

#[test]
fn jsonl_terminal_fold_is_pinned_and_fails_closed() {
    use std::fs::{self, OpenOptions};
    let mut f = Fixture::new(BackendKind::Jsonl);
    f.append(vec![text("first pinned")]);
    f.append(vec![text("pinned terminal")]);
    let oracle = f.snapshot();
    let expected = read(&f, &oracle, 1, 1).unwrap().records;
    let warm = f.snapshot();
    let path = f.descriptor.record_location.clone().unwrap();
    let prefix = fs::read_to_string(&path).unwrap();
    f.append(vec![text("later append")]);
    let mut forged = warm.clone();
    forged.revision.session_seq += 1;
    assert!(read(&f, &forged, 2, 1).is_err());
    assert_eq!(read(&f, &warm, 1, 1).unwrap().records, expected);
    let with_append = fs::read_to_string(&path).unwrap();
    for (needle, changed) in [
        ("first pinned", "first forged"),
        ("pinned terminal", "forged terminal"),
    ] {
        assert_eq!(with_append.matches(needle).count(), 1);
        fs::write(&path, with_append.replace(needle, changed)).unwrap();
        assert!(read(&f, &warm, 1, 1).is_err());
        fs::write(&path, &with_append).unwrap();
        assert_eq!(read(&f, &warm, 1, 1).unwrap().records, expected);
    }
    OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_len(prefix.len() as u64 - 1)
        .unwrap();
    assert!(read(&f, &warm, 1, 1).is_err());
}

#[test]
fn jsonl_terminal_fold_reads_external_predecessors_even_on_retry() {
    let mut f = Fixture::new(BackendKind::Jsonl);
    f.append(vec![text(&"B".repeat(300_000))]);
    f.append(vec![text("inline terminal")]);
    let _ = f.snapshot();
    let warm = f.snapshot();
    let blob = std::fs::read_dir(f.descriptor.local_path.as_ref().unwrap().join("blobs"))
        .unwrap()
        .filter_map(Result::ok)
        .find(|e| e.file_type().unwrap().is_file())
        .unwrap()
        .path();
    let original = std::fs::read(&blob).unwrap();
    std::fs::remove_file(&blob).unwrap();
    assert!(read(&f, &warm, 1, 1).is_err());
    std::fs::write(&blob, &original).unwrap();
    assert_eq!(read(&f, &warm, 1, 1).unwrap().records[0].session_seq, 2);
    std::fs::remove_file(blob).unwrap();
    assert!(read(&f, &warm, 1, 1).is_err());
}

#[test]
fn jsonl_singleton_reuses_typed_terminal_and_reauthenticates_shared_chunks() {
    use std::fs;

    let mut f = Fixture::new(BackendKind::Jsonl);
    f.append(vec![text(&"repeated packed history ".repeat(40_000))]);
    let snapshot = f.snapshot();
    let expected = read(&f, &snapshot, 0, 1).unwrap().records;
    let warm = f.snapshot();
    crate::diagnostics::reset();
    assert_eq!(read(&f, &warm, 0, 1).unwrap().records, expected);
    assert_eq!(crate::diagnostics::get().decoded, 1);

    let journal = fs::read(f.descriptor.record_location.as_ref().unwrap()).unwrap();
    let line = journal.strip_suffix(b"\n").unwrap();
    let dir = f.descriptor.local_path.as_ref().unwrap();
    let mut witness = None;
    crate::codec::decode_with_witness(dir, warm.session.session_id, line, Some(&mut witness))
        .unwrap();
    let witness = witness.unwrap();
    assert!(witness.reauthenticate(dir, line).unwrap());
    assert!(!witness.reauthenticate(dir, b"changed header").unwrap());
    let chunk = fs::read_dir(dir.join("blobs/shared"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let original = fs::read(&chunk).unwrap();
    let mut corrupt = original.clone();
    corrupt[0] ^= 1;
    fs::write(&chunk, corrupt).unwrap();
    assert!(witness.reauthenticate(dir, line).is_err());
    fs::write(chunk, original).unwrap();
    assert!(witness.reauthenticate(dir, line).unwrap());
}

// Change only the physical file after the LAST line was read, not merely before
// the request. Wrapping the real fixed source makes this interleaving repeatable.
#[test]
fn jsonl_terminal_fold_discards_its_capture_on_append_during_validation() {
    use crate::backend::{JournalBackend, RecordSnapshot, SourceVersion};
    use std::io::Write;
    struct AppendAtEof {
        inner: Box<dyn RecordSnapshot>,
        append: Option<std::fs::File>,
        after_prefix_check: std::cell::RefCell<Option<std::fs::File>>,
    }
    impl RecordSnapshot for AppendAtEof {
        fn page_cursor(&self) -> crate::backend::PageCursor {
            self.inner.page_cursor()
        }
        fn restore_page_cursor(
            &mut self,
            cursor: crate::backend::PageCursor,
        ) -> anyhow::Result<()> {
            self.inner.restore_page_cursor(cursor)
        }
        fn next(&mut self) -> anyhow::Result<Option<JournalRecord>> {
            let record = self.inner.next()?;
            if record.is_none()
                && let Some(mut file) = self.append.take()
            {
                file.write_all(b"concurrent suffix\n")?;
            }
            Ok(record)
        }
        fn reset(&mut self) -> anyhow::Result<()> {
            self.inner.reset()
        }
        fn source_version(&self) -> anyhow::Result<Option<SourceVersion>> {
            self.inner.source_version()
        }
        fn verify_fixed_prefix(&self) -> anyhow::Result<()> {
            self.inner.verify_fixed_prefix()?;
            if let Some(mut file) = self.after_prefix_check.take() {
                file.write_all(b"second concurrent suffix\n")?;
            }
            Ok(())
        }
        fn confirm_verified_data(&self) -> anyhow::Result<bool> {
            self.inner.confirm_verified_data()
        }
        fn fingerprint(&self) -> &str {
            self.inner.fingerprint()
        }
        fn read_hash(&self) -> ring::digest::Context {
            self.inner.read_hash()
        }
        fn extent(&self) -> u64 {
            self.inner.extent()
        }
        fn prefix_fingerprint(&mut self, seq: u64) -> anyhow::Result<Option<String>> {
            self.inner.prefix_fingerprint(seq)
        }
    }
    let mut f = Fixture::new(BackendKind::Jsonl);
    f.append(vec![text("pinned first")]);
    f.append(vec![text("pinned last")]);
    let identity = f.snapshot();
    let expected = read(&f, &identity, 1, 1).unwrap();
    let dir = f.descriptor.local_path.as_ref().unwrap();
    let inner = crate::backend::Jsonl::new()
        .snapshot(dir, identity.session.session_id)
        .unwrap();
    let append = Some(
        std::fs::OpenOptions::new()
            .append(true)
            .open(f.descriptor.record_location.as_ref().unwrap())
            .unwrap(),
    );
    let after_prefix_check =
        std::cell::RefCell::new(Some(append.as_ref().unwrap().try_clone().unwrap()));
    let mut snapshot = crate::snapshot::SnapshotState::new(
        identity,
        Box::new(AppendAtEof {
            inner,
            append,
            after_prefix_check,
        }),
        false,
        None,
    )
    .unwrap();
    crate::diagnostics::reset();
    assert_eq!(
        snapshot.page(1, 1, true).unwrap(),
        (expected.records, expected.next_after_seq)
    );
    assert!(
        !snapshot.is_verified_unchanged().unwrap(),
        "the append after prefix verification still needs a fresh check"
    );
    assert_eq!(
        crate::diagnostics::get().decoded,
        4,
        "changed source uses the ordinary second scan"
    );
}

#[test]
fn jsonl_buffer_boundaries_preserve_records_and_prefix_hashes() {
    use crate::backend::JournalBackend;

    let mut f = Fixture::new(BackendKind::Jsonl);
    // The large lines are inline but cross the underlying 64 KiB buffer.
    // Small records before and after must survive both forward reads and rewinds.
    let values = [
        "first small".to_owned(),
        "c".repeat(120_000),
        "middle small".to_owned(),
        "д".repeat(40_000),
        "final small".to_owned(),
    ];
    let entries: Vec<_> = values
        .iter()
        .map(|v| f.append(vec![text(v)]).entry)
        .collect();
    let raw = std::fs::read(f.descriptor.record_location.as_ref().unwrap()).unwrap();
    let whole_hash = crate::io::sha256_hex(&raw);
    let mut source = crate::backend::Jsonl::new()
        .snapshot(
            f.descriptor.local_path.as_ref().unwrap(),
            f.descriptor.session.session_id,
        )
        .unwrap();
    for _ in 0..2 {
        let mut consumed = 0;
        for (i, line) in raw.split_inclusive(|&byte| byte == b'\n').enumerate() {
            let record = source.next().unwrap().unwrap();
            assert_eq!(record.session_seq, i as u64 + 1);
            assert_eq!(record.entry, entries[i]);
            consumed += line.len();
            assert_eq!(
                source.consumed_fingerprint(),
                crate::io::sha256_hex(&raw[..consumed])
            );
        }
        assert_eq!(consumed, raw.len());
        assert!(source.next().unwrap().is_none());
        assert_eq!(source.fingerprint(), whole_hash);
        source.reset().unwrap();
    }
}
