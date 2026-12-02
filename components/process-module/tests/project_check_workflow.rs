#[path = "fixtures/session_storage.rs"]
mod session_storage;

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use async_trait::async_trait;
use proteus_contracts::contracts::{ApprovalRequest, ApprovalResponse, ApprovalTransport};
use proteus_contracts::model_standard::MessageRole;
use proteus_core::{
    core::{
        AgentRuntime, AppConfig, JOURNAL_FILE, JournalEntry, ModuleCatalog, ToolCallRecordPhase,
        TurnSettlementStatus,
    },
    process_adapters::ProcessComponentConfig,
};
use serde_json::json;

struct ApprovingTransport;

#[async_trait]
impl ApprovalTransport for ApprovingTransport {
    fn can_request_approval(&self) -> bool {
        true
    }

    async fn request_approval(
        &self,
        _request: ApprovalRequest,
    ) -> anyhow::Result<ApprovalResponse> {
        Ok(ApprovalResponse::approve())
    }
}

fn workspace_file(path: &str) -> PathBuf {
    PathBuf::from(
        std::env::var_os("PROTEUS_TEST_HARNESS_ROOT").expect("run python3 scripts/test.py"),
    )
    .join(path)
}

fn component(value: serde_json::Value) -> ProcessComponentConfig {
    serde_json::from_value(value).expect("valid process component config")
}

