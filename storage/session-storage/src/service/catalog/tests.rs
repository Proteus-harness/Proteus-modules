//! Exercise catalog persistence and interleave a detached replay with real writes.
use super::*;
use crate::tests::{Fixture, backends, text};

#[test]
fn catalog_and_recency_observe_only_the_selected_backend_wal() {
    use std::{fs, time::Duration};
    for kind in [BackendKind::Jsonl, BackendKind::Sqlite] {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path().canonicalize().unwrap();
        let session_id = Uuid::from_u128(17);
        let dir = workspace
            .join(workspace_dir::encode_workspace_path(&workspace).unwrap())
            .join(identity::short_session_directory_name(session_id));
        fs::create_dir_all(&dir).unwrap();
        identity::ensure_writable_identity(&dir, session_id, None, &workspace, true).unwrap();
        let journal = kind.description_path(&dir);
        let file = fs::File::create(&journal).unwrap();
        let old = UNIX_EPOCH + Duration::from_secs(100_000);
        file.set_modified(old).unwrap();
        let mut sidecar = journal.clone().into_os_string();
        sidecar.push("-wal");
        let before = source_stamp(&dir, kind).unwrap();
        for len in [0, 8] {
            let file = fs::File::create(&sidecar).unwrap();
            file.set_len(len).unwrap();
            let newer = old + Duration::from_secs(10);
            file.set_modified(newer).unwrap();
            drop(file);
            let real_wal = matches!(kind, BackendKind::Sqlite) && len != 0;
            assert_eq!(!source_matches(&dir, kind, &before).unwrap(), real_wal);
            let descriptor = descriptor::open(kind, &dir).unwrap();
            assert_eq!(
                descriptor.updated_at_ms,
                if real_wal { 100_010_000 } else { 100_000_000 }
            );
        }
        fs::remove_file(sidecar).unwrap();
        assert!(source_matches(&dir, kind, &before).unwrap());
    }
}

#[test]
fn metadata_survives_refreshing_the_descriptor_without_reinterpreting_history() {
    use proteus_contracts::{
        contracts::SessionLocator, domain::new_session_id, model_standard::MessageRole,
    };

    let descriptor = StorageSessionDescriptor {
        session: SessionLocator {
            session_id: new_session_id(),
            key: "fixture".into(),
        },
        parent_session_id: None,
        workspace_path: "fixture-root".into(),
        local_path: None,
        record_location: None,
        created_at_ms: 1,
        updated_at_ms: 2,
    };
    let messages = [
        CanonicalMessage::text(MessageRole::Assistant, "fallback"),
        CanonicalMessage::text(MessageRole::User, " \n "),
        CanonicalMessage::text(MessageRole::User, "  Пример  "),
    ];
    let summary = SessionListFacts::from_history(&messages).with_descriptor(descriptor.clone());
    assert_eq!(summary.descriptor, descriptor);
    assert_eq!(summary.message_count, 3);
    assert_eq!(summary.preview.as_deref(), Some("Пример"));

    let current = StorageSessionDescriptor {
        updated_at_ms: 3,
        ..descriptor
    };
    let cached = SessionListFacts::from_cached(&summary).with_descriptor(current.clone());
    assert_eq!(
        cached,
        SessionListFacts::from_history(&messages).with_descriptor(current.clone())
    );

    let empty = SessionListFacts::from_history(&[]).with_descriptor(current);
    assert_eq!(empty.message_count, 0);
    assert_eq!(empty.preview, None);
}

