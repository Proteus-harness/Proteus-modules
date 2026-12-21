use super::*;
use proteus_contracts::contracts::StorageMetadataDocument;

#[cfg(all(unix, feature = "private-conversation"))]
#[test]
fn large_validation_is_reclaimed_before_the_first_page_and_not_again_on_an_unused_handle() {
    use SessionStorageRequest::*;
    for (size, expected) in [(64, 0), (SESSION_STORAGE_PAGE_BYTE_BUDGET, 1)] {
        let mut f = Fixture::new(BackendKind::Jsonl);
        f.append_owned(vec![CanonicalMessage::text(
            MessageRole::User,
            "x".repeat(size),
        )]);
        f.service
            .execute(ReleaseWriter {
                lease: f.lease.clone(),
            })
            .unwrap();
        let path = f.descriptor.local_path.clone().unwrap();
        crate::activate_conversation(&path, f.descriptor.session.session_id).unwrap();
        let SessionStorageResponse::Session { descriptor } =
            f.service.execute(Open { path }).unwrap()
        else {
            panic!("missing migrated locator")
        };
        f.descriptor = descriptor;
        crate::diagnostics::reset();
        let snapshot = f.snapshot();
        assert_eq!(crate::diagnostics::get().allocator_releases, expected);
        f.service.execute(ReleaseSnapshot { snapshot }).unwrap();
        assert_eq!(crate::diagnostics::get().allocator_releases, expected);
    }
}

#[cfg(all(unix, feature = "private-conversation"))]
#[test]
fn conversation_pages_share_validation_only_for_the_exact_unchanged_source() {
    use SessionStorageRequest::*;
    use SessionStorageResponse::*;
    let mut f = Fixture::new(BackendKind::Jsonl);
    f.append(vec![text("sealed base")]);
    let path = f.descriptor.local_path.clone().unwrap();
    f.service
        .execute(ReleaseWriter {
            lease: f.lease.clone(),
        })
        .unwrap();
    crate::activate_conversation(&path, f.descriptor.session.session_id).unwrap();
    let Session { descriptor } = f.service.execute(Open { path: path.clone() }).unwrap() else {
        panic!("expected the migrated session");
    };
    f.descriptor = descriptor;
    let session = f.descriptor.session.clone();
    let source = f.snapshot();
    f.service
        .execute(ReleaseSnapshot {
            snapshot: source.clone(),
        })
        .unwrap();
    let write = |source: &StorageSnapshot, page| WriteCache {
        session: session.clone(),
        key: format!("transcript-{page}"),
        source: source.clone(),
        value: serde_json::json!([page]),
    };
    crate::diagnostics::reset();
    for page in 0..32 {
        assert!(matches!(
            f.service.execute(write(&source, page)).unwrap(),
            CacheWritten { etag: Some(_) }
        ));
    }
    assert_eq!(crate::diagnostics::get().decoded, 0);
    // A disposable cache hit must never authorize a canonical read.
    let checked = f.snapshot();
    assert_eq!(crate::diagnostics::get().decoded, 1);
    f.service
        .execute(ReleaseSnapshot { snapshot: checked })
        .unwrap();
    let mut wrong = source.clone();
    wrong.content_sha256 = "e".repeat(64);
    assert_eq!(
        f.service.execute(write(&wrong, 32)).unwrap(),
        CacheWritten { etag: None }
    );

    // A writer in another service may advance the WAL without checkpointing.
    let reader = std::mem::replace(&mut f.service, StorageService::new(BackendKind::Jsonl));
    let Writer { lease, .. } = f
        .service
        .execute(AcquireWriter {
            session: session.clone(),
        })
        .unwrap()
    else {
        panic!("missing receiver writer");
    };
    f.lease = lease;
    f.append(vec![text("new tail")]);
    assert_eq!(
        reader.execute(write(&source, 33)).unwrap(),
        CacheWritten { etag: None }
    );
    let current = f.snapshot();
    assert!(matches!(
        reader.execute(write(&current, 34)).unwrap(),
        CacheWritten { etag: Some(_) }
    ));
    f.service
        .execute(ReleaseSnapshot {
            snapshot: current.clone(),
        })
        .unwrap();
    f.service
        .execute(ReleaseWriter {
            lease: f.lease.clone(),
        })
        .unwrap();
    assert!(matches!(
        reader.execute(write(&current, 35)).unwrap(),
        CacheWritten { etag: Some(_) }
    ));

    // Even an unchanged sequence cannot hide a broken seal or birth receipt.
    let stage = path.join(".conversation/legacy-history.sqlite-wal");
    std::fs::write(&stage, b"unexpected sidecar").unwrap();
    assert!(reader.execute(write(&current, 36)).is_err());
    std::fs::remove_file(stage).unwrap();
    let manifest = path.join(".conversation/legacy-source.json");
    std::fs::write(&manifest, b"{}").unwrap();
    assert!(reader.execute(write(&current, 37)).is_err());
}

