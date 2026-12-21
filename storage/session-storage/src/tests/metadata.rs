use super::*;

fn append_owned_text(fixture: &mut Fixture, text: String) {
    fixture.append_owned(vec![CanonicalMessage::text(MessageRole::User, text)]);
}

#[test]
fn catalog_preview_trims_before_cutting_at_a_unicode_scalar_boundary() {
    let prefix = "🦀".repeat(160);
    let selected = |s: String| {
        proteus_session_semantics::session_preview::canonical(&[
            CanonicalMessage::text(MessageRole::Assistant, "fallback"),
            CanonicalMessage::new(
                MessageRole::User,
                vec![
                    ContentPart::Text { text: "  ".into() },
                    ContentPart::ReasoningSummary { text: s },
                ],
            ),
        ])
    };
    assert_eq!(selected(format!("　{prefix}　")), Some(prefix.clone()));
    assert_eq!(
        selected(format!(" {prefix}я ")),
        Some(format!("{prefix}..."))
    );
    assert_eq!(selected("　".into()).as_deref(), Some("fallback"));
}

#[test]
fn metadata_cas_receipts_survive_reopen_and_reject_conflicts() {
    for kind in backends() {
        let f = Fixture::new(kind);
        let op = uuid::Uuid::new_v4();
        let request = SessionStorageRequest::CompareExchangeMetadata {
            lease: f.lease.clone(),
            operation_id: op,
            key: "settings".into(),
            expected_etag: None,
            value: Some(serde_json::json!({"theme":"dark"})),
        };
        let result = f.service.execute(request.clone()).unwrap();
        assert_eq!(result, f.service.execute(request.clone()).unwrap());
        let mut changed = request.clone();
        let SessionStorageRequest::CompareExchangeMetadata { value, .. } = &mut changed else {
            panic!()
        };
        *value = Some(serde_json::json!({"theme":"other"}));
        assert!(f.service.execute(changed).is_err());
        drop(f.service);
        let service = StorageService::new(kind);
        let SessionStorageResponse::Writer { lease, .. } = service
            .execute(SessionStorageRequest::AcquireWriter {
                session: f.descriptor.session,
            })
            .unwrap()
        else {
            panic!()
        };
        let mut request = request;
        let SessionStorageRequest::CompareExchangeMetadata { lease: target, .. } = &mut request
        else {
            panic!()
        };
        *target = lease;
        assert_eq!(result, service.execute(request).unwrap());
    }
}

#[test]
fn existing_session_metadata_uses_ownership_without_replaying_the_journal() {
    use std::io::Write;

    let mut f = Fixture::new(BackendKind::Jsonl);
    f.append(vec![text("saved history")]);
    let session = f.descriptor.session.clone();
    let journal = f.descriptor.local_path.unwrap().join("journal.jsonl");
    let request = SessionStorageRequest::CompareExchangeSessionMetadata {
        session: session.clone(),
        operation_id: uuid::Uuid::new_v4(),
        key: "settings".into(),
        expected_etag: None,
        value: Some(serde_json::json!({"model": "example"})),
    };
    let cold = StorageService::new(BackendKind::Jsonl);
    let conflict = cold.execute(request.clone()).unwrap_err();
    assert!(conflict.to_string().contains("active writer"));
    f.service
        .execute(SessionStorageRequest::ReleaseWriter { lease: f.lease })
        .unwrap();

    // A complete invalid record must still fail ordinary writer recovery.
    std::fs::OpenOptions::new()
        .append(true)
        .open(&journal)
        .unwrap()
        .write_all(b"corruption\n")
        .unwrap();
    let original = std::fs::read(&journal).unwrap();
    let ack = cold.execute(request.clone()).unwrap();
    assert_eq!(ack, cold.execute(request).unwrap());
    assert_eq!(
        ack,
        cold.execute(SessionStorageRequest::ReadMetadata {
            session: session.clone(),
            key: "settings".into(),
        })
        .unwrap()
    );
    assert!(
        cold.execute(SessionStorageRequest::AcquireWriter { session })
            .is_err()
    );
    assert_eq!(std::fs::read(journal).unwrap(), original);
}

