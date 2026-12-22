use super::*;
use SessionStorageRequest as Request;
use SessionStorageResponse as Response;
use proteus_contracts::domain::ToolResult;

fn output(id: &str, bytes: usize) -> CanonicalMessage {
    CanonicalMessage::new(
        MessageRole::Tool,
        vec![ContentPart::ToolResult {
            result: ToolResult::ok(id.into(), "x".repeat(bytes)),
        }],
    )
}

fn history(f: &Fixture) -> Vec<CanonicalMessage> {
    f.service
        .with_writer_history_reply(
            &Request::Resume {
                lease: f.lease.clone(),
            },
            |_, rows| Ok(rows.to_vec()),
        )
        .unwrap()
}

#[test]
fn paging_is_shared_across_small_appends_and_pinned_rows_outlive_replacement() {
    for kind in backends() {
        let mut f = Fixture::new(kind);
        crate::diagnostics::reset();
        f.append_owned(vec![text("keep me")]);
        assert_eq!(crate::diagnostics::get().allocator_releases, 0);
        for i in 0..8 {
            f.append_owned(vec![output(&i.to_string(), 1024 * 1024)]);
        }
        let pin = history(&f);
        assert_eq!(pin.len(), 9);
        assert!(!pin[0].parts.is_cold());
        assert!(pin[1..7].iter().all(|row| row.parts.is_cold()));
        assert!(crate::diagnostics::get().allocator_releases > 0);
        let bytes = serde_json::to_vec(&pin).unwrap();
        assert!(history(&f)[1].parts.is_cold());
        let mut replace = f.append_record(vec![text("replacement")]);
        let JournalEntry::HistoryMutated(change) = &mut replace.entry else {
            unreachable!()
        };
        change.mutation = HistoryMutationKind::Replace;
        f.submit_append(replace);
        let rows = history(&f);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].display_text(), "replacement");
        drop(f);
        assert_eq!(serde_json::to_vec(&pin).unwrap(), bytes);
        assert!(pin[1].parts.is_cold());
    }
}

#[test]
fn compact_commit_drops_hot_ack_before_trim_and_recovery_repages_the_same_rows() {
    for kind in backends() {
        let mut f = Fixture::new(kind);
        let original = output("large", SESSION_STORAGE_PAGE_BYTE_BUDGET);
        let request = Request::Commit {
            commit: f.append_record(vec![original.clone()]),
        };
        crate::diagnostics::reset();
        f.revision = f
            .service
            .with_commit_reply(request, |reply, unchanged| {
                assert!(unchanged);
                let Response::Committed { ack } = reply else {
                    panic!()
                };
                assert_eq!(crate::diagnostics::get().allocator_releases, 0);
                Ok(ack.revision)
            })
            .unwrap();
        assert_eq!(crate::diagnostics::get().allocator_releases, 1);
        f.service
            .execute(Request::HibernateWriter {
                lease: f.lease.clone(),
            })
            .unwrap();
        let rows = history(&f);
        assert_eq!(rows, [original]);
        assert!(rows[0].parts.is_cold());
        f.append_owned(vec![text("user wins over tool preview")]);
        let snapshot = f.snapshot();
        assert_eq!(snapshot.revision, f.revision);
        assert!(history(&f)[0].parts.is_cold());
        let Response::Sessions { sessions } = f
            .service
            .execute(Request::List {
                config_root: f.root.path().to_owned(),
                workspace_path: None,
                audit: false,
            })
            .unwrap()
        else {
            panic!()
        };
        assert_eq!(
            sessions[0].preview.as_deref(),
            Some("user wins over tool preview")
        );
    }
}

#[cfg(all(unix, feature = "private-conversation"))]
#[test]
fn short_heavy_journal_hands_off_verified_snapshot_to_writer() {
    let mut f = Fixture::with_service(StorageService::conversation());
    let session = f.descriptor.session.clone();
    for i in 0..9 {
        f.append_owned(vec![output(
            &i.to_string(),
            SESSION_STORAGE_PAGE_BYTE_BUDGET,
        )]);
    }
    let expected = f.snapshot();
    // A cold OpenSnapshot, not the OpenDisplaySnapshot fast path. Before
    // admission this used a disposable validator and decoded every row again.
    f.service = StorageService::conversation();
    crate::diagnostics::reset();
    let current = f.snapshot();
    assert_eq!(current.content_sha256, expected.content_sha256);
    assert_eq!(crate::diagnostics::get().decoded, f.revision.session_seq);
    crate::diagnostics::reset();
    let Response::Writer { lease, revision } = f
        .service
        .execute(Request::AcquireWriter { session })
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(revision, expected.revision);
    f.lease = lease;
    f.append_owned(vec![text("followup")]);
    let rows = history(&f);
    assert_eq!(rows.len(), 10);
    assert!(rows[..9].iter().all(|row| row.parts.is_cold()));
    assert_eq!(rows[9].display_text(), "followup");
    assert_eq!(crate::diagnostics::get().decoded, 0);
}

#[cfg(all(unix, feature = "private-conversation"))]
#[test]
fn oversized_display_hands_off_verified_pages_and_wakes_without_replay() {
    let mut f = Fixture::with_service(StorageService::conversation());
    let session = f.descriptor.session.clone();
    // Keep individual durable rows comfortably below the single-record limit.
    for i in 0..8 {
        f.append_owned(vec![output(
            &i.to_string(),
            SESSION_STORAGE_PAGE_BYTE_BUDGET,
        )]);
    }
    let expected = f.snapshot();
    let display = || Request::OpenDisplaySnapshot {
        session: session.clone(),
    };
    crate::diagnostics::reset();
    assert!(matches!(
        f.service.execute(display()).unwrap(),
        Response::DisplaySnapshot { projection: None }
    ));
    assert_eq!(crate::diagnostics::get().decoded, 0);
    f.service = StorageService::conversation();
    assert!(matches!(
        f.service.execute(display()).unwrap(),
        Response::DisplaySnapshot { projection: None }
    ));
    assert_eq!(crate::diagnostics::get().decoded, f.revision.session_seq);
    crate::diagnostics::reset();
    assert!(matches!(
        f.service.execute(display()).unwrap(),
        Response::DisplaySnapshot { projection: None }
    ));
    let snapshot = f.snapshot();
    assert_eq!(snapshot.content_sha256, expected.content_sha256);
    let rows = f
        .conversation(snapshot, StorageHistoryPoint::Current)
        .messages;
    assert_eq!(rows.len(), 8);
    assert!(rows.iter().all(|row| row.parts.is_cold()));
    let Response::Writer { lease, revision } = f
        .service
        .execute(Request::AcquireWriter { session })
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(revision, f.revision);
    f.lease = lease;
    f.service
        .execute(Request::HibernateWriter {
            lease: f.lease.clone(),
        })
        .unwrap();
    f.append_owned(vec![text("next")]);
    let current = history(&f);
    assert_eq!(&current[..8], rows);
    assert!(current[0].parts.is_cold());
    assert_eq!(crate::diagnostics::get().decoded, 0);
}
