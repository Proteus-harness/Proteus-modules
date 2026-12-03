use super::*;

#[test]
fn plan_execute_review_runs_plan_execute_and_review_requests() {
    let mut input = workflow_input("change code");
    input.runtime.reasoning = ReasoningConfig::new(Some("high".to_owned()), true);
    let run_input = input.clone();
    let review_messages = vec![
        CanonicalMessage::text(MessageRole::Assistant, "intermediate commentary"),
        CanonicalMessage::text(MessageRole::Assistant, "final"),
        CanonicalMessage::new(
            MessageRole::Assistant,
            vec![ContentPart::ReasoningSummary {
                text: "trailing non-answer".into(),
            }],
        ),
    ];
    let mut host = FakeHost::with_responses(vec![
        CanonicalModelResponse::new(
            CanonicalMessage::text(MessageRole::Assistant, "plan"),
            Vec::new(),
            FinishReason::Stop,
        )
        .with_usage(TokenUsage::new(8000, 100)),
        CanonicalModelResponse::new(
            CanonicalMessage::text(MessageRole::Assistant, "draft"),
            Vec::new(),
            FinishReason::Stop,
        )
        .with_usage(TokenUsage::new(6000, 100)),
        CanonicalModelResponse::from_messages(
            review_messages.clone(),
            Vec::new(),
            FinishReason::Stop,
        ),
    ]);

    let run_output = CodingPlanExecuteReviewWorkflow
        .run(run_input, &mut host)
        .expect("workflow succeeds");
    let output: WorkflowModuleOutput = run_output;

    assert_eq!(output.output.text, "final");
    assert_eq!(
        output.output.metadata["workflow"]["module_id"],
        PLAN_EXECUTE_REVIEW_MODULE_ID
    );
    assert_eq!(
        output.output.metadata["phases"],
        json!(["plan", "execute", "review"])
    );
    assert_eq!(output.new_messages, review_messages);
    assert!(
        output
            .new_messages
            .iter()
            .all(|message| message.metadata["workflow_phase"] != "plan")
    );

    let requests = host.requests.lock().expect("requests");
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0].tool_choice, ToolChoice::Auto);
    assert_eq!(
        requests[0].reasoning,
        ReasoningConfig::new(Some("high".to_owned()), true)
    );
    assert!(
        requests[0]
            .tools
            .iter()
            .all(|tool| matches!(tool.safety, ToolSafety::ReadOnly))
    );
    assert_eq!(requests[2].tool_choice, ToolChoice::None);
    assert_eq!(requests[2].tools.len(), 0);

    let compactions = host.compactions.lock().expect("compactions");
    assert_eq!(compactions.len(), 3);
    assert_eq!(compactions[2].reason.as_deref(), Some("review"));
    assert!(compactions[1].token_estimate.unwrap() >= 8100);
    assert!(compactions[2].token_estimate.unwrap() >= 6100);
    assert_eq!(compactions[2].window_tokens, Some(16_000));
    assert!(
        compactions[2]
            .messages
            .iter()
            .any(|message| message_text(message) == "draft")
    );
}

