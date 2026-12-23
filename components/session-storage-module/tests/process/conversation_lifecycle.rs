use super::*;
use proteus_contracts::{domain::ImageRef, model_standard::ContentPart};
use std::{fs, path::Path};

#[path = "paged_resume.rs"]
mod paged_resume;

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

fn append(
    lease: StorageWriterLease,
    expected: StorageRevision,
    message: CanonicalMessage,
) -> StorageCommit {
    StorageCommit {
        lease,
        operation_id: new_record_id(),
        expected,
        timestamp_ms: 42,
        attribution: StorageRecordAttribution {
            execution_id: None,
            thread_id: Some(new_thread_id()),
            turn_id: None,
        },
        entry: JournalEntry::HistoryMutated(HistoryMutated {
            previous_revision: expected.history_revision,
            new_revision: expected.history_revision + 1,
            mutation: HistoryMutationKind::Append,
            messages: vec![message],
            compaction: None,
            tool_results: vec![],
        }),
    }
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

fn assert_retired(client: &mut Client, session: SessionLocator) {
    client.send(&SessionStorageRequest::AcquireWriter { session });
    assert!(
        client.receive().get("error").is_some(),
        "retired locator admitted"
    );
}

#[test]
fn execution_step_usage_is_opt_in_even_for_empty_history() {
    for offered in [&[][..], &[SESSION_STORAGE_MODEL_STEPS_FEATURE][..]] {
        let (mut client, manifest) = Client::with_features("conversation", offered);
        assert_eq!(manifest, json!(offered));
        let root = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let session = create(&mut client, root.path(), workspace.path()).session;
        let (lease, _) = acquire(&mut client, &session);
        client.send(&SessionStorageRequest::ReadExecutionState { lease });
        let reply = client.receive();
        assert_eq!(reply["result"]["result"], "execution_state");
        let steps = reply["result"].get("model_steps");
        if offered.is_empty() {
            assert!(steps.is_none());
        } else {
            assert_eq!(steps, Some(&json!({})));
        }
    }
}

#[test]
fn ordinary_conversation_preview_stops_at_resets_and_oversized_rows() {
    let module = "conversation";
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
    let (mut reader, _) = Client::with_features(module, &[SESSION_STORAGE_DISPLAY_TAIL_FEATURE]);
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
    let large = commit(&mut client, append(lease.clone(), latest.revision, big));
    // A single newest history row may exceed the 512 KiB scan window,
    // but never the separate wire budget. Nothing older may follow it.
    let preview = reader.execute(request.clone());
    request.validate_response(&preview).unwrap();
    assert_eq!(
        preview,
        SessionStorageResponse::DisplayTail {
            records: vec![large.record],
            source_matches: false,
        }
    );
    let batch = |revision, count| {
        let mut commit = append(
            lease.clone(),
            revision,
            CanonicalMessage::text(MessageRole::User, "start"),
        );
        let JournalEntry::HistoryMutated(change) = &mut commit.entry else {
            unreachable!()
        };
        change.messages.extend((0..count).map(|i| {
            CanonicalMessage::text(MessageRole::User, format!("row {i} {}", "b".repeat(8192)))
        }));
        commit
    };
    // A batch exceeding the normal 512 KiB window can still supply the
    // provisional tail. It must never pull in its oversize predecessor.
    let rows = commit(&mut client, batch(large.revision, 80));
    let preview = reader.execute(request.clone());
    request.validate_response(&preview).unwrap();
    assert_eq!(
        preview,
        SessionStorageResponse::DisplayTail {
            records: vec![rows.record],
            source_matches: false,
        }
    );
    // A readable batch larger than one wire page supplies whole trailing
    // messages only. The durable commit keeps its original revision and data.
    let mut trimmed = commit(&mut client, batch(rows.revision, 513));
    let preview = reader.execute(request.clone());
    request.validate_response(&preview).unwrap();
    assert!(serde_json::to_vec(&preview).unwrap().len() <= SESSION_STORAGE_PAGE_BYTE_BUDGET);
    let JournalEntry::HistoryMutated(change) = &mut trimmed.record.entry else {
        unreachable!()
    };
    change.messages.drain(..change.messages.len() - 100);
    assert_eq!(
        preview,
        SessionStorageResponse::DisplayTail {
            records: vec![trimmed.record],
            source_matches: false,
        }
    );
    // If even the last message cannot fit, do not truncate it or leak older rows.
    let mut blocked = batch(trimmed.revision, 0);
    let JournalEntry::HistoryMutated(change) = &mut blocked.entry else {
        unreachable!()
    };
    change.messages.push(CanonicalMessage::text(
        MessageRole::User,
        "z".repeat(SESSION_STORAGE_PAGE_BYTE_BUDGET),
    ));
    commit(&mut client, blocked);
    assert_eq!(
        reader.execute(request),
        SessionStorageResponse::DisplayTail {
            records: vec![],
            source_matches: false
        }
    );
}

#[test]
fn checkpoint_time_never_reorders_conversations_after_restart() {
    let module = "conversation";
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

#[test]
fn restart_preserves_native_owner_and_attached_image() {
    let module = "conversation";
    let config = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let mut enabled = Client::new(module);
    let fresh = create(&mut enabled, config.path(), workspace.path());
    assert!(fresh.record_location.is_none());
    let dir = fresh.local_path.unwrap();
    assert!(!dir.exists(), "Create must remain a read-only reservation");
    let (lease, start) = acquire(&mut enabled, &fresh.session);
    assert_eq!(start, StorageRevision::default());
    let image = put_png(&mut enabled, &lease, WHITE);
    let ack = commit(&mut enabled, append(lease, start, image));
    enabled.kill();
    assert!(!dir.join("journal.jsonl").exists());
    assert!(!dir.join("journal.sqlite").exists());
    assert!(!dir.join("images").exists());

    let mut cold = Client::new(module);
    let current = open(&mut cold, &dir);
    assert_eq!(current.session, fresh.session);
    assert_eq!(current.parent_session_id, fresh.parent_session_id);
    assert!(
        current
            .record_location
            .unwrap()
            .starts_with(dir.join(".conversation"))
    );
    let (lease, head) = acquire(&mut cold, &fresh.session);
    assert_eq!(head, ack.revision);
    let state = resume(&mut cold, &lease);
    assert_png(
        &mut cold,
        &lease.session,
        &dir.join(".conversation"),
        state.messages[0].image_refs().next().unwrap(),
        WHITE,
    );
    cold.kill();
    fs::remove_file(dir.parent().unwrap().join(format!(
        ".{}.storage-control.json",
        dir.file_name().unwrap().to_str().unwrap()
    )))
    .unwrap();
    let mut lost = Client::new(module);
    lost.send(&SessionStorageRequest::Open { path: dir.clone() });
    assert!(lost.receive().get("error").is_some());
    assert!(!dir.join("journal.jsonl").exists());
}

#[test]
fn native_delete_and_recreation_fence_the_original_reservation() {
    let module = "conversation";
    let config = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let mut creator = Client::new(module);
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

#[test]
fn negotiated_prefix_miss_never_commits_partial_history() {
    let root = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let offered = ["compact_commit_ack", "commit_prefix_v1"];
    let (mut client, features) = Client::with_features("conversation", &offered);
    assert_eq!(features, json!(offered));
    let descriptor = create(&mut client, root.path(), workspace.path());
    let (lease, start) = acquire(&mut client, &descriptor.session);
    let seed = CanonicalMessage::text(MessageRole::User, "a".repeat(70_000));
    let first = append(lease.clone(), start, seed.clone());
    let digest = record_store::object_io::sha256_hex(&serde_json::to_vec(&first.entry).unwrap());
    client.send(&SessionStorageRequest::Commit { commit: first });
    let reply = client.receive();
    assert_eq!(reply["result"]["result"], "committed_unchanged");
    assert_eq!(reply["result"]["entry_sha256"], digest);
    assert!(reply.to_string().len() < 1024);
    let revision = serde_json::from_value(reply["result"]["revision"].clone()).unwrap();
    let mut change = append(
        lease.clone(),
        revision,
        CanonicalMessage::text(MessageRole::User, "suffix"),
    );
    let JournalEntry::HistoryMutated(ref mut edit) = change.entry else {
        panic!()
    };
    edit.mutation = HistoryMutationKind::Checkpoint;
    let mut wire = serde_json::to_value(SessionStorageRequest::Commit { commit: change }).unwrap();
    wire["prefix"] = json!({"references":[[0,seed.id]],"entry_sha256":"0".repeat(64)});
    client.send_params(wire);
    assert_eq!(client.receive()["result"], json!({"result":"prefix_miss"}));
    let state = resume(&mut client, &lease);
    assert_eq!(state.revision, revision);
    assert_eq!(state.messages, vec![seed]);
}

#[test]
fn private_checkpoint_follows_the_leased_writer_not_just_a_revision() {
    use SessionStorageRequest::*;
    let root = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let mut client = Client::new("conversation");
    let mut start = |text: &str| {
        let session = create(&mut client, root.path(), workspace.path()).session;
        let (lease, revision) = acquire(&mut client, &session);
        let message = CanonicalMessage::text(MessageRole::User, text);
        let ack = commit(
            &mut client,
            append(lease.clone(), revision, message.clone()),
        );
        (lease, message, ack.revision)
    };
    let (a, first, revision) = start("one");
    let (b, other, same) = start("two");
    assert_eq!(revision, same);
    let (still_a, _) = acquire(&mut client, &a.session);
    let SessionStorageResponse::Snapshot { snapshot } = client.execute(OpenSnapshot {
        session: a.session.clone(),
    }) else {
        panic!()
    };

    // One bounded slot: B displaces A. A's cold replay must not consume B.
    for lease in [&a, &a, &b] {
        client.execute(HibernateWriter {
            lease: lease.clone(),
        });
    }
    assert_eq!(resume(&mut client, &a).messages, [first.clone()]);
    assert_eq!(resume(&mut client, &b).messages, [other]);
    let next = CanonicalMessage::text(MessageRole::User, "next");
    client.execute(HibernateWriter { lease: a.clone() });
    client.execute(ReleaseWriter { lease: a.clone() });
    commit(&mut client, append(still_a.clone(), revision, next.clone()));
    let SessionStorageResponse::Conversation { conversation } = client.execute(ReadConversation {
        snapshot,
        point: StorageHistoryPoint::Current,
    }) else {
        panic!()
    };
    assert_eq!(conversation.messages, [first.clone()]);
    client.execute(HibernateWriter {
        lease: still_a.clone(),
    });
    client.execute(ReleaseWriter {
        lease: still_a.clone(),
    });
    let (fresh, _) = acquire(&mut client, &a.session);
    client.send(&Resume { lease: still_a });
    assert!(client.receive().get("error").is_some());
    assert_eq!(resume(&mut client, &fresh).messages, [first, next]);
}

#[test]
fn usage_summary_requires_negotiation_and_preserves_ordinary_read_usage() {
    for offered in [&[][..], &[SESSION_STORAGE_USAGE_SUMMARY_FEATURE][..]] {
        let (mut client, manifest) = Client::with_features("conversation", offered);
        assert_eq!(manifest, json!(offered));
        let root = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let session = create(&mut client, root.path(), workspace.path()).session;
        let (lease, start) = acquire(&mut client, &session);
        commit(
            &mut client,
            append(
                lease,
                start,
                CanonicalMessage::text(MessageRole::User, "hi"),
            ),
        );
        let SessionStorageResponse::Snapshot { snapshot } =
            client.execute(SessionStorageRequest::OpenSnapshot { session })
        else {
            panic!("expected snapshot");
        };
        let query = UsageSummaryQuery {
            window: 20,
            split: 100,
            models: vec!["fixture".into()],
        };
        let request = SessionStorageRequest::ReadUsage {
            snapshot: snapshot.clone(),
        };
        let mut params = json!(request);
        params["summary"] = json!(query);
        client.send_params(params.clone());
        let reply = client.receive();
        if offered.is_empty() {
            assert!(reply.get("error").is_some());
        } else {
            let result: UsageSummaryReply =
                serde_json::from_value(reply["result"].clone()).unwrap();
            assert_eq!(
                result.checked(&snapshot, &query).unwrap(),
                query.summarize(&[])
            );
            params["summary"]["window"] = json!(0);
            client.send_params(params);
            assert!(client.receive().get("error").is_some());
            let mut release = json!(SessionStorageRequest::ReleaseSnapshot {
                snapshot: snapshot.clone()
            });
            release["summary"] = json!(query);
            client.send_params(release);
            assert!(client.receive().get("error").is_some());
        }
        let SessionStorageResponse::Usage { usage } = client.execute(request) else {
            panic!("expected ledger")
        };
        assert!(usage.requests.is_empty());
        client.execute(SessionStorageRequest::ReleaseSnapshot { snapshot });
    }
}
