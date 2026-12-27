use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
};

use proteus_contracts::{
    contracts::ExecutionAttribution,
    domain::{ToolResult, new_execution_id},
    process_module::*,
};
use serde_json::{Value, json};

const FILE_BYTES: usize = 2 * 1024 * 1024;
thread_local! { static DOUBLING: Cell<Option<usize>> = const { Cell::new(None) }; }

struct InputGrowthCounter;
#[global_allocator]
static ALLOCATOR: InputGrowthCounter = InputGrowthCounter;

unsafe impl GlobalAlloc for InputGrowthCounter {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        if layout.size() == FILE_BYTES && size == 2 * FILE_BYTES {
            let _ = DOUBLING.try_with(|counter| {
                if let Some(n) = counter.get() {
                    counter.set(Some(n + 1));
                }
            });
        }
        unsafe { System.realloc(ptr, layout, size) }
    }
}

struct Registry {
    config: Value,
    tools: Vec<ToolModuleObject>,
}
impl ModuleRegistry for Registry {
    fn module_config(&self) -> &Value {
        &self.config
    }
    fn register_tool(&mut self, tool: ToolModuleObject) -> ProcessModuleResult<()> {
        self.tools.push(tool);
        Ok(())
    }
    fn register_model(&mut self, _: String, _: ModelModuleObject) -> ProcessModuleResult<()> {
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
    fn register_hook(&mut self, _: String, _: HookModuleObject) -> ProcessModuleResult<()> {
        unreachable!()
    }
    fn register_workflow(&mut self, _: String, _: WorkflowModuleObject) -> ProcessModuleResult<()> {
        unreachable!()
    }
}

struct Host;
impl ToolModuleHost for Host {
    fn is_cancelled(&self) -> ProcessModuleResult<bool> {
        Ok(false)
    }
}

#[test]
fn whole_file_read_does_not_double_the_full_input_buffer() {
    let workspace = tempfile::tempdir().unwrap();
    let expected = "я".repeat(FILE_BYTES / 2);
    std::fs::write(workspace.path().join("generated.txt"), &expected).unwrap();
    let mut registry = Registry {
        config: json!({}),
        tools: Vec::new(),
    };
    file_tools::register_modules(&mut registry).unwrap();
    let tool = registry
        .tools
        .iter()
        .find(|tool| {
            serde_json::from_str::<Value>(&tool.spec_json()).unwrap()["name"] == "read_file"
        })
        .unwrap();
    let call = json!({"id":"read-generated","name":"read_file","args":{"path":"generated.txt"}})
        .to_string();
    let context = serde_json::to_string(&ToolModuleInvocationContext {
        cwd: workspace.path().into(),
        attribution: ExecutionAttribution::detached(new_execution_id()),
        skills: Default::default(),
        config: json!({}),
    })
    .unwrap();
    DOUBLING.set(Some(0));
    let reply = tool.invoke_json(call, context, &mut Host);
    let growth = DOUBLING.replace(None).unwrap();
    let wire = reply.unwrap();
    assert_eq!(
        wire.capacity(),
        wire.len(),
        "final reply buffer exceeded encoded size"
    );
    let reply: ToolResult = serde_json::from_str(&wire).unwrap();
    assert!(reply.ok, "{:?}", reply.error);
    assert_eq!(reply.output, expected);
    assert_eq!(reply.metadata["total_lines"], 1);
    assert_eq!(reply.metadata["returned_lines"], 1);
    assert_eq!(reply.metadata["truncated"], false);
    println!("whole-file 2→4 MiB reallocations: {growth}");
    assert_eq!(growth, 0);
}