#[test]
fn list_can_be_canceled_while_waiting_for_the_catalog() {
    use std::{
        cell::Cell,
        sync::{
            atomic::{AtomicBool, Ordering},
            mpsc,
        },
        thread,
        time::Duration,
    };

    let fixture = Fixture::new(BackendKind::Jsonl);
    let service = &fixture.service;
    let request = SessionStorageRequest::List {
        config_root: fixture.root.path().to_owned(),
        workspace_path: None,
        audit: false,
    };
    let cancelled = AtomicBool::new(false);
    let (waiting, waiting_rx) = mpsc::channel();
    let (finished, finished_rx) = mpsc::channel();
    let response = thread::scope(|scope| {
        let lock = service.catalog_scan.lock().unwrap();
        let next = request.clone();
        let flag = &cancelled;
        scope.spawn(move || {
            let checks = Cell::new(0);
            let result = service.execute_with_cancellation(next, &|| {
                checks.set(checks.get() + 1);
                if checks.get() == 2 {
                    let _ = waiting.send(());
                }
                flag.load(Ordering::Acquire)
            });
            let _ = finished.send(result);
        });
        let wait = waiting_rx.recv_timeout(Duration::from_secs(2));
        cancelled.store(true, Ordering::Release);
        let response = finished_rx.recv_timeout(Duration::from_secs(2));
        drop(lock);
        wait.expect("list checked cancellation again while the catalog was locked");
        response.expect("canceled list finished while the catalog was locked")
    });
    assert!(response.unwrap_err().to_string().contains("canceled"));
    assert!(service.execute(request).is_ok());
}

#[test]
fn canceled_cold_list_publishes_no_partial_catalog() {
    for kind in backends() {
        let mut fixture = Fixture::new(kind);
        for index in 0..12 {
            fixture.append(vec![text(&format!("saved message {index}"))]);
        }
        let session = &fixture.descriptor.session;
        let dir = fixture.descriptor.local_path.as_ref().unwrap();
        let index = dir.join(".storage-catalog-v1.json");
        if index.exists() {
            std::fs::remove_file(&index).unwrap();
        }
        let service = StorageService::new(kind);
        let list = SessionStorageRequest::List {
            config_root: fixture.root.path().to_owned(),
            workspace_path: None,
            audit: false,
        };
        crate::diagnostics::reset();
        let result = service
            .execute_with_cancellation(list.clone(), &|| crate::diagnostics::get().decoded >= 3);
        assert!(result.unwrap_err().to_string().contains("canceled"));
        assert_eq!(crate::diagnostics::get().decoded, 3);
        assert!(!index.exists());
        {
            let state = service.lock_state().unwrap();
            assert!(state.catalog.get(session).is_none());
            assert!(state.prefixes.get(session).is_none());
        }

        let SessionStorageResponse::Sessions { sessions } = service.execute(list).unwrap() else {
            panic!("expected the complete catalog");
        };
        assert_eq!(sessions.len(), 1);
        assert_eq!(&sessions[0].descriptor.session, session);
        assert_eq!(sessions[0].message_count, 12);
    }
}

#[test]
fn resident_catalog_uses_observed_descriptor_with_the_cached_projection() {
    for kind in backends() {
        let mut f = Fixture::new(kind);
        f.append(vec![text("one verified resident message")]);
        let dir = f.descriptor.local_path.as_ref().unwrap();
        let expected = f.service.catalog_summary(dir, false, &|| false).unwrap();
        let index = dir.join(".storage-catalog-v1.json");
        // There must be no disk hit to mask an accidentally missed resident.
        std::fs::remove_file(&index).unwrap();
        {
            let mut state = f.service.lock_state().unwrap();
            let session = &expected.descriptor.session;
            assert!(Arc::ptr_eq(
                &state.catalog.get(session).unwrap().stamps,
                &state.prefixes.get(session).unwrap().stamps,
            ));
            let cached = state.catalog.get_mut(session).unwrap();
            // Model older descriptor data in the disposable, verified cache.
            // The source journal, locator and source stamps are untouched.
            cached.summary.descriptor.created_at_ms ^= 1;
            cached.summary.descriptor.updated_at_ms ^= 1;
            assert_ne!(cached.summary.descriptor, expected.descriptor);
        }
        crate::diagnostics::reset();
        let hit = f.service.catalog_summary(dir, false, &|| false).unwrap();
        assert_eq!(hit, expected);
        assert_eq!(crate::diagnostics::get().decoded, 0);
        assert!(!index.exists(), "resident hit does not rewrite the index");
    }
}