#[test]
fn cache_file_bytes_and_failed_replacement_are_stable() {
    for kind in backends() {
        let mut f = Fixture::new(kind);
        f.append(vec![text("cache source")]);
        let mut source = f.snapshot();
        // A long, escaped handle still describes the same prefix.
        source.snapshot_id = "\n".repeat(530_000);
        source.snapshot_id.push('x');
        let value = serde_json::json!({"parts":["\u{0000}","юникод", {"text":"Z".repeat(24_000)}]});
        let etag = storage_value_etag(&value).unwrap();
        let source_json = serde_json::to_string(&source).unwrap();
        let value_json = serde_json::to_string(&value).unwrap();
        let key = "display.pages";
        let expected =
            format!(r#"{{"etag":"{etag}","source":{source_json},"value":{value_json}}}"#);
        let read = SessionStorageRequest::ReadCache {
            session: source.session.clone(),
            key: key.into(),
            source: Some(source.clone()),
        };
        let request = SessionStorageRequest::WriteCache {
            session: source.session.clone(),
            key: key.into(),
            source,
            value: value.clone(),
        };
        let path = f.descriptor.local_path.as_ref().unwrap().join(format!(
            ".storage-cache-{}.json",
            crate::io::sha256_hex(key.as_bytes())
        ));
        assert_eq!(
            f.service.execute(request.clone()).unwrap(),
            SessionStorageResponse::CacheWritten {
                etag: Some(etag.clone())
            }
        );
        assert_eq!(std::fs::read(&path).unwrap(), expected.as_bytes());
        assert_eq!(
            f.service.execute(read.clone()).unwrap(),
            SessionStorageResponse::Metadata {
                document: Some(StorageMetadataDocument {
                    etag: etag.clone(),
                    value: value.clone()
                }),
            }
        );
        for tag in ["f".repeat(63), "f".repeat(64), "f".repeat(65)] {
            assert_ne!(tag, etag);
            let broken =
                format!(r#"{{"etag":"{tag}","source":{source_json},"value":{value_json}}}"#);
            std::fs::write(&path, broken).unwrap();
            assert_eq!(
                f.service.execute(read.clone()).unwrap(),
                SessionStorageResponse::Metadata { document: None },
            );
        }
        let mut damaged: serde_json::Value = serde_json::from_str(&expected).unwrap();
        damaged["value"]["parts"][1] = serde_json::json!("changed");
        std::fs::write(&path, serde_json::to_vec(&damaged).unwrap()).unwrap();
        assert_eq!(
            f.service.execute(read.clone()).unwrap(),
            SessionStorageResponse::Metadata { document: None }
        );
        let legacy = format!(r#"{{"source":{source_json},"value":{value_json}}}"#);
        std::fs::write(&path, legacy).unwrap();
        assert_eq!(
            f.service.execute(read).unwrap(),
            SessionStorageResponse::Metadata {
                document: Some(StorageMetadataDocument { etag, value })
            }
        );
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap(); // force rename failure
        assert_eq!(
            f.service.execute(request).unwrap(),
            SessionStorageResponse::CacheWritten { etag: None }
        );
        assert!(path.is_dir());
        assert!(
            !std::fs::read_dir(path.parent().unwrap()).unwrap().any(|e| e
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".tmp"))
        );
    }
}

#[cfg(all(unix, feature = "private-conversation"))]
#[test]
fn conversation_display_survives_restart_without_replaying_and_expires_on_append() {
    use SessionStorageRequest::*;
    use SessionStorageResponse::*;
    let mut f = Fixture::with_service(StorageService::conversation());
    f.append(vec![text("first")]);
    let session = f.descriptor.session.clone();
    let open = || {
        StorageService::conversation()
            .execute(OpenSnapshot {
                session: session.clone(),
            })
            .unwrap()
    };
    let Snapshot { snapshot } = open() else {
        panic!()
    };
    let read = |source: StorageSnapshot| {
        StorageService::conversation()
            .execute(ReadDisplayTail {
                session: session.clone(),
                source: Some(source),
            })
            .unwrap()
    };
    crate::diagnostics::reset();
    assert!(
        matches!(read(snapshot.clone()),DisplayTail{source_matches:true,records} if records.is_empty())
    );
    assert_eq!(crate::diagnostics::get().decoded, 0);
    let mut stale = snapshot.clone();
    stale.content_sha256 = "a".repeat(64);
    assert!(matches!(
        read(stale),
        DisplayTail {
            source_matches: false,
            ..
        }
    ));
    f.append(vec![text("second")]);
    assert!(matches!(read(snapshot),DisplayTail{source_matches:false,records} if records.len()==2));
    let Snapshot { snapshot } = open() else {
        panic!()
    };
    assert!(matches!(
        read(snapshot.clone()),
        DisplayTail {
            source_matches: true,
            ..
        }
    ));
    let dir = f.descriptor.local_path.as_ref().unwrap();
    let manifest = dir.join(".conversation/legacy-source.json");
    let bytes = std::fs::read(&manifest).unwrap();
    std::fs::write(&manifest, [&bytes[..], b" "].concat()).unwrap();
    assert!(matches!(
        read(snapshot),
        DisplayTail {
            source_matches: false,
            ..
        }
    ));
}

#[cfg(all(unix, feature = "private-conversation"))]
#[test]
fn hibernated_conversation_publishes_pages_without_replaying_each_one() {
    use SessionStorageRequest::*;
    use SessionStorageResponse::*;
    let mut f = Fixture::with_service(StorageService::conversation());
    f.append(vec![text("one")]);
    let source = f.snapshot();
    f.service
        .execute(ReleaseSnapshot {
            snapshot: source.clone(),
        })
        .unwrap();
    f.service
        .execute(HibernateWriter {
            lease: f.lease.clone(),
        })
        .unwrap();
    crate::diagnostics::reset();
    for page in 0..5 {
        assert!(matches!(
            f.service
                .execute(WriteCache {
                    session: f.descriptor.session.clone(),
                    key: format!("page-{page}"),
                    source: source.clone(),
                    value: serde_json::json!(page)
                })
                .unwrap(),
            CacheWritten { etag: Some(_) }
        ));
    }
    f.append(vec![text("second turn")]);
    assert_eq!(crate::diagnostics::get().decoded, 0);
    let next = f.snapshot();
    let cold = StorageService::conversation()
        .execute(OpenSnapshot {
            session: f.descriptor.session.clone(),
        })
        .unwrap();
    let Snapshot { snapshot } = cold else {
        panic!()
    };
    assert_eq!(next.content_sha256, snapshot.content_sha256);
    assert_eq!(next.revision, snapshot.revision);
    f.service
        .execute(HibernateWriter {
            lease: f.lease.clone(),
        })
        .unwrap();
    let manifest = f
        .descriptor
        .local_path
        .as_ref()
        .unwrap()
        .join(".conversation/legacy-source.json");
    std::fs::write(&manifest, b"{}").unwrap();
    assert!(
        f.service
            .execute(Resume {
                lease: f.lease.clone()
            })
            .is_err()
    );
}

#[cfg(all(unix, feature = "private-conversation"))]
#[test]
fn conversation_writer_reuses_only_an_unchanged_display_replay() {
    use SessionStorageRequest::*;
    use SessionStorageResponse::*;
    for advance in [false, true] {
        let mut f = Fixture::with_service(StorageService::conversation());
        f.append(vec![text("first")]);
        let session = f.descriptor.session.clone();
        let reader = StorageService::conversation();
        assert!(matches!(
            reader
                .execute(OpenDisplaySnapshot {
                    session: session.clone()
                })
                .unwrap(),
            DisplaySnapshot {
                projection: Some(_)
            }
        ));
        if advance {
            f.append(vec![text("second")]);
        }
        let expected = f.revision;
        drop(f.service);
        crate::diagnostics::reset();
        let Writer { revision, .. } = reader.execute(AcquireWriter { session }).unwrap() else {
            panic!()
        };
        assert_eq!(revision, expected);
        assert_eq!(
            crate::diagnostics::get().decoded,
            if advance { 2 } else { 0 }
        );
    }
}

#[cfg(all(unix, feature = "private-conversation"))]
#[test]
fn long_conversation_validates_parallel_decodes_in_record_order() {
    use SessionStorageRequest::*;
    use SessionStorageResponse::*;
    let mut f = Fixture::with_service(StorageService::conversation());
    for i in 0..135 {
        let size = match i {
            // Reuse the same buffer for consecutive, differently sized packed
            // rows, including across a fingerprint block boundary and at EOF.
            2 | 134 => 600_000,
            3 | 133 => 130_000,
            _ if i % 5 == 0 => 70_000,
            _ => 5,
        };
        f.append_owned(vec![text(&format!("{i} {}", "x".repeat(size)))]);
    }
    let expected = f.snapshot().content_sha256;
    let session = f.descriptor.session.clone();
    let reader = StorageService::conversation();
    let checks = std::cell::Cell::new(0);
    let open = || OpenDisplaySnapshot {
        session: session.clone(),
    };
    assert!(
        reader
            .execute_with_cancellation(open(), &|| {
                checks.set(checks.get() + 1);
                checks.get() > 50
            })
            .is_err()
    );
    drop(f.service);
    crate::diagnostics::reset();
    assert!(matches!(
        reader.execute(open()).unwrap(),
        DisplaySnapshot {
            projection: Some(projection)
        } if projection.snapshot.content_sha256 == expected
    ));
    assert_eq!(crate::diagnostics::get().decoded, 135);
    let Writer { revision, .. } = reader.execute(AcquireWriter { session }).unwrap() else {
        panic!()
    };
    assert_eq!(revision, f.revision);
    assert_eq!(crate::diagnostics::get().decoded, 135);
}

#[cfg(all(unix, feature = "private-conversation"))]
#[test]
fn strict_display_replay_seeds_one_restart_and_repairs_the_display_hint() {
    use SessionStorageRequest::*;
    use SessionStorageResponse::*;
    let mut f = Fixture::with_service(StorageService::conversation());
    for i in 0..128 {
        f.append_owned(vec![text(&format!("row {i}"))]);
    }
    let session = f.descriptor.session.clone();
    let dir = f.descriptor.local_path.as_ref().unwrap();
    let checkpoint = dir.join(".storage-writer-v1");
    let tail = |source| ReadDisplayTail {
        session: session.clone(),
        source,
    };
    drop(f.service);
    let reader = StorageService::conversation();
    reader.execute(tail(None)).unwrap();
    assert!(!checkpoint.exists());
    let DisplaySnapshot {
        projection: Some(projection),
    } = reader
        .execute(OpenDisplaySnapshot {
            session: session.clone(),
        })
        .unwrap()
    else {
        panic!()
    };
    assert!(checkpoint.is_file());
    drop(reader);

    // Simulate maintenance which discards the display stamp without changing any rows.
    for file in std::fs::read_dir(dir).unwrap() {
        let path = file.unwrap().path();
        if path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with(".storage-cache-")
        {
            std::fs::remove_file(path).unwrap();
        }
    }
    crate::diagnostics::reset();
    let confirm = || {
        assert!(matches!(
            StorageService::conversation().execute(tail(Some(projection.snapshot.clone()))).unwrap(),
            DisplayTail { source_matches: true, records } if records.is_empty()
        ));
    };
    confirm();
    let Writer { revision, .. } = StorageService::conversation()
        .execute(AcquireWriter {
            session: session.clone(),
        })
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(revision, f.revision);
    assert_eq!(crate::diagnostics::get().decoded, 0);
    std::fs::remove_file(checkpoint).unwrap();
    confirm();
}

#[cfg(all(unix, feature = "private-conversation"))]
#[test]
fn legacy_checkpoint_migrates_once_then_only_the_new_suffix_is_needed() {
    use SessionStorageRequest::*;
    use SessionStorageResponse::*;
    let mut f = Fixture::with_service(StorageService::conversation());
    for i in 0..128 {
        f.append_owned(vec![text(&format!("row {i}"))]);
    }
    let path = f
        .descriptor
        .local_path
        .as_ref()
        .unwrap()
        .join(".storage-writer-v1");
    let session = f.descriptor.session.clone();
    let source = f.snapshot();
    f.service
        .execute(HibernateWriter {
            lease: f.lease.clone(),
        })
        .unwrap();
    let saved = std::fs::read(&path).unwrap();
    let restart = |f: &mut Fixture| {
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
        f.lease = lease;
        crate::diagnostics::get().decoded
    };
    assert_eq!(restart(&mut f), 0);
    assert_eq!(f.snapshot().content_sha256, source.content_sha256);
    let mut corrupted = saved.clone();
    *corrupted.last_mut().unwrap() ^= 1;
    std::fs::write(&path, corrupted).unwrap();
    // SQLite now owns the verified projection, independently of the old file.
    assert_eq!(restart(&mut f), 0);
    std::fs::remove_file(&path).unwrap();
    assert_eq!(restart(&mut f), 0);
    f.append_owned(vec![text("new message")]);
    let advanced = f.snapshot();
    assert_eq!(restart(&mut f), 1);
    assert_eq!(f.snapshot().content_sha256, advanced.content_sha256);
}

#[cfg(all(unix, feature = "private-conversation"))]
#[test]
fn cold_writer_preserves_recovery_without_a_first_turn_commit() {
    use SessionStorageRequest::*;
    use SessionStorageResponse::*;
    let mut f = Fixture::with_service(StorageService::conversation());
    for i in 0..130 {
        f.append_owned(vec![text(&format!("row {i}"))]);
    }
    let session = f.descriptor.session.clone();
    let expected = f
        .service
        .execute(Resume {
            lease: f.lease.clone(),
        })
        .unwrap();
    let hash = f.snapshot().content_sha256;
    drop(f.service);

    // No display pass, hibernation, or TurnSettled between the two opens.
    for decoded in [130, 0] {
        let service = StorageService::conversation();
        crate::diagnostics::reset();
        let Writer { revision, lease } = service
            .execute(AcquireWriter {
                session: session.clone(),
            })
            .unwrap()
        else {
            panic!()
        };
        assert_eq!(revision, f.revision);
        assert_eq!(service.execute(Resume { lease }).unwrap(), expected);
        assert_eq!(crate::diagnostics::get().decoded, decoded);
        let Snapshot { snapshot } = service
            .execute(OpenSnapshot {
                session: session.clone(),
            })
            .unwrap()
        else {
            panic!()
        };
        assert_eq!(snapshot.content_sha256, hash);
    }
}

#[cfg(all(unix, feature = "private-conversation"))]
#[test]
fn migration_rejects_corrupt_or_stale_legacy_state_before_installing_anything() {
    use SessionStorageRequest::*;
    use SessionStorageResponse::*;
    for stale in [false, true] {
        let mut f = Fixture::with_service(StorageService::conversation());
        for i in 0..128 {
            f.append_owned(vec![text(&format!("row {i}"))]);
        }
        let session = f.descriptor.session.clone();
        let path = f
            .descriptor
            .local_path
            .as_ref()
            .unwrap()
            .join(".storage-writer-v1");
        f.service
            .execute(HibernateWriter {
                lease: f.lease.clone(),
            })
            .unwrap();
        if stale {
            f.append_owned(vec![text("newer than checkpoint")]);
        } else {
            let mut bytes = std::fs::read(&path).unwrap();
            *bytes.last_mut().unwrap() ^= 1;
            std::fs::write(&path, bytes).unwrap();
        }
        let expected = f.service.execute(Resume { lease: f.lease }).unwrap();
        drop(f.service);
        for decoded in [f.revision.session_seq, 0] {
            crate::diagnostics::reset();
            let service = StorageService::conversation();
            let Writer { lease, revision } = service
                .execute(AcquireWriter {
                    session: session.clone(),
                })
                .unwrap()
            else {
                panic!()
            };
            assert_eq!(revision, f.revision);
            assert_eq!(service.execute(Resume { lease }).unwrap(), expected);
            assert_eq!(crate::diagnostics::get().decoded, decoded);
        }
    }
}

#[cfg(all(target_os = "linux", feature = "private-conversation"))]
#[test]
fn canceled_display_cache_read_stops_io_and_does_not_invalidate_the_page() {
    use SessionStorageRequest::*;
    use SessionStorageResponse::*;
    use std::cell::Cell;

    fn bytes_read() -> u64 {
        std::fs::read_to_string("/proc/thread-self/io")
            .unwrap()
            .lines()
            .find_map(|line| line.strip_prefix("rchar: "))
            .unwrap()
            .parse()
            .unwrap()
    }

    let mut f = Fixture::with_service(StorageService::conversation());
    f.append_owned(vec![text("display source")]);
    let source = f.snapshot();
    let key = "ordinary-large-display-page";
    let value = serde_json::json!({"rows":[{"text":"A".repeat(3 << 20)}]});
    let CacheWritten { etag: Some(etag) } = f
        .service
        .execute(WriteCache {
            session: f.descriptor.session.clone(),
            key: key.into(),
            source,
            value: value.clone(),
        })
        .unwrap()
    else {
        panic!("missing stored display page");
    };

    let request = ReadCache {
        session: f.descriptor.session.clone(),
        key: key.into(),
        source: None,
    };
    let probes = Cell::new(0);
    let before = bytes_read();
    let result = f.service.execute_with_cancellation(request.clone(), &|| {
        probes.set(probes.get() + 1);
        probes.get() >= 8
    });
    let read = bytes_read() - before;
    let canceled = result
        .as_ref()
        .is_err_and(|e| e.to_string() == "storage read canceled");
    eprintln!(
        "display page I/O after cancellation cutoff: {read} bytes, {} polls, canceled={canceled}",
        probes.get()
    );
    assert!(canceled);
    assert!(read > 0 && read < 1 << 20);
    assert!(matches!(f.service.execute(request).unwrap(),
        Metadata { document: Some(document) } if document.etag == etag && document.value == value));
}
