//! A config-only context swap through the real workflow/context/search workers.
#[path = "fixtures/session_storage.rs"]
mod session_storage;

use std::{path::PathBuf, sync::Arc, time::Duration};

use proteus_contracts::{
    contracts::{ApprovalRequest, ApprovalResponse, ApprovalTransport},
    model_standard::ContentPart,
};
use proteus_core::core::{
    AgentRuntime, AppConfig, JournalEntry, ModuleCatalog, TurnSettlementStatus,
};
use serde_json::json;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

#[tokio::test]
async fn context_search_profile_prefetches_code_and_preserves_saved_history() {
    let workspace = tempfile::tempdir().unwrap();
    std::fs::write(
        workspace.path().join("AGENTS.md"),
        "Keep public names stable.\n",
    )
    .unwrap();
    let root = PathBuf::from(
        std::env::var_os("PROTEUS_TEST_HARNESS_ROOT").expect("run python3 scripts/test.py"),
    );
    let artifacts = std::env::var_os("PROTEUS_TEST_MODULE_ARTIFACTS")
        .expect("run python3 scripts/test.py full to prepare independent workers");
    let artifacts: serde_json::Value =
        serde_json::from_slice(&std::fs::read(artifacts).unwrap()).unwrap();
    let packages = artifacts["packages"].as_object().unwrap();
    for prefetch in [false, true] {
        std::fs::write(
            workspace.path().join("names.py"),
            "def normalize_name(value): return value.strip()\n",
        )
        .unwrap();
        let store_root = tempfile::tempdir().unwrap();
        let config_path = store_root.path().join("config.json");
        // Exercise the native context/model assembly explicitly; the default
        // Codex profile selects Go and does not use this loopback API fixture.
        let mut profile = json!({"include":root.join("configs/codex-subscription.config.toml")});
        profile["instructions"] = json!([{
            "kind":"System","file":root.join("configs/prompts/codex-default.md"),"priority":100
        }]);
        if prefetch {
            profile["modules"] = json!({"context":"repo_aware"});
            profile["components"] =
                json!({"reference-context":{"exports":{"context":{"repo_aware":{}}}}});
            profile["module_config"] = json!({"context":{"repo_aware":{
                "search_provider":"rg_search",
                "providers":["project_instructions","skills","environment","search"],
                "max_context_bytes":60000,"max_bytes_per_file":12000,
                "max_search_results":8,"project_instruction_files":["AGENTS.override.md","AGENTS.md"]
            }}});
        }
        std::fs::write(&config_path, serde_json::to_vec(&profile).unwrap()).unwrap();
        let mut config = AppConfig::load(Some(&config_path)).await.unwrap();
        crate::session_storage::configure(&mut config);
        for (component_id, component) in &mut config.components {
            if component_id == "fixture-session-storage" {
                continue;
            }
            let mut value = serde_json::to_value(&*component).unwrap();
            // The pinned production profile uses independent packages. Resolve
            // their actual Cargo artifacts instead of depending on the user's
            // PATH or substituting the aggregate reference executable.
            let package = packages
                .values()
                .find(|package| package["binary"] == value["command"])
                .unwrap_or_else(|| panic!("no prepared worker for {}", value["command"]));
            value["command"] = package["executable"].clone();
            *component = serde_json::from_value(value).unwrap();
        }
        // Preserve the provider capabilities; only HTTP inference is stubbed.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let model = config
            .module_config
            .get_mut("model")
            .unwrap()
            .get_mut("openai_codex")
            .unwrap();
        model["implementation"] = json!("openai");
        model.as_object_mut().unwrap().remove("auth_file");
        model["api_key"] = json!("fixture-key");
        model["base_url"] = json!(format!("http://{}", listener.local_addr().unwrap()));
        // Ignore the owner's proxy environment for this loopback fixture.
        let component = config.components.get_mut("reference-model").unwrap();
        let mut value = serde_json::to_value(&*component).unwrap();
        value["env_allowlist"] = json!([]);
        *component = serde_json::from_value(value).unwrap();
        let server = tokio::spawn(respond_once(listener));
        let runtime = AgentRuntime::builder(config.clone(), workspace.path().to_path_buf())
            .with_approval(Arc::new(ClientApproval))
            .with_config_path(Some(&config_path))
            .with_module_catalog(ModuleCatalog::from_config(&config).unwrap())
            .build_async()
            .await
            .unwrap();
        tokio::time::timeout(
            Duration::from_secs(30),
            runtime.run("Проверь normalize_name.".to_owned()),
        )
        .await
        .unwrap()
        .unwrap();
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
        let session_dir: PathBuf = runtime.session_dir().unwrap().into();
        drop(runtime);
        let store = crate::session_storage::open(session_dir.clone()).unwrap();
        let journal = std::fs::read(store.journal_path()).unwrap();
        let projection = store.load_projection().unwrap();
        let request = projection
            .records
            .iter()
            .find_map(|record| match &record.entry {
                JournalEntry::ModelRequestRecorded(model) => Some(&model.request),
                _ => None,
            })
            .expect("canonical model request");
        let chunks = request
            .messages
            .iter()
            .flat_map(|message| &message.parts)
            .filter_map(|part| match &part.payload {
                ContentPart::Context { chunk } => Some(chunk),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert!(
            chunks
                .iter()
                .any(|chunk| chunk.content.contains("Keep public names stable."))
        );
        assert_eq!(
            chunks.iter().any(|chunk| chunk
                .content
                .contains("def normalize_name(value): return value.strip()")),
            prefetch,
            "{profile}"
        );
        assert!(projection.unsettled_turns.is_empty());

        assert_eq!(
            projection
                .records
                .iter()
                .filter(|record| matches!(
                    &record.entry,
                    JournalEntry::TurnSettled(turn) if turn.status == TurnSettlementStatus::Success
                ))
                .count(),
            1
        );

        // Reopening saved history must not rebuild context from changed source.
        std::fs::write(
            workspace.path().join("names.py"),
            "def normalize_name(value): return value.lower()\n",
        )
        .unwrap();
        let cold = proteus_core::app_server::AgentAppServer::launch_resumed(
            config,
            workspace.path().to_path_buf(),
            Some(&config_path),
            session_dir,
        )
        .await
        .unwrap();
        let transcript = cold.transcript().await.unwrap();
        assert!(transcript.iter().any(|item| item.text == "Проверено."));
        cold.shutdown().await;
        assert_eq!(std::fs::read(store.journal_path()).unwrap(), journal);
    }
}

// Match the app-server's interactive approval surface. Headless mode hides
// Ask tools, so it is a different setup for tool visibility.
struct ClientApproval;

#[async_trait::async_trait]
impl ApprovalTransport for ClientApproval {
    fn can_request_approval(&self) -> bool {
        true
    }

    async fn request_approval(&self, _: ApprovalRequest) -> anyhow::Result<ApprovalResponse> {
        anyhow::bail!("context fixture must not execute tools")
    }
}

async fn respond_once(listener: TcpListener) {
    let (mut socket, _) = listener.accept().await.unwrap();
    let mut bytes = Vec::new();
    let (header_end, length) = loop {
        let mut buffer = [0; 4096];
        let n = socket.read(&mut buffer).await.unwrap();
        assert!(n > 0);
        bytes.extend_from_slice(&buffer[..n]);
        if let Some(offset) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
            let headers = std::str::from_utf8(&bytes[..offset]).unwrap();
            let length = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().unwrap())
                })
                .unwrap();
            break (offset + 4, length);
        }
    };
    while bytes.len() < header_end + length {
        let mut buffer = [0; 4096];
        let n = socket.read(&mut buffer).await.unwrap();
        assert!(n > 0);
        bytes.extend_from_slice(&buffer[..n]);
    }
    let response = json!({"id":"fixture", "output":[{"id":"answer", "type":"message", "role":"assistant", "phase":"final_answer", "content":[{"type":"output_text", "text":"Проверено."}]}], "usage":{"input_tokens":10, "output_tokens":2, "total_tokens":12}});
    let body = format!(
        "event: response.completed\ndata: {}\n\n",
        json!({"type": "response.completed", "response": response})
    );
    socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
}
