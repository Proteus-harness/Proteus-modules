use super::{migrated_owner::append, *};
use proteus_contracts::{
    domain::{ImageRef, SessionId},
    model_standard::ContentPart,
};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Output,
};

/// Two real 1x1 PNGs (black and white). Paths are exercised by opening the
/// files, just as a model adapter does, in addition to both blob RPCs.
const BLACK: (&str, &str) = (
    "eaa4a94ea300e0d2c775968cbe42f0b5b51ceafdeb73d64e9efddf6d4e880865",
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAAAAAA6fptVAAAACklEQVR4nGNgAAAAAgABSK+kcQAAAABJRU5ErkJggg==",
);
const WHITE: (&str, &str) = (
    "d44c0303173ecdb8ba72a7ab688f020583b31865537e2f9ab57e56aeec687807",
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAAAAAA6fptVAAAACklEQVR4nGP4DwABAQEAsTj2FAAAAABJRU5ErkJggg==",
);

fn run(command: &str, source: &Path, id: SessionId) -> Output {
    Command::new(env!("CARGO_BIN_EXE_proteus-session-storage-module"))
        .arg(command)
        .arg(source)
        .arg(id.to_string())
        .env_remove(proteus_contracts::record_store::INTERNAL_WORKER_ENV)
        .output()
        .unwrap()
}