#[test]
fn metadata_receipt_keeps_the_original_tuple_fingerprint() {
    for kind in backends() {
        let f = Fixture::new(kind);
        let key = "settings.compatibility".to_owned();
        let first = Some(serde_json::json!({
            "nested": {"z": [null, -2, 0.5, true], "a": "quote:\" tab:\t Русский 🦀"},
            "text": "ordinary metadata"
        }));
        let mut expected = None;
        for (operation_id, value) in [
            (uuid::Uuid::from_u128(111), first),
            (uuid::Uuid::from_u128(222), None),
        ] {
            let legacy =
                crate::io::sha256_hex(&serde_json::to_vec(&(&key, &expected, &value)).unwrap());
            let request = SessionStorageRequest::CompareExchangeMetadata {
                lease: f.lease.clone(),
                operation_id,
                key: key.clone(),
                expected_etag: expected.take(),
                value,
            };
            let written = f.service.execute(request.clone()).unwrap();
            assert_eq!(f.service.execute(request).unwrap(), written);
            let path = f
                .descriptor
                .local_path
                .as_ref()
                .unwrap()
                .join(".storage-metadata.json");
            let ledger: serde_json::Value =
                serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
            assert_eq!(
                ledger["receipts"][operation_id.to_string()]["request_sha256"],
                legacy
            );
            let SessionStorageResponse::Metadata { document } = written else {
                panic!("expected metadata response");
            };
            expected = document.map(|document| document.etag);
        }
    }
}

#[test]
fn cache_is_disposable_source_bound_and_does_not_acquire_writer() {
    for kind in backends() {
        let mut f = Fixture::new(kind);
        f.append(vec![text("one")]);
        let old = f.snapshot();
        f.service
            .execute(SessionStorageRequest::ReleaseWriter {
                lease: f.lease.clone(),
            })
            .unwrap();
        let cached = f
            .service
            .execute(SessionStorageRequest::WriteCache {
                session: f.descriptor.session.clone(),
                key: "view.head".into(),
                source: old.clone(),
                value: serde_json::json!({"title":"cached"}),
            })
            .unwrap();
        assert!(matches!(
            cached,
            SessionStorageResponse::CacheWritten { etag: Some(_) }
        ));
        let equal_prefix = f.snapshot();
        assert_ne!(old.snapshot_id, equal_prefix.snapshot_id);
        assert!(matches!(
            f.service
                .execute(SessionStorageRequest::ReadCache {
                    session: f.descriptor.session.clone(),
                    key: "view.head".into(),
                    source: Some(equal_prefix)
                })
                .unwrap(),
            SessionStorageResponse::Metadata { document: Some(_) }
        ));
        let outsider = StorageService::new(kind);
        let SessionStorageResponse::Writer { lease, .. } = outsider
            .execute(SessionStorageRequest::AcquireWriter {
                session: f.descriptor.session.clone(),
            })
            .unwrap()
        else {
            panic!()
        };
        outsider
            .execute(SessionStorageRequest::ReleaseWriter { lease })
            .unwrap();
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
        f.append(vec![text("two")]);
        let current = f.snapshot();
        assert!(matches!(
            f.service
                .execute(SessionStorageRequest::ReadCache {
                    session: f.descriptor.session.clone(),
                    key: "view.head".into(),
                    source: Some(current)
                })
                .unwrap(),
            SessionStorageResponse::Metadata { document: None }
        ));
        assert!(matches!(
            f.service
                .execute(SessionStorageRequest::ReadCache {
                    session: f.descriptor.session.clone(),
                    key: "view.head".into(),
                    source: None
                })
                .unwrap(),
            SessionStorageResponse::Metadata { document: Some(_) }
        ));
        assert!(matches!(
            f.service
                .execute(SessionStorageRequest::WriteCache {
                    session: f.descriptor.session,
                    key: "view.head".into(),
                    source: old,
                    value: serde_json::json!({})
                })
                .unwrap(),
            SessionStorageResponse::CacheWritten { etag: None }
        ));
    }
}

