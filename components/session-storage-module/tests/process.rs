//! Real SDK process boundary: transport loss cannot duplicate a durable record.
use proteus_contracts::{
    contracts::*,
    domain::{new_record_id, new_session_id, new_thread_id},
    model_standard::{CanonicalMessage, MessageRole},
    storage::journal::*,
};
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Read, Write},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
};

#[cfg(all(unix, feature = "private-conversation"))]
#[path = "process/conversation_lifecycle.rs"]
mod conversation_lifecycle;
struct Client {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    sequence: u64,
    module: String,
}
impl Client {
    fn new(module: &str) -> Self {
        Self::with_features(module, &[]).0
    }

    fn with_features(module: &str, host_features: &[&str]) -> (Self, Value) {
        Self::configured(module, host_features, json!({}))
    }

    fn configured(module: &str, host_features: &[&str], config: Value) -> (Self, Value) {
        let (client, manifest) = Self::initialize(module, host_features, config);
        (client, manifest["module_features"].clone())
    }

    fn initialize(module: &str, host_features: &[&str], config: Value) -> (Self, Value) {
        let mut child = Command::new(env!("CARGO_BIN_EXE_proteus-session-storage-module"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        let output = BufReader::new(child.stdout.take().unwrap());
        let mut this = Self {
            child,
            input,
            output,
            sequence: 0,
            module: module.into(),
        };
        let init = json!({"jsonrpc":"2.0","id":"h:1:0","method":"initialize","params":{
            "protocol_version":"proteus.component/v1","component_id":"storage-test","exports":[{"slot":"session_storage","module_id":module,
            "contract_version":"v1","composition":"select_one","module_config":config,"host_features":host_features}]}});
        this.send_frame(&init);
        let response = this.receive();
        assert!(response.get("result").is_some(), "{response}");
        (this, response["result"]["exports"][0].clone())
    }
    fn send_frame(&mut self, frame: &Value) {
        serde_json::to_writer(&mut self.input, frame).unwrap();
        self.input.write_all(b"\n").unwrap();
        self.input.flush().unwrap();
    }
    fn receive(&mut self) -> Value {
        let mut line = String::new();
        assert_ne!(self.output.read_line(&mut line).unwrap(), 0);
        serde_json::from_str(&line).unwrap()
    }
    fn send(&mut self, request: &SessionStorageRequest) {
        self.send_params(serde_json::to_value(request).unwrap());
    }
    fn send_params(&mut self, request: Value) {
        self.sequence += 1;
        let id = format!("h:1:{}", self.sequence);
        let frame = json!({"jsonrpc":"2.0","id":id,"method":"execute","params":{
            "export":{"slot":"session_storage","module_id":self.module},
            "lineage":{"root_invocation_id":id,"parent_invocation_id":null,"depth":0},"params":request}});
        self.send_frame(&frame);
    }
    fn execute(&mut self, request: SessionStorageRequest) -> SessionStorageResponse {
        self.send(&request);
        let value = self.receive();
        assert!(value.get("error").is_none(), "{value}");
        serde_json::from_value(value["result"].clone()).unwrap()
    }
    fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
impl Drop for Client {
    fn drop(&mut self) {
        self.kill();
    }
}

#[test]
fn storage_has_one_format_and_no_format_options() {
    let (_, manifest) = Client::initialize("conversation", &[], json!({}));
    assert!(manifest["config_schema"].is_null());
    for command in [
        "--rollback-conversation",
        "--prepare-conversation",
        "--activate-conversation",
        "--verify-conversation",
        "--compact-archive",
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_proteus-session-storage-module"))
            .arg(command)
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(
            String::from_utf8_lossy(&output.stderr)
                .contains("usage: proteus-session-storage-module [--version]")
        );
    }
}

#[test]
fn provisional_display_tail_requires_negotiation() {
    let config = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let offered = [SESSION_STORAGE_DISPLAY_TAIL_FEATURE];
    for (module, features, supported) in [
        ("conversation", offered.as_slice(), true),
        ("conversation", &[], false),
    ] {
        let (mut client, manifest) = Client::with_features(module, features);
        let expected = if supported { json!(offered) } else { json!([]) };
        assert_eq!(manifest, expected);
        let SessionStorageResponse::Session { descriptor } =
            client.execute(SessionStorageRequest::Create {
                config_root: config.path().into(),
                workspace_path: workspace.path().into(),
                session_id: new_session_id(),
                parent_session_id: None,
            })
        else {
            panic!("expected reserved session descriptor");
        };
        let request = SessionStorageRequest::ReadDisplayTail {
            session: descriptor.session,
            source: None,
        };
        if supported {
            assert_eq!(
                client.execute(request),
                SessionStorageResponse::DisplayTail {
                    records: vec![],
                    source_matches: false,
                }
            );
        } else {
            client.send(&request);
            assert!(client.receive().get("error").is_some());
        }
        assert!(!descriptor.local_path.unwrap().exists());
    }
}

#[test]
fn committed_record_survives_process_death_before_application_receives_ack() {
    let module = "conversation";
    let config = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let mut client = Client::new(module);
    let SessionStorageResponse::Session { descriptor } =
        client.execute(SessionStorageRequest::Create {
            config_root: config.path().into(),
            workspace_path: workspace.path().into(),
            session_id: new_session_id(),
            parent_session_id: None,
        })
    else {
        panic!()
    };
    let SessionStorageResponse::Writer { lease, revision } =
        client.execute(SessionStorageRequest::AcquireWriter {
            session: descriptor.session.clone(),
        })
    else {
        panic!()
    };
    let message = CanonicalMessage::text(MessageRole::User, "one confirmed effect");
    let commit = StorageCommit {
        lease,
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
    };
    client.send(&SessionStorageRequest::Commit {
        commit: commit.clone(),
    });
    // SDK starts output only after execute has completed its durable transaction.
    // Discard the transport while the application still has no complete ACK.
    let mut first = [0];
    client.output.read_exact(&mut first).unwrap();
    assert_eq!(first[0], b'{');
    client.kill();
    let mut resumed = Client::new(module);
    let SessionStorageResponse::CommitStatus { ack: Some(ack) } =
        resumed.execute(SessionStorageRequest::CommitStatus {
            session: descriptor.session.clone(),
            operation_id: commit.operation_id,
        })
    else {
        panic!()
    };
    assert_eq!(
        ack.revision,
        StorageRevision {
            session_seq: 1,
            history_revision: 1
        }
    );
    let SessionStorageResponse::Writer { lease, .. } =
        resumed.execute(SessionStorageRequest::AcquireWriter {
            session: descriptor.session.clone(),
        })
    else {
        panic!()
    };
    let mut retry = commit;
    retry.lease = lease;
    assert_eq!(
        resumed.execute(SessionStorageRequest::Commit { commit: retry }),
        SessionStorageResponse::Committed { ack }
    );
    let SessionStorageResponse::Snapshot { snapshot } =
        resumed.execute(SessionStorageRequest::OpenSnapshot {
            session: descriptor.session,
        })
    else {
        panic!()
    };
    let SessionStorageResponse::Conversation { conversation } =
        resumed.execute(SessionStorageRequest::ReadConversation {
            snapshot,
            point: StorageHistoryPoint::Current,
        })
    else {
        panic!()
    };
    assert_eq!(conversation.messages, [message]);
    assert_eq!(conversation.revision.session_seq, 1);
}

#[test]
fn unmaterialized_create_survives_worker_restart_with_parent_identity() {
    let module = "conversation";
    let config = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let parent = new_session_id();
    let mut client = Client::new(module);
    let SessionStorageResponse::Session { descriptor } =
        client.execute(SessionStorageRequest::Create {
            config_root: config.path().into(),
            workspace_path: workspace.path().into(),
            session_id: new_session_id(),
            parent_session_id: Some(parent),
        })
    else {
        panic!()
    };
    assert!(!descriptor.local_path.as_ref().unwrap().exists());
    client.kill();
    let mut client = Client::new(module);
    let SessionStorageResponse::Writer { lease, revision } =
        client.execute(SessionStorageRequest::AcquireWriter {
            session: descriptor.session.clone(),
        })
    else {
        panic!()
    };
    assert_eq!(revision, StorageRevision::default());
    let SessionStorageResponse::Session { descriptor: opened } =
        client.execute(SessionStorageRequest::Open {
            path: descriptor.local_path.unwrap(),
        })
    else {
        panic!()
    };
    assert_eq!(opened.parent_session_id, Some(parent));
    assert_eq!(opened.session, descriptor.session);
    client.execute(SessionStorageRequest::ReleaseWriter { lease });
}

#[test]
fn cache_writes_keep_wire_replies_and_admission_at_the_builtin_boundary() {
    let module = "conversation";
    let config = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let mut client = Client::new(module);
    let SessionStorageResponse::Session { descriptor } =
        client.execute(SessionStorageRequest::Create {
            config_root: config.path().into(),
            workspace_path: workspace.path().into(),
            session_id: new_session_id(),
            parent_session_id: None,
        })
    else {
        panic!()
    };
    let dir = descriptor.local_path.unwrap();
    let session = descriptor.session;
    let SessionStorageResponse::Writer { lease, .. } =
        client.execute(SessionStorageRequest::AcquireWriter {
            session: session.clone(),
        })
    else {
        panic!()
    };
    let SessionStorageResponse::Snapshot { snapshot } =
        client.execute(SessionStorageRequest::OpenSnapshot {
            session: session.clone(),
        })
    else {
        panic!()
    };

    let cache_files = || {
        std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                let name = path.file_name().unwrap().to_string_lossy();
                name.starts_with(".storage-cache-") && name.ends_with(".json")
            })
            .collect::<Vec<_>>()
    };
    // Snapshot verification publishes a separate source tag. Writing the
    // requested page must add exactly one document without replacing the tag.
    let [marker] = <[_; 1]>::try_from(cache_files()).unwrap();
    let tag = std::fs::read(&marker).unwrap();
    let digest: String = serde_json::from_slice(&tag).unwrap();
    assert_eq!(digest.len(), 64);
    assert!(digest.bytes().all(|b| b.is_ascii_hexdigit()));
    let key = "display-revision-test";
    let value = json!({
        "pages": ["é🦀\n\u{0000}", {"text": "Z".repeat(128 * 1024)}],
        "summary": {"messages": 2}
    });
    let etag = storage_value_etag(&value).unwrap();
    let write =
        |key: &str, source: StorageSnapshot, value: Value| SessionStorageRequest::WriteCache {
            session: session.clone(),
            key: key.into(),
            source,
            value,
        };
    client.send(&write(key, snapshot.clone(), value.clone()));
    let reply = client.receive();
    assert_eq!(
        reply["result"],
        serde_json::to_value(SessionStorageResponse::CacheWritten {
            etag: Some(etag.clone()),
        })
        .unwrap()
    );

    let files = cache_files();
    assert_eq!(files.len(), 2);
    let document = files.iter().find(|path| **path != marker).unwrap();
    assert_eq!(std::fs::read(&marker).unwrap(), tag);
    let saved = format!(
        r#"{{"etag":"{etag}","source":{},"value":{}}}"#,
        serde_json::to_string(&snapshot).unwrap(),
        serde_json::to_string(&value).unwrap()
    );
    assert_eq!(std::fs::read(document).unwrap(), saved.as_bytes());

    let mut wrong_session = snapshot.clone();
    wrong_session.session.session_id = new_session_id();
    for (request, message) in [
        (
            write(".", wrong_session, json!({"different": true})),
            "storage cache source belongs to another session",
        ),
        (
            write(".", snapshot.clone(), json!({"different": true})),
            "invalid storage metadata key",
        ),
    ] {
        let expected = request.validate().unwrap_err();
        assert_eq!(expected.to_string(), message);
        client.send(&request);
        let reply = client.receive();
        assert!(reply.get("result").is_none(), "{reply}");
        assert_eq!(reply["error"]["code"].as_i64(), Some(-32_000));
        assert_eq!(reply["error"]["message"].as_str(), Some(message));
    }

    let mut stale = snapshot.clone();
    stale.content_sha256 = if stale.content_sha256 == "0".repeat(64) {
        "1".repeat(64)
    } else {
        "0".repeat(64)
    };
    let stale = write(key, stale, json!({"different": true}));
    stale.validate().unwrap();
    assert_eq!(
        client.execute(stale),
        SessionStorageResponse::CacheWritten { etag: None }
    );
    assert_eq!(std::fs::read(document).unwrap(), saved.as_bytes());
    assert_eq!(
        client.execute(SessionStorageRequest::ReadCache {
            session,
            key: key.into(),
            source: Some(snapshot),
        }),
        SessionStorageResponse::Metadata {
            document: Some(StorageMetadataDocument { etag, value }),
        }
    );
    client.execute(SessionStorageRequest::ReleaseWriter { lease });
}

#[cfg(unix)]
#[test]
fn attachment_retention_requires_mutual_negotiation_and_never_creates_a_draft() {
    let module = "conversation";
    let config = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let (mut old, features) = Client::with_features(module, &[]);
    assert_eq!(features, json!([]));
    let SessionStorageResponse::Session { descriptor } =
        old.execute(SessionStorageRequest::Create {
            config_root: config.path().into(),
            workspace_path: workspace.path().into(),
            session_id: new_session_id(),
            parent_session_id: None,
        })
    else {
        panic!()
    };
    let request = SessionStorageRequest::InspectAttachmentRetention {
        session: descriptor.session.clone(),
    };
    old.send(&request);
    assert!(old.receive().get("error").is_some());
    let offered = [SESSION_STORAGE_ATTACHMENT_RETENTION_FEATURE];
    let (mut current, features) = Client::with_features(module, &offered);
    assert_eq!(features, json!(offered));
    assert_eq!(
        current.execute(request.clone()),
        SessionStorageResponse::AttachmentRetention {
            report: AttachmentRetention::RetainAll {
                reason: RetentionHold::Unverified
            },
        }
    );
    assert!(!descriptor.local_path.unwrap().exists());
    let SessionStorageResponse::Writer { lease, .. } =
        old.execute(SessionStorageRequest::AcquireWriter {
            session: descriptor.session,
        })
    else {
        panic!()
    };
    assert_eq!(
        current.execute(request),
        SessionStorageResponse::AttachmentRetention {
            report: AttachmentRetention::RetainAll {
                reason: RetentionHold::Active
            },
        }
    );
    old.execute(SessionStorageRequest::ReleaseWriter { lease });
}