fn revision(output: Output) -> StorageRevision {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn create(client: &mut Client, root: &Path, workspace: &Path) -> StorageSessionDescriptor {
    let SessionStorageResponse::Session { descriptor } =
        client.execute(SessionStorageRequest::Create {
            config_root: root.into(),
            workspace_path: workspace.into(),
            session_id: new_session_id(),
            parent_session_id: Some(new_session_id()),
        })
    else {
        panic!("reservation")
    };
    descriptor
}

fn open(client: &mut Client, path: &Path) -> StorageSessionDescriptor {
    let SessionStorageResponse::Session { descriptor } =
        client.execute(SessionStorageRequest::Open { path: path.into() })
    else {
        panic!("open")
    };
    descriptor
}

fn acquire(client: &mut Client, session: &SessionLocator) -> (StorageWriterLease, StorageRevision) {
    let SessionStorageResponse::Writer { lease, revision } =
        client.execute(SessionStorageRequest::AcquireWriter {
            session: session.clone(),
        })
    else {
        panic!("writer")
    };
    (lease, revision)
}

fn put_png(
    client: &mut Client,
    lease: &StorageWriterLease,
    (sha, data): (&str, &str),
) -> CanonicalMessage {
    let SessionStorageResponse::Blob {
        local_path: Some(path),
        ..
    } = client.execute(SessionStorageRequest::PutBlob {
        lease: lease.clone(),
        operation_id: new_record_id(),
        data_base64: data.to_owned(),
        expected: StorageBlobRef {
            sha256: sha.to_owned(),
            bytes: 67,
        },
    })
    else {
        panic!("PNG upload")
    };
    CanonicalMessage::new(
        MessageRole::User,
        vec![ContentPart::Image {
            image: ImageRef {
                id: sha.into(),
                name: "sample.png".into(),
                mime_type: "image/png".into(),
                path,
            },
        }],
    )
}

fn assert_png(
    client: &mut Client,
    session: &SessionLocator,
    owner: &Path,
    image: &ImageRef,
    (sha, data): (&str, &str),
) {
    assert_eq!(image.id, sha);
    assert_eq!(image.path, owner.join("images").join(sha));
    assert_eq!(&fs::read(&image.path).unwrap()[..8], b"\x89PNG\r\n\x1a\n");
    let blob = StorageBlobRef {
        sha256: sha.into(),
        bytes: 67,
    };
    for request in [
        SessionStorageRequest::ReadBlob {
            session: session.clone(),
            blob: blob.clone(),
        },
        SessionStorageRequest::ReadBlobByHash {
            session: session.clone(),
            sha256: sha.into(),
            max_bytes: 67,
        },
    ] {
        assert_eq!(
            client.execute(request),
            SessionStorageResponse::BlobData {
                blob: blob.clone(),
                data_base64: data.into(),
            }
        );
    }
}

fn commit(client: &mut Client, commit: StorageCommit) -> StorageCommitAck {
    let SessionStorageResponse::Committed { ack } =
        client.execute(SessionStorageRequest::Commit { commit })
    else {
        panic!("commit")
    };
    ack
}

fn resume(client: &mut Client, lease: &StorageWriterLease) -> StorageConversation {
    let SessionStorageResponse::Resumed { state } = client.execute(SessionStorageRequest::Resume {
        lease: lease.clone(),
    }) else {
        panic!("resume")
    };
    state.conversation
}

struct Migrated {
    _config: tempfile::TempDir,
    _workspace: tempfile::TempDir,
    dir: PathBuf,
    journal: PathBuf,
    old: SessionLocator,
    first: StorageCommit,
}

impl Migrated {
    fn new(module: &str) -> Self {
        let config = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let mut client = Client::legacy(module);
        let descriptor = create(&mut client, config.path(), workspace.path());
        let old = descriptor.session;
        let dir = descriptor.local_path.unwrap();
        let journal = descriptor.record_location.unwrap();
        let (lease, start) = acquire(&mut client, &old);
        let message = put_png(&mut client, &lease, BLACK);
        let first = append(lease.clone(), start, message);
        let ack = commit(&mut client, first.clone());
        client.execute(SessionStorageRequest::ReleaseWriter { lease });
        client.kill();
        let before = fs::read(&journal).unwrap();
        assert_eq!(
            revision(run("--activate-conversation", &dir, old.session_id)),
            ack.revision
        );
        assert_eq!(fs::read(&journal).unwrap(), before);
        fs::rename(dir.join("images"), dir.join("donor-offline")).unwrap();
        Self {
            _config: config,
            _workspace: workspace,
            dir,
            journal,
            old,
            first,
        }
    }
}

#[test]
fn conversation_serves_and_appends_images_without_a_donor_store() {
    for module in ["jsonl", "sqlite"] {
        let f = Migrated::new(module);
        let before = fs::read(&f.journal).unwrap();
        let root = f.dir.join(".conversation");
        let mut client = Client::new(module);
        let session = open(&mut client, &f.dir).session;
        let (lease, previous) = acquire(&mut client, &session);
        let state = resume(&mut client, &lease);
        let black = state.messages[0].image_refs().next().unwrap();
        assert_png(&mut client, &session, &root, black, BLACK);

        // A retry carrying the old local path still names the same object.
        let mut retry = f.first.clone();
        retry.lease = lease.clone();
        assert_eq!(commit(&mut client, retry).revision, previous);
        let white = put_png(&mut client, &lease, WHITE);
        assert_png(
            &mut client,
            &session,
            &root,
            white.image_refs().next().unwrap(),
            WHITE,
        );
        let mut next = append(lease.clone(), previous, white);
        let JournalEntry::HistoryMutated(delta) = &mut next.entry else {
            unreachable!()
        };
        delta.mutation = HistoryMutationKind::Replace;
        delta.messages.insert(0, state.messages[0].clone());
        let ack = commit(&mut client, next);
        client.kill();

        let mut cold = Client::new(module);
        let SessionStorageResponse::Snapshot { snapshot } =
            cold.execute(SessionStorageRequest::OpenSnapshot {
                session: session.clone(),
            })
        else {
            panic!("cold snapshot")
        };
        let SessionStorageResponse::Conversation { conversation } =
            cold.execute(SessionStorageRequest::ReadConversation {
                snapshot,
                point: StorageHistoryPoint::Current,
            })
        else {
            panic!("cold history")
        };
        assert_eq!(conversation.revision, ack.revision);
        assert_eq!(conversation.messages.len(), 2);
        for (message, png) in conversation.messages.iter().zip([BLACK, WHITE]) {
            assert_png(
                &mut cold,
                &session,
                &root,
                message.image_refs().next().unwrap(),
                png,
            );
        }
        assert!(!f.dir.join("images").exists());
        assert_eq!(fs::read(&f.journal).unwrap(), before);
        assert_eq!(
            revision(run("--activate-conversation", &f.dir, f.old.session_id)),
            previous
        );
    }
}

#[test]
fn interrupted_preparation_is_retryable_but_never_moves_the_active_owner() {
    for module in ["jsonl", "sqlite"] {
        let config = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let mut client = Client::legacy(module);
        let descriptor = create(&mut client, config.path(), workspace.path());
        let path = descriptor.local_path.unwrap();
        let id = descriptor.session.session_id;
        let (lease, start) = acquire(&mut client, &descriptor.session);
        let png = put_png(&mut client, &lease, BLACK);
        let ack = commit(&mut client, append(lease.clone(), start, png));
        let receiver = path.join(".conversation");
        fs::create_dir(&receiver).unwrap();
        let partial = receiver.join("legacy-history.sqlite");
        fs::write(&partial, b"interrupted").unwrap();
        let activate = |id| run("--activate-conversation", &path, id);
        assert!(!activate(id).status.success(), "live writer was bypassed");
        client.execute(SessionStorageRequest::ReleaseWriter { lease });
        client.kill();
        assert!(!activate(new_session_id()).status.success());
        assert_eq!(fs::read(&partial).unwrap(), b"interrupted");

        // Fail a real copy, restore the one broken donor object and retry.
        let source = path.join("images").join(BLACK.0);
        let bytes = fs::read(&source).unwrap();
        fs::write(&source, b"bad digest").unwrap();
        assert!(!activate(id).status.success());
        assert!(!receiver.exists());
        let saved = fs::read_dir(&path)
            .unwrap()
            .filter_map(|e| e.ok())
            .find(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".conversation-incomplete-")
            })
            .unwrap()
            .path();
        assert_eq!(
            fs::read(saved.join("legacy-history.sqlite")).unwrap(),
            b"interrupted"
        );
        fs::write(&source, bytes).unwrap();
        assert_eq!(revision(activate(id)), ack.revision);

        let receipt = receiver.join("prepared-conversation.json");
        let backup = path.join("receipt.offline");
        let stage = fs::read(&partial).unwrap();
        fs::rename(&receipt, &backup).unwrap();
        assert!(
            !activate(id).status.success(),
            "active receiver was replaced"
        );
        assert_eq!(fs::read(&partial).unwrap(), stage);
        fs::rename(&backup, &receipt).unwrap();
        assert_eq!(revision(activate(id)), ack.revision);
        let mut cold = Client::new(module);
        let live = open(&mut cold, &path).session;
        assert_eq!(acquire(&mut cold, &live).1, ack.revision);
    }
}

