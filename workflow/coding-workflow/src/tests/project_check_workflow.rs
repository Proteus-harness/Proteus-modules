use super::*;

fn run_project_check(input: WorkflowModuleInput, host: &mut FakeHost) -> WorkflowModuleOutput {
    let run_input = input.clone();
    let run_output = CodingProjectCheckWorkflow
        .run(run_input, host)
        .unwrap_or_else(|error| panic!("project check failed: {}", error.message));
    run_output
}

fn successful_tool(output: &str, metadata: Value) -> ToolResult {
    ToolResult::ok(String::new(), output).with_metadata(metadata)
}

fn failed_test(output: &str, exit_code: i64) -> ToolResult {
    ToolResult::new(
        String::new(),
        false,
        output.to_owned(),
        Vec::new(),
        Some(format!("process exited with code {exit_code}")),
        json!({
            "exit_code": exit_code,
            "timed_out": false,
        }),
    )
}

#[test]
fn deterministic_project_check_passes_without_context_compaction_or_model() {
    let input = workflow_input("проверь проект");
    let mut host = FakeHost::default().with_tool_results(vec![
        successful_tool("## main", json!({})),
        successful_tool("file\tCargo.toml\ndir\tsrc", json!({})),
        successful_tool(
            "test result: ok",
            json!({ "exit_code": 0, "timed_out": false }),
        ),
    ]);

    let output = run_project_check(input, &mut host);

    let calls = host.executed_calls.lock().expect("executed calls");
    assert_eq!(
        calls
            .iter()
            .map(|call| call.name.as_str())
            .collect::<Vec<_>>(),
        ["git_status", "list_dir", "shell"]
    );
    assert_eq!(calls[1].args, json!({ "path": "." }));
    assert_eq!(calls[2].args["command"], "cargo test");
    drop(calls);
    assert!(host.requests.lock().expect("requests").is_empty());
    assert!(host.compactions.lock().expect("compactions").is_empty());
    assert!(
        host.context_builds
            .lock()
            .expect("context builds")
            .is_empty()
    );
    assert_eq!(output.output.metadata["project_check"]["status"], "passed");
    assert_eq!(output.output.metadata["project_check"]["model_calls"], 0);
    assert_eq!(output.new_messages.len(), 1);
    assert!(output.output.text.contains("завершена успешно"));
}

#[test]
fn failed_tests_trigger_exactly_one_tool_free_model_explanation() {
    let mut response = CanonicalModelResponse::new(
        CanonicalMessage::text(MessageRole::Assistant, "Ошибка находится в assertion."),
        Vec::new(),
        FinishReason::Stop,
    );
    response
        .messages
        .push(CanonicalMessage::text(MessageRole::Assistant, "  "));
    let mut host = FakeHost::with_responses(vec![response]).with_tool_results(vec![
        successful_tool("## main\n M src/lib.rs", json!({})),
        successful_tool("file\tCargo.toml", json!({})),
        failed_test("assertion failed: left != right", 101),
    ]);

    let output = run_project_check(workflow_input("проверь проект"), &mut host);

    let requests = host.requests.lock().expect("requests");
    assert_eq!(requests.len(), 1);
    assert!(requests[0].tools.is_empty());
    assert_eq!(requests[0].tool_choice, ToolChoice::None);
    assert_eq!(requests[0].messages.len(), 1);
    assert!(message_text(&requests[0].messages[0]).contains("assertion failed: left != right"));
    drop(requests);
    assert_eq!(output.output.metadata["project_check"]["status"], "failed");
    assert_eq!(output.output.metadata["project_check"]["model_calls"], 1);
    assert_eq!(
        output.output.metadata["project_check"]["project"]["kind"],
        "rust"
    );
    assert_eq!(
        output.output.metadata["project_check"]["model_finish_reason"],
        "Stop"
    );
    assert!(
        output
            .output
            .text
            .ends_with("Ошибка находится в assertion.")
    );
    assert_eq!(message_text(&output.new_messages[0]), output.output.text);
}

