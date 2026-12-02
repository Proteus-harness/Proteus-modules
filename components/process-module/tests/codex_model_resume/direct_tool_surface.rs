use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use async_trait::async_trait;
use proteus_contracts::contracts::{ApprovalRequest, ApprovalResponse, ApprovalTransport};
use proteus_core::core::{
    AgentRuntime, AppConfig, JournalEntry, ToolCallRecordPhase, TurnSettlementStatus,
};
use proteus_core::process_adapters::ProcessComponentConfig;
use serde_json::{Value, json};
use tokio::{io::AsyncWriteExt, net::TcpListener, process::Command};

const CHILD_ROOT: &str = "PROTEUS_CODEX_DIRECT_TOOLS_TEST_ROOT";
const WRITTEN_CONTENT: &str = "direct Codex profile tool call\n";

pub(super) struct ApprovingTransport;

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

pub(super) fn workspace_file(path: &str) -> PathBuf {
    PathBuf::from(
        std::env::var_os("PROTEUS_TEST_HARNESS_ROOT").expect("run python3 scripts/test.py"),
    )
    .join(path)
}

/// Keep synthetic fixture/journal evidence when a shell effect is missing;
/// otherwise a TempDir panic discards the actual tool failure before diagnosis.
pub(super) fn read_effect(path: &Path, fixture: &Path, session: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|error| {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let evidence = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/test-failures")
            .join(format!("shell-effect-{}-{stamp}", std::process::id()));
        fn copy_files(from: &Path, to: &Path) -> std::io::Result<()> {
            std::fs::create_dir_all(to)?;
            for entry in std::fs::read_dir(from)? {
                let entry = entry?;
                let kind = entry.file_type()?;
                if kind.is_dir() {
                    copy_files(&entry.path(), &to.join(entry.file_name()))?;
                } else if kind.is_file() {
                    std::fs::copy(entry.path(), to.join(entry.file_name()))?;
                }
            }
            Ok(())
        }
        let fixture_copy = copy_files(fixture, &evidence.join("fixture"));
        let session_copy = copy_files(session, &evidence.join("session"));
        let results = crate::session_storage::open(session.to_owned())
            .and_then(|store| store.load_projection())
            .map(|projection| projection.records.into_iter().filter_map(|record| {
                if let JournalEntry::ToolResultRecorded(tool) = record.entry {
                    Some(tool.result)
                } else { None }
            }).collect::<Vec<_>>());
        panic!(
            "cannot read shell effect {}: {error}; tool results: {results:#?}; evidence: {} (fixture copy: {fixture_copy:?}, session copy: {session_copy:?})",
            path.display(), evidence.display()
        );
    })
}

fn response(output: Value, round: usize) -> Value {
    json!({
        "id": format!("direct_tools_{round}"),
        "object": "response",
        "status": "completed",
        "output": output,
    })
}

fn responses() -> Vec<Value> {
    vec![
        response(
            json!([{
                "type": "function_call",
                "id": "write_item",
                "status": "completed",
                "call_id": "call_write",
                "name": "write_file",
                "arguments": serde_json::to_string(&json!({
                    "path": "created-by-direct-tool.txt",
                    "content": WRITTEN_CONTENT,
                }))
                .unwrap(),
            }]),
            0,
        ),
        response(
            json!([{
                "type": "message",
                "id": "message_written",
                "status": "completed",
                "role": "assistant",
                "phase": "final_answer",
                "content": [{
                    "type": "output_text",
                    "text": "Файл записан напрямую.",
                    "annotations": [],
                }],
            }]),
            1,
        ),
        response(
            json!([{
                "type": "message",
                "id": "message_resumed",
                "status": "completed",
                "role": "assistant",
                "phase": "final_answer",
                "content": [{
                    "type": "output_text",
                    "text": "История восстановлена.",
                    "annotations": [],
                }],
            }]),
            2,
        ),
    ]
}