#[test]
fn cache_writes_leave_public_snapshot_handles_alone() {
    for kind in backends() {
        for stale in [false, true] {
            let mut f = Fixture::new(kind);
            let mut other = Fixture::new(kind);
            other.append(vec![text("other session")]);
            let SessionStorageResponse::Snapshot {
                snapshot: other_snapshot,
            } = f
                .service
                .execute(SessionStorageRequest::OpenSnapshot {
                    session: other.descriptor.session.clone(),
                })
                .unwrap()
            else {
                panic!("expected the other session's snapshot");
            };
            let mut held = vec![other_snapshot];
            f.append(vec![text("before")]);
            held.push(f.snapshot());
            f.append(vec![text("after")]);
            held.extend((2..32).map(|_| f.snapshot()));

            let source = if stale { &held[1] } else { &held[31] };
            let SessionStorageResponse::CacheWritten { etag } = f
                .service
                .execute(SessionStorageRequest::WriteCache {
                    session: f.descriptor.session.clone(),
                    key: "view.head".into(),
                    source: source.clone(),
                    value: serde_json::json!("cached"),
                })
                .unwrap()
            else {
                panic!("expected a cache write result");
            };
            assert_eq!(etag.is_some(), !stale);
            for (i, snapshot) in held.iter().enumerate() {
                let state = f.conversation(snapshot.clone(), StorageHistoryPoint::Current);
                assert_eq!(state.messages.len(), if i < 2 { 1 } else { 2 });
            }

            let extra = f.snapshot();
            let release = |snapshot| {
                f.service
                    .execute(SessionStorageRequest::ReleaseSnapshot { snapshot })
            };
            let error = release(held.remove(0)).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("snapshot handle expired or unknown")
            );
            for snapshot in held.into_iter().chain([extra]) {
                release(snapshot).unwrap();
            }
        }
    }
}

#[test]
fn metadata_imports_old_filename_once_and_deletion_does_not_resurrect_it() {
    for kind in backends() {
        let f = Fixture::new(kind);
        let file = f
            .descriptor
            .local_path
            .clone()
            .unwrap()
            .join("model-selection.json");
        let original = b"{\"model\":\"before\"}";
        std::fs::write(&file, original).unwrap();
        let SessionStorageResponse::Metadata {
            document: Some(old),
        } = f
            .service
            .execute(SessionStorageRequest::ReadMetadata {
                session: f.descriptor.session.clone(),
                key: "model-selection.json".into(),
            })
            .unwrap()
        else {
            panic!()
        };
        assert_eq!(old.value, serde_json::json!({"model":"before"}));
        let SessionStorageResponse::Metadata {
            document: Some(new),
        } = f
            .service
            .execute(SessionStorageRequest::CompareExchangeMetadata {
                lease: f.lease.clone(),
                operation_id: uuid::Uuid::new_v4(),
                key: "model-selection.json".into(),
                expected_etag: Some(old.etag),
                value: Some(serde_json::json!({"model":"after"})),
            })
            .unwrap()
        else {
            panic!()
        };
        assert_eq!(
            std::fs::read(&file).unwrap(),
            original,
            "import must not rewrite old source"
        );
        f.service
            .execute(SessionStorageRequest::CompareExchangeMetadata {
                lease: f.lease,
                operation_id: uuid::Uuid::new_v4(),
                key: "model-selection.json".into(),
                expected_etag: Some(new.etag),
                value: None,
            })
            .unwrap();
        assert_eq!(
            f.service
                .execute(SessionStorageRequest::ReadMetadata {
                    session: f.descriptor.session,
                    key: "model-selection.json".into()
                })
                .unwrap(),
            SessionStorageResponse::Metadata { document: None }
        );
    }
}

#[test]
fn durable_catalog_reopens_without_decoding_and_canonical_reads_remain_strict() {
    for kind in backends() {
        let mut f = Fixture::new(kind);
        append_owned_text(&mut f, "long history ".repeat(30_000));
        let request = SessionStorageRequest::List {
            config_root: f.root.path().into(),
            workspace_path: None,
            audit: false,
        };
        let expected = f.service.execute(request.clone()).unwrap();
        let cold = StorageService::new(kind);
        crate::diagnostics::reset();
        assert_eq!(cold.execute(request).unwrap(), expected);
        assert_eq!(crate::diagnostics::get().decoded, 0);
        assert_eq!(crate::diagnostics::get().fingerprint_bytes, 0);
        let SessionStorageResponse::Snapshot { snapshot } = cold
            .execute(SessionStorageRequest::OpenSnapshot {
                session: f.descriptor.session.clone(),
            })
            .unwrap()
        else {
            panic!()
        };
        assert_eq!(crate::diagnostics::get().decoded, 0);
        let SessionStorageResponse::Conversation { conversation } = cold
            .execute(SessionStorageRequest::ReadConversation {
                snapshot,
                point: StorageHistoryPoint::Current,
            })
            .unwrap()
        else {
            panic!()
        };
        assert_eq!(conversation.messages.len(), 1);
        assert!(crate::diagnostics::get().decoded > 0);
    }
}