#[test]
fn unsupported_project_stops_in_code_without_running_tests_or_model() {
    let mut host = FakeHost::default().with_tool_results(vec![
        successful_tool("## main", json!({})),
        successful_tool("file\tREADME.md", json!({})),
    ]);

    let output = run_project_check(workflow_input("проверь проект"), &mut host);

    let calls = host.executed_calls.lock().expect("executed calls");
    assert_eq!(
        calls
            .iter()
            .map(|call| call.name.as_str())
            .collect::<Vec<_>>(),
        ["git_status", "list_dir"]
    );
    drop(calls);
    assert!(host.requests.lock().expect("requests").is_empty());
    assert_eq!(
        output.output.metadata["project_check"]["status"],
        "unsupported"
    );
}

#[test]
fn policy_or_tool_failure_does_not_get_reinterpreted_by_the_model() {
    let denied = ToolResult::error(String::new(), "shell denied by policy");
    let mut host = FakeHost::default().with_tool_results(vec![
        successful_tool("## main", json!({})),
        successful_tool("file\tCargo.toml", json!({})),
        denied,
    ]);

    let output = run_project_check(workflow_input("проверь проект"), &mut host);

    assert!(host.requests.lock().expect("requests").is_empty());
    assert_eq!(output.output.metadata["project_check"]["status"], "blocked");
    assert!(output.output.text.contains("shell denied by policy"));
    assert_eq!(output.new_messages.len(), 1);
    assert_eq!(message_text(&output.new_messages[0]), output.output.text);
    assert!(matches!(
        host.events.lock().unwrap().as_slice(),
        [Event::TaskReceived { .. }, Event::TurnFinished { output: finished }]
            if finished == &output.output
    ));
}

#[test]
fn model_free_failure_report_reuses_the_completed_test_output_buffer() {
    let mut input = workflow_input("check local project");
    input.runtime.model_ref = None;
    let diagnostic = "test failed 🦀\n".repeat(65_536);
    let mut log = String::with_capacity(diagnostic.len() + 1_024);
    log.push_str(&diagnostic);
    let ptr = log.as_ptr();
    let completed = ToolResult::new(
        String::new(),
        false,
        log,
        Vec::new(),
        Some("process exited with code 101".into()),
        json!({"exit_code": 101, "timed_out": false}),
    );
    let mut host = FakeHost::default().with_tool_results(vec![
        successful_tool("## main", json!({})),
        successful_tool("file\tCargo.toml", json!({})),
        completed,
    ]);
    let output = run_project_check(input, &mut host);
    assert!(host.requests.lock().unwrap().is_empty());
    assert_eq!(output.output.metadata["project_check"]["status"], "failed");
    assert_eq!(output.output.metadata["project_check"]["exit_code"], 101);
    let ContentPart::Text { text } = &output.new_messages[0].parts[0].payload else {
        panic!("expected canonical check report");
    };
    assert!(text == &output.output.text);
    assert!(text.starts_with("Проверка проекта завершилась ошибкой.\n"));
    assert!(text.ends_with(&diagnostic));
    assert_eq!(text.as_ptr(), ptr);
}

#[test]
fn failure_explanation_uses_one_sized_prompt_for_large_original_task() {
    use proteus_contracts::model_standard::ContentPart;
    let task = format!(
        "{}\nVerify the project.",
        "large task where details matter\n".repeat(32_768)
    );
    let log = "🦀".repeat(12_001);
    let expected = format!(
        "Original task:\n{task}\n\nProject kind: rust\nMarker: Cargo.toml\nCommand: cargo test\nGit working tree: чистое\nTool error: process exited with code 101\n\nCommand output:\n{}\n[diagnostics truncated]",
        "🦀".repeat(12_000)
    );
    let expected = std::sync::Arc::new(expected);
    let observe = std::sync::Arc::clone(&expected);
    let mut host = FakeHost::default().with_tool_results(vec![
        successful_tool("## main", json!({})),
        successful_tool("file\tCargo.toml", json!({})),
        failed_test(&log, 101),
    ]);
    host.observe_rows = Some(Box::new(move |phase, rows| {
        if phase != "model" {
            return;
        }
        let ContentPart::Text { text } = &rows[0].parts[0].payload else {
            panic!("diagnostic prompt is text");
        };
        assert!(text.as_str() == observe.as_str());
        assert_eq!(
            text.capacity(),
            text.len(),
            "diagnostic retained excess capacity"
        );
    }));

    let output = run_project_check(workflow_input(&task), &mut host);
    assert_eq!(output.output.metadata["project_check"]["model_calls"], 1);
    assert_eq!(host.requests.lock().unwrap().len(), 1);
}