async fn serve(listener: TcpListener) -> Vec<Value> {
    let mut requests = Vec::new();
    for fixture in responses() {
        let (mut socket, _) = listener.accept().await.unwrap();
        requests.push(super::read_json_request(&mut socket).await);
        let body = fixture.to_string();
        socket
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            )
            .await
            .unwrap();
    }
    requests
}

pub(super) async fn fixture_config(endpoint: &str) -> AppConfig {
    let profile = workspace_file("configs/codex-subscription.config.toml");
    let mut config = AppConfig::load(Some(&profile))
        .await
        .expect("tracked Codex subscription profile loads");

    // Exercise the maintained assembly against a local Responses fixture:
    // no OAuth credentials or live subscription endpoint are involved.
    let mut provider = config
        .providers
        .remove(config.active_provider.as_ref().unwrap())
        .expect("active Codex provider");
    provider.provider = "openai".to_owned();
    provider.stream = false;
    config.providers.insert("openai".to_owned(), provider);
    config.active_provider = Some("openai".to_owned());
    let models = config
        .module_config
        .get_mut("model")
        .expect("model export configs");
    models.remove("openai_codex");
    models.insert(
        "openai".to_owned(),
        json!({
            "implementation": "openai",
            "api_key": "local-fixture-only",
            "base_url": endpoint,
            "http1_only": true,
            "max_input_tokens": 400000,
            "support_verbosity": true,
            "default_verbosity": "low",
            "capabilities": {
                "supports_image_input": false,
                "supports_parallel_tool_calls": true,
                "supports_freeform_tools": false,
                "supports_json_schema": true,
                "supports_reasoning_config": true,
            },
        }),
    );

    // These recovery fixtures use function-call patches and file tools with
    // scripted provider responses. Declare that assembly explicitly instead of
    // inheriting the native profile's custom patch surface and five-tool set.
    config
        .module_config
        .get_mut("tool")
        .unwrap()
        .get_mut("codex_patch")
        .unwrap()["freeform"] = json!(false);
    for name in ["read_file", "write_file", "grep", "git_diff", "shell"] {
        config.tools.enabled.push(name.to_owned());
    }

    // Keep the existing context baseline for recovery tests.
    config
        .module_config
        .get_mut("context")
        .unwrap()
        .get_mut("codex_context")
        .unwrap()["providers"] = json!(["project_instructions", "skills", "environment"]);

    for (component_id, component) in &mut config.components {
        let mut value = serde_json::to_value(&*component).expect("component config value");
        value["command"] = json!(env!("CARGO_BIN_EXE_proteus-reference-module"));
        if component_id == "reference-model" {
            value["exports"]["model"] = json!({"openai": {}});
        }
        *component = serde_json::from_value::<ProcessComponentConfig>(value)
            .expect("fixture worker command");
    }
    config.runtime.model_timeout_ms = 5_000;
    config.runtime.workflow_timeout_ms = 15_000;
    crate::session_storage::configure(&mut config);
    config
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn direct_surface_cold_runtime_child() {
    let Some(root) = std::env::var_os(CHILD_ROOT).map(PathBuf::from) else {
        return;
    };
    let config_path = root.join("config.json");
    let config: AppConfig = serde_json::from_slice(&std::fs::read(&config_path).unwrap()).unwrap();
    let note_path = root.join("resume.json");
    let mut builder =
        AgentRuntime::builder(config, root.join("workspace")).with_config_path(Some(&config_path));
    let prompt = if note_path.exists() {
        let note: Value = serde_json::from_slice(&std::fs::read(&note_path).unwrap()).unwrap();
        let thread_id = serde_json::from_value(note["thread_id"].clone()).unwrap();
        builder = builder
            .resume_from_session_dir(
                PathBuf::from(note["session_dir"].as_str().unwrap()),
                thread_id,
            )
            .unwrap();
        "Продолжи по сохранённой истории."
    } else {
        let thread_id = proteus_contracts::domain::new_thread_id();
        builder = builder.with_session_ids(proteus_contracts::domain::new_session_id(), thread_id);
        std::fs::write(
            root.join("thread.json"),
            serde_json::to_vec(&thread_id).unwrap(),
        )
        .unwrap();
        "Создай файл через write_file."
    };
    let runtime = builder
        .with_approval(Arc::new(ApprovingTransport))
        .build_async()
        .await
        .unwrap();
    let output = runtime.run(prompt.to_owned()).await.unwrap();
    assert!(!output.text.is_empty());
    let thread_id: proteus_contracts::domain::ThreadId =
        serde_json::from_slice(&std::fs::read(root.join("thread.json")).unwrap()).unwrap();
    std::fs::write(
        note_path,
        json!({"session_dir": runtime.session_dir().unwrap(), "thread_id": thread_id}).to_string(),
    )
    .unwrap();
}

async fn run_child(root: &Path) {
    let output = tokio::time::timeout(
        Duration::from_secs(25),
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "direct_tool_surface::direct_surface_cold_runtime_child",
                "--nocapture",
            ])
            .env(CHILD_ROOT, root)
            .env("NO_PROXY", "127.0.0.1")
            .env("no_proxy", "127.0.0.1")
            .kill_on_drop(true)
            .output(),
    )
    .await
    .expect("bounded child runtime")
    .unwrap();
    assert!(
        output.status.success(),
        "child failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn request_tool_names(request: &Value) -> HashSet<&str> {
    request["tools"]
        .as_array()
        .expect("Responses tools array")
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn standalone_codex_subscription_profile_sends_five_native_tools_with_freeform_patch() {
    let profile = AppConfig::load(Some(&workspace_file(
        "configs/codex-subscription.config.toml",
    )))
    .await
    .unwrap();
    assert_eq!(
        profile.module_config["model"]["openai_codex"]["capabilities"]["supports_freeform_tools"],
        true
    );
    assert_eq!(
        profile.module_config["tool"]["codex_patch"]["freeform"],
        true
    );
    assert_eq!(
        profile.tools.enabled,
        [
            "exec_command",
            "write_stdin",
            "apply_patch",
            "update_plan",
            "request_user_input"
        ]
    );

    let root = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut config = fixture_config(&format!("http://{}", listener.local_addr().unwrap())).await;
    config.agent_control.surface = proteus_core::core::AgentControlSurface::None;
    config.tools.enabled = profile.tools.enabled;
    config.module_config.get_mut("tool").unwrap().insert(
        "codex_patch".to_owned(),
        profile.module_config["tool"]["codex_patch"].clone(),
    );
    config
        .module_config
        .get_mut("model")
        .unwrap()
        .get_mut("openai")
        .unwrap()["capabilities"]["supports_freeform_tools"] = json!(true);
    super::use_subscription(&mut config, root.path());
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let request = super::read_json_request(&mut socket).await;
        let body = super::sse_body(&response(
            json!([super::message(
                "final_answer",
                &["Native tool surface checked."]
            )]),
            0,
        ));
        socket.write_all(format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        ).as_bytes()).await.unwrap();
        request
    });
    let runtime = AgentRuntime::builder(config, root.path().to_path_buf())
        .with_approval(Arc::new(ApprovingTransport))
        .build_async()
        .await
        .unwrap();
    runtime
        .run("Check the supplied tool surface.".to_owned())
        .await
        .unwrap();
    let request = tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        request_tool_names(&request),
        HashSet::from([
            "exec_command",
            "write_stdin",
            "apply_patch",
            "update_plan",
            "request_user_input"
        ])
    );
    let patch = request["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "apply_patch")
        .unwrap();
    assert_eq!(patch["type"], "custom");
    assert_eq!(patch["format"]["type"], "grammar");
    assert_eq!(patch["format"]["syntax"], "lark");
    assert!(request.get("max_output_tokens").is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn extended_codex_profile_exposes_and_executes_policy_visible_tools_directly() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join("workspace")).unwrap();
    std::fs::write(
        root.path().join("workspace/AGENTS.md"),
        "Use direct tools.\n",
    )
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config = fixture_config(&format!("http://{}", listener.local_addr().unwrap())).await;
    assert!(
        !config
            .modules
            .hooks
            .iter()
            .any(|hook| hook == "tool_selection.dynamic")
    );
    let configured_tools = config.tools.enabled.clone();
    std::fs::write(
        root.path().join("config.json"),
        serde_json::to_vec(&config).unwrap(),
    )
    .unwrap();

    let server = tokio::spawn(serve(listener));
    run_child(root.path()).await;
    assert_eq!(
        std::fs::read_to_string(root.path().join("workspace/created-by-direct-tool.txt")).unwrap(),
        WRITTEN_CONTENT
    );
    run_child(root.path()).await;
    let requests = tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(requests.len(), 3);

    for request in &requests {
        let names = request_tool_names(request);
        for expected in &configured_tools {
            assert!(
                names.contains(expected.as_str()),
                "configured policy-visible tool {expected} missing from direct surface; got {names:?}"
            );
        }
        for expected in ["grep", "git_diff", "write_file"] {
            assert!(
                names.contains(expected),
                "{expected} missing from direct tool surface"
            );
        }
        for forbidden in [
            "proteus_tool_search",
            "proteus_tool_describe",
            "proteus_tool_call",
        ] {
            assert!(!names.contains(forbidden), "unexpected tool {forbidden}");
        }
    }
    let result = requests[1]["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["type"] == "function_call_output")
        .expect("write_file result reaches the following model request");
    assert_eq!(result["call_id"], "call_write");
    assert!(result["output"].as_str().unwrap().contains("Wrote"));

    let note: Value =
        serde_json::from_slice(&std::fs::read(root.path().join("resume.json")).unwrap()).unwrap();
    let session_dir = PathBuf::from(note["session_dir"].as_str().unwrap());
    let store = crate::session_storage::open(session_dir.clone()).unwrap();
    let journal = std::fs::read(store.journal_path()).unwrap();
    let projection = store.load_projection().unwrap();
    let requested: Vec<_> = projection
        .records
        .iter()
        .filter_map(|record| match &record.entry {
            JournalEntry::ToolCallRecorded(tool)
                if matches!(tool.phase, ToolCallRecordPhase::Requested { .. })
                    && tool.call.name == "write_file" =>
            {
                Some(&tool.call.id)
            }
            _ => None,
        })
        .collect();
    assert_eq!(requested, ["call_write"]);
    let results = projection
        .records
        .iter()
        .filter(|record| {
            matches!(
                &record.entry,
                JournalEntry::ToolResultRecorded(result) if result.result.call_id == "call_write"
            )
        })
        .count();
    assert_eq!(results, 1, "one canonical result for the one execution");
    assert!(projection.unresolved_tool_calls.is_empty());

    let target = root.path().join("workspace/created-by-direct-tool.txt");
    std::fs::remove_file(&target).unwrap();
    let cold = proteus_core::app_server::AgentAppServer::launch_resumed(
        config,
        root.path().join("workspace"),
        Some(&root.path().join("config.json")),
        session_dir,
    )
    .await
    .unwrap();
    let transcript = cold.transcript().await.unwrap();
    assert!(
        transcript
            .iter()
            .any(|item| item.text.contains("Файл записан напрямую."))
    );
    assert!(
        transcript
            .iter()
            .any(|item| item.text.contains("История восстановлена."))
    );

    let turns: Vec<_> = projection
        .records
        .iter()
        .filter_map(|record| match &record.entry {
            JournalEntry::TurnSettled(settled)
                if settled.status == TurnSettlementStatus::Success =>
            {
                record.turn_id
            }
            _ => None,
        })
        .collect();
    assert_eq!(turns.len(), 2);
    assert_ne!(turns[0], turns[1]);
    assert_eq!(
        transcript
            .iter()
            .filter_map(|item| item.tool.as_ref())
            .filter(|tool| tool.call_id == "call_write" && tool.status == "done")
            .count(),
        1
    );
    cold.shutdown().await;
    assert_eq!(std::fs::read(store.journal_path()).unwrap(), journal);
    assert!(
        !target.exists(),
        "opening the saved chat must not repeat write_file"
    );
}
