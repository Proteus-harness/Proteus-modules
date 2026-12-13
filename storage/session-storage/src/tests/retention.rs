#![cfg(unix)]

use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use proteus_contracts::{
    contracts::{AttachmentOwner, AttachmentRetention, AttachmentRoot as Root, RetentionHold},
    domain::ImageRef,
};
use std::{fs, path::PathBuf};

fn upload(f: &Fixture, bytes: &[u8]) -> ImageRef {
    let expected = StorageBlobRef {
        sha256: crate::io::sha256_hex(bytes),
        bytes: bytes.len() as u64,
    };
    let SessionStorageResponse::Blob {
        blob,
        local_path: Some(path),
    } = f
        .service
        .execute(SessionStorageRequest::PutBlob {
            lease: f.lease.clone(),
            operation_id: uuid::Uuid::new_v4(),
            data_base64: STANDARD.encode(bytes),
            expected: expected.clone(),
        })
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(expected, blob);
    ImageRef {
        id: blob.sha256,
        path,
        name: "fixture.png".into(),
        mime_type: "image/png".into(),
    }
}

fn message(image: &ImageRef) -> CanonicalMessage {
    CanonicalMessage::new(
        MessageRole::User,
        vec![ContentPart::Image {
            image: image.clone(),
        }],
    )
}

fn release(f: &Fixture) {
    f.service
        .execute(SessionStorageRequest::ReleaseWriter {
            lease: f.lease.clone(),
        })
        .unwrap();
}

fn inspect(f: &Fixture, service: &StorageService) -> AttachmentRetention {
    let request = SessionStorageRequest::InspectAttachmentRetention {
        session: f.descriptor.session.clone(),
    };
    let response = service.execute(request.clone()).unwrap();
    request.validate_response(&response).unwrap();
    let SessionStorageResponse::AttachmentRetention { report } = response else {
        panic!()
    };
    report
}

fn roots<'a>(report: &'a AttachmentRetention, id: &str) -> &'a [Root] {
    let AttachmentRetention::Inspected { images, .. } = report else {
        panic!("{report:?}")
    };
    &images
        .iter()
        .find(|item| item.image.sha256 == id)
        .unwrap()
        .roots
}

fn insert_unattributed(directory: &std::path::Path) -> (String, PathBuf) {
    let hash = crate::io::sha256_hex(b"unattributed");
    let path = directory.join("images").join(&hash);
    fs::write(&path, b"unattributed").unwrap();
    (hash, path)
}

#[test]
fn retention_covers_pre_compaction_records_receipts_and_unattributed_files() {
    for kind in backends() {
        let mut f = Fixture::new(kind);
        let old = upload(&f, b"before");
        f.append(vec![message(&old)]);
        let new = upload(&f, b"after");
        let receipt = upload(&f, b"receipt-only");
        let mut commit = f.append_record(vec![message(&new)]);
        let JournalEntry::HistoryMutated(delta) = &mut commit.entry else {
            panic!()
        };
        let mut report = HistoryCompactionReport::unchanged(1, None);
        report.changed = true;
        delta.mutation = HistoryMutationKind::Replace;
        delta.compaction = Some(report);
        f.submit_append(commit);
        let cold = StorageService::new(kind);
        for service in [&f.service, &cold] {
            assert_eq!(
                inspect(&f, service),
                AttachmentRetention::RetainAll {
                    reason: RetentionHold::Active
                }
            );
        }
        release(&f);
        let dir = f.descriptor.local_path.as_ref().unwrap();
        let (extra, path) = insert_unattributed(dir);
        let report = inspect(&f, &cold);
        assert_eq!(
            roots(&report, &old.id),
            [Root::HistoryRecord, Root::UploadReceipt]
        );
        assert_eq!(
            roots(&report, &new.id),
            [
                Root::HistoryRecord,
                Root::CurrentHistory,
                Root::UploadReceipt
            ]
        );
        assert_eq!(roots(&report, &receipt.id), [Root::UploadReceipt]);
        assert_eq!(roots(&report, &extra), [Root::Unattributed]);
        assert!(
            matches!(&report, AttachmentRetention::Inspected { revision, owner: AttachmentOwner::Session, images, .. }
            if revision == &f.revision && images.len() == 4)
        );
        assert_eq!(inspect(&f, &cold), report);
        assert_eq!(fs::read(path).unwrap(), b"unattributed");
        assert_eq!(fs::read(old.path).unwrap(), b"before");
        let _snapshot = f.snapshot();
        assert_eq!(
            inspect(&f, &f.service),
            AttachmentRetention::RetainAll {
                reason: RetentionHold::Active
            }
        );
    }
}

