#[path = "fixtures/session_storage.rs"]
mod session_storage;

use std::{
    collections::HashSet,
    future::pending,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use async_trait::async_trait;
use proteus_contracts::standard_process_authority::current_process_contract_authority;
use proteus_contracts::{
    contracts::{
        CONTEXT_HOST_PROVIDER_METHOD, CancellationToken, ModelCallOrigin,
        OPERATION_HOST_COMPLETE_MODEL_METHOD, OperationOwner, UserInputRequest, UserInputResponse,
        UserInputTransport, WORKFLOW_HOST_COMPLETE_MODEL_METHOD, WORKFLOW_HOST_EXECUTE_TOOL_METHOD,
    },
    domain::{ToolCall, new_call_id},
    model_standard::ContentPart,
};
use proteus_core::{
    core::{
        AgentRuntime, AppConfig, JOURNAL_FILE, JournalEntry, ModelResponseOutcome, ModuleCatalog,
        ToolCallRecordPhase, TurnSettlementStatus,
    },
    process_adapters::ProcessComponentConfig,
};
use serde_json::json;
use tokio::sync::Notify;

const COMPONENT_ID: &str = "reference-agent";

fn workspace_file(path: &str) -> PathBuf {
    PathBuf::from(
        std::env::var_os("PROTEUS_TEST_HARNESS_ROOT").expect("run python3 scripts/test.py"),
    )
    .join(path)
}

fn worker_binary() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_proteus-reference-module"))
}

fn install_pid_recording_command(config: &mut AppConfig, marker: &Path) {
    let component = config
        .components
        .get(COMPONENT_ID)
        .expect("one-component profile")
        .clone();
    let mut value = serde_json::to_value(component).expect("component value");
    value["command"] = json!("/bin/sh");
    value["args"] = json!([
        "-c",
        "printf '%s\\n' \"$$\" >> \"$1\"\nexec \"$2\"",
        "p4-reference-agent",
        marker,
        worker_binary(),
    ]);
    config.components.insert(
        COMPONENT_ID.to_owned(),
        serde_json::from_value::<ProcessComponentConfig>(value).expect("instrumented component"),
    );
}

fn recorded_pids(marker: &Path) -> Vec<u32> {
    std::fs::read_to_string(marker)
        .expect("pid marker")
        .lines()
        .map(|line| line.parse::<u32>().expect("numeric worker pid"))
        .collect()
}

fn assert_separate_slot_authority(config: &AppConfig) {
    let component = config
        .components
        .get(COMPONENT_ID)
        .expect("one-component profile");
    let slots = component
        .exports()
        .map(|(slot, _, _)| slot)
        .collect::<HashSet<_>>();
    assert_eq!(
        slots,
        HashSet::from([
            "model",
            "workflow",
            "context_provider",
            "context",
            "policy",
            "hook",
            "tool",
        ])
    );

    let workflow = current_process_contract_authority("workflow").expect("workflow authority");
    let context = current_process_contract_authority("context").expect("context authority");
    let hook = current_process_contract_authority("hook").expect("hook authority");
    let tool = current_process_contract_authority("tool").expect("tool authority");

    assert!(workflow.allows_host_method(WORKFLOW_HOST_COMPLETE_MODEL_METHOD));
    assert!(workflow.allows_host_method(WORKFLOW_HOST_EXECUTE_TOOL_METHOD));
    assert!(!workflow.allows_host_method(CONTEXT_HOST_PROVIDER_METHOD));
    assert!(context.allows_host_method(CONTEXT_HOST_PROVIDER_METHOD));
    assert!(!context.allows_host_method(WORKFLOW_HOST_COMPLETE_MODEL_METHOD));
    assert!(hook.allows_host_method(OPERATION_HOST_COMPLETE_MODEL_METHOD));
    assert!(hook.allows_host_method(WORKFLOW_HOST_EXECUTE_TOOL_METHOD));
    assert_eq!(
        tool.host_methods,
        &[
            proteus_contracts::contracts::TOOL_HOST_PUBLISH_TERMINAL_METHOD,
            proteus_contracts::contracts::OPERATION_HOST_COMPLETE_MODEL_METHOD,
            proteus_contracts::contracts::OPERATION_HOST_EXECUTE_TOOL_METHOD,
            proteus_contracts::contracts::TOOL_HOST_READ_CONVERSATION_METHOD,
            proteus_contracts::contracts::TOOL_HOST_CONVERSATION_SNAPSHOT_METHOD
        ]
    );
    assert!(tool.allows_host_method(WORKFLOW_HOST_COMPLETE_MODEL_METHOD));
}

