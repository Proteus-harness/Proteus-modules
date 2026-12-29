use super::*;
use proteus_contracts::contracts::HISTORY_REF_KEY;

// These are the ordinary rows a Workflow sees after the runtime has decoded
// an opening. Only the host knows the original bodies.
fn opening() -> WorkflowModuleInput {
    let mut input = workflow_input("inspect project");
    let prefix = (0..32).map(|i| {
        let row = if i % 2 == 0 {
            CanonicalMessage::new(MessageRole::Assistant, vec![])
        } else {
            CanonicalMessage::new(MessageRole::Tool, vec![])
                .with_tool_call_id(format!("old-{}", i / 2))
        };
        row.with_metadata(json!({(HISTORY_REF_KEY): format!("{i:064x}")}))
    });
    input.history.splice(..0, prefix);
    input
}

#[test]
fn sampling_preserves_the_projected_opening_across_tool_acks_and_private_phases() {
    let single = CodingSingleLoopWorkflow::default();
    for (workflow, samples) in [
        (&single as &dyn WorkflowModule, 2),
        (&CodingPlanExecuteReviewWorkflow, 4),
    ] {
        assert!(workflow.supports_history_refs());
        let input = opening();
        let prefix = input.history.clone();
        let call = ToolCall::new("new-read", "read_file", json!({"path":"src/lib.rs"}));
        let read = test_tool("read_file", "Read file", ToolSafety::ReadOnly);
        let mut host = FakeHost::with_responses(vec![tool_call_response(call.clone())])
            .with_tools(vec![read.clone()], vec![read])
            .with_tool_results(vec![ToolResult::ok(call.id, "file contents")]);
        host.checkpoint_prefix = Some(prefix.clone());
        let output = workflow.run(input, &mut host).unwrap();
        let requests = host.requests.lock().unwrap();
        let preparations = host.compactions.lock().unwrap();
        assert_eq!(requests.len(), samples);
        assert_eq!(preparations.len(), samples);
        for (request, preparation) in requests.iter().zip(preparations.iter()) {
            assert_eq!(request.messages, preparation.messages);
            assert_eq!(request.messages[0].name.as_deref(), Some("context"));
            assert!(request.messages[1..].starts_with(&prefix));
            assert!(
                !request.messages[1 + prefix.len()..]
                    .iter()
                    .any(history::is_history_ref)
            );
        }
        // Only the new call, its result and the final answer are public.
        assert_eq!(output.new_messages.len(), 3);
        assert!(output.history_replacement.is_none());
        assert!(!output.new_messages.iter().any(history::is_history_ref));
        let checkpoints = host.checkpoints.lock().unwrap();
        assert!(!checkpoints.is_empty());
        for checkpoint in checkpoints.iter() {
            assert!(checkpoint.history.history_replacement.is_none());
            assert!(
                !checkpoint
                    .history
                    .new_messages
                    .iter()
                    .any(history::is_history_ref)
            );
        }
    }
}

#[test]
fn project_check_does_not_forward_the_opening_to_the_diagnostic_model() {
    assert!(CodingProjectCheckWorkflow.supports_history_refs());
    let input = opening();
    let mut host = FakeHost::default().with_tool_results(vec![
        ToolResult::ok(String::new(), "## main"),
        ToolResult::ok(String::new(), "file\tCargo.toml"),
        ToolResult::error(String::new(), "build failed")
            .with_metadata(json!({"exit_code":1, "timed_out":false})),
    ]);
    host.checkpoint_prefix = Some(input.history.clone());
    let output = CodingProjectCheckWorkflow.run(input, &mut host).unwrap();
    let requests = host.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].messages.len(), 1);
    assert_eq!(requests[0].messages[0].role, MessageRole::User);
    assert!(message_text(&requests[0].messages[0]).contains("build failed"));
    assert!(host.compactions.lock().unwrap().is_empty());
    assert!(output.history_replacement.is_none());
    assert_eq!(output.new_messages.len(), 1);
    assert!(!history::is_history_ref(&output.new_messages[0]));
}