#[test]
fn retention_is_fail_closed_for_unknown_corrupt_or_missing_objects() {
    let unverified = AttachmentRetention::RetainAll {
        reason: RetentionHold::Unverified,
    };
    for kind in backends() {
        let mut f = Fixture::new(kind);
        let old = upload(&f, b"before");
        f.append(vec![message(&old)]);
        release(&f);
        let cold = StorageService::new(kind);
        let original = inspect(&f, &cold);
        assert!(matches!(original, AttachmentRetention::Inspected { .. }));
        let other_backend = match kind {
            BackendKind::Jsonl => BackendKind::Sqlite,
            BackendKind::Sqlite => BackendKind::Jsonl,
        };
        assert_eq!(inspect(&f, &StorageService::new(other_backend)), unverified);
        let SessionStorageResponse::AttachmentRetention { report } = cold
            .execute_with_cancellation(
                SessionStorageRequest::InspectAttachmentRetention {
                    session: f.descriptor.session.clone(),
                },
                &|| true,
            )
            .unwrap()
        else {
            panic!()
        };
        assert_eq!(report, unverified);
        let dir = f.descriptor.local_path.as_ref().unwrap();
        let unknown = dir.join("images/.storage-foreign.tmp");
        fs::write(&unknown, b"pending").unwrap();
        assert_eq!(inspect(&f, &cold), unverified);
        assert_eq!(fs::read(&unknown).unwrap(), b"pending");
        fs::remove_file(&unknown).unwrap();
        fs::write(&old.path, b"bad").unwrap();
        assert_eq!(inspect(&f, &cold), unverified);
        fs::remove_file(&old.path).unwrap();
        assert_eq!(inspect(&f, &cold), unverified);
        let other = f.root.path().join("other");
        fs::write(&other, b"before").unwrap();
        std::os::unix::fs::symlink(&other, &old.path).unwrap();
        assert_eq!(inspect(&f, &cold), unverified);
        fs::remove_file(&old.path).unwrap();
        fs::hard_link(&other, &old.path).unwrap();
        assert_eq!(inspect(&f, &cold), unverified);
        fs::remove_file(&old.path).unwrap();
        fs::write(&old.path, b"before").unwrap();
        assert_eq!(inspect(&f, &cold), original);
        let envelope = dir.join(".storage-metadata.json");
        let ledger = fs::read(&envelope).unwrap();
        let mut invalid: serde_json::Value = serde_json::from_slice(&ledger).unwrap();
        invalid["receipts"].as_object_mut().unwrap().clear();
        fs::write(&envelope, invalid.to_string()).unwrap();
        assert_eq!(inspect(&f, &cold), unverified);
        let mut invalid: serde_json::Value = serde_json::from_slice(&ledger).unwrap();
        invalid["documents"].as_object_mut().unwrap().clear();
        fs::write(&envelope, invalid.to_string()).unwrap();
        assert_eq!(inspect(&f, &cold), unverified);
        let mut tombstone: serde_json::Value = serde_json::from_slice(&ledger).unwrap();
        *tombstone["documents"]
            .as_object_mut()
            .unwrap()
            .values_mut()
            .next()
            .unwrap() = serde_json::Value::Null;
        fs::write(&envelope, tombstone.to_string()).unwrap();
        assert_eq!(inspect(&f, &cold), original);
        fs::write(&envelope, ledger).unwrap();
        assert_eq!(inspect(&f, &cold), original);
        assert_eq!(fs::read(other).unwrap(), b"before");
    }
}

#[cfg(feature = "private-conversation")]
fn reopen_after_transfer(f: &mut Fixture, source: &std::path::Path) {
    assert_eq!(
        inspect(f, &f.service),
        AttachmentRetention::RetainAll {
            reason: RetentionHold::Unverified
        }
    );
    let SessionStorageResponse::Session { descriptor } = f
        .service
        .execute(SessionStorageRequest::Open {
            path: source.to_owned(),
        })
        .unwrap()
    else {
        panic!()
    };
    assert_ne!(descriptor.session.key, f.descriptor.session.key);
    assert_eq!(
        descriptor.session.session_id,
        f.descriptor.session.session_id
    );
    f.descriptor = descriptor;
}

