use std::{
    alloc::{GlobalAlloc, Layout, System},
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use proteus_contracts::{
    contracts::{
        ContextPreparationInput, ContextPreparationOutput, ExecutionAttribution, HookEvent,
        HookInput, HookResponse,
    },
    domain::{ModelLimits, ModelRef, ToolCall, ToolContent, ToolResult, new_execution_id},
    model_standard::{
        CanonicalMessage, CanonicalModelRequest, CanonicalModelResponse, CanonicalPart,
        ContentPart, FinishReason, MessageRole, ModelCapabilities, ModelOperation, PartProvenance,
        PartScope,
    },
    process_module::*,
};
use serde_json::{Value, json};

const OUTPUT_BYTES: usize = 600_017;
const ATTACHMENT_BYTES: usize = 400_021;
const ERROR_BYTES: usize = 150_007;
const TRUNCATED: &str = "Output exceeded the available model context and was truncated";
static MEASURE: AtomicBool = AtomicBool::new(false);
static COPIED_BYTES: AtomicUsize = AtomicUsize::new(0);

struct AllocationCounter;
#[global_allocator]
static ALLOCATOR: AllocationCounter = AllocationCounter;

unsafe impl GlobalAlloc for AllocationCounter {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if matches!(layout.size(), OUTPUT_BYTES | ATTACHMENT_BYTES | ERROR_BYTES)
            && MEASURE.load(Ordering::Relaxed)
        {
            COPIED_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
        }
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

struct Registry(Value, Option<HookModuleObject>);
impl ModuleRegistry for Registry {
    fn module_config(&self) -> &Value {
        &self.0
    }
    fn register_hook(&mut self, id: String, hook: HookModuleObject) -> ProcessModuleResult<()> {
        assert_eq!(id, "codex_compact");
        self.1 = Some(hook);
        Ok(())
    }
    fn register_model(&mut self, _: String, _: ModelModuleObject) -> ProcessModuleResult<()> {
        unreachable!()
    }
    fn register_tool(&mut self, _: ToolModuleObject) -> ProcessModuleResult<()> {
        unreachable!()
    }
    fn register_policy(&mut self, _: String, _: PolicyModuleObject) -> ProcessModuleResult<()> {
        unreachable!()
    }
    fn register_context_provider(
        &mut self,
        _: String,
        _: ContextProviderModuleObject,
    ) -> ProcessModuleResult<()> {
        unreachable!()
    }
    fn register_context(
        &mut self,
        _: String,
        _: ContextBuilderModuleObject,
    ) -> ProcessModuleResult<()> {
        unreachable!()
    }
    fn register_workflow(&mut self, _: String, _: WorkflowModuleObject) -> ProcessModuleResult<()> {
        unreachable!()
    }
}

#[derive(Default)]
struct Host(Mutex<Vec<CanonicalModelRequest>>);
impl HookModuleHost for Host {
    fn is_cancelled(&self) -> ProcessModuleResult<bool> {
        Ok(false)
    }
    fn complete_model_json(&self, request: String) -> ProcessModuleResult<String> {
        self.0
            .lock()
            .unwrap()
            .push(serde_json::from_str(&request).unwrap());
        let checkpoint = CanonicalMessage::new(
            MessageRole::Assistant,
            vec![ContentPart::Opaque {
                format: "fixture.checkpoint".into(),
                data: json!({"note":"real tool results were represented by truncation markers"}),
            }],
        );
        Ok(serde_json::to_string(&CanonicalModelResponse::new(
            checkpoint,
            vec![],
            FinishReason::Stop,
        ))
        .unwrap())
    }
}

#[test]
fn remote_context_pruning_never_copies_discarded_tool_payloads() {
    let mut registry = Registry(json!({"trigger_tokens":100, "stream_max_retries":0}), None);
    codex_context_preparation::register_modules(&mut registry).unwrap();
    let hook = registry.1.take().unwrap();
    let user = CanonicalMessage::text(MessageRole::User, "Inspect generated reports.");
    let calls = CanonicalMessage::new(
        MessageRole::Assistant,
        vec![
            ContentPart::ToolCall {
                call: ToolCall::new("report", "read_file", json!({"path":"report.txt"})),
            },
            ContentPart::ToolCall {
                call: ToolCall::new("warning", "read_file", json!({"path":"build.log"})),
            },
        ],
    );
    let report = ToolResult::ok("report".into(), "R".repeat(OUTPUT_BYTES))
        .with_content(vec![ToolContent::Text {
            text: "A".repeat(ATTACHMENT_BYTES),
        }])
        .with_metadata(json!({"lines":7200, "path":"report.txt"}));
    let warning = ToolResult::error("warning".into(), "W".repeat(ERROR_BYTES))
        .with_metadata(json!({"phase":"read", "path":"build.log"}));
    let result = CanonicalMessage::from_parts(
        MessageRole::Tool,
        vec![
            CanonicalPart::new(
                PartProvenance::Tool,
                PartScope::Conversation,
                ContentPart::ToolResult { result: report },
            ),
            CanonicalPart::new(
                PartProvenance::Tool,
                PartScope::Conversation,
                ContentPart::ToolResult { result: warning },
            ),
        ],
    )
    .with_name("saved results")
    .with_metadata(json!({"batch":"reports"}));
    let rows = vec![user, calls, result];
    let request = CanonicalModelRequest::new(ModelRef::new("fixture", "fixture"), rows.clone())
        .with_limits(ModelLimits::new(Some(250), None));
    let material = ContextPreparationInput::from_request(request)
        .with_window_tokens(Some(250))
        .with_token_estimate(Some(150_000));
    let event = HookInput {
        event: HookEvent::BeforeContext {
            input: material,
            output: ContextPreparationOutput::unchanged(rows.clone()),
            target: None,
            model_capabilities: Some(ModelCapabilities::empty().with_compaction(true)),
        },
        attribution: ExecutionAttribution::detached(new_execution_id()),
        cwd: "/tmp".into(),
        conversation: None,
    };
    let mut host = Host::default();
    MEASURE.store(true, Ordering::Relaxed);
    let reply = hook.invoke(&event, &mut host);
    MEASURE.store(false, Ordering::Relaxed);
    let HookResponse::ContextPreparation { output } = reply.unwrap() else {
        panic!("expected remote checkpoint")
    };
    assert!(output.changed);
    let requests = host.0.lock().unwrap();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.operation, ModelOperation::Compact);
    assert_eq!(request.messages.len(), rows.len());
    assert_eq!(
        &request.messages[..2],
        &rows[..2],
        "user and original calls stay intact"
    );
    let (source, trimmed) = (&rows[2], &request.messages[2]);
    assert_ne!(source.id, trimmed.id);
    assert_eq!(source.name, trimmed.name);
    assert_eq!(source.metadata, trimmed.metadata);
    assert_eq!(source.parts.len(), trimmed.parts.len());
    for (index, (old, new)) in source.parts.iter().zip(trimmed.parts.iter()).enumerate() {
        assert_ne!(old.part_id, new.part_id);
        assert_eq!(old.provenance, new.provenance);
        assert_eq!(old.scope, new.scope);
        let ContentPart::ToolResult { result: before } = &old.payload else {
            panic!()
        };
        let ContentPart::ToolResult { result: after } = &new.payload else {
            panic!()
        };
        assert_eq!(before.call_id, after.call_id);
        assert_eq!(before.ok, after.ok);
        assert_eq!(before.metadata, after.metadata);
        assert!(after.content.is_empty());
        assert_eq!(after.output, TRUNCATED);
        assert_eq!(after.error.as_deref(), (index == 1).then_some(TRUNCATED));
        if index == 0 {
            assert_eq!(before.output.len(), OUTPUT_BYTES);
            assert!(
                matches!(&before.content[0], ToolContent::Text { text } if text.len() == ATTACHMENT_BYTES)
            );
        } else {
            assert_eq!(before.error.as_deref().unwrap().len(), ERROR_BYTES);
        }
    }
    let copied = COPIED_BYTES.load(Ordering::Relaxed);
    println!("discarded payload allocation bytes: {copied}");
    assert_eq!(
        copied, 0,
        "trimming must not copy the discarded old payloads"
    );
}