#[test]
fn committed_snapshot_head_survives_writer_release_and_direct_reopen() {
    for kind in backends() {
        let mut f = Fixture::new(kind);
        append_owned_text(&mut f, "first large message ".repeat(20_000));
        let initial = f.snapshot();
        f.service
            .execute(SessionStorageRequest::ReleaseSnapshot { snapshot: initial })
            .unwrap();
        append_owned_text(&mut f, "second large message ".repeat(20_000));
        crate::diagnostics::reset();
        let head = f.snapshot();
        assert_eq!(head.revision, f.revision);
        assert_eq!(crate::diagnostics::get().decoded, 0);
        assert_eq!(crate::diagnostics::get().fingerprint_bytes, 0);
        f.service
            .execute(SessionStorageRequest::ReleaseSnapshot {
                snapshot: head.clone(),
            })
            .unwrap();
        f.service
            .execute(SessionStorageRequest::ReleaseWriter {
                lease: f.lease.clone(),
            })
            .unwrap();

        let cold = StorageService::new(kind);
        let inspect = |service: &StorageService| {
            let SessionStorageResponse::Snapshot { snapshot } = service
                .execute(SessionStorageRequest::OpenSnapshot {
                    session: f.descriptor.session.clone(),
                })
                .unwrap()
            else {
                panic!()
            };
            assert_eq!(snapshot.revision, head.revision);
            assert_eq!(snapshot.content_sha256, head.content_sha256);
            snapshot
        };
        crate::diagnostics::reset();
        let snapshot = inspect(&cold);
        let SessionStorageResponse::Sessions { sessions } = StorageService::new(kind)
            .execute(SessionStorageRequest::List {
                config_root: f.root.path().to_owned(),
                workspace_path: None,
                audit: false,
            })
            .unwrap()
        else {
            panic!()
        };
        assert_eq!(sessions[0].message_count, 2);
        assert_eq!(crate::diagnostics::get().decoded, 0);
        assert_eq!(crate::diagnostics::get().fingerprint_bytes, 0);

        let SessionStorageResponse::Conversation { conversation } = cold
            .execute(SessionStorageRequest::ReadConversation {
                snapshot,
                point: StorageHistoryPoint::Current,
            })
            .unwrap()
        else {
            panic!()
        };
        assert_eq!(conversation.messages.len(), 2);
        assert_eq!(crate::diagnostics::get().decoded, 2);
    }
}

#[test]
fn direct_open_of_legacy_head_seeds_the_next_open_and_rejects_blob_corruption() {
    let kind = BackendKind::Jsonl;
    let mut f = Fixture::new(kind);
    append_owned_text(&mut f, "large journal message ".repeat(20_000));
    let open = SessionStorageRequest::OpenSnapshot {
        session: f.descriptor.session.clone(),
    };
    let cold = StorageService::new(kind);
    crate::diagnostics::reset();
    cold.execute(open.clone()).unwrap();
    assert!(crate::diagnostics::get().decoded > 0);
    crate::diagnostics::reset();
    StorageService::new(kind).execute(open.clone()).unwrap();
    assert_eq!(crate::diagnostics::get().decoded, 0);
    assert_eq!(crate::diagnostics::get().fingerprint_bytes, 0);

    let chunk = std::fs::read_dir(
        f.descriptor
            .local_path
            .as_ref()
            .unwrap()
            .join("blobs/shared"),
    )
    .unwrap()
    .next()
    .unwrap()
    .unwrap()
    .path();
    let length = std::fs::metadata(&chunk).unwrap().len() as usize;
    std::fs::write(chunk, vec![b'!'; length]).unwrap();
    assert!(f.service.execute(open.clone()).is_err(), "resident writer");
    assert!(cold.execute(open.clone()).is_err(), "warm index");
    assert!(
        StorageService::new(kind).execute(open).is_err(),
        "cold index"
    );
}

#[test]
fn durable_catalog_discards_damaged_index_and_rechecks_audit() {
    for kind in backends() {
        let mut f = Fixture::new(kind);
        f.append(vec![text("unchanged title")]);
        let config_root = f.root.path().to_owned();
        let list = |audit| SessionStorageRequest::List {
            config_root: config_root.clone(),
            workspace_path: None,
            audit,
        };
        let expected = f.service.execute(list(false)).unwrap();
        let dir = f.descriptor.local_path.as_ref().unwrap();
        std::fs::write(dir.join(".storage-catalog-v1.json"), b"{invalid").unwrap();
        crate::diagnostics::reset();
        assert_eq!(
            StorageService::new(kind).execute(list(false)).unwrap(),
            expected
        );
        assert!(crate::diagnostics::get().decoded > 0);
        crate::diagnostics::reset();
        assert_eq!(
            StorageService::new(kind).execute(list(true)).unwrap(),
            expected
        );
        assert!(crate::diagnostics::get().decoded > 0);
        f.append(vec![text("updated history")]);
        let SessionStorageResponse::Sessions { sessions } =
            StorageService::new(kind).execute(list(false)).unwrap()
        else {
            panic!()
        };
        assert_eq!(sessions[0].message_count, 2);
    }
}