#[cfg(feature = "private-conversation")]
#[test]
fn retention_checks_archived_and_current_media_after_cutover_and_rollback() {
    for kind in backends() {
        let mut f = Fixture::new(kind);
        let old = upload(&f, b"legacy");
        let history = vec![message(&old)];
        f.append(history.clone());
        let hook = append_hook_with_image(&mut f, history);
        release(&f);
        let source = f.descriptor.local_path.clone().unwrap();
        let target = source.join(".conversation");
        let session = f.descriptor.session.clone();
        crate::conversation_migration::prepare(&source, session.session_id, &target).unwrap();
        crate::activate_conversation(&source, session.session_id).unwrap();
        reopen_after_transfer(&mut f, &source);
        verify_hook_image(&f, hook, &target.join("images").join(&old.id));
        let SessionStorageResponse::Writer { lease, revision } = f
            .service
            .execute(SessionStorageRequest::AcquireWriter {
                session: f.descriptor.session.clone(),
            })
            .unwrap()
        else {
            panic!()
        };
        f.lease = lease;
        f.revision = revision;
        let new = upload(&f, b"live");
        f.append(vec![message(&new)]);
        release(&f);
        let cold = StorageService::new(kind);
        let report = inspect(&f, &cold);
        assert!(
            matches!(
                report,
                AttachmentRetention::Inspected {
                    owner: AttachmentOwner::Conversation,
                    ..
                }
            ),
            "{report:?}"
        );
        assert_eq!(
            roots(&report, &old.id),
            [
                Root::HistoryRecord,
                Root::CurrentHistory,
                Root::HookTrace,
                Root::UploadReceipt,
                Root::ArchivedCopy
            ]
        );
        assert_eq!(
            roots(&report, &new.id),
            [
                Root::HistoryRecord,
                Root::CurrentHistory,
                Root::UploadReceipt
            ]
        );
        let slot = f
            .descriptor
            .record_location
            .as_ref()
            .unwrap()
            .parent()
            .unwrap();
        let guard = record_store::SlotWriterLease::acquire_slot(slot).unwrap();
        assert_eq!(
            inspect(&f, &cold),
            AttachmentRetention::RetainAll {
                reason: RetentionHold::Active
            }
        );
        drop(guard);
        let active_copy = target.join("images").join(&old.id);
        fs::remove_file(&active_copy).unwrap();
        assert_eq!(
            inspect(&f, &cold),
            AttachmentRetention::RetainAll {
                reason: RetentionHold::Unverified
            }
        );
        fs::write(&active_copy, b"legacy").unwrap();
        assert_eq!(inspect(&f, &cold), report);
        let unverified = AttachmentRetention::RetainAll {
            reason: RetentionHold::Unverified,
        };
        // A good active copy cannot mask a missing donor or a divergent
        // inventory that would prevent the next handback.
        fs::remove_file(&old.path).unwrap();
        assert_eq!(inspect(&f, &cold), unverified);
        fs::write(&old.path, b"legacy").unwrap();
        let (_, extra) = insert_unattributed(&source);
        assert_eq!(inspect(&f, &cold), unverified);
        assert_eq!(fs::read(&extra).unwrap(), b"unattributed");
        fs::remove_file(extra).unwrap();
        assert_eq!(inspect(&f, &cold), report);
        crate::rollback_conversation(&source, session.session_id).unwrap();
        reopen_after_transfer(&mut f, &source);
        verify_hook_image(&f, hook, &old.path);
        let report = inspect(&f, &StorageService::new(kind));
        assert!(
            matches!(
                report,
                AttachmentRetention::Inspected {
                    owner: AttachmentOwner::Session,
                    ..
                }
            ),
            "{report:?}"
        );
        assert!(roots(&report, &new.id).contains(&Root::CurrentHistory));
        assert_eq!(
            fs::read(source.join("images").join(&new.id)).unwrap(),
            b"live"
        );
        crate::activate_conversation(&source, session.session_id).unwrap();
        reopen_after_transfer(&mut f, &source);
        let retired = fs::read_dir(&source)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| {
                path.file_name()
                    .unwrap()
                    .as_encoded_bytes()
                    .starts_with(b".conversation-retired-")
            })
            .unwrap();
        let (archived, path) = insert_unattributed(&retired);
        let complete = inspect(&f, &cold);
        assert_eq!(roots(&complete, &archived), [Root::ArchivedCopy]);
        // The old object is in the sealed manifest, the new one exists only
        // in the continued journal. Both still exist in the other owners.
        for image in [&old, &new] {
            let copy = retired.join("images").join(&image.id);
            let original = fs::read(&copy).unwrap();
            fs::remove_file(&copy).unwrap();
            assert_eq!(inspect(&f, &cold), unverified);
            assert_eq!(
                fs::read(target.join("images").join(&image.id)).unwrap(),
                original
            );
            fs::write(&copy, original).unwrap();
            assert_eq!(inspect(&f, &cold), complete);
        }
        let receipt = retired.join("rolled-back.json");
        let bytes = fs::read(&receipt).unwrap();
        let mut invalid: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        invalid["revision"]["session_seq"] = serde_json::json!(0);
        fs::write(&receipt, invalid.to_string()).unwrap();
        assert_eq!(inspect(&f, &cold), unverified);
        fs::write(&receipt, bytes).unwrap();
        assert_eq!(inspect(&f, &cold), complete);
        let incomplete = source.join(".conversation-staging-unfinished");
        fs::create_dir(&incomplete).unwrap();
        assert_eq!(
            inspect(&f, &cold),
            AttachmentRetention::RetainAll {
                reason: RetentionHold::Unverified
            }
        );
        assert_eq!(fs::read(path).unwrap(), b"unattributed");
        assert!(incomplete.is_dir());
    }
}