fn rollback(f: &Migrated) -> Output {
    run("--rollback-conversation", &f.dir, f.old.session_id)
}

fn assert_retired(client: &mut Client, session: SessionLocator) {
    client.send(&SessionStorageRequest::AcquireWriter { session });
    assert!(
        client.receive().get("error").is_some(),
        "retired locator admitted"
    );
}

fn ledger(dir: &Path) -> PathBuf {
    dir.parent().unwrap().join(format!(
        ".{}.storage-control.json",
        dir.file_name().unwrap().to_str().unwrap()
    ))
}

#[test]
fn missing_owner_ledger_does_not_reopen_a_donor_or_start_an_empty_journal() {
    for module in ["jsonl", "sqlite"] {
        for migrated in [false, true] {
            let config = tempfile::tempdir().unwrap();
            let workspace = tempfile::tempdir().unwrap();
            let mut creator = if migrated {
                Client::legacy(module)
            } else {
                Client::new(module)
            };
            let initial = create(&mut creator, config.path(), workspace.path());
            let dir = initial.local_path.unwrap();
            let id = initial.session.session_id;
            let (lease, start) = acquire(&mut creator, &initial.session);
            let first = commit(
                &mut creator,
                append(
                    lease,
                    start,
                    CanonicalMessage::text(MessageRole::User, "first"),
                ),
            );
            creator.kill();
            if migrated {
                // Pre-ledger legacy sessions must still support explicit transfer.
                fs::remove_file(ledger(&dir)).unwrap();
                assert_eq!(
                    revision(run("--activate-conversation", &dir, id)),
                    first.revision
                );
            }
            let mut live = Client::new(module);
            let session = open(&mut live, &dir).session;
            let (lease, start) = acquire(&mut live, &session);
            let latest = commit(
                &mut live,
                append(
                    lease,
                    start,
                    CanonicalMessage::text(MessageRole::User, "latest"),
                ),
            );
            live.kill();
            let original = fs::read(ledger(&dir)).unwrap();
            let donor = dir.join(format!("journal.{module}"));
            let before = fs::read(&donor).ok();
            fs::remove_file(ledger(&dir)).unwrap();
            for mut worker in [Client::new(module), Client::legacy(module)] {
                for request in [
                    SessionStorageRequest::Open { path: dir.clone() },
                    SessionStorageRequest::AcquireWriter {
                        session: session.clone(),
                    },
                    SessionStorageRequest::OpenSnapshot {
                        session: session.clone(),
                    },
                ] {
                    worker.send(&request);
                    assert!(worker.receive().get("error").is_some());
                }
            }
            assert!(!ledger(&dir).exists());
            assert_eq!(fs::read(&donor).ok(), before);
            fs::write(ledger(&dir), original).unwrap();
            let mut cold = Client::new(module);
            assert_eq!(acquire(&mut cold, &session).1, latest.revision);
        }
    }
}