#[test]
fn plan_execute_review_executes_read_only_plan_tool_calls_before_execute() {
    let input = workflow_input("change code");
    let run_input = input.clone();
    let read_file = test_tool("read_file", "Read file", ToolSafety::ReadOnly);
    let plan_call = ToolCall::new(new_call_id(), "read_file", json!({ "path": "src/lib.rs" }));
    let mut plan_reply = tool_call_response(plan_call.clone());
    plan_reply.messages.insert(
        0,
        CanonicalMessage::text(MessageRole::Assistant, "inspect before deciding")
            .with_phase(MessagePhase::Commentary)
            .with_metadata(json!({ "provider": "fixture" })),
    );
    let expected_plan = plan_reply
        .messages
        .iter()
        .cloned()
        .map(|message| {
            crate::metadata::with_workflow_phase(message, PLAN_EXECUTE_REVIEW_MODULE_ID, "plan")
        })
        .collect::<Vec<_>>();
    let mut host = FakeHost::with_responses(vec![
        plan_reply,
        CanonicalModelResponse::new(
            CanonicalMessage::text(MessageRole::Assistant, "plan"),
            Vec::new(),
            FinishReason::Stop,
        ),
        CanonicalModelResponse::new(
            CanonicalMessage::text(MessageRole::Assistant, "draft"),
            Vec::new(),
            FinishReason::Stop,
        ),
        CanonicalModelResponse::new(
            CanonicalMessage::text(MessageRole::Assistant, "final"),
            Vec::new(),
            FinishReason::Stop,
        ),
    ])
    .with_tools(vec![read_file.clone()], vec![read_file]);

    let run_output = CodingPlanExecuteReviewWorkflow
        .run(run_input, &mut host)
        .expect("workflow succeeds");
    let output: WorkflowModuleOutput = run_output;

    let executed = host.executed_calls.lock().expect("executed calls");
    assert_eq!(executed.len(), 1);
    assert_eq!(executed[0].name, "read_file");
    drop(executed);

    assert_eq!(output.output.text, "final");
    assert_eq!(output.output.metadata["plan_tool_rounds_used"], json!(1));
    let checkpoints = host.checkpoints.lock().expect("checkpoints");
    assert_eq!(checkpoints[0].history.new_messages, expected_plan);
    assert_eq!(checkpoints[0].tool_results[0].execution_call, plan_call);
    assert_eq!(output.new_messages[..expected_plan.len()], expected_plan);

    // Tool result plan-фазы виден execute-фазе в следующем model request.
    let requests = host.requests.lock().expect("requests");
    assert_eq!(requests.len(), 4);
    let execute_request = &requests[2];
    assert!(
        requests[1]
            .messages
            .windows(expected_plan.len())
            .any(|messages| messages == expected_plan)
    );
    assert!(
        execute_request.messages.iter().any(|message| {
            message.parts.iter().any(|part| {
                matches!(
                    &part.payload,
                    ContentPart::ToolResult { result } if result.output.contains("read_file ok")
                )
            })
        }),
        "plan tool result must be visible to the execute phase"
    );

    // Plan tool call и его результат сохраняются в persistent messages.
    assert!(
        output
            .new_messages
            .iter()
            .any(|message| message.role == MessageRole::Tool)
    );
}

#[test]
fn plan_execute_review_errors_when_plan_calls_non_readonly_tool() {
    let input = workflow_input("change code");
    let run_input = input.clone();
    let read_file = test_tool("read_file", "Read file", ToolSafety::ReadOnly);
    let apply_patch = test_tool("apply_patch", "Apply patch", ToolSafety::WritesFiles);
    let call = ToolCall::new(
        new_call_id(),
        "apply_patch",
        json!({ "patch": "*** Begin Patch\n*** End Patch" }),
    );
    let mut host = FakeHost::with_responses(vec![tool_call_response(call)])
        .with_tools(vec![read_file, apply_patch.clone()], vec![apply_patch]);

    let error = CodingPlanExecuteReviewWorkflow
        .run(run_input, &mut host)
        .expect_err("workflow must fail");

    assert!(
        error
            .message
            .as_str()
            .contains("plan model requested tool 'apply_patch' that was not present")
    );
    assert_no_executed_calls(&host);
}

#[test]
fn plan_execute_review_errors_when_execute_calls_unrequested_tool() {
    let input = workflow_input("change code");
    let run_input = input.clone();
    let read_file = test_tool("read_file", "Read file", ToolSafety::ReadOnly);
    let apply_patch = test_tool("apply_patch", "Apply patch", ToolSafety::WritesFiles);
    let call = ToolCall::new(
        new_call_id(),
        "apply_patch",
        json!({ "patch": "*** Begin Patch\n*** End Patch" }),
    );
    let mut host = FakeHost::with_responses(vec![
        CanonicalModelResponse::new(
            CanonicalMessage::text(MessageRole::Assistant, "plan"),
            Vec::new(),
            FinishReason::Stop,
        ),
        tool_call_response(call),
    ])
    .with_tools(vec![read_file.clone(), apply_patch], vec![read_file]);

    let error = CodingPlanExecuteReviewWorkflow
        .run(run_input, &mut host)
        .expect_err("workflow must fail");

    assert!(
        error
            .message
            .as_str()
            .contains("execute model requested tool 'apply_patch' that was not present")
    );
    assert_no_executed_calls(&host);
}

