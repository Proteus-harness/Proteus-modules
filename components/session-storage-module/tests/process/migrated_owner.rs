use std::{fs, path::Path};

use super::*;

pub(super) fn append(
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

fn activate(source: &Path, session: &SessionLocator) {
    let output = Command::new(env!("CARGO_BIN_EXE_proteus-session-storage-module"))
        .arg("--activate-conversation")
        .arg(source)
        .arg(session.session_id.to_string())
        .env_remove(proteus_contracts::record_store::INTERNAL_WORKER_ENV)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn migrated_stock_writer_reconciles_interrupted_ack_without_touching_legacy() {
    for (legacy_module, alternate_module) in [("jsonl", "sqlite"), ("sqlite", "jsonl")] {
        let config = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let parent_session_id = Some(new_session_id());
        let mut legacy = Client::legacy(legacy_module);
        let SessionStorageResponse::Session { descriptor } =
            legacy.execute(SessionStorageRequest::Create {
                config_root: config.path().into(),
                workspace_path: workspace.path().into(),
                session_id: new_session_id(),
                parent_session_id,
            })
        else {
            panic!("no legacy descriptor");
        };
        let legacy_session = descriptor.session;
        let source = descriptor.local_path.unwrap();
        let legacy_journal = descriptor.record_location.unwrap();
        let SessionStorageResponse::Writer { lease, revision } =
            legacy.execute(SessionStorageRequest::AcquireWriter {
                session: legacy_session.clone(),
            })
        else {
            panic!("no legacy writer");
        };
        let legacy_generation = lease.generation;
        let base_message = CanonicalMessage::text(MessageRole::User, "legacy before transfer");
        let base_commit = append(lease, revision, base_message.clone());
        let SessionStorageResponse::Committed { ack: base_ack } =
            legacy.execute(SessionStorageRequest::Commit {
                commit: base_commit.clone(),
            })
        else {
            panic!("no durable legacy record");
        };
        legacy.execute(SessionStorageRequest::ReleaseWriter {
            lease: base_commit.lease.clone(),
        });
        legacy.kill();
        let frozen = fs::read(&legacy_journal).unwrap();
        activate(&source, &legacy_session);

        let mut current = Client::new(alternate_module);
        current.send(&SessionStorageRequest::AcquireWriter {
            session: legacy_session.clone(),
        });
        assert!(
            current.receive().get("error").is_some(),
            "legacy locator could still acquire the transferred slot"
        );
        let SessionStorageResponse::Session { descriptor } =
            current.execute(SessionStorageRequest::Open {
                path: source.clone(),
            })
        else {
            panic!("no migrated descriptor");
        };
        assert_eq!(descriptor.parent_session_id, parent_session_id);
        assert_eq!(descriptor.session.session_id, legacy_session.session_id);
        assert_ne!(descriptor.session, legacy_session);
        let session = descriptor.session;
        assert_eq!(
            current.execute(SessionStorageRequest::CommitStatus {
                session: session.clone(),
                operation_id: base_commit.operation_id,
            }),
            SessionStorageResponse::CommitStatus {
                ack: Some(base_ack.clone()),
            }
        );
        let SessionStorageResponse::Writer { lease, revision } =
            current.execute(SessionStorageRequest::AcquireWriter {
                session: session.clone(),
            })
        else {
            panic!("no migrated writer");
        };
        assert_ne!(lease.generation, legacy_generation);
        assert_eq!(revision, base_ack.revision);
        let committed_message = CanonicalMessage::text(MessageRole::User, "durable without ACK");
        let mut commit = append(lease, revision, committed_message.clone());
        current.send(&SessionStorageRequest::Commit {
            commit: commit.clone(),
        });
        // Output starts only after SQLite has committed the row and revision.
        // Kill the process before the client receives a complete acknowledgement.
        let mut first = [0];
        current.output.read_exact(&mut first).unwrap();
        assert_eq!(first, [b'{']);
        current.kill();

        // An activation retry can observe the published owner after appends.
        activate(&source, &session);
        let mut resumed = Client::new(legacy_module);
        let SessionStorageResponse::CommitStatus { ack: Some(ack) } =
            resumed.execute(SessionStorageRequest::CommitStatus {
                session: session.clone(),
                operation_id: commit.operation_id,
            })
        else {
            panic!("migrated commit did not survive worker death");
        };
        assert_eq!(
            ack.revision,
            StorageRevision {
                session_seq: 2,
                history_revision: 2,
            }
        );
        let SessionStorageResponse::Writer { lease, revision } =
            resumed.execute(SessionStorageRequest::AcquireWriter {
                session: session.clone(),
            })
        else {
            panic!("migrated writer did not reopen");
        };
        assert_eq!(revision, ack.revision);
        commit.lease = lease;
        assert_eq!(
            resumed.execute(SessionStorageRequest::Commit { commit }),
            SessionStorageResponse::Committed { ack: ack.clone() }
        );
        let SessionStorageResponse::Snapshot { snapshot } =
            resumed.execute(SessionStorageRequest::OpenSnapshot { session })
        else {
            panic!("no cold migrated snapshot");
        };
        let SessionStorageResponse::Conversation { conversation } =
            resumed.execute(SessionStorageRequest::ReadConversation {
                snapshot,
                point: StorageHistoryPoint::Current,
            })
        else {
            panic!("could not read base and tail through ordinary storage");
        };
        assert_eq!(conversation.messages, [base_message, committed_message]);
        assert_eq!(conversation.revision, ack.revision);
        assert_eq!(fs::read(&legacy_journal).unwrap(), frozen);
    }
}