#[test]
fn compacted_catalog_reopens_and_invalidates_when_a_shared_chunk_is_corrupt() {
    let mut f = Fixture::new(BackendKind::Jsonl);
    append_owned_text(&mut f, "shared history ".repeat(30_000));
    let dir = f.descriptor.local_path.as_ref().unwrap().clone();
    f.service
        .execute(SessionStorageRequest::ReleaseWriter {
            lease: f.lease.clone(),
        })
        .unwrap();
    crate::archive::compact_jsonl_archive(&dir).unwrap();
    let list = SessionStorageRequest::List {
        config_root: f.root.path().into(),
        workspace_path: None,
        audit: false,
    };
    crate::diagnostics::reset();
    let SessionStorageResponse::Sessions { sessions } = StorageService::new(BackendKind::Jsonl)
        .execute(list.clone())
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(sessions.len(), 1);
    assert_eq!(crate::diagnostics::get().decoded, 0);
    let chunk = std::fs::read_dir(dir.join("blobs/shared"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let bytes = std::fs::read(&chunk).unwrap();
    std::fs::write(chunk, vec![b'!'; bytes.len()]).unwrap();
    let SessionStorageResponse::Sessions { sessions } = StorageService::new(BackendKind::Jsonl)
        .execute(list)
        .unwrap()
    else {
        panic!()
    };
    assert!(sessions.is_empty());
}

#[test]
fn durable_catalog_rejects_rewritten_blob_even_with_unchanged_size_and_mtime() {
    let mut f = Fixture::new(BackendKind::Jsonl);
    append_owned_text(&mut f, "large payload ".repeat(30_000));
    let list = SessionStorageRequest::List {
        config_root: f.root.path().into(),
        workspace_path: None,
        audit: false,
    };
    f.service.execute(list.clone()).unwrap();
    let dir = f.descriptor.local_path.as_ref().unwrap();
    let stored: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.join("journal.jsonl")).unwrap()).unwrap();
    assert_eq!(stored["payload"]["storage"], "blob");
    let blob = dir.join(stored["payload"]["relative_path"].as_str().unwrap());
    let old_modified = std::fs::metadata(&blob).unwrap().modified().unwrap();
    let mut bytes = std::fs::read(&blob).unwrap();
    bytes[0] = b'!';
    std::fs::write(&blob, bytes).unwrap();
    std::fs::File::open(&blob)
        .unwrap()
        .set_modified(old_modified)
        .unwrap();
    let SessionStorageResponse::Sessions { sessions } = StorageService::new(BackendKind::Jsonl)
        .execute(list)
        .unwrap()
    else {
        panic!()
    };
    assert!(sessions.is_empty());
}

#[test]
fn catalog_cache_invalidates_after_committed_history_changes() {
    for kind in backends() {
        let mut f = Fixture::new(kind);
        f.append(vec![text("first title")]);
        let request = SessionStorageRequest::List {
            config_root: f.root.path().into(),
            workspace_path: None,
            audit: false,
        };
        let SessionStorageResponse::Sessions { sessions } =
            f.service.execute(request.clone()).unwrap()
        else {
            panic!()
        };
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].message_count, 1);
        assert_eq!(sessions[0].preview.as_deref(), Some("first title"));
        let catalog = f
            .descriptor
            .local_path
            .as_ref()
            .unwrap()
            .join(".storage-catalog-v1.json");
        let stale_index = std::fs::read(&catalog).unwrap();
        f.append(vec![text("later conversation")]);
        // A restart can see the previous index, a partial replacement, or no
        // index at all. Each case must still list the current durable history.
        for index in [Some(stale_index.as_slice()), Some(b"{".as_slice()), None] {
            match index {
                Some(bytes) => std::fs::write(&catalog, bytes).unwrap(),
                None => std::fs::remove_file(&catalog).unwrap(),
            }
            let SessionStorageResponse::Sessions { sessions } =
                StorageService::new(kind).execute(request.clone()).unwrap()
            else {
                panic!()
            };
            assert_eq!(sessions.len(), 1);
            assert_eq!(sessions[0].message_count, 2);
            assert_eq!(sessions[0].preview.as_deref(), Some("first title"));
        }
        let record_path = f.descriptor.record_location.as_ref().unwrap();
        let SessionStorageResponse::Session { descriptor } = f
            .service
            .execute(SessionStorageRequest::Open {
                path: record_path.clone(),
            })
            .unwrap()
        else {
            panic!()
        };
        assert_eq!(descriptor.session, f.descriptor.session);
    }
}