#[test]
fn ordinary_conversation_preview_stops_at_resets_and_oversized_rows() {
    for module in ["jsonl", "sqlite"] {
        let config = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let mut client = Client::new(module);
        let descriptor = create(&mut client, config.path(), workspace.path());
        let session = descriptor.session;
        let (lease, start) = acquire(&mut client, &session);
        let original = commit(
            &mut client,
            append(
                lease.clone(),
                start,
                CanonicalMessage::text(MessageRole::User, "before reset"),
            ),
        );
        let image = put_png(&mut client, &lease, WHITE);
        let mut replacement = append(lease.clone(), original.revision, image);
        let JournalEntry::HistoryMutated(change) = &mut replacement.entry else {
            unreachable!()
        };
        change.mutation = HistoryMutationKind::Replace;
        let reset = commit(&mut client, replacement);
        let latest = commit(
            &mut client,
            append(
                lease.clone(),
                reset.revision,
                CanonicalMessage::text(MessageRole::User, "after reset"),
            ),
        );
        let (mut reader, _) =
            Client::with_features(module, &[SESSION_STORAGE_DISPLAY_TAIL_FEATURE]);
        let request = SessionStorageRequest::ReadDisplayTail {
            session,
            source: None,
        };
        let preview = reader.execute(request.clone());
        request.validate_response(&preview).unwrap();
        assert_eq!(
            preview,
            SessionStorageResponse::DisplayTail {
                records: vec![reset.record, latest.record],
                source_matches: false,
            }
        );
        let big = CanonicalMessage::text(MessageRole::User, "x".repeat(512 * 1024));
        commit(&mut client, append(lease, latest.revision, big));
        assert_eq!(
            reader.execute(request),
            SessionStorageResponse::DisplayTail {
                records: vec![],
                source_matches: false,
            }
        );
    }
}

#[test]
fn rollback_preserves_both_image_generations_and_all_confirmed_operations() {
    for module in ["jsonl", "sqlite"] {
        let f = Migrated::new(module);
        let mut active = Client::new(module);
        let descriptor = open(&mut active, &f.dir);
        let current = descriptor.session;
        let (lease, start) = acquire(&mut active, &current);
        let prior = resume(&mut active, &lease);
        let white = put_png(&mut active, &lease, WHITE);
        let mut second = append(lease.clone(), start, white);
        let JournalEntry::HistoryMutated(row) = &mut second.entry else {
            unreachable!()
        };
        row.mutation = HistoryMutationKind::Replace;
        row.messages.insert(0, prior.messages[0].clone());
        let ack = commit(&mut active, second.clone());
        let previous_owner = fs::read(ledger(&f.dir)).unwrap();
        active.execute(SessionStorageRequest::HibernateWriter {
            lease: lease.clone(),
        });
        assert!(
            !rollback(&f).status.success(),
            "hibernating writer still owns its slot"
        );
        active.kill();
        assert!(
            !run("--rollback-conversation", &f.dir, new_session_id())
                .status
                .success()
        );
        assert_eq!(fs::read(ledger(&f.dir)).unwrap(), previous_owner);
        assert!(!f.dir.join("images").exists());

        assert_eq!(revision(rollback(&f)), ack.revision);
        let receipt = fs::read(ledger(&f.dir)).unwrap();
        assert_eq!(revision(rollback(&f)), ack.revision);
        assert_eq!(fs::read(ledger(&f.dir)).unwrap(), receipt);
        let mut cold = Client::new(module);
        let restored = open(&mut cold, &f.dir);
        assert_eq!(restored.session.session_id, current.session_id);
        assert_eq!(restored.record_location.as_ref().unwrap(), &f.journal);
        assert_eq!(restored.parent_session_id, descriptor.parent_session_id);
        assert_retired(&mut cold, current);
        assert_retired(&mut cold, f.old.clone());
        let (new_lease, head) = acquire(&mut cold, &restored.session);
        assert_ne!(new_lease.generation, lease.generation);
        assert_eq!(head, ack.revision);
        let state = resume(&mut cold, &new_lease);
        assert_eq!(state.messages.len(), 2);
        for (msg, png) in state.messages.iter().zip([BLACK, WHITE]) {
            assert_png(
                &mut cold,
                &restored.session,
                &f.dir,
                msg.image_refs().next().unwrap(),
                png,
            );
        }
        second.lease = new_lease.clone();
        let recovered = commit(&mut cold, second.clone());
        assert_eq!(recovered.operation_id, ack.operation_id);
        assert_eq!(recovered.revision, head);
        assert_eq!(recovered.record.timestamp_ms, ack.record.timestamp_ms);
        assert_eq!(recovered.record.thread_id, ack.record.thread_id);
        assert_eq!(
            cold.execute(SessionStorageRequest::CommitStatus {
                session: restored.session.clone(),
                operation_id: second.operation_id,
            }),
            SessionStorageResponse::CommitStatus {
                ack: Some(recovered)
            }
        );
        let third = commit(
            &mut cold,
            append(
                new_lease.clone(),
                head,
                CanonicalMessage::text(MessageRole::User, "after rollback"),
            ),
        );
        cold.execute(SessionStorageRequest::ReleaseWriter { lease: new_lease });
        cold.kill();
        assert_eq!(
            revision(rollback(&f)),
            head,
            "retry must not roll back newer writes"
        );
        assert_eq!(
            revision(run("--activate-conversation", &f.dir, f.old.session_id)),
            third.revision
        );
        assert!(
            fs::read_dir(&f.dir)
                .unwrap()
                .filter_map(|entry| entry.ok())
                .any(|entry| {
                    entry
                        .file_name()
                        .to_string_lossy()
                        .starts_with(".conversation-retired-")
                })
        );
        let mut again = Client::new(module);
        let second_owner = open(&mut again, &f.dir).session;
        assert_retired(&mut again, restored.session);
        let (lease, revision) = acquire(&mut again, &second_owner);
        assert_eq!(revision, third.revision);
        assert_eq!(resume(&mut again, &lease).messages.len(), 3);
    }
}

