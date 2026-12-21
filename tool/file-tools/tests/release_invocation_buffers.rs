#![cfg(unix)]

use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
    ffi::{CString, c_char, c_int},
    fs,
    os::unix::ffi::OsStrExt,
};

use proteus_contracts::{
    contracts::ExecutionAttribution,
    domain::{ToolResult, new_execution_id},
    process_module::*,
};
use serde_json::{Value, json};

unsafe extern "C" {
    fn access(path: *const c_char, mode: c_int) -> c_int;
}

#[derive(Clone, Copy)]
struct Observation {
    call: usize,
    context: usize,
    target: *const c_char,
    call_before_commit: Option<bool>,
    context_before_commit: Option<bool>,
}

thread_local! {
    static OBSERVATION: Cell<Option<Observation>> = const { Cell::new(None) };
}

struct ReleaseObserver;

#[global_allocator]
static ALLOCATOR: ReleaseObserver = ReleaseObserver;

unsafe impl GlobalAlloc for ReleaseObserver {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        let _ = OBSERVATION.try_with(|slot| {
            if let Some(mut value) = slot.get() {
                let released = ptr as usize;
                if released == value.call || released == value.context {
                    // The test keeps the NUL-terminated target alive for the
                    // whole observation. F_OK makes this an allocation-free
                    // snapshot of whether the atomic install has happened.
                    let before_commit = unsafe { access(value.target, 0) } != 0;
                    if released == value.call && value.call_before_commit.is_none() {
                        value.call_before_commit = Some(before_commit);
                    }
                    if released == value.context && value.context_before_commit.is_none() {
                        value.context_before_commit = Some(before_commit);
                    }
                    slot.set(Some(value));
                }
            }
        });
        unsafe { System.dealloc(ptr, layout) };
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
fn write_file_releases_rpc_inputs_before_installing_the_file() {
    let workspace = tempfile::tempdir().unwrap();
    let path = workspace.path().join("generated.txt");
    let target = CString::new(path.as_os_str().as_bytes()).unwrap();
    let content = "Generated project configuration: α, путь, 🧭.\n".repeat(10000);
    let mut registry = Registry {
        config: json!({}),
        tools: vec![],
    };
    file_tools::register_modules(&mut registry).unwrap();
    let tool = registry
        .tools
        .iter()
        .find(|t| serde_json::from_str::<Value>(&t.spec_json()).unwrap()["name"] == "write_file")
        .unwrap();
    let args = json!({"path":"generated.txt", "content":content});
    let call = json!({
        "id":"write-generated", "name":"write_file",
        "raw_arguments":args.to_string(), "args":args,
    })
    .to_string();
    let context = serde_json::to_string(&ToolModuleInvocationContext {
        cwd: workspace.path().into(),
        attribution: ExecutionAttribution::detached(new_execution_id()),
        skills: Default::default(),
        config: json!({}),
    })
    .unwrap();
    let call_bytes = call.len();

    OBSERVATION.set(Some(Observation {
        call: call.as_ptr() as usize,
        context: context.as_ptr() as usize,
        target: target.as_ptr(),
        call_before_commit: None,
        context_before_commit: None,
    }));
    let reply = tool.invoke_json(call, context, &mut Host);
    let observed = OBSERVATION.replace(None).unwrap();
    let reply: ToolResult = serde_json::from_str(&reply.unwrap()).unwrap();

    assert!(reply.ok);
    assert_eq!(reply.metadata["bytes_written"], content.len());
    assert_eq!(fs::read_to_string(path).unwrap(), content);
    eprintln!(
        "call bytes {call_bytes}, released before install: {:?}; context: {:?}",
        observed.call_before_commit, observed.context_before_commit
    );
    assert_eq!(
        (observed.call_before_commit, observed.context_before_commit),
        (Some(true), Some(true))
    );
}
