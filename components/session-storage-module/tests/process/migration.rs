use std::{fs, path::Path, process::Output};

use super::*;

fn maintenance(arguments: &[&Path]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_proteus-session-storage-module"))
        .args(arguments)
        .env_remove(proteus_contracts::record_store::INTERNAL_WORKER_ENV)
        .output()
        .unwrap()
}

fn successful_json(output: Output) -> Value {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn prepares_and_cold_verifies_both_real_stock_formats_under_the_old_lease() {
    for module in ["jsonl", "sqlite"] {
        let config = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let transfer = tempfile::tempdir().unwrap();
        let destination = transfer.path().join("prepared");
        let id = new_session_id();
        let mut old = Client::legacy(module);
        let SessionStorageResponse::Session { descriptor } =
            old.execute(SessionStorageRequest::Create {
                config_root: config.path().into(),
                workspace_path: workspace.path().into(),
                session_id: id,
                parent_session_id: None,
            })
        else {
            panic!("no stock session");
        };
        let source = descriptor.local_path.unwrap();
        let journal = descriptor.record_location.unwrap();
        let session = descriptor.session;
        let SessionStorageResponse::Writer { lease, revision } =
            old.execute(SessionStorageRequest::AcquireWriter {
                session: session.clone(),
            })
        else {
            panic!("no stock writer");
        };
        let message = CanonicalMessage::text(MessageRole::User, "saved before migration");
        let SessionStorageResponse::Committed { ack } =
            old.execute(SessionStorageRequest::Commit {
                commit: StorageCommit {
                    lease: lease.clone(),
                    operation_id: new_record_id(),
                    expected: revision,
                    timestamp_ms: 42,
                    attribution: StorageRecordAttribution {
                        execution_id: None,
                        thread_id: Some(new_thread_id()),
                        turn_id: None,
                    },
                    entry: JournalEntry::HistoryMutated(HistoryMutated {
                        previous_revision: 0,
                        new_revision: 1,
                        mutation: HistoryMutationKind::Append,
                        messages: vec![message.clone()],
                        compaction: None,
                        tool_results: vec![],
                    }),
                },
            })
        else {
            panic!("no confirmed legacy history");
        };

        let prepare = Path::new("--prepare-conversation");
        let uuid = id.to_string();
        let arguments = [
            prepare,
            source.as_path(),
            Path::new(&uuid),
            destination.as_path(),
        ];
        assert!(!maintenance(&arguments).status.success());
        assert!(!destination.exists());
        old.execute(SessionStorageRequest::ReleaseWriter { lease });
        old.kill();
        let old_bytes = fs::read(&journal).unwrap();

        let incorrect = new_session_id().to_string();
        assert!(
            !maintenance(&[prepare, &source, Path::new(&incorrect), &destination])
                .status
                .success()
        );
        assert!(!destination.exists());

        let prepared = successful_json(maintenance(&arguments));
        assert_eq!(prepared["launch"]["binding"]["session_id"], uuid);
        assert_eq!(prepared["source_revision"], json!(ack.revision));
        assert_eq!(prepared["rows"], 1);
        assert_eq!(
            successful_json(maintenance(&[
                Path::new("--verify-conversation"),
                &destination
            ])),
            prepared
        );
        assert!(!maintenance(&arguments).status.success());
        assert_eq!(fs::read(&journal).unwrap(), old_bytes);

        let mut old = Client::new(module);
        let SessionStorageResponse::Snapshot { snapshot } =
            old.execute(SessionStorageRequest::OpenSnapshot { session })
        else {
            panic!("no cold stock history after staging");
        };
        let SessionStorageResponse::Conversation { conversation } =
            old.execute(SessionStorageRequest::ReadConversation {
                snapshot,
                point: StorageHistoryPoint::Current,
            })
        else {
            panic!("no stock conversation after staging");
        };
        assert_eq!(conversation.revision, ack.revision);
        assert_eq!(conversation.messages, [message]);

        let source_manifest = destination.join("legacy-source.json");
        let mut changed: Value =
            serde_json::from_slice(&fs::read(&source_manifest).unwrap()).unwrap();
        changed["workspace"] = json!(workspace.path().join("different"));
        fs::write(source_manifest, serde_json::to_vec(&changed).unwrap()).unwrap();
        assert!(
            !maintenance(&[Path::new("--verify-conversation"), &destination])
                .status
                .success()
        );
    }
}