#[test]
fn rollback_after_lost_publication_reuses_only_an_exact_prefix() {
    for module in ["jsonl", "sqlite"] {
        let f = Migrated::new(module);
        let mut current = Client::new(module);
        let session = open(&mut current, &f.dir).session;
        let (lease, start) = acquire(&mut current, &session);
        let first = commit(
            &mut current,
            append(lease, start, CanonicalMessage::text(MessageRole::User, "a")),
        );
        current.kill();
        let before = fs::read(ledger(&f.dir)).unwrap();
        assert_eq!(revision(rollback(&f)), first.revision);

        // Restore only the synthetic pre-publication ledger. This is exactly
        // the durable state after writing the receipt but before Control rename.
        fs::write(ledger(&f.dir), before).unwrap();
        let mut continued = Client::new(module);
        let (lease, head) = acquire(&mut continued, &session);
        assert_eq!(head, first.revision);
        let latest = commit(
            &mut continued,
            append(lease, head, CanonicalMessage::text(MessageRole::User, "b")),
        );
        continued.kill();
        assert_eq!(revision(rollback(&f)), latest.revision);
        let mut cold = Client::new(module);
        let restored = open(&mut cold, &f.dir).session;
        let (lease, head) = acquire(&mut cold, &restored);
        assert_eq!(head, latest.revision);
        let state = resume(&mut cold, &lease);
        assert_eq!(state.messages.len(), 3);
        assert_eq!(state.messages[1].display_text(), "a");
        assert_eq!(state.messages[2].display_text(), "b");
    }
}

