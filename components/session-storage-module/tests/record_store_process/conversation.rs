use std::path::Path;

use proteus_contracts::{
    contracts::StorageRevision, domain::ExecutionId, record_store::conversation as wire,
};
use record_store::{
    sqlite_conversation as disk,
    sqlite_stage::{StageIdentity, StageRecord, verify_stage, write_stage},
};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{Client, LogId, Read, assert_denied, private_root};

const SOURCE_ROWS: [(&str, &[u8]); 2] = [
    (
        "00000000-0000-4000-8000-000000000101",
        b"{\n  \"role\":\"user\",\"text\":\"older request\"\n}",
    ),
    (
        "00000000-0000-4000-8000-000000000102",
        b"{\"role\":\"assistant\",\"text\":\"older reply\"}",
    ),
];

struct Fixture {
    staged: tempfile::TempDir,
    carrier: tempfile::TempDir,
    launch: wire::Launch,
    disk_binding: disk::ConversationBinding,
}

impl Fixture {
    fn new() -> Self {
        let staged = private_root();
        let carrier = private_root();
        let binding = wire::Binding {
            scope: Uuid::new_v4(),
            log_id: LogId::from_uuid(Uuid::new_v4()),
            session_id: Uuid::new_v4(),
            incarnation: Uuid::new_v4(),
        };
        let stage = write_stage(
            &staged.path().join("stage.sqlite"),
            &stage_identity(&binding.scope.to_string()),
            SOURCE_ROWS.map(|(key, body)| StageRecord { key, body }),
        )
        .unwrap();
        let launch = wire::Launch {
            binding,
            base_history_revision: 4,
            base_seal_sha256: wire::Sha256::new(stage.seal_sha256).unwrap(),
            expected_head: wire::ExpectedHead::SealedBase {},
            mode: wire::LaunchMode::ContinueExisting,
        };
        let disk_binding = disk::ConversationBinding {
            scope: binding.scope,
            log_id: binding.log_id.into_uuid(),
            session_id: binding.session_id,
            generation: binding.incarnation,
            base_history_revision: launch.base_history_revision,
            base_seal_sha256: launch.base_seal_sha256.as_str().to_owned(),
        };
        drop(disk::SqliteConversationWriter::create(carrier.path(), &disk_binding).unwrap());
        let fixture = Self {
            staged,
            carrier,
            launch,
            disk_binding,
        };
        fixture.verify_source();
        fixture
    }

