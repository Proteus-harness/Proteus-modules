//! Exercise the shipped binary and the same typed v3 broker used by Core.
use proteus_contracts::{
    contracts::{
        ExecutionAttribution, PROCESS_TOOL_INVOKE_METHOD, PROCESS_TOOL_LIST_METHOD,
        ProcessComponentExportRef, ProcessToolInvokeInput, ProcessToolInvokeResponse,
        ProcessToolListResponse,
    },
    domain::{ToolCall, ToolResult, ToolSafety, new_call_id, new_execution_id},
    standard_process_authority::{
        PROCESS_CONTRACT_AUTHORITIES, current_process_contract_authority,
    },
};
use proteus_module_protocol::{
    ProcessComponentBinding, ProcessExportBinding,
    v3::{ComponentBroker, InvocationTerminal},
};
use proteus_process_host::ProcessSpec;
use serde_json::{Value, json};
use std::time::Duration;

struct Worker {
    broker: ComponentBroker,
    target: ProcessComponentExportRef,
    root: tempfile::TempDir,
}

impl Worker {
    fn start() -> Self {
        let root = tempfile::tempdir().unwrap();
        let version = current_process_contract_authority("tool")
            .unwrap()
            .contract_version;
        let export = ProcessExportBinding::new("tool", "web_fetch", version, json!({})).unwrap();
        let target = export.export_ref();
        let binding =
            ProcessComponentBinding::new("web-fetch", [export], PROCESS_CONTRACT_AUTHORITIES)
                .unwrap();
        let process = ProcessSpec::new(env!("CARGO_BIN_EXE_proteus-web-fetch-module"))
            .cwd(root.path())
            .env("HOME", root.path().display().to_string());
        let broker = ComponentBroker::connect(process, binding, Default::default()).unwrap();
        Self {
            broker,
            target,
            root,
        }
    }

    fn invoke(&self, method: &str, params: Value) -> Value {
        match self
            .broker
            .invoke_blocking(&self.target, method, params, Duration::from_secs(40))
            .unwrap()
        {
            InvocationTerminal::Success(value) => value,
            other => panic!("{method} failed: {other:?}"),
        }
    }

    fn fetch(&self, args: Value) -> ToolResult {
        let id = new_call_id();
        let input = ProcessToolInvokeInput {
            call: ToolCall::new(id.clone(), "web_fetch", args),
            cwd: self.root.path().to_owned(),
            attribution: ExecutionAttribution::detached(new_execution_id()),
            skills: Default::default(),
        };
        let result: ProcessToolInvokeResponse = serde_json::from_value(self.invoke(
            PROCESS_TOOL_INVOKE_METHOD,
            serde_json::to_value(input).unwrap(),
        ))
        .unwrap();
        assert_eq!(result.result.call_id, id);
        result.result
    }
}

#[test]
fn exports_one_network_tool_and_rejects_invalid_requests_without_contacting_a_server() {
    let worker = Worker::start();
    let list: ProcessToolListResponse =
        serde_json::from_value(worker.invoke(PROCESS_TOOL_LIST_METHOD, Value::Null)).unwrap();
    assert_eq!(list.result.len(), 1);
    let tool = &list.result[0];
    assert_eq!(tool.spec.name, "web_fetch");
    assert_eq!(tool.spec.safety, ToolSafety::Network);
    assert_eq!(tool.spec.timeout_ms, Some(120_000));
    assert!(tool.model_visible && tool.user_command.is_none());
    for args in [
        json!({"url":"file:///never-read"}),
        json!({"url":"https://localhost/"}),
        json!({"url":"https://example.org","headers":{"X-Fixture":"not-echoed"}}),
        json!({"url":"https://example.org","timeout":121}),
        json!({"url":"https://example.org","format":"binary"}),
    ] {
        let result = worker.fetch(args);
        assert!(!result.ok && result.output.is_empty());
        assert!(!result.error.unwrap().contains("not-echoed"));
    }
}

#[test]
#[ignore = "explicit public documentation check; normal tests remain offline"]
fn reads_public_tool_documentation() {
    let worker = Worker::start();
    let result = worker.fetch(json!({"url":"https://opencode.ai/docs/tools/","limit":12000}));
    assert!(result.ok, "{:?}", result.error);
    assert_eq!(result.metadata["untrusted"], true);
    assert_eq!(result.metadata["format"], "markdown");
    assert!(result.output.to_lowercase().contains("webfetch"));
    assert!(result.output.len() <= 50 * 1024);
}
