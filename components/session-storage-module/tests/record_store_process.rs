#![cfg(all(unix, feature = "private-record-store"))]
//! Real worker process over existing v3 transport. No production fault hook.
use std::{
    fs::{self, Permissions},
    io::{BufRead, BufReader, Read, Write},
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
};

use proteus_contracts::record_store::{
    ACCEPTED, APPEND_ACCEPTED, AcceptedRead, AggregateCandidate, AggregateResult, AppendAccepted,
    CONTRACT_VERSION, INTERNAL_WORKER_ENV, LogId, MODULE_ID, ReadAccepted, RecordStoreFormat,
    RecordStoreInit, RecordStoreMode, RecordStoreReceipt, SLOT,
};
use serde_json::{Value, json};

#[cfg(feature = "private-conversation")]
#[path = "record_store_process/conversation.rs"]
mod conversation;

struct Client {
    process: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    request: u64,
}

impl Client {
    fn start(root: &Path, private: bool) -> Self {
        Self::start_in_mode(root, private.then_some("1"))
    }

    fn start_in_mode(root: &Path, mode: Option<&str>) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_proteus-session-storage-module"));
        command
            .current_dir(root)
            .env_remove(INTERNAL_WORKER_ENV)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        if let Some(mode) = mode {
            command.env(INTERNAL_WORKER_ENV, mode);
        }
        let mut process = command.spawn().unwrap();
        Self {
            input: process.stdin.take().unwrap(),
            output: BufReader::new(process.stdout.take().unwrap()),
            process,
            request: 0,
        }
    }

    fn write(&mut self, frame: &Value) {
        serde_json::to_writer(&mut self.input, frame).unwrap();
        self.input.write_all(b"\n").unwrap();
        self.input.flush().unwrap();
    }

    fn read(&mut self) -> Option<Value> {
        let mut line = String::new();
        if self.output.read_line(&mut line).unwrap() == 0 {
            return None;
        }
        let frame: Value = serde_json::from_str(&line).unwrap();
        assert!(frame.get("method").is_none(), "worker initiated a callback");
        assert_eq!(frame["id"], format!("h:1:{}", self.request));
        Some(frame)
    }

    fn initialize(&mut self, exports: Vec<Value>) -> Option<Value> {
        self.write(
            &json!({"jsonrpc":"2.0","id":"h:1:0","method":"initialize","params":{
                "protocol_version":"proteus.component/v1","component_id":"record-store-private-test","exports":exports
            }}),
        );
        self.read()
    }

    fn send(&mut self, method: &str, params: Value) {
        self.send_export(SLOT, MODULE_ID, method, params);
    }

    fn send_export(&mut self, slot: &str, module: &str, method: &str, params: Value) {
        self.request += 1;
        let id = format!("h:1:{}", self.request);
        self.write(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":{
            "export":{"slot":slot,"module_id":module},
            "lineage":{"root_invocation_id":id,"parent_invocation_id":null,"depth":0},
            "params":params
        }}));
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        self.send(method, params);
        self.read().expect("no worker RPC result")
    }

    fn kill(&mut self) {
        if matches!(self.process.try_wait(), Ok(None)) {
            self.process.kill().unwrap();
            assert!(!self.process.wait().unwrap().success());
        }
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.kill();
    }
}

fn binding(init: RecordStoreInit) -> Value {
    json!({
        "slot": SLOT, "module_id": MODULE_ID, "contract_version": CONTRACT_VERSION,
        "composition": "select_one", "module_config": init, "host_features": []
    })
}

fn init(mode: RecordStoreMode) -> RecordStoreInit {
    RecordStoreInit {
        scope: "00000000-0000-4000-8000-000000000133".parse().unwrap(),
        log_id: LogId::from_uuid("00000000-0000-4000-8000-000000000134".parse().unwrap()),
        incarnation: "00000000-0000-4000-8000-000000000135".parse().unwrap(),
        format: RecordStoreFormat::SqliteAggregateV1,
        mode,
    }
}

fn request() -> AppendAccepted {
    AppendAccepted {
        operation_id: "00000000-0000-4000-8000-000000000136".parse().unwrap(),
        expected_sequence: 0,
        accepted: AggregateCandidate {
            schema_version: 1,
            contract: "aggregate/v1".into(),
            input_sha256: "a".repeat(64),
            result: AggregateResult {
                count: 4,
                sum: 11,
                min: -4,
                max: 10,
            },
        },
    }
}

fn ensure_handshake(client: &mut Client, init: RecordStoreInit) {
    let manifest = client.initialize(vec![binding(init)]).unwrap();
    let exports = manifest["result"]["exports"]
        .as_array()
        .expect("missing manifest exports");
    assert_eq!(exports.len(), 1);
    assert_eq!(exports[0]["slot"], SLOT);
    assert_eq!(exports[0]["module_id"], MODULE_ID);
    assert_eq!(exports[0]["contract_version"], CONTRACT_VERSION);
    assert_eq!(exports[0]["module_features"], json!([]));
}