    fn verify_source(&self) {
        let binding = self.launch.binding;
        let mut position = 0;
        verify_stage(
            &self.staged.path().join("stage.sqlite"),
            &stage_identity(&binding.scope.to_string()),
            self.launch.base_seal_sha256.as_str(),
            |sequence, key, body| {
                assert_eq!(sequence, position as u64 + 1);
                assert_eq!((key, body), SOURCE_ROWS[position]);
                position += 1;
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(position, SOURCE_ROWS.len());
    }
}

fn stage_identity(scope: &str) -> StageIdentity<'_> {
    // The donor's log and incarnation differ from the receiving writer's.
    StageIdentity {
        scope,
        log_id: "00000000-0000-4000-8000-000000000103",
        incarnation: "00000000-0000-4000-8000-000000000104",
        source_manifest: b"{\"source\":\"verified synthetic history\",\"history_revision\":4}",
    }
}

fn export(launch: &wire::Launch) -> Value {
    json!({
        "slot":wire::SLOT, "module_id":wire::MODULE_ID, "contract_version":wire::CONTRACT_VERSION,
        "composition":"select_one", "module_config":launch, "host_features":[]
    })
}

fn owner() -> wire::AttemptOwner {
    wire::AttemptOwner {
        opened_id: Uuid::new_v4(),
        execution_id: ExecutionId::from_uuid(Uuid::new_v4()),
        terminal_operation_id: Uuid::new_v4(),
    }
}

fn body(value: &str) -> wire::BoundedBody {
    wire::BoundedBody::new(value.to_owned()).unwrap()
}

fn start(root: &Path, launch: &wire::Launch) -> Client {
    let mut client = Client::start_in_mode(root, Some(wire::WORKER_CONTROL));
    let reply = client.initialize(vec![export(launch)]).unwrap();
    assert_eq!(
        reply["result"]["exports"],
        json!([{
            "slot":wire::SLOT, "module_id":wire::MODULE_ID, "contract_version":wire::CONTRACT_VERSION,
            "composition":"select_one", "module_features":[], "config_schema":null
        }]),
        "{reply}"
    );
    client
}

fn send(client: &mut Client, request: &wire::Request) {
    client.send_export(wire::SLOT, wire::MODULE_ID, wire::METHOD, json!(request));
}

fn call(client: &mut Client, binding: wire::Binding, request: wire::Operation) -> wire::Outcome {
    let request = wire::Request { binding, request };
    send(client, &request);
    let frame = client.read().unwrap();
    assert!(frame.get("error").is_none(), "{frame}");
    let response: wire::Response = serde_json::from_value(frame["result"].clone()).unwrap();
    response.validate_for(&request).unwrap();
    response.response
}

#[test]
fn lost_reply_recovers_exact_terminal_without_repeating_a_turn() {
    let fixture = Fixture::new();
    let root = fixture.carrier.path();
    let binding = fixture.launch.binding;
    let predecessor = fixture.launch.expected_revision();
    let owner = owner();
    let mut client = start(root, &fixture.launch);
    assert_denied(
        Client::start_in_mode(root, Some(wire::WORKER_CONTROL))
            .initialize(vec![export(&fixture.launch)]),
    );

    assert!(matches!(
        call(
            &mut client,
            binding,
            wire::Operation::TerminalStatus { owner }
        ),
        wire::Outcome::Absent { .. }
    ));
    assert!(matches!(
        call(
            &mut client,
            binding,
            wire::Operation::Open {
                owner,
                predecessor,
                body: body("{\"turn\":\"opened\"}")
            }
        ),
        wire::Outcome::Opened { .. }
    ));
    assert!(matches!(
        call(
            &mut client,
            binding,
            wire::Operation::Fact {
                owner,
                fact_id: Uuid::new_v4(),
                prior_count: 0,
                body: body("{\"fact\":1}")
            }
        ),
        wire::Outcome::FactStored { fact_count: 1, .. }
    ));
    assert!(matches!(
        call(
            &mut client,
            binding,
            wire::Operation::TerminalStatus { owner }
        ),
        wire::Outcome::Unconfirmed { fact_count: 1, .. }
    ));

    let output = body("{\n  \"text\": \"first accepted ответ\"\n}  ");
    let finish = wire::Operation::Finish {
        owner,
        predecessor,
        fact_count: 1,
        next_history_revision: 5,
        body: output.clone(),
    };
    let mut stale = finish.clone();
    if let wire::Operation::Finish {
        predecessor,
        next_history_revision,
        ..
    } = &mut stale
    {
        predecessor.history_revision = 3;
        *next_history_revision = 4;
    }
    send(
        &mut client,
        &wire::Request {
            binding,
            request: stale,
        },
    );
    assert_denied(client.read());
    send(
        &mut client,
        &wire::Request {
            binding,
            request: finish.clone(),
        },
    );
    // Publication of the first response byte proves transport started. Losing
    // the remainder gives the host no terminal receipt from the first process.
    let mut first_byte = [0];
    client.output.read_exact(&mut first_byte).unwrap();
    assert_eq!(first_byte, [b'{']);
    client.kill();

    let stored_owner = disk::AttemptOwner {
        opened_id: owner.opened_id,
        execution_id: owner.execution_id.into_uuid(),
        terminal_operation_id: owner.terminal_operation_id,
    };
    let disk::OwnedTerminalStatus::Committed {
        receipt,
        body: stored_bytes,
        ..
    } = disk::read_owned_terminal_status(root, &fixture.disk_binding, stored_owner).unwrap()
    else {
        panic!("no committed terminal on cold disk")
    };
    assert_eq!(stored_bytes, output.as_bytes());
    assert_eq!(
        receipt.current,
        disk::Boundary {
            sequence: 1,
            history_revision: 5
        }
    );
    let current = StorageRevision {
        session_seq: 1,
        history_revision: 5,
    };
    let expected = wire::TerminalReceipt {
        owner,
        predecessor,
        current,
        record_sha256: wire::Sha256::new(receipt.record_sha256).unwrap(),
        body_sha256: wire::Sha256::of_bytes(&stored_bytes),
    };
    // The previously selected base cannot start a replacement writer now.
    assert_denied(
        Client::start_in_mode(root, Some(wire::WORKER_CONTROL))
            .initialize(vec![export(&fixture.launch)]),
    );
    let restart = wire::Launch {
        expected_head: wire::ExpectedHead::Terminal {
            receipt: expected.clone(),
        },
        ..fixture.launch.clone()
    };
    let mut client = start(root, &restart);
    let terminal = wire::Terminal {
        receipt: expected,
        body: output,
    };
    assert_eq!(
        call(
            &mut client,
            binding,
            wire::Operation::TerminalStatus { owner }
        ),
        wire::Outcome::Committed {
            terminal: terminal.clone()
        }
    );
    assert_eq!(
        call(&mut client, binding, finish),
        wire::Outcome::Finished { terminal }
    );
    fixture.verify_source();
}

#[test]
fn conversation_export_requires_the_private_exact_binding() {
    let fixture = Fixture::new();
    let root = fixture.carrier.path();
    let mut stock = Client::start_in_mode(root, None);
    assert_denied(stock.initialize(vec![export(&fixture.launch)]));
    let mut advertised_root = export(&fixture.launch);
    advertised_root["module_config"]["root"] = json!(".");
    assert_denied(
        Client::start_in_mode(root, Some(wire::WORKER_CONTROL)).initialize(vec![advertised_root]),
    );
    let mut mixed = Client::start_in_mode(root, Some(wire::WORKER_CONTROL));
    assert_denied(mixed.initialize(vec![
        export(&fixture.launch),
        json!({"slot":"session_storage","module_id":"sqlite","contract_version":"v2",
            "composition":"select_one","module_config":{},"host_features":[]}),
    ]));
    let mut foreign = fixture.launch.clone();
    foreign.binding.incarnation = Uuid::new_v4();
    assert_denied(
        Client::start_in_mode(root, Some(wire::WORKER_CONTROL)).initialize(vec![export(&foreign)]),
    );
    let mut client = start(root, &fixture.launch);
    let request = wire::Request {
        binding: foreign.binding,
        request: wire::Operation::TerminalStatus { owner: owner() },
    };
    send(&mut client, &request);
    assert_denied(client.read());
    fixture.verify_source();
}