#[test]
fn generic_blob_api_preserves_legacy_image_paths_and_reads_unknown_sizes_by_hash() {
    use base64::{Engine, engine::general_purpose::STANDARD};
    for kind in backends() {
        let f = Fixture::new(kind);
        let bytes = b"\x89PNG\r\n\x1a\nsynthetic-image";
        let blob = StorageBlobRef {
            sha256: crate::io::sha256_hex(bytes),
            bytes: bytes.len() as u64,
        };
        let request = SessionStorageRequest::PutBlob {
            lease: f.lease.clone(),
            operation_id: uuid::Uuid::new_v4(),
            data_base64: STANDARD.encode(bytes),
            expected: blob.clone(),
        };
        let SessionStorageResponse::Blob {
            blob: stored,
            local_path: Some(path),
        } = f.service.execute(request.clone()).unwrap()
        else {
            panic!()
        };
        assert_eq!(stored, blob);
        assert_eq!(
            path,
            f.descriptor
                .local_path
                .as_ref()
                .unwrap()
                .join("images")
                .join(&blob.sha256)
        );
        assert_eq!(std::fs::read(path).unwrap(), bytes);
        assert_eq!(
            f.service.execute(request).unwrap(),
            SessionStorageResponse::Blob {
                blob: blob.clone(),
                local_path: Some(
                    f.descriptor
                        .local_path
                        .as_ref()
                        .unwrap()
                        .join("images")
                        .join(&blob.sha256)
                )
            }
        );
        let read = SessionStorageRequest::ReadBlobByHash {
            session: f.descriptor.session.clone(),
            sha256: blob.sha256.clone(),
            max_bytes: 5 * 1024 * 1024,
        };
        assert_eq!(
            f.service.execute(read).unwrap(),
            SessionStorageResponse::BlobData {
                blob: blob.clone(),
                data_base64: STANDARD.encode(bytes)
            }
        );
        assert!(
            f.service
                .execute(SessionStorageRequest::ReadBlobByHash {
                    session: f.descriptor.session,
                    sha256: blob.sha256,
                    max_bytes: 1
                })
                .is_err()
        );
    }
}

#[test]
fn normal_catalog_skips_corrupt_entries_but_audit_reports_them() {
    for kind in backends() {
        for corrupt_identity in [false, true] {
            let mut f = Fixture::new(kind);
            f.append(vec![text("this entry will become corrupt")]);
            let list = |audit| SessionStorageRequest::List {
                config_root: f.root.path().to_owned(),
                workspace_path: None,
                audit,
            };
            // Prime the warm catalog before the backing files change.
            f.service.execute(list(false)).unwrap();
            let SessionStorageResponse::Session { descriptor: valid } = f
                .service
                .execute(SessionStorageRequest::Create {
                    config_root: f.root.path().to_owned(),
                    workspace_path: f.descriptor.workspace_path.clone(),
                    session_id: new_session_id(),
                    parent_session_id: None,
                })
                .unwrap()
            else {
                panic!()
            };
            let SessionStorageResponse::Writer { lease, .. } = f
                .service
                .execute(SessionStorageRequest::AcquireWriter {
                    session: valid.session.clone(),
                })
                .unwrap()
            else {
                panic!()
            };
            f.service
                .execute(SessionStorageRequest::ReleaseWriter { lease })
                .unwrap();
            f.service
                .execute(SessionStorageRequest::ReleaseWriter {
                    lease: f.lease.clone(),
                })
                .unwrap();
            let corrupt = if corrupt_identity {
                f.descriptor
                    .local_path
                    .as_ref()
                    .unwrap()
                    .join("session.json")
            } else {
                f.descriptor.record_location.clone().unwrap()
            };
            std::fs::write(corrupt, b"definitely corrupt complete record\n").unwrap();
            let SessionStorageResponse::Sessions { sessions } =
                f.service.execute(list(false)).unwrap()
            else {
                panic!()
            };
            assert_eq!(sessions.len(), 1);
            assert_eq!(sessions[0].descriptor.session, valid.session);
            assert!(f.service.execute(list(true)).is_err());
        }
    }
}