fn private_root() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    fs::set_permissions(root.path(), Permissions::from_mode(0o700)).unwrap();
    root
}

fn assert_denied(frame: Option<Value>) {
    assert!(frame.is_none_or(|v| v.get("result").is_none() && v.get("error").is_some()));
}

#[test]
fn private_record_store_worker_returns_same_receipt_after_lost_transport() {
    let root = private_root();
    let mut first = Client::start(root.path(), true);
    ensure_handshake(&mut first, init(RecordStoreMode::CreateNew));
    let append = request();
    let read = json!(ReadAccepted {
        operation_id: append.operation_id
    });
    let absent = first.call(ACCEPTED, read.clone());
    assert_eq!(
        serde_json::from_value::<AcceptedRead>(absent["result"].clone()).unwrap(),
        AcceptedRead::VerifiedAbsent {}
    );
    first.send(APPEND_ACCEPTED, json!(&append));
    // The SDK writes success only after commit. Read only the first byte: the
    // caller has not received an application-level receipt when transport dies.
    let mut lead = [0];
    first.output.read_exact(&mut lead).unwrap();
    assert_eq!(lead, [b'{']);
    first.kill();

    let mut second = Client::start(root.path(), true);
    ensure_handshake(&mut second, init(RecordStoreMode::OpenExisting));
    let reply = second.call(ACCEPTED, read.clone());
    let AcceptedRead::VerifiedAccepted { receipt } =
        serde_json::from_value(reply["result"].clone()).unwrap()
    else {
        panic!("no durable receipt: {reply}")
    };
    assert_eq!(receipt.operation_id, append.operation_id);
    assert_eq!(receipt.accepted, append.accepted);
    assert_eq!(receipt.sequence, 1);
    assert_eq!(
        serde_json::from_value::<RecordStoreReceipt>(
            second.call(APPEND_ACCEPTED, json!(&append))["result"].clone()
        )
        .unwrap(),
        receipt
    );
    let mut changed = append.clone();
    changed.expected_sequence = 1;
    assert_denied(Some(second.call(APPEND_ACCEPTED, json!(&changed))));
    assert_denied(Some(second.call(
        ACCEPTED,
        json!({"operation_id":append.operation_id,"path":"."}),
    )));
    assert_denied(Some(second.call("execute", json!({}))));

    let mut following = append;
    following.operation_id = "00000000-0000-4000-8000-000000000137".parse().unwrap();
    following.expected_sequence = 1;
    assert_eq!(
        second.call(APPEND_ACCEPTED, json!(following))["result"]["sequence"],
        2
    );
    assert_eq!(
        second.call(ACCEPTED, read)["result"],
        json!(AcceptedRead::VerifiedAccepted { receipt })
    );
    assert!(!root.path().join("sessions").exists());
}

#[test]
fn private_worker_refuses_missing_binding_mixed_exports_and_wrong_incarnation() {
    let root = private_root();
    let create = init(RecordStoreMode::CreateNew);
    let public = tempfile::tempdir().unwrap();
    fs::set_permissions(public.path(), Permissions::from_mode(0o755)).unwrap();
    assert_denied(Client::start(public.path(), true).initialize(vec![binding(create)]));
    assert!(!public.path().join("record-store-v1").exists());
    let existing = init(RecordStoreMode::OpenExisting);
    let mut stock = Client::start(root.path(), false);
    assert_denied(stock.initialize(vec![binding(create)]));
    let mut missing = Client::start(root.path(), true);
    assert_denied(missing.initialize(vec![binding(existing)]));
    let mut mixed = Client::start(root.path(), true);
    assert_denied(mixed.initialize(vec![
        binding(create),
        json!({"slot":"session_storage","module_id":"sqlite","contract_version":"v1",
            "composition":"select_one","module_config":{},"host_features":[]}),
    ]));
    assert!(!root.path().join("record-store-v1").exists());

    let mut owner = Client::start(root.path(), true);
    ensure_handshake(&mut owner, create);
    let mut repeated = Client::start(root.path(), true);
    assert_denied(repeated.initialize(vec![binding(create)]));
    let mut foreign = Client::start(root.path(), true);
    let other = RecordStoreInit {
        incarnation: create.scope,
        ..existing
    };
    assert_denied(foreign.initialize(vec![binding(other)]));
    let mut unknown = Client::start(root.path(), true);
    let mut forbidden = binding(existing);
    forbidden["module_config"]["root"] = json!(".");
    assert_denied(unknown.initialize(vec![forbidden]));
}
