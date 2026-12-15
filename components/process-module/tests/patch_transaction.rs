//! Real-process tool/v1 patch transactions with distinct direct/Codex algorithms.

use std::{path::Path, time::Duration};

use proteus_contracts::standard_process_authority::{
    PROCESS_CONTRACT_AUTHORITIES, current_process_contract_authority,
};
use proteus_contracts::{
    contracts::{
        ExecutionAttribution, PROCESS_TOOL_INVOKE_METHOD, PROCESS_TOOL_LIST_METHOD,
        ProcessComponentExportRef, ProcessToolInvokeInput, ProcessToolInvokeResponse,
        ProcessToolListResponse,
    },
    domain::{ToolCall, ToolSafety, new_call_id, new_execution_id},
};
use proteus_module_protocol::{
    ProcessComponentBinding, ProcessExportBinding,
    v1::{ComponentBroker, ComponentBrokerOptions, InvocationTerminal},
};
use proteus_process_host::ProcessSpec;
use serde_json::{Value, json};

const TIMEOUT: Duration = Duration::from_secs(5);

struct PatchWorker<'a> {
    broker: ComponentBroker,
    target: ProcessComponentExportRef,
    cwd: &'a Path,
}

impl<'a> PatchWorker<'a> {
    fn connect(cwd: &'a Path, module_id: &str) -> Self {
        let version = current_process_contract_authority("tool")
            .expect("tool authority")
            .contract_version;
        let export = ProcessExportBinding::new("tool", module_id, version, json!({}))
            .expect("patch tool export");
        let target = export.export_ref();
        let binding =
            ProcessComponentBinding::new("reference-patch", [export], PROCESS_CONTRACT_AUTHORITIES)
                .unwrap();
        let broker = ComponentBroker::connect(
            ProcessSpec::new(env!("CARGO_BIN_EXE_proteus-reference-module")).cwd(cwd),
            binding,
            ComponentBrokerOptions::default(),
        )
        .expect("patch worker");
        Self {
            broker,
            target,
            cwd,
        }
    }

    async fn invoke(&self, method: &str, params: Value) -> InvocationTerminal {
        self.broker
            .invoke(&self.target, method, params, TIMEOUT)
            .await
            .expect("patch invocation")
    }

    async fn apply(&self, patch: &str) -> InvocationTerminal {
        let input = ProcessToolInvokeInput {
            call: ToolCall::new(new_call_id(), "apply_patch", json!({"patch": patch})),
            cwd: self.cwd.to_owned(),
            attribution: ExecutionAttribution::detached(new_execution_id()),
            skills: Default::default(),
        };
        self.invoke(
            PROCESS_TOOL_INVOKE_METHOD,
            serde_json::to_value(input).unwrap(),
        )
        .await
    }
}

#[track_caller]
fn assert_rejected(terminal: InvocationTerminal, reason: &str) {
    assert!(
        matches!(&terminal, InvocationTerminal::ModuleError(error) if error.message.contains(reason)),
        "expected rejection containing {reason:?}, got {terminal:?}"
    );
}

#[track_caller]
fn assert_applied(terminal: InvocationTerminal) {
    let InvocationTerminal::Success(value) = terminal else {
        panic!("patch failed: {terminal:?}");
    };
    let response: ProcessToolInvokeResponse = serde_json::from_value(value).unwrap();
    assert!(response.result.ok);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn process_patcher_rejects_invalid_full_plan_without_partial_changes() {
    let workspace = tempfile::tempdir().unwrap();
    let sample = workspace.path().join("sample.txt");
    let repeated = workspace.path().join("repeated.txt");
    std::fs::write(&sample, "old\n").unwrap();
    std::fs::write(&repeated, "old\nseparator\nold\n").unwrap();
    let worker = PatchWorker::connect(workspace.path(), "direct_patch");

    let partial = worker
        .apply(
            "*** Begin Patch\n*** Update File: sample.txt\n@@\n-old\n+changed\n*** Update File: missing.txt\n@@\n-old\n+changed\n*** End Patch",
        )
        .await;
    assert_rejected(partial, "missing.txt");
    assert_eq!(std::fs::read_to_string(&sample).unwrap(), "old\n");

    let positional = worker
        .apply(
            "*** Begin Patch\n*** Update File: repeated.txt\n@@ -3,1 +3,1 @@\n-old\n+changed\n*** End Patch",
        )
        .await;
    assert_rejected(positional, "non-bare");
    assert_eq!(
        std::fs::read_to_string(&repeated).unwrap(),
        "old\nseparator\nold\n"
    );

    let valid = worker
        .apply("*** Begin Patch\n*** Update File: sample.txt\n@@\n-old\n+valid\n*** End Patch")
        .await;
    assert_applied(valid);
    assert_eq!(std::fs::read_to_string(sample).unwrap(), "valid\n");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn patch_tool_substitution_keeps_contract_and_selects_module_semantics() {
    for module_id in ["direct_patch", "codex_patch"] {
        let workspace = tempfile::tempdir().unwrap();
        let worker = PatchWorker::connect(workspace.path(), module_id);
        let listed = worker.invoke(PROCESS_TOOL_LIST_METHOD, Value::Null).await;
        let InvocationTerminal::Success(value) = listed else {
            panic!("{module_id}: {listed:?}");
        };
        let response: ProcessToolListResponse = serde_json::from_value(value).unwrap();
        assert_eq!(response.result.len(), 1);
        let definition = &response.result[0];
        assert!(definition.model_visible);
        assert_eq!(definition.spec.name, "apply_patch");
        assert_eq!(definition.spec.safety, ToolSafety::WritesFiles);
        assert!(!definition.spec.supports_parallel_tool_calls);
        assert_eq!(
            definition.spec.metadata["approval"]["cache_scopes"],
            json!(["workspace_write"])
        );
        let target = workspace.path().join("f");
        let created = worker
            .apply("*** Begin Patch\n*** Add File: f\n+first\n+old\n+last\n+old\n*** End Patch")
            .await;
        assert_applied(created);
        let anchored = worker
            .apply(
                "*** Begin Patch\n*** Update File: f\n@@ last\n-old\n+new\n*** End of File\n*** End Patch",
            )
            .await;
        if module_id == "direct_patch" {
            assert_rejected(anchored, "non-bare");
            assert_eq!(
                std::fs::read_to_string(&target).unwrap(),
                "first\nold\nlast\nold\n"
            );
        } else {
            assert!(
                matches!(anchored, InvocationTerminal::Success(_)),
                "{anchored:?}"
            );
            assert_eq!(
                std::fs::read_to_string(&target).unwrap(),
                "first\nold\nlast\nnew\n"
            );
            let rejected = worker
                .apply(
                    "*** Begin Patch\n*** Add File: untouched\n+new\n*** Update File: f\n@@ absent\n-old\n+bad\n*** End Patch",
                )
                .await;
            assert_rejected(rejected, "Failed to find context");
            assert!(!workspace.path().join("untouched").exists());
        }
        // Reuse the same process after an algorithm-level error.
        let recovered = worker
            .apply("*** Begin Patch\n*** Delete File: f\n*** End Patch")
            .await;
        assert!(
            matches!(recovered, InvocationTerminal::Success(_)),
            "{recovered:?}"
        );
        assert!(!target.exists());
    }
}