#[test]
fn candidate_discovery_never_decodes_history_and_strict_list_still_validates() {
    for kind in backends() {
        let mut f = Fixture::new(kind);
        f.append(vec![text("one message")]);
        let path = f.descriptor.local_path.clone().unwrap();
        // Force catalog recovery. Display discovery must remain bounded even
        // when this disposable index is missing.
        let _ = std::fs::remove_file(path.join(".storage-catalog-v1.json"));
        let service = StorageService::new(kind);
        crate::diagnostics::reset();
        let request = SessionStorageRequest::ListCandidates {
            config_root: f.root.path().into(),
            workspace_path: Some(f.descriptor.workspace_path.clone()),
        };
        let canceled = service
            .execute_with_cancellation(request.clone(), &|| true)
            .expect_err("canceled candidate discovery must not return a partial catalog");
        assert_eq!(canceled.to_string(), "storage catalog scan canceled");
        let response = service.execute(request.clone()).unwrap();
        request.validate_response(&response).unwrap();
        let SessionStorageResponse::Candidates { sessions } = response else {
            panic!("expected candidates");
        };
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].session, f.descriptor.session);
        assert_eq!(crate::diagnostics::get().decoded, 0);
        let wrong_workspace = tempfile::tempdir().unwrap();
        let response = service
            .execute(SessionStorageRequest::ListCandidates {
                config_root: f.root.path().into(),
                workspace_path: Some(wrong_workspace.path().into()),
            })
            .unwrap();
        assert!(
            matches!(response, SessionStorageResponse::Candidates { sessions } if sessions.is_empty())
        );
        let SessionStorageResponse::Sessions { sessions } = service
            .execute(SessionStorageRequest::List {
                config_root: f.root.path().into(),
                workspace_path: Some(f.descriptor.workspace_path.clone()),
                audit: true,
            })
            .unwrap()
        else {
            panic!("expected verified catalog");
        };
        assert_eq!(sessions[0].message_count, 1);
        assert!(crate::diagnostics::get().decoded > 0);
    }
}

#[test]
fn repeated_blob_put_checks_existing_bytes_through_eof_before_writing_a_receipt() {
    use base64::{Engine, engine::general_purpose::STANDARD};
    for kind in backends() {
        let f = Fixture::new(kind);
        let bytes = (0..40_000).map(|i| (i % 251) as u8).collect::<Vec<_>>();
        let blob = StorageBlobRef {
            sha256: crate::io::sha256_hex(&bytes),
            bytes: bytes.len() as u64,
        };
        let put = |operation_id| {
            f.service.execute(SessionStorageRequest::PutBlob {
                lease: f.lease.clone(),
                operation_id,
                data_base64: STANDARD.encode(&bytes),
                expected: blob.clone(),
            })
        };
        let SessionStorageResponse::Blob {
            local_path: Some(path),
            ..
        } = put(uuid::Uuid::new_v4()).unwrap()
        else {
            panic!()
        };
        let ledger = f
            .descriptor
            .local_path
            .as_ref()
            .unwrap()
            .join(".storage-metadata.json");
        let receipt = std::fs::read(&ledger).unwrap();
        let retry = uuid::Uuid::new_v4();
        for corrupt in [
            Vec::new(),
            bytes[..bytes.len() - 1].to_vec(),
            [&bytes[..], &[0xff]].concat(),
            {
                let mut v = bytes.clone();
                *v.last_mut().unwrap() ^= 1;
                v
            },
        ] {
            std::fs::write(&path, &corrupt).unwrap();
            assert!(
                put(retry)
                    .unwrap_err()
                    .to_string()
                    .contains("content-addressed blob collision")
            );
            assert_eq!(std::fs::read(&ledger).unwrap(), receipt);
            assert_eq!(std::fs::read(&path).unwrap(), corrupt);
        }
        std::fs::write(&path, &bytes).unwrap();
        assert!(put(retry).is_ok());
    }
}