#[test]
fn warm_writer_reuses_stamp_storage_without_accepting_changed_metadata() {
    for kind in backends() {
        let mut f = Fixture::new(kind);
        f.append(vec![text("ordinary first record")]);
        let dir = f.descriptor.local_path.clone().unwrap();
        let observe = |fixture: &Fixture| {
            let state = fixture.service.lock_state().unwrap();
            let head = state.writers[&fixture.lease.session]
                .journal_head()
                .unwrap();
            assert!(*head.stamps == source_stamp(&dir, kind).unwrap());
            (head.stamps.as_ptr(), head.extent)
        };
        let (allocation, first_extent) = observe(&f);
        f.append(vec![text("ordinary second record")]);
        let (next_allocation, second_extent) = observe(&f);
        assert_eq!(next_allocation, allocation);
        assert!(second_extent > first_extent);

        // Change only the synthetic session marker's mtime, not its content
        // or any journal/WAL bytes. A stale head must still be discarded.
        let marker = std::fs::OpenOptions::new()
            .write(true)
            .open(dir.join("session.json"))
            .unwrap();
        let before = marker.metadata().unwrap().modified().unwrap();
        marker
            .set_modified(before - std::time::Duration::from_secs(3600))
            .unwrap();
        assert_ne!(marker.metadata().unwrap().modified().unwrap(), before);
        drop(marker);
        f.append(vec![text("ordinary third record")]);
        let state = f.service.lock_state().unwrap();
        assert!(state.writers[&f.lease.session].journal_head().is_none());
    }
}

fn pending(f: &Fixture) -> (PathBuf, DetachedCatalog) {
    let dir = f.descriptor.local_path.clone().unwrap();
    let descriptor = descriptor::open(f.service.kind, &dir).unwrap();
    let source = CatalogRead {
        descriptor,
        stamps: Arc::new(source_stamp(&dir, f.service.kind).unwrap()),
    };
    let blobs = durable::blob_stamps(&dir).unwrap();
    let projection = source.replay(f.service.kind, &dir, Some(&blobs), &|| false);
    assert!(projection.is_ok());
    (
        dir,
        DetachedCatalog {
            source,
            blobs,
            projection,
        },
    )
}

#[test]
fn inventory_keeps_relative_paths_for_siblings_and_nested_entries() {
    use durable::{blob_stamp_digest, blob_stamps};
    use std::collections::BTreeMap;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("blobs");
    let files = [
        ("short", b"x".as_slice()),
        ("longer Ω name", b"xyz".as_slice()),
        ("nested/coincident", b"abc".as_slice()),
        ("nested/deeper/coincident", b"abcde".as_slice()),
    ];
    let folders = ["nested", "nested/deeper"];
    for folder in folders {
        std::fs::create_dir_all(root.join(folder)).unwrap();
    }
    for (file, bytes) in files {
        std::fs::write(root.join(file), bytes).unwrap();
    }
    let expected: BTreeMap<_, _> = folders
        .into_iter()
        .chain(files.map(|(file, _)| file))
        .map(|relative| {
            let path = PathBuf::from(relative);
            let metadata = std::fs::symlink_metadata(root.join(&path)).unwrap();
            (path, file_stamp(&metadata).unwrap())
        })
        .collect();
    for location in [
        dir.path().to_path_buf(),
        dir.path().join(""),
        dir.path().join(".").join(""),
    ] {
        let observed = blob_stamps(&location).unwrap();
        assert!(observed == expected);
        assert_eq!(blob_stamp_digest(&observed), blob_stamp_digest(&expected));
    }
}