#[test]
fn corrupted_or_conflicting_rollback_targets_do_not_replace_the_owner() {
    for module in ["jsonl", "sqlite"] {
        let f = Migrated::new(module);
        let mut client = Client::new(module);
        let current = open(&mut client, &f.dir).session;
        let (lease, start) = acquire(&mut client, &current);
        let latest = commit(
            &mut client,
            append(
                lease,
                start,
                CanonicalMessage::text(MessageRole::User, "active"),
            ),
        );
        client.kill();
        let before = fs::read(ledger(&f.dir)).unwrap();
        let journal = fs::read(&f.journal).unwrap();
        let image = f.dir.join(".conversation").join("images").join(BLACK.0);
        let bytes = fs::read(&image).unwrap();
        fs::write(&image, b"corrupt").unwrap();
        assert!(!rollback(&f).status.success());
        assert_eq!(fs::read(ledger(&f.dir)).unwrap(), before);
        assert_eq!(fs::read(&f.journal).unwrap(), journal);
        fs::write(&image, &bytes).unwrap();
        fs::create_dir(f.dir.join("images")).unwrap();
        let conflicting = f.dir.join("images").join(BLACK.0);
        fs::write(&conflicting, b"collision").unwrap();
        assert!(!rollback(&f).status.success());
        assert_eq!(fs::read(&conflicting).unwrap(), b"collision");
        assert_eq!(fs::read(ledger(&f.dir)).unwrap(), before);
        fs::remove_file(&conflicting).unwrap();
        fs::write(
            &f.journal,
            b"damaged donor
",
        )
        .unwrap();
        assert!(!rollback(&f).status.success());
        assert_eq!(fs::read(ledger(&f.dir)).unwrap(), before);
        assert_eq!(
            fs::read(&f.journal).unwrap(),
            b"damaged donor
"
        );
        let mut current_client = Client::new(module);
        let (lease, head) = acquire(&mut current_client, &current);
        assert_eq!(head, latest.revision);
        assert_eq!(resume(&mut current_client, &lease).messages.len(), 2);
    }
}

fn explicitly_enabled(module: &str) -> Client {
    Client::configured(module, &[], json!({"new_conversations": true})).0
}

#[test]
fn checkpoint_time_never_reorders_conversations_after_restart() {
    for module in ["jsonl", "sqlite"] {
        let config = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let mut writer = Client::new(module);
        let chat = create(&mut writer, config.path(), workspace.path());
        let (lease, start) = acquire(&mut writer, &chat.session);
        let dir = chat.local_path.unwrap();
        commit(
            &mut writer,
            append(
                lease.clone(),
                start,
                CanonicalMessage::text(MessageRole::User, "first"),
            ),
        );
        let active = open(&mut writer, &dir);
        writer.execute(SessionStorageRequest::ReleaseWriter { lease });
        // Simulate a checkpoint when the older tab is closed last.
        let journal = active.record_location.unwrap();
        let file = fs::File::options().write(true).open(&journal).unwrap();
        let later = std::time::SystemTime::now() + std::time::Duration::from_secs(60);
        file.set_modified(later).unwrap();
        drop(file);
        writer.kill();
        let mut cold = Client::new(module);
        let reopened = open(&mut cold, &dir);
        assert!(active.updated_at_ms > 0);
        assert_eq!(reopened.updated_at_ms, active.updated_at_ms);
        let (lease, head) = acquire(&mut cold, &reopened.session);
        commit(
            &mut cold,
            append(
                lease,
                head,
                CanonicalMessage::text(MessageRole::User, "next"),
            ),
        );
        assert!(open(&mut cold, &dir).updated_at_ms > active.updated_at_ms);
    }
}

#[test]
fn default_conversation_and_explicit_legacy_never_convert_existing_chats() {
    for module in ["jsonl", "sqlite"] {
        let config = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let mut legacy = Client::legacy(module);
        let old = create(&mut legacy, config.path(), workspace.path());
        let (lease, start) = acquire(&mut legacy, &old.session);
        let ack = commit(
            &mut legacy,
            append(
                lease,
                start,
                CanonicalMessage::text(MessageRole::User, "ordinary"),
            ),
        );
        legacy.kill();

        let mut enabled = Client::new(module);
        let (lease, head) = acquire(&mut enabled, &old.session);
        assert_eq!(head, ack.revision);
        enabled.execute(SessionStorageRequest::ReleaseWriter { lease });
        assert!(old.record_location.unwrap().is_file());
        assert!(!old.local_path.unwrap().join(".conversation").exists());

        let fresh = create(&mut enabled, config.path(), workspace.path());
        assert!(fresh.record_location.is_none());
        let dir = fresh.local_path.unwrap();
        assert!(!dir.exists(), "Create must remain a read-only reservation");
        let id = fresh.session.session_id;
        let (lease, start) = acquire(&mut enabled, &fresh.session);
        assert_eq!(start, StorageRevision::default());
        let image = put_png(&mut enabled, &lease, WHITE);
        let ack = commit(&mut enabled, append(lease, start, image));
        enabled.kill();
        assert!(!dir.join("journal.jsonl").exists());
        assert!(!dir.join("journal.sqlite").exists());
        assert!(!dir.join("images").exists());

        // A worker with an explicit opt-out must honour the published owner and the exact
        // pre-creation descriptor even though no donor journal ever existed.
        let mut disabled = Client::legacy(module);
        let current = open(&mut disabled, &dir);
        assert_eq!(current.session, fresh.session);
        assert_eq!(current.parent_session_id, fresh.parent_session_id);
        assert!(
            current
                .record_location
                .unwrap()
                .starts_with(dir.join(".conversation"))
        );
        let (lease, head) = acquire(&mut disabled, &fresh.session);
        assert_eq!(head, ack.revision);
        let state = resume(&mut disabled, &lease);
        assert_png(
            &mut disabled,
            &lease.session,
            &dir.join(".conversation"),
            state.messages[0].image_refs().next().unwrap(),
            WHITE,
        );
        disabled.kill();

        assert_eq!(
            revision(run("--rollback-conversation", &dir, id)),
            ack.revision
        );
        let mut again = Client::new(module);
        let restored = open(&mut again, &dir);
        assert_eq!(
            restored.record_location.unwrap(),
            dir.join(format!("journal.{module}"))
        );
        assert_retired(&mut again, fresh.session);
        let (lease, head) = acquire(&mut again, &restored.session);
        assert_eq!(head, ack.revision);
        let state = resume(&mut again, &lease);
        assert_png(
            &mut again,
            &lease.session,
            &dir,
            state.messages[0].image_refs().next().unwrap(),
            WHITE,
        );
    }
}

