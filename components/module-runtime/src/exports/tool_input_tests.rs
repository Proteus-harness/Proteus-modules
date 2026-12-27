use super::*;
use proteus_contracts::{
    contracts::{
        ExecutionAttribution, PROCESS_TOOL_CONTRACT_VERSION, ProcessComponentInitialize,
        ProcessModuleComposition,
    },
    domain::{ToolCall, ToolCallSurface, ToolSafety, ToolSpec, new_execution_id},
    process_module::{ProcessModuleResult, ToolModule, ToolModuleHost},
};
use serde_json::json;
use std::{
    io::{BufRead, BufReader, Write},
    os::unix::net::UnixStream,
    sync::Arc,
    thread,
    time::Duration,
};

struct Probe {
    expected_call: Arc<Mutex<ToolCall>>,
    expected_context: ToolModuleInvocationContext,
}

impl ToolModule for Probe {
    fn spec_json(&self) -> String {
        serde_json::to_string(&ToolSpec::new(
            "probe",
            "Check the decoded call on a local fixture",
            json!({"type": "object"}),
            ToolSafety::ReadOnly,
        ))
        .unwrap()
    }

    fn invoke_json(
        &self,
        call: String,
        context: String,
        host: &mut dyn ToolModuleHost,
    ) -> ProcessModuleResult<String> {
        let decoded = serde_json::from_str::<ToolCall>(&call).unwrap();
        let expected = self.expected_call.lock().unwrap();
        assert_eq!(&decoded, &*expected);
        assert_eq!(call, serde_json::to_string(&*expected).unwrap());
        assert_eq!(
            context,
            serde_json::to_string(&self.expected_context).unwrap()
        );
        assert!(!host.is_cancelled()?);
        Ok(serde_json::to_string(&ToolResult::ok(decoded.id, "complete")).unwrap())
    }
}

#[test]
fn tool_dispatch_preserves_argument_and_context_bytes_across_sdk() {
    let (host, worker) = UnixStream::pair().unwrap();
    host.set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut writer = host.try_clone().unwrap();
    let mut reader = BufReader::new(host);
    let mut call = ToolCall::new(
        "call-1",
        "probe",
        json!({
            "content": "строка \"with slash\\ and emoji🙂\r\n".repeat(8192),
            "nested": [null, {"option": false}, 81]
        }),
    );
    call.surface = ToolCallSurface::Freeform;
    call.raw_arguments = Some("raw \nprovided by the model".repeat(1024));
    let expected = Arc::new(Mutex::new(call.clone()));
    let context = ToolModuleInvocationContext {
        cwd: "/fixture".into(),
        attribution: ExecutionAttribution::detached(new_execution_id()),
        skills: Default::default(),
        config: json!({"fixture": {"message": "конфиг"}}),
    };
    let module_context = context.clone();
    let server = thread::spawn(move || {
        let out = worker.try_clone().unwrap();
        proteus_module_sdk::serve(BufReader::new(worker), out, |binding| {
            let expected_context = module_context.clone();
            let expected_call = Arc::clone(&expected);
            Ok(Box::new(ModuleExport::register(
                binding,
                |registry, _| {
                    registry.register_tool(Box::new(Probe {
                        expected_context,
                        expected_call,
                    }))?;
                    Ok(())
                },
                |_| None,
            )?))
        })
    });
    let binding = ProcessComponentExportInitialize::new(
        "tool",
        "probe",
        PROCESS_TOOL_CONTRACT_VERSION,
        ProcessModuleComposition::OrderedMany,
        context.config,
        Vec::<String>::new(),
    );
    let mut exchange = |id: &str, method: &str, params: Value| {
        let frame = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        writeln!(writer, "{frame}").unwrap();
        let mut line = String::new();
        assert_ne!(reader.read_line(&mut line).unwrap(), 0);
        serde_json::from_str::<Value>(&line).unwrap()
    };
    let ready = exchange(
        "h:1:0",
        "initialize",
        json!(ProcessComponentInitialize::new("tool-dispatch", [binding])),
    );
    assert_eq!(ready["result"]["exports"][0]["module_id"], "probe");
    let input = ProcessToolInvokeInput {
        call,
        cwd: context.cwd,
        attribution: context.attribution,
        skills: context.skills,
    };
    let response = exchange(
        "h:1:1",
        PROCESS_TOOL_INVOKE_METHOD,
        json!({
            "export":{"slot":"tool","module_id":"probe"},
            "lineage":{"root_invocation_id":"h:1:1","parent_invocation_id":null,"depth":0},
            "params":input,
        }),
    );
    assert_eq!(
        response["result"]["result"],
        json!(ToolResult::ok("call-1".into(), "complete"))
    );
    writer.shutdown(std::net::Shutdown::Both).unwrap();
    drop(reader);
    drop(writer);
    server.join().unwrap().unwrap();
}