#[cfg(unix)]
#[test]
fn inventory_rejects_child_symlinks_without_following_either_target() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("blobs");
    let nested = root.join("nested");
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::write(root.join("target"), b"file").unwrap();
    assert!(durable::blob_stamps(dir.path()).is_some());
    for target in [root.join("target"), nested] {
        let link = root.join("link");
        symlink(target, &link).unwrap();
        assert!(durable::blob_stamps(dir.path()).is_none());
        std::fs::remove_file(link).unwrap();
        assert!(durable::blob_stamps(dir.path()).is_some());
    }
}

#[test]
fn intervening_commit_revalidates_before_publishing_a_cold_catalog() {
    for kind in backends() {
        let mut f = Fixture::new(kind);
        f.append(vec![text("old")]);
        let (dir, read) = pending(&f);
        let (facts, prefix) = read.projection.as_ref().unwrap();
        assert_eq!(facts.message_count, 1);
        assert!(Arc::ptr_eq(&prefix.stamps, &read.source.stamps));
        f.append(vec![text("new")]);
        let current = f
            .service
            .finish_catalog(&dir, read, false, &|| false)
            .unwrap();
        assert_eq!(current.message_count, 2);
        let cold = StorageService::new(kind);
        crate::diagnostics::reset();
        assert_eq!(
            cold.catalog_summary(&dir, false, &|| false).unwrap(),
            current
        );
        assert_eq!(crate::diagnostics::get().decoded, 0);
    }
}

#[test]
fn retired_replay_cannot_publish_into_a_recreated_session() {
    for kind in backends() {
        let mut f = Fixture::new(kind);
        f.append(vec![text("retired")]);
        let (dir, read) = pending(&f);
        f.service
            .execute(SessionStorageRequest::Delete {
                lease: f.lease.clone(),
                operation_id: Uuid::new_v4(),
            })
            .unwrap();
        assert!(!dir.exists());
        let SessionStorageResponse::Session { descriptor } = f
            .service
            .execute(SessionStorageRequest::Create {
                config_root: f.root.path().into(),
                workspace_path: f.descriptor.workspace_path.clone(),
                session_id: f.descriptor.session.session_id,
                parent_session_id: None,
            })
            .unwrap()
        else {
            panic!("expected session")
        };
        assert_ne!(descriptor.session, read.source.descriptor.session);
        f.service
            .execute(SessionStorageRequest::AcquireWriter {
                session: descriptor.session,
            })
            .unwrap();
        let index = dir.join(".storage-catalog-v1.json");
        let before = std::fs::read(&index).ok();
        assert!(
            f.service
                .finish_catalog(&dir, read, false, &|| false)
                .is_err()
        );
        assert_eq!(before, std::fs::read(&index).ok());
        assert_eq!(
            f.service
                .catalog_summary(&dir, true, &|| false)
                .unwrap()
                .message_count,
            0
        );
    }
}

#[test]
fn audit_still_publishes_only_the_verified_prefix() {
    for kind in backends() {
        let mut fixture = Fixture::new(kind);
        fixture.append(vec![text("audit fixture")]);
        let dir = fixture.descriptor.local_path.as_deref().unwrap();
        let index = dir.join(".storage-catalog-v1.json");
        let before = std::fs::read(&index).ok();
        let service = StorageService::new(kind);
        let summary = service.catalog_summary(dir, true, &|| false).unwrap();
        let state = service.lock_state().unwrap();
        assert_eq!(summary.message_count, 1);
        assert!(state.catalog.is_empty());
        assert_eq!(
            state.prefixes[&summary.descriptor.session]
                .revision
                .session_seq,
            1
        );
        assert_eq!(std::fs::read(index).ok(), before);
    }
}