#[test]
fn plan_execute_review_errors_when_review_calls_tool() {
    let input = workflow_input("change code");
    let run_input = input.clone();
    let read_file = test_tool("read_file", "Read file", ToolSafety::ReadOnly);
    let call = ToolCall::new(new_call_id(), "read_file", json!({ "path": "src/lib.rs" }));
    let mut host = FakeHost::with_responses(vec![
        CanonicalModelResponse::new(
            CanonicalMessage::text(MessageRole::Assistant, "plan"),
            Vec::new(),
            FinishReason::Stop,
        ),
        CanonicalModelResponse::new(
            CanonicalMessage::text(MessageRole::Assistant, "draft"),
            Vec::new(),
            FinishReason::Stop,
        ),
        tool_call_response(call),
    ])
    .with_tools(vec![read_file.clone()], vec![read_file]);

    let error = CodingPlanExecuteReviewWorkflow
        .run(run_input, &mut host)
        .expect_err("workflow must fail");

    assert!(
        error
            .message
            .as_str()
            .contains("review model requested tool 'read_file' that was not present")
    );
    assert_no_executed_calls(&host);
}

#[test]
fn plan_execute_review_stops_plan_tool_loop_at_round_limit() {
    let input = workflow_input("change code");
    let run_input = input.clone();
    let read_file = test_tool("read_file", "Read file", ToolSafety::ReadOnly);
    let mut responses = Vec::new();
    for _ in 0..3 {
        responses.push(tool_call_response(ToolCall::new(
            new_call_id(),
            "read_file",
            json!({ "path": "src/lib.rs" }),
        )));
    }
    responses.push(CanonicalModelResponse::new(
        CanonicalMessage::text(MessageRole::Assistant, "forced plan"),
        Vec::new(),
        FinishReason::Stop,
    ));
    responses.push(CanonicalModelResponse::new(
        CanonicalMessage::text(MessageRole::Assistant, "draft"),
        Vec::new(),
        FinishReason::Stop,
    ));
    responses.push(CanonicalModelResponse::new(
        CanonicalMessage::text(MessageRole::Assistant, "final"),
        Vec::new(),
        FinishReason::Stop,
    ));
    let mut host =
        FakeHost::with_responses(responses).with_tools(vec![read_file.clone()], vec![read_file]);

    let run_output = CodingPlanExecuteReviewWorkflow
        .run(run_input, &mut host)
        .expect("workflow succeeds");
    let output: WorkflowModuleOutput = run_output;

    // Максимум 3 tool-раунда в plan-фазе; последний plan-запрос идёт без tools.
    let executed = host.executed_calls.lock().expect("executed calls");
    assert_eq!(executed.len(), 3);
    drop(executed);

    let requests = host.requests.lock().expect("requests");
    let last_plan_request = &requests[3];
    assert_eq!(last_plan_request.tool_choice, ToolChoice::None);
    assert!(last_plan_request.tools.is_empty());
    drop(requests);

    assert_eq!(output.output.metadata["plan_tool_rounds_used"], json!(3));
    assert_eq!(output.output.text, "final");
}

#[test]
fn private_plan_survives_a_durable_tool_checkpoint() {
    use proteus_contracts::contracts::{WorkflowCheckpointAck, WorkflowHistoryUpdate};
    let input = workflow_input("change code");
    let tool = ToolSpec::new(
        "read_file",
        "Read",
        json!({"type":"object"}),
        ToolSafety::ReadOnly,
    );
    let call = ToolCall::new(new_call_id(), "read_file", json!({"path":"src/lib.rs"}));
    let mut host = FakeHost::with_responses(vec![
        CanonicalModelResponse::new(
            CanonicalMessage::text(MessageRole::Assistant, "private plan sentinel"),
            vec![],
            FinishReason::Stop,
        ),
        tool_call_response(call),
        CanonicalModelResponse::new(
            CanonicalMessage::text(MessageRole::Assistant, "draft"),
            vec![],
            FinishReason::Stop,
        ),
        CanonicalModelResponse::new(
            CanonicalMessage::text(MessageRole::Assistant, "final"),
            vec![],
            FinishReason::Stop,
        ),
    ])
    .with_tools(vec![tool.clone()], vec![tool]);
    *host.checkpoint_ack.lock().unwrap() = Some(WorkflowCheckpointAck {
        messages: input.history.clone(),
        history: WorkflowHistoryUpdate::new(Vec::new()),
        revision: Some(1),
    });
    CodingPlanExecuteReviewWorkflow
        .run(input.clone(), &mut host)
        .unwrap();
    let requests = host.requests.lock().unwrap();
    assert!(
        requests[2]
            .messages
            .iter()
            .any(|message| message.display_text() == "private plan sentinel")
    );
    assert!(
        requests[3]
            .messages
            .iter()
            .any(|message| message.display_text() == "private plan sentinel")
    );
}