#[test]
fn project_check_discards_a_late_test_result_after_stop() {
    use proteus_contracts::contracts::{
        ContextPreparationResult, ToolSelectionRequest, ToolSelectionSnapshot,
        WorkflowCheckpointAck, WorkflowHistoryCheckpoint, WorkflowModelStreamCursor,
        WorkflowModelStreamItem,
    };

    struct StopOnTest {
        base: FakeHost,
        stop: std::sync::atomic::AtomicBool,
    }

    impl WorkflowModuleHost for StopOnTest {
        fn checkpoint_history(
            &self,
            checkpoint: &WorkflowHistoryCheckpoint,
        ) -> Result<WorkflowCheckpointAck, ProcessModuleError> {
            self.base.checkpoint_history(checkpoint)
        }
        fn is_cancelled(&self) -> Result<bool, ProcessModuleError> {
            Ok(self.stop.load(Ordering::SeqCst))
        }
        fn queued_user_messages(&self) -> Result<u32, ProcessModuleError> {
            self.base.queued_user_messages()
        }
        fn build_context(&self, _: &AgentTask) -> Result<ContextBundle, ProcessModuleError> {
            unreachable!()
        }
        fn start_model_stream(
            &self,
            _: &CanonicalModelRequest,
        ) -> Result<WorkflowModelStreamCursor, ProcessModuleError> {
            unreachable!()
        }
        fn next_model_stream(
            &self,
            _: &WorkflowModelStreamCursor,
        ) -> Result<WorkflowModelStreamItem, ProcessModuleError> {
            unreachable!()
        }
        fn complete_model(
            &self,
            _: &CanonicalModelRequest,
        ) -> Result<CanonicalModelResponse, ProcessModuleError> {
            unreachable!()
        }
        fn prepare_context(
            &self,
            _: &ContextPreparationInput,
        ) -> Result<ContextPreparationResult, ProcessModuleError> {
            unreachable!()
        }
        fn visible_tools(&self, _: &std::path::Path) -> Result<Vec<ToolSpec>, ProcessModuleError> {
            unreachable!()
        }
        fn select_tools(
            &self,
            _: &ToolSelectionRequest,
        ) -> Result<ToolSelectionSnapshot, ProcessModuleError> {
            unreachable!()
        }
        fn execute_tool(
            &self,
            task: &AgentTask,
            call: &ToolCall,
        ) -> Result<ToolResult, ProcessModuleError> {
            let result = self.base.execute_tool(task, call);
            if call.name == "shell" {
                self.stop.store(true, Ordering::SeqCst);
            }
            result
        }
        fn execute_tools(
            &self,
            _: &AgentTask,
            _: &[ToolCall],
        ) -> Result<Vec<ToolResult>, ProcessModuleError> {
            unreachable!()
        }
        fn emit_event(&self, event: &Event) -> Result<(), ProcessModuleError> {
            self.base.emit_event(event)
        }
    }

    let mut host = StopOnTest {
        base: FakeHost::default().with_tool_results(vec![
            successful_tool("## main", json!({})),
            successful_tool("file\tCargo.toml", json!({})),
            successful_tool("test result: ok", json!({"exit_code":0})),
        ]),
        stop: false.into(),
    };
    let failure = CodingProjectCheckWorkflow
        .run(workflow_input("verify project"), &mut host)
        .expect_err("a stopped check must not settle as a success");
    assert_eq!(failure.message.as_str(), "turn canceled by client");
    assert_eq!(host.base.executed_calls.lock().unwrap().len(), 3);
    assert!(
        !host
            .base
            .events
            .lock()
            .unwrap()
            .iter()
            .any(|event| matches!(event, Event::TurnFinished { .. }))
    );
    assert!(host.base.checkpoints.lock().unwrap().is_empty());
}