#[test]
fn refreshing_a_full_catalog_preserves_other_residents_and_renews_eviction_order() {
    let fixture = Fixture::new(BackendKind::Jsonl);
    let (dir, read) = pending(&fixture);
    let service = StorageService::new(BackendKind::Jsonl);
    let mut state = service.lock_state().unwrap();
    let summary = read.source.publish(
        &mut state,
        &dir,
        Some(read.blobs),
        read.projection.unwrap(),
        true,
    );
    let prefix = state.prefixes.remove(&summary.descriptor.session).unwrap();
    assert!(state.prefixes.is_empty());
    let key = |i: usize| SessionLocator {
        key: format!("resident-{i}"),
        ..summary.descriptor.session.clone()
    };
    let remember = |state: &mut State, i, seq| {
        let mut summary = summary.clone();
        summary.descriptor.session = key(i);
        summary.message_count = seq;
        let mut prefix = prefix.clone();
        prefix.revision.session_seq = seq as u64;
        state.remember_prefix(&summary.descriptor.session, prefix);
        state.remember_summary(Arc::new([None, None, None]), summary);
    };
    for i in 0..MAX_CATALOG_ENTRIES {
        remember(&mut state, i, 0);
    }
    let first_key_buffer = state.prefixes.front().unwrap().0.key.as_ptr();
    remember(&mut state, 0, 1);
    remember(&mut state, 0, 2);
    assert_eq!(
        state.prefixes.back().unwrap().0.key.as_ptr(),
        first_key_buffer,
        "refresh preserves the resident queue key's allocation"
    );
    assert_eq!(
        (state.catalog.len(), state.prefixes.len()),
        (MAX_CATALOG_ENTRIES, MAX_CATALOG_ENTRIES),
        "a refresh must not evict any other resident"
    );
    assert_eq!(state.catalog[&key(0)].summary.message_count, 2);
    assert_eq!(state.prefixes[&key(0)].revision.session_seq, 2);

    remember(&mut state, MAX_CATALOG_ENTRIES, 3);
    let expected: Vec<_> = (2..MAX_CATALOG_ENTRIES)
        .chain([0, MAX_CATALOG_ENTRIES])
        .map(key)
        .collect();
    assert!(state.catalog.keys().eq(&expected));
    assert!(state.prefixes.keys().eq(&expected));
    assert!(!state.catalog.contains_key(&key(1)));
    assert!(!state.prefixes.contains_key(&key(1)));
    assert_eq!(
        (state.catalog.len(), state.prefixes.len()),
        (MAX_CATALOG_ENTRIES, MAX_CATALOG_ENTRIES)
    );
}

#[test]
fn sidecar_load_checks_the_canonical_data_not_its_wire_spelling() {
    use serde_json::{Value, json};

    for kind in backends() {
        let mut f = Fixture::new(kind);
        f.append(vec![text("quote \"; slash \\; unicode: café 🦀")]);
        let dir = f.descriptor.local_path.as_ref().unwrap();
        let blobs = dir.join("blobs");
        std::fs::create_dir_all(&blobs).unwrap();
        for i in 0..16 {
            std::fs::write(blobs.join(format!("inventory-{i}")), b"fixture").unwrap();
        }
        let expected = StorageService::new(kind)
            .catalog_summary(dir, false, &|| false)
            .unwrap();
        let descriptor = descriptor::open(kind, dir).unwrap();
        let stamps = source_stamp(dir, kind).unwrap();
        let index = dir.join(".storage-catalog-v1.json");
        let canonical = std::fs::read(&index).unwrap();
        let (_, prefix) = durable::load(kind, dir, &descriptor, &stamps).unwrap();
        let assert_hit = || {
            let (summary, actual) = durable::load(kind, dir, &descriptor, &stamps).unwrap();
            assert_eq!(summary, expected);
            assert_eq!(actual.revision, prefix.revision);
            assert_eq!(actual.hint.extent, prefix.hint.extent);
            assert_eq!(actual.hint.fingerprint, prefix.hint.fingerprint);
            assert_eq!(actual.blob_digest, prefix.blob_digest);
        };

        let envelope: Value = serde_json::from_slice(&canonical).unwrap();
        let checksum = envelope["checksum"].as_str().unwrap();
        let data = &envelope["data"];
        let pretty = serde_json::to_string_pretty(data)
            .unwrap()
            .replace('é', r"\u00e9");
        assert!(pretty.contains(r"\u00e9"));
        let reordered = format!("{{\n  \"data\": {pretty},\n  \"checksum\": \"{checksum}\"\n}}\n");
        std::fs::write(&index, reordered).unwrap();
        assert_hit();

        // Serde also accepts positional struct representations. On this input
        // the canonical object form is larger than the entire sidecar on disk.
        let mut blobs = data["blobs"].clone();
        for stamp in blobs.as_object_mut().unwrap().values_mut() {
            *stamp = json!([
                stamp["len"],
                stamp["modified"],
                stamp["device"],
                stamp["inode"],
                stamp["changed"]
            ]);
        }
        let positional = json!([
            checksum,
            [
                data["summary"],
                data["stamps"],
                blobs,
                data["revision"],
                data["extent"],
                data["fingerprint"]
            ]
        ]);
        let compact = serde_json::to_vec(&positional).unwrap();
        assert!(compact.len() + 87 < canonical.len());
        std::fs::write(&index, &compact).unwrap();
        assert_hit();

        // Keep the checksum but change a typed field. A miss must not be
        // concealed by the ordinary List path's replay-and-rewrite fallback.
        let mut changed = envelope;
        changed["data"]["summary"]["preview"] = json!("different");
        std::fs::write(&index, serde_json::to_vec(&changed).unwrap()).unwrap();
        assert!(durable::load(kind, dir, &descriptor, &stamps).is_none());
    }
}