#[test]
fn empty_sqlite_wal_does_not_change_descriptor_recency() {
    use std::{
        fs::{File, FileTimes},
        time::{Duration, UNIX_EPOCH},
    };

    for kind in backends() {
        let mut f = Fixture::new(kind);
        f.append(vec![text("last committed message")]);
        f.service
            .execute(SessionStorageRequest::ReleaseWriter {
                lease: f.lease.clone(),
            })
            .unwrap();
        let dir = f.descriptor.local_path.as_ref().unwrap();
        let journal = f.descriptor.record_location.as_ref().unwrap();
        let wal = std::path::PathBuf::from(format!("{}-wal", journal.display()));
        assert!(!wal.exists());
        let open = || {
            let SessionStorageResponse::Session { descriptor } = f
                .service
                .execute(SessionStorageRequest::Open { path: dir.clone() })
                .unwrap()
            else {
                panic!("expected descriptor");
            };
            descriptor.updated_at_ms
        };
        File::options()
            .write(true)
            .open(journal)
            .unwrap()
            .set_times(FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(10)))
            .unwrap();
        assert_eq!(open(), 10_000);

        File::create(&wal)
            .unwrap()
            .set_times(FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(20)))
            .unwrap();
        assert_eq!(std::fs::metadata(wal).unwrap().len(), 0);
        assert_eq!(open(), 10_000);
    }
}

#[cfg(all(unix, feature = "private-conversation"))]
#[test]
fn workspace_health_checks_metadata_without_loading_archive_rows() {
    let mut f = Fixture::with_service(StorageService::conversation());
    f.append(vec![text("hello")]);
    let request = SessionStorageRequest::CheckWorkspace {
        config_root: f.root.path().to_owned(),
        workspace_path: f.descriptor.workspace_path.clone(),
    };
    let service = StorageService::conversation();
    crate::diagnostics::reset();
    let result = service.execute(request.clone()).unwrap();
    request.validate_response(&result).unwrap();
    assert!(
        matches!(result, SessionStorageResponse::Candidates { sessions }
        if sessions.len() == 1 && sessions[0].session == f.descriptor.session)
    );
    assert_eq!(crate::diagnostics::get().decoded, 0);
    assert_eq!(crate::diagnostics::get().fingerprint_bytes, 0);
    assert!(
        service
            .execute_with_cancellation(request.clone(), &|| true)
            .is_err()
    );
    let meta = f
        .descriptor
        .local_path
        .as_ref()
        .unwrap()
        .join("session.json");
    std::fs::write(meta, b"broken").unwrap();
    assert!(service.execute(request).is_err());
    assert_eq!(crate::diagnostics::get().decoded, 0);
}

#[test]
fn a_rejected_attachment_retry_does_not_publish_a_new_object() {
    use SessionStorageRequest::*;
    use SessionStorageResponse::*;
    use base64::{Engine, engine::general_purpose::STANDARD};

    let fixtures = backends().into_iter().map(Fixture::new);
    #[cfg(all(unix, feature = "private-conversation"))]
    let fixtures = fixtures.chain([Fixture::with_service(StorageService::conversation())]);
    for f in fixtures {
        let operation_id = uuid::Uuid::new_v4();
        let current = b"attachment originally submitted";
        let another = b"different local attachment submitted after an ambiguous reply";
        let request = |operation_id, bytes: &[u8]| PutBlob {
            lease: f.lease.clone(),
            operation_id,
            data_base64: STANDARD.encode(bytes),
            expected: StorageBlobRef {
                sha256: crate::io::sha256_hex(bytes),
                bytes: bytes.len() as u64,
            },
        };
        let first = request(operation_id, current);
        let accepted = f.service.execute(first.clone()).unwrap();
        let Blob {
            local_path: Some(path),
            ..
        } = &accepted
        else {
            panic!("expected original attachment");
        };
        let ledger = f
            .descriptor
            .local_path
            .as_ref()
            .unwrap()
            .join(".storage-metadata.json");
        let receipt = std::fs::read(&ledger).unwrap();
        let rejected_path = path.with_file_name(crate::io::sha256_hex(another));
        assert!(!rejected_path.exists());
        let err = f
            .service
            .execute(request(operation_id, another))
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "metadata operation id conflicts with earlier content"
        );
        assert_eq!(std::fs::read(path).unwrap(), current);
        assert_eq!(std::fs::read(&ledger).unwrap(), receipt);
        assert!(
            !rejected_path.exists(),
            "the rejected retry published a new attachment"
        );

        // Exact retry is still able to recover the known attachment after a
        // local file loss, without changing the accepted receipt.
        std::fs::remove_file(path).unwrap();
        assert_eq!(f.service.execute(first).unwrap(), accepted);
        assert_eq!(std::fs::read(path).unwrap(), current);
        assert_eq!(std::fs::read(&ledger).unwrap(), receipt);
        assert!(
            matches!(f.service.execute(request(uuid::Uuid::new_v4(), another)).unwrap(),
            Blob { local_path: Some(path), .. } if path == rejected_path)
        );
    }
}