#[test]
fn retention_holds_interrupted_turns_after_the_writer_is_gone() {
    use proteus_contracts::domain::{AgentTask, new_execution_id, new_turn_id};
    for kind in backends() {
        let mut f = Fixture::new(kind);
        let image = upload(&f, b"unfinished");
        let mut commit = f.append_record(vec![]);
        commit.attribution.execution_id = Some(new_execution_id());
        commit.attribution.turn_id = Some(new_turn_id());
        commit.entry = JournalEntry::TurnOpened(TurnOpened {
            task: AgentTask::new("unfinished", f.descriptor.workspace_path.clone()),
            intent: None,
            base_history_revision: 0,
            module_epoch: 0,
            config_snapshot: serde_json::json!({}),
        });
        f.submit_append(commit);
        release(&f);
        assert_eq!(
            inspect(&f, &StorageService::new(kind)),
            AttachmentRetention::RetainAll {
                reason: RetentionHold::Active
            }
        );
        assert_eq!(fs::read(image.path).unwrap(), b"unfinished");
    }
}

#[cfg(feature = "private-conversation")]
fn append_hook_with_image(
    f: &mut Fixture,
    history: Vec<CanonicalMessage>,
) -> proteus_contracts::domain::RecordId {
    use proteus_contracts::{
        contracts::{
            ContextPreparationInput, ContextPreparationOutput, ConversationSnapshot,
            ExecutionAttribution, HookEvent, HookInput, HookTrace, OperationOwner,
        },
        domain::new_execution_id,
    };
    let execution_id = new_execution_id();
    let event = HookEvent::BeforeContext {
        input: ContextPreparationInput::new(history.clone(), None),
        output: ContextPreparationOutput::unchanged(history.clone()),
        model_capabilities: None,
        target: None,
    };
    let mut commit = f.append_record(vec![]);
    let operation_id = commit.operation_id;
    commit.attribution.thread_id = None;
    commit.attribution.execution_id = Some(execution_id);
    commit.entry = JournalEntry::HookInvoked(HookTrace {
        owner: OperationOwner::Workflow,
        input: HookInput {
            event: event.clone(),
            attribution: ExecutionAttribution::detached(execution_id),
            cwd: f.descriptor.workspace_path.clone(),
            conversation: Some(ConversationSnapshot {
                revision: f.revision.history_revision,
                messages: history,
                model_context: vec![],
            }),
        },
        steps: vec![],
        output: Some(event),
    });
    f.submit_append(commit);
    operation_id
}

#[cfg(feature = "private-conversation")]
fn verify_hook_image(
    f: &Fixture,
    operation_id: proteus_contracts::domain::RecordId,
    expected: &std::path::Path,
) {
    use proteus_contracts::contracts::HookEvent;
    let SessionStorageResponse::CommitStatus { ack: Some(ack) } = f
        .service
        .execute(SessionStorageRequest::CommitStatus {
            session: f.descriptor.session.clone(),
            operation_id,
        })
        .unwrap()
    else {
        panic!()
    };
    let JournalEntry::HookInvoked(hook) = ack.record.entry else {
        panic!()
    };
    for event in [hook.input.event, hook.output.unwrap()] {
        let HookEvent::BeforeContext { input, output, .. } = event else {
            panic!()
        };
        for messages in [input.messages, output.messages] {
            assert_eq!(messages[0].image_refs().next().unwrap().path, expected);
        }
    }
    assert_eq!(
        hook.input.conversation.unwrap().messages[0]
            .image_refs()
            .next()
            .unwrap()
            .path,
        expected
    );
}

#[test]
fn retention_keeps_uploads_before_the_first_journal_entry() {
    for kind in backends() {
        let f = Fixture::new(kind);
        let image = upload(&f, b"uploaded before the first message");
        release(&f);
        let journal = f.descriptor.record_location.as_ref().unwrap();
        let existed = journal.exists();
        let report = inspect(&f, &StorageService::new(kind));
        if existed {
            assert_eq!(roots(&report, &image.id), [Root::UploadReceipt]);
        } else {
            // JSONL can defer materializing the first journal. There is no
            // reliable way to distinguish this from a missing journal.
            assert_eq!(
                report,
                AttachmentRetention::RetainAll {
                    reason: RetentionHold::Unverified
                }
            );
        }
        assert_eq!(journal.exists(), existed);
        assert_eq!(
            fs::read(image.path).unwrap(),
            b"uploaded before the first message"
        );
    }
}