#[test]
fn sidecar_load_limit_still_covers_the_original_wire_bytes() {
    for kind in backends() {
        let mut f = Fixture::new(kind);
        f.append(vec![text("bounded input")]);
        let dir = f.descriptor.local_path.as_ref().unwrap();
        let expected = StorageService::new(kind)
            .catalog_summary(dir, false, &|| false)
            .unwrap();
        let descriptor = descriptor::open(kind, dir).unwrap();
        let stamps = source_stamp(dir, kind).unwrap();
        let index = dir.join(".storage-catalog-v1.json");
        let mut bytes = std::fs::read(&index).unwrap();
        let limit = 4 * 1024 * 1024;
        assert!(bytes.len() < limit);
        bytes.resize(limit, b' ');
        std::fs::write(&index, &bytes).unwrap();
        assert_eq!(
            durable::load(kind, dir, &descriptor, &stamps).unwrap().0,
            expected
        );
        bytes.push(b' ');
        std::fs::write(&index, &bytes).unwrap();
        assert!(durable::load(kind, dir, &descriptor, &stamps).is_none());
    }
}

#[test]
fn blob_only_change_replays_the_candidate_once_before_catalog_publication() {
    for kind in backends() {
        let mut f = Fixture::new(kind);
        f.append(vec![text("ordinary retained message")]);
        let dir = f.descriptor.local_path.as_ref().unwrap();
        let blobs = dir.join("blobs");
        std::fs::create_dir_all(&blobs).unwrap();
        let present = blobs.join("existing");
        std::fs::write(&present, b"old").unwrap();
        let (dir, read) = pending(&f);
        let journal = f.descriptor.record_location.as_ref().unwrap();
        let bytes = std::fs::read(journal).unwrap();

        std::fs::write(&present, b"updated fixture").unwrap();
        std::fs::write(blobs.join("new"), b"new").unwrap();
        crate::diagnostics::reset();
        let result = f
            .service
            .finish_catalog(&dir, read, false, &|| false)
            .unwrap();
        assert_eq!(result.message_count, 1);
        assert_eq!(crate::diagnostics::get().decoded, 1);
        assert_eq!(std::fs::read(journal).unwrap(), bytes);
        let restarted = StorageService::new(kind);
        crate::diagnostics::reset();
        assert_eq!(
            restarted.catalog_summary(&dir, false, &|| false).unwrap(),
            result
        );
        assert_eq!(crate::diagnostics::get().decoded, 0);
    }
}