#[test]
fn empty_native_birth_can_resume_after_lost_publication_and_rollback() {
    for module in ["jsonl", "sqlite"] {
        let config = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let mut creator = explicitly_enabled(module);
        let fresh = create(&mut creator, config.path(), workspace.path());
        let dir = fresh.local_path.unwrap();
        let session = fresh.session;
        let (lease, start) = acquire(&mut creator, &session);
        creator.kill();

        // Simulate death after reservation but before the final ledger rename.
        let mut pending: Value = serde_json::from_slice(&fs::read(ledger(&dir)).unwrap()).unwrap();
        let manifest: Value = serde_json::from_slice(
            &fs::read(dir.join(".conversation/legacy-source.json")).unwrap(),
        )
        .unwrap();
        pending
            .as_object_mut()
            .unwrap()
            .remove("conversation")
            .unwrap();
        pending["generation"] = manifest["generation"].clone();
        fs::write(ledger(&dir), serde_json::to_vec(&pending).unwrap()).unwrap();
        assert!(
            !run("--activate-conversation", &dir, session.session_id)
                .status
                .success()
        );
        let mut cold = Client::legacy(module);
        let (recovered, revision_after_restart) = acquire(&mut cold, &session);
        assert_eq!(recovered.generation, lease.generation);
        assert_eq!(revision_after_restart, start);
        cold.kill();
        assert_eq!(
            revision(run("--rollback-conversation", &dir, session.session_id)),
            start
        );
        assert!(dir.join(format!("journal.{module}")).is_file());
        assert_eq!(
            revision(run("--activate-conversation", &dir, session.session_id)),
            start
        );
    }
}

#[test]
fn native_delete_and_recreation_fence_the_original_reservation() {
    for module in ["jsonl", "sqlite"] {
        let config = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let mut creator = explicitly_enabled(module);
        let first = create(&mut creator, config.path(), workspace.path());
        let (lease, _) = acquire(&mut creator, &first.session);
        let first_generation = lease.generation;
        creator.execute(SessionStorageRequest::Delete {
            lease,
            operation_id: new_record_id(),
        });
        let SessionStorageResponse::Session { descriptor } =
            creator.execute(SessionStorageRequest::Create {
                config_root: config.path().into(),
                workspace_path: workspace.path().into(),
                session_id: first.session.session_id,
                parent_session_id: first.parent_session_id,
            })
        else {
            panic!("recreated reservation")
        };
        assert_ne!(descriptor.session, first.session);
        let (current, _) = acquire(&mut creator, &descriptor.session);
        assert_ne!(current.generation, first_generation);
        creator.kill();
        let mut cold = Client::new(module);
        assert_retired(&mut cold, first.session);
        let reopened = open(&mut cold, descriptor.local_path.as_deref().unwrap());
        assert_eq!(reopened.session, descriptor.session);
        assert_eq!(
            acquire(&mut cold, &reopened.session).0.generation,
            current.generation
        );
    }
}