async fn project_check_config(git_failure: bool, test_failure: bool) -> AppConfig {
    let profile = workspace_file("examples/configs/proteus.project-check.example.toml");
    let mut config = AppConfig::load(Some(&profile))
        .await
        .expect("project-check example profile");
    config.components.clear();
    config.components.insert(
        "project-check-controller".to_owned(),
        component(json!({
            "command": env!("CARGO_BIN_EXE_proteus-reference-module"),
            "exports": {
                "workflow": { "coding.project_check": {} },
                "policy": { "ask_write": {} },
            },
        })),
    );
    config.components.insert(
        "project-check-tools".to_owned(),
        component(json!({
            "command": "python3",
            "args": [Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/project_check_tools.py")],
            "env": {
                "PYTHONDONTWRITEBYTECODE": "1",
                "PYTHONPATH": workspace_file("examples/modules"),
                "PROJECT_CHECK_GIT_FAILURE": git_failure.to_string(),
                "PROJECT_CHECK_TEST_FAILURE": test_failure.to_string(),
            },
            "exports": {
                "tool": { "project-check-fixture-tools": {} },
            },
        })),
    );
    crate::session_storage::configure(&mut config);
    config
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deterministic_controller_records_success_without_a_model() {
    for continuations in [0, 2] {
        check_model_free_project(false, false, continuations).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deterministic_controller_records_git_failure_without_a_model() {
    for continuations in [0, 2] {
        check_model_free_project(true, false, continuations).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deterministic_controller_returns_test_diagnostics_without_a_model() {
    for continuations in [0, 2] {
        check_model_free_project(false, true, continuations).await;
    }
}

async fn check_model_free_project(git_failure: bool, test_failure: bool, continuations: usize) {
    let config_root = tempfile::tempdir().expect("config root");
    let workspace = tempfile::tempdir().expect("workspace");
    let config_path = config_root.path().join("config.toml");
    let mut config = project_check_config(git_failure, test_failure).await;
    if continuations > 0 {
        config.modules.hooks = vec!["review".into()];
        config.components.insert("review-hook".into(), component(json!({
            "command":"node", "args":[workspace_file("examples/modules/hook-process/worker.mjs")],
            "exports":{"hook":{"review":{}}}
        })));
        config
            .module_config
            .entry("hook".into())
            .or_default()
            .insert(
                "review".into(),
                json!({
                    "entry":workspace_file("crates/proteus-core/tests/fixtures/review_hooks.mjs"),
                    "settings":{"continuations":continuations}
                }),
            );
    }
    let expected_status = if git_failure {
        "blocked"
    } else if test_failure {
        "failed"
    } else {
        "passed"
    };
    let expected_tools = if git_failure {
        vec!["git_status"]
    } else {
        vec!["git_status", "list_dir", "shell"]
    }
    .repeat(continuations + 1);
    let expected_approvals = if git_failure { 0 } else { continuations + 1 };
    let catalog = ModuleCatalog::from_config(&config).expect("project-check module catalog");
    let runtime = AgentRuntime::builder(config.clone(), workspace.path().to_path_buf())
        .with_config_path(Some(&config_path))
        .with_module_catalog(catalog)
        .with_approval(Arc::new(ApprovingTransport))
        .build_async()
        .await
        .expect("project-check runtime");

    let output = runtime
        .run("проверь проект".to_owned())
        .await
        .expect("deterministic project check");
    assert!(output.text.contains(if git_failure {
        "остановлена"
    } else if test_failure {
        "ошибкой"
    } else {
        "завершена успешно"
    }));
    assert_eq!(
        output.metadata["workflow"]["module_id"],
        "coding.project_check"
    );
    assert_eq!(output.metadata["project_check"]["status"], expected_status);
    assert_eq!(output.metadata["project_check"]["model_calls"], 0);

    let session_dir = runtime.session_dir().expect("session dir").to_path_buf();
    let live_history = runtime.history().await.expect("live history");
    drop(runtime);
    let journal = session_dir.join(JOURNAL_FILE);
    let original_bytes = std::fs::read(&journal).expect("written journal");
    let projection = crate::session_storage::open(session_dir.clone())
        .expect("session store")
        .load_projection()
        .expect("canonical projection");
    assert_eq!(projection.history, live_history);
    assert!(projection.unsettled_turns.is_empty());
    assert!(projection.unresolved_tool_calls.is_empty());
    assert!(projection.interrupted_model_exchanges.is_empty());
    assert_eq!(projection.history.len(), 2 + continuations);
    assert_eq!(projection.history[0].role, MessageRole::User);
    assert_eq!(projection.history[1].role, MessageRole::Assistant);

    let model_requests = projection
        .records
        .iter()
        .filter(|record| matches!(record.entry, JournalEntry::ModelRequestRecorded(_)))
        .count();
    assert_eq!(model_requests, 0);
    let [opened] = projection
        .records
        .iter()
        .filter(|record| matches!(record.entry, JournalEntry::TurnOpened(_)))
        .collect::<Vec<_>>()[..]
    else {
        panic!("the diagnostics opened exactly one turn");
    };
    let turn_id = opened.turn_id.expect("persisted turn");
    let execution_id = opened.execution_id.expect("persisted execution");
    let mut calls = Vec::new();
    let mut results = Vec::new();
    let mut settlement = None;
    for record in &projection.records {
        match &record.entry {
            JournalEntry::ToolCallRecorded(tool)
                if matches!(tool.phase, ToolCallRecordPhase::Requested { .. }) =>
            {
                assert_eq!(record.turn_id, Some(turn_id));
                assert_eq!(record.execution_id, Some(execution_id));
                calls.push((&tool.call, record.session_seq));
            }
            JournalEntry::ToolResultRecorded(tool) => {
                assert_eq!(record.turn_id, Some(turn_id));
                assert_eq!(record.execution_id, Some(execution_id));
                results.push((&tool.result, record.session_seq));
            }
            JournalEntry::TurnSettled(settled) => {
                assert_eq!(record.turn_id, Some(turn_id));
                assert!(settlement.replace((settled, record.session_seq)).is_none());
            }
            _ => {}
        }
    }
    let (settlement, settled_seq) = settlement.expect("turn settlement");
    assert_eq!(settlement.status, TurnSettlementStatus::Success);
    assert!(settlement.error.is_none());
    assert_eq!(settlement.output.as_ref(), Some(&output));
    assert_eq!(calls.len(), expected_tools.len());
    assert_eq!(results.len(), expected_tools.len());
    let mut call_ids = std::collections::HashSet::new();
    for (((call, request_seq), (result, result_seq)), expected_tool) in
        calls.into_iter().zip(results).zip(&expected_tools)
    {
        assert_eq!(call.name, *expected_tool);
        assert!(call_ids.insert(&call.id));
        assert_eq!(result.call_id, call.id);
        assert!(
            opened.session_seq < request_seq
                && request_seq < result_seq
                && result_seq < settled_seq
        );
        let (expected_output, expected_error) = match *expected_tool {
            "git_status" if git_failure => ("", Some("recorded git failure")),
            "git_status" => ("## main", None),
            "list_dir" => ("file\tCargo.toml\ndir\tsrc", None),
            "shell" if test_failure => (
                "test result: FAILED. recorded assertion",
                Some("process exited with code 1"),
            ),
            "shell" => ("test result: ok. 1 passed; 0 failed", None),
            tool => panic!("unexpected fixture tool: {tool}"),
        };
        assert_eq!(result.ok, expected_error.is_none());
        assert_eq!(result.error.as_deref(), expected_error);
        assert_eq!(result.output, expected_output);
    }
    let eval = crate::session_storage::eval(&session_dir).expect("model-free eval report");
    assert!(eval.succeeded());
    assert_eq!(eval.model_calls, 0);
    assert_eq!(eval.tool_calls, expected_tools.len());
    assert_eq!(
        eval.tool_failures,
        usize::from(git_failure || test_failure) * (continuations + 1)
    );
    assert_eq!(eval.approvals_requested, expected_approvals);
    assert_eq!(eval.approvals_resolved, expected_approvals);
    assert_eq!(eval.approvals_approved, expected_approvals);

    assert_eq!(std::fs::read(journal).unwrap(), original_bytes);
}