struct BlockingUserInput {
    started: Arc<Notify>,
}

#[async_trait]
impl UserInputTransport for BlockingUserInput {
    fn can_request_user_input(&self) -> bool {
        true
    }

    async fn request_user_input(
        &self,
        _request: UserInputRequest,
    ) -> anyhow::Result<UserInputResponse> {
        self.started.notify_one();
        pending::<anyhow::Result<UserInputResponse>>().await
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_component_profile_preserves_pid_authority_cancellation_and_cold_journal() {
    let config_root = tempfile::tempdir().expect("config root");
    let workspace = tempfile::tempdir().expect("workspace");
    let marker = config_root.path().join("component-pids.txt");
    let config_path = config_root.path().join("config.toml");
    let profile_path = workspace_file("examples/configs/proteus.one-component.example.toml");
    let mut config = AppConfig::load(Some(&profile_path))
        .await
        .expect("one-component profile loads");
    crate::session_storage::configure(&mut config);
    install_pid_recording_command(&mut config, &marker);
    assert_separate_slot_authority(&config);
    std::fs::write(
        workspace.path().join("probe.txt"),
        "P4 tool call stayed in the shared component.\n",
    )
    .expect("probe file");

    let user_input_started = Arc::new(Notify::new());
    let runtime = Arc::new(
        AgentRuntime::builder(config.clone(), workspace.path().to_path_buf())
            .with_config_path(Some(&config_path))
            .with_module_catalog(ModuleCatalog::from_config(&config).expect("module catalog"))
            .with_user_input(Arc::new(BlockingUserInput {
                started: Arc::clone(&user_input_started),
            }))
            .build_async()
            .await
            .expect("one-component runtime"),
    );
    let initial_pids = recorded_pids(&marker);
    assert_eq!(
        initial_pids.len(),
        1,
        "catalog bootstrap starts one process"
    );
    let live_pid = initial_pids[0];

    let cancellation = CancellationToken::new();
    let canceled_run = tokio::spawn({
        let runtime = Arc::clone(&runtime);
        let cancellation = cancellation.clone();
        async move {
            runtime
                .run_with_cancellation("request_user_input".to_owned(), cancellation)
                .await
        }
    });
    tokio::time::timeout(Duration::from_secs(10), user_input_started.notified())
        .await
        .expect("workflow reached blocking user-input callback");

    let sibling = tokio::time::timeout(
        Duration::from_secs(5),
        runtime.execute_tool(
            ToolCall::new(
                new_call_id(),
                "remember_fact",
                json!({"kind":"fact", "content":"independent sibling"}),
            ),
            CancellationToken::new(),
        ),
    )
    .await
    .expect("independent memory invocation did not deadlock")
    .expect("independent memory invocation");
    assert!(sibling.ok, "independent tool write must succeed");
    assert_eq!(recorded_pids(&marker), [live_pid]);

    cancellation.cancel();
    let canceled_error = tokio::time::timeout(Duration::from_secs(5), canceled_run)
        .await
        .expect("canceled workflow settled")
        .expect("canceled workflow task")
        .expect_err("first turn must be canceled");
    assert!(
        format!("{canceled_error:#}").contains("canceled"),
        "{canceled_error:#}"
    );
    // Simple context no longer echoes the task as a context chunk. Seed a
    // real recall match and verify that it survives the cold journal read.
    let fact = "after cancellation: read_file probe.txt";
    let after_cancel = runtime
        .execute_tool(
            ToolCall::new(
                new_call_id(),
                "remember_fact",
                json!({"kind":"fact", "content":fact}),
            ),
            CancellationToken::new(),
        )
        .await
        .expect("component remains usable after targeted cancellation");
    assert!(after_cancel.ok);

    let output = runtime
        .run("read_file probe.txt".to_owned())
        .await
        .expect("complete process-backed workflow turn");
    assert!(
        output
            .text
            .contains("P4 tool call stayed in the shared component")
    );
    assert_eq!(
        recorded_pids(&marker),
        [live_pid],
        "cancel, sibling and full turn must keep one generation/PID"
    );

    let session_dir = runtime.session_dir().expect("session dir").to_path_buf();
    let live_history = runtime.history().await.expect("live canonical history");
    drop(runtime);
    let journal_path = session_dir.join(JOURNAL_FILE);
    let journal_before_read = std::fs::read(&journal_path).expect("original journal bytes");
    let store = crate::session_storage::open(session_dir).expect("cold session store");
    let projection = store.load_projection().expect("canonical projection");
    assert_eq!(projection.history, live_history);
    assert!(projection.unsettled_turns.is_empty());
    assert!(projection.interrupted_model_exchanges.is_empty());

    let settlements = projection
        .records
        .iter()
        .filter_map(|record| match (&record.turn_id, &record.entry) {
            (Some(turn_id), JournalEntry::TurnSettled(settled)) => Some((*turn_id, settled)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(settlements.len(), 2);
    assert_eq!(settlements[0].1.status, TurnSettlementStatus::Canceled);
    assert_eq!(settlements[1].1.status, TurnSettlementStatus::Success);
    let canceled_turn = settlements[0].0;
    let successful_turn = settlements[1].0;

    let canceled_calls = projection
        .records
        .iter()
        .filter_map(|record| match &record.entry {
            JournalEntry::ToolCallRecorded(tool)
                if record.turn_id == Some(canceled_turn)
                    && matches!(tool.phase, ToolCallRecordPhase::Requested { .. }) =>
            {
                Some(tool.call.id.clone())
            }
            _ => None,
        })
        .collect::<HashSet<_>>();
    assert!(
        projection
            .unresolved_tool_calls
            .iter()
            .all(|call_id| canceled_calls.contains(call_id)),
        "only externally canceled work may remain without a tool result"
    );

    assert_eq!(settlements[1].1.output.as_ref(), Some(&output));
    assert!(settlements[1].1.error.is_none());

    let mut tool_requests = Vec::new();
    let mut tool_results = Vec::new();
    let mut model_requests = Vec::new();
    let mut model_responses = Vec::new();
    for record in projection
        .records
        .iter()
        .filter(|record| record.turn_id == Some(successful_turn))
    {
        match &record.entry {
            JournalEntry::ToolCallRecorded(tool)
                if matches!(tool.phase, ToolCallRecordPhase::Requested { .. }) =>
            {
                assert!(matches!(
                    tool.phase,
                    ToolCallRecordPhase::Requested {
                        owner: OperationOwner::Workflow
                    }
                ));
                tool_requests.push((record, &tool.call));
            }
            JournalEntry::ToolResultRecorded(tool) => tool_results.push((record, &tool.result)),
            JournalEntry::ModelRequestRecorded(model) => model_requests.push((record, model)),
            JournalEntry::ModelResponseRecorded(model) => model_responses.push((record, model)),
            _ => {}
        }
    }
    let [(tool_request, call)] = tool_requests.as_slice() else {
        panic!("the successful turn must request exactly one tool");
    };
    let [(tool_result, result)] = tool_results.as_slice() else {
        panic!("the successful turn must produce exactly one tool result");
    };
    assert_eq!(call.name, "read_file");
    assert_eq!(result.call_id, call.id);
    assert!(result.ok);
    assert!(
        result
            .output
            .contains("P4 tool call stayed in the shared component")
    );
    assert!(tool_request.session_seq < tool_result.session_seq);
    assert!(tool_request.execution_id.is_some());
    assert_eq!(tool_request.execution_id, tool_result.execution_id);
    assert!(!projection.unresolved_tool_calls.contains(&call.id));

    assert!(!model_requests.is_empty(), "workflow called the model");
    assert_eq!(model_requests.len(), model_responses.len());
    let mut exchange_ids = HashSet::new();
    for ((request_record, request), (response_record, response)) in
        model_requests.iter().zip(model_responses.iter())
    {
        assert!(exchange_ids.insert(request.exchange_id));
        assert_eq!(request.exchange_id, response.exchange_id);
        assert_eq!(request.origin, ModelCallOrigin::Direct);
        assert_eq!(request.owner, OperationOwner::Workflow);
        assert_eq!(request_record.execution_id, tool_request.execution_id);
        assert_eq!(response_record.execution_id, request_record.execution_id);
        assert!(request_record.session_seq < response_record.session_seq);
        assert!(matches!(
            response.outcome,
            ModelResponseOutcome::Response { .. }
        ));
    }
    assert!(model_requests.iter().any(|(_, model)| {
        model.request.messages.iter().any(|message| {
            message
                .parts
                .iter()
                .any(|part| matches!(&part.payload, ContentPart::Context { chunk } if chunk.source == "memory:fact" && chunk.content == fact))
        })
    }));

    drop(store);
    assert_eq!(std::fs::read(journal_path).unwrap(), journal_before_read);
    assert_eq!(
        recorded_pids(&marker),
        [live_pid],
        "opening committed history must not start another profile process"
    );
}
