use super::*;
use proteus_contracts::contracts::ModelContextObservation;

#[test]
fn compaction_can_retain_only_the_exact_body_of_an_opening_reference() {
    use proteus_contracts::contracts::{
        ContextPreparationOutput, HISTORY_REF_KEY, HistoryRowIdentity,
    };
    for tamper in [false, true] {
        let mut input = workflow_input("continue");
        let first = CanonicalMessage::text(MessageRole::Assistant, "restored first");
        let mut original = CanonicalMessage::text(MessageRole::Assistant, "restored second");
        for (index, row) in [&first, &original].into_iter().enumerate() {
            let hash = HistoryRowIdentity::from_message(row).unwrap().sha256;
            let stub = CanonicalMessage::new(MessageRole::Assistant, vec![])
                .with_id(row.id)
                .with_metadata(json!({(HISTORY_REF_KEY): hash}));
            input.history.insert(index, stub);
        }
        if tamper {
            original.parts[0].payload = ContentPart::Text {
                text: "changed".into(),
            };
        }
        let mut host =
            FakeHost::default().with_compaction_outputs(vec![ContextPreparationOutput::changed(
                vec![first.clone(), original.clone()],
                Some("compacted".into()),
            )]);
        let result = CodingCodexLoopWorkflow.run(input, &mut host);
        if tamper {
            let failure = result.unwrap_err();
            assert_eq!(failure.message, "compaction changed an archived message");
            assert!(failure.history.is_none());
            assert!(host.checkpoints.lock().unwrap().is_empty());
            assert!(host.requests.lock().unwrap().is_empty());
        } else {
            let replacement = result.unwrap().history_replacement.unwrap();
            assert_eq!(replacement[..2], [first, original]);
        }
    }
}

#[test]
fn projected_prefix_survives_preparation_steering_and_follow_up_without_entering_checkpoints() {
    use proteus_contracts::contracts::{
        HISTORY_REF_KEY, WorkflowCheckpointAck, WorkflowHistoryUpdate,
    };
    let mut input = workflow_input("continue");
    let references = [
        CanonicalMessage::new(MessageRole::Assistant, vec![])
            .with_metadata(json!({(HISTORY_REF_KEY): "a".repeat(64)})),
        CanonicalMessage::new(MessageRole::Tool, vec![])
            .with_tool_call_id("old-call".to_owned())
            .with_metadata(json!({(HISTORY_REF_KEY): "b".repeat(64)})),
    ];
    input.history.splice(..0, references.clone());
    let progress = CanonicalMessage::text(MessageRole::Assistant, "in progress");
    let steering = CanonicalMessage::text(MessageRole::User, "additional instructions");
    let mut accepted = input.history.clone();
    accepted.extend([progress.clone(), steering.clone()]);
    let mut host = FakeHost::with_responses(vec![
        CanonicalModelResponse::new(progress.clone(), vec![], FinishReason::Stop)
            .with_end_turn(false),
    ]);
    *host.checkpoint_ack.lock().unwrap() = Some(WorkflowCheckpointAck {
        messages: accepted,
        revision: Some(2),
        history: WorkflowHistoryUpdate::new(vec![progress.clone(), steering.clone()]),
    });
    let output = CodingCodexLoopWorkflow.run(input, &mut host).unwrap();
    let requests = host.requests.lock().unwrap();
    let preparations = host.compactions.lock().unwrap();
    assert_eq!(preparations.len(), 2);
    assert_eq!(requests.len(), 2);
    assert_eq!(preparations[0].messages, references);
    assert_eq!(requests[0].messages[1..3], references);
    assert_eq!(requests[0].messages.len(), 4);
    assert_eq!(preparations[1].messages, requests[1].messages);
    assert!(requests[1].messages.starts_with(&requests[0].messages));
    assert_eq!(requests[1].messages[4..], [progress, steering]);
    assert_eq!(output.new_messages.len(), 3);
    for checkpoint in host.checkpoints.lock().unwrap().iter() {
        assert!(checkpoint.history.history_replacement.is_none());
        assert!(
            !checkpoint
                .history
                .new_messages
                .iter()
                .any(crate::history::is_history_ref)
        );
    }
    assert!(output.history_replacement.is_none());
    assert!(
        !output
            .new_messages
            .iter()
            .any(crate::history::is_history_ref)
    );
}

#[test]
fn pre_turn_compaction_and_first_sampling_share_one_selected_freeform_tool_surface() {
    let mut input = workflow_input("continue editing");
    input
        .history
        .insert(0, CanonicalMessage::text(MessageRole::User, "prior task"));
    let current_user = input.history.last().unwrap().clone();
    let mut apply_patch = ToolSpec::new(
        "apply_patch",
        "Apply a patch",
        json!({"type":"object", "properties":{"input":{"type":"string"}},
            "required":["input"], "additionalProperties":false}),
        ToolSafety::WritesFiles,
    );
    apply_patch.surface = ToolSurface::freeform_lark("start: /[\\s\\S]+/");
    let hidden = test_tool("read_file", "Read file", ToolSafety::ReadOnly);
    let checkpoint = CanonicalMessage::new(
        MessageRole::Assistant,
        vec![ContentPart::Opaque {
            format: "fixture.compaction".into(),
            data: json!({"checkpoint":"opaque"}),
        }],
    );
    let mut prepared = proteus_contracts::contracts::ContextPreparationOutput::changed(
        vec![checkpoint.clone()],
        None,
    );
    prepared.trigger_tokens = Some(12_800);
    let mut host = FakeHost::default()
        .with_tools(vec![apply_patch.clone(), hidden], vec![apply_patch.clone()])
        .with_compaction_outputs(vec![prepared]);
    CodingCodexLoopWorkflow
        .run(input.clone(), &mut host)
        .unwrap();

    let compactions = host.compactions.lock().unwrap();
    assert_eq!(compactions.len(), 1);
    assert_eq!(compactions[0].reason.as_deref(), Some("codex_pre_turn"));
    let template = compactions[0].request.as_ref().unwrap();
    assert!(
        template.tools.contains(&apply_patch),
        "native pre-turn compaction must receive the selected freeform binding"
    );
    assert!(
        template
            .tools
            .iter()
            .any(|tool| tool.name == dynamic_tools::TOOL_CALL)
    );
    assert!(!template.messages.contains(&current_user));
    let requests = host.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].tools, template.tools);
    assert_eq!(requests[0].instructions, template.instructions);
    assert_eq!(requests[0].reasoning, template.reasoning);
    assert_eq!(requests[0].cache, template.cache);
    assert_eq!(requests[0].metadata["compaction_trigger_tokens"], 12_800);
    assert!(requests[0].messages.contains(&checkpoint));
    assert!(requests[0].messages.contains(&current_user));
    assert!(
        requests[0]
            .messages
            .iter()
            .any(|message| message.name.as_deref() == Some("context"))
    );
    let selections = host.tool_selections.lock().unwrap();
    assert_eq!(
        selections.len(),
        1,
        "reuse the pre-turn selection rather than selecting again for sampling"
    );
    assert_eq!(selections[0].phase.as_deref(), Some("codex_loop"));
}

#[test]
fn codex_loop_carries_overflow_estimate_until_provider_reports_usage() {
    let mut input = workflow_input("continue");
    input.runtime.model_context = vec![
        ModelContextObservation::Usage {
            total_tokens: 400,
            last_tokens: 150,
        },
        ModelContextObservation::ContextWindowExceeded {
            max_input_tokens: 1_000,
        },
    ];
    // The next model may have a different window; it must not clear the old
    // observation, while the compactor sees the current model's limit.
    input.runtime.max_input_tokens = Some(16_000);
    let responses = vec![
        CanonicalModelResponse::new(
            CanonicalMessage::text(MessageRole::Assistant, "continue without usage"),
            Vec::new(),
            FinishReason::Stop,
        )
        .with_end_turn(false),
        CanonicalModelResponse::new(
            CanonicalMessage::text(MessageRole::Assistant, "usage arrived"),
            Vec::new(),
            FinishReason::Stop,
        )
        .with_usage(TokenUsage::new(20, 5))
        .with_end_turn(false),
        CanonicalModelResponse::new(
            CanonicalMessage::text(MessageRole::Assistant, "done"),
            Vec::new(),
            FinishReason::Stop,
        ),
    ];
    let mut host = FakeHost::with_responses(responses);
    CodingCodexLoopWorkflow
        .run(input.clone(), &mut host)
        .expect("workflow succeeds");

    let compactions = host.compactions.lock().expect("compactions");
    assert_eq!(compactions.len(), 3);
    assert_eq!(compactions[0].window_tokens, Some(16_000));
    assert_eq!(compactions[0].token_estimate, Some(550));
    assert_eq!(compactions[1].token_estimate, Some(550));
    assert!(compactions[2].token_estimate.unwrap() < 550);
}

#[test]
fn repeated_overflow_does_not_force_compaction_estimate() {
    let mut input = workflow_input("continue");
    input.runtime.model_context = vec![
        ModelContextObservation::ContextWindowExceeded {
            max_input_tokens: 1_000,
        },
        ModelContextObservation::ContextWindowExceeded {
            max_input_tokens: 1_000,
        },
    ];
    let mut host = FakeHost::default();
    CodingCodexLoopWorkflow
        .run(input.clone(), &mut host)
        .expect("workflow succeeds");

    let compactions = host.compactions.lock().expect("compactions");
    let prepared = &compactions[0];
    assert_eq!(
        prepared.token_estimate,
        Some(estimate_message_tokens(&prepared.messages))
    );
}

#[test]
fn codex_loop_runs_tool_round_then_stops_on_non_tool_response() {
    let mut input = workflow_input("change code");
    input.runtime.instructions = vec![InstructionBlock::new(
        InstructionKind::System,
        "runtime codex base instructions",
        100,
    )];
    let run_input = input.clone();
    let read_file = test_tool("read_file", "Read file", ToolSafety::ReadOnly);
    let apply_patch = test_tool("apply_patch", "Apply patch", ToolSafety::WritesFiles);
    let call = ToolCall::new(new_call_id(), "read_file", json!({ "path": "src/lib.rs" }));
    let mut host = FakeHost::with_responses(vec![
        // Tool calls still require another round despite an explicit end flag.
        tool_call_response(call.clone())
            .with_end_turn(true)
            .with_usage(TokenUsage::new(120, 10).with_cached_input_tokens(Some(96))),
        CanonicalModelResponse::new(
            CanonicalMessage::text(MessageRole::Assistant, "final answer"),
            Vec::new(),
            FinishReason::Stop,
        ),
    ])
    .with_tools(vec![read_file.clone(), apply_patch], vec![read_file]);

    let run_output = CodingCodexLoopWorkflow
        .run(run_input, &mut host)
        .expect("workflow succeeds");
    let output: WorkflowModuleOutput = run_output;

    assert_eq!(output.output.text, "final answer");
    assert_eq!(
        output.output.metadata["workflow"]["module_id"],
        CODEX_LOOP_MODULE_ID
    );
    assert_eq!(output.output.metadata["phases"], json!(["turn_loop"]));
    assert_eq!(output.output.metadata["tool_rounds"], json!(1));
    assert!(output.output.metadata["tool_round_limit_reached"].is_null());
    assert!(output.history_replacement.is_none());

    let persisted = output
        .new_messages
        .iter()
        .map(|message| (message.role.clone(), message_text(message)))
        .collect::<Vec<_>>();
    assert_eq!(
        persisted,
        vec![
            (MessageRole::Assistant, "<empty model response>".to_owned()),
            (MessageRole::Tool, "<empty model response>".to_owned()),
            (MessageRole::Assistant, "final answer".to_owned()),
        ]
    );
    let persisted_tool_output = output
        .new_messages
        .iter()
        .find_map(|message| {
            message.parts.iter().find_map(|part| match &part.payload {
                ContentPart::ToolResult { result } => Some(result.output.as_str()),
                _ => None,
            })
        })
        .expect("persisted tool result");
    assert_eq!(persisted_tool_output, "read_file ok");
    let executed_calls = host.executed_calls.lock().expect("executed calls");
    assert_eq!(executed_calls.len(), 1);
    assert_eq!(executed_calls[0].name, "read_file");

    let requests = host.requests.lock().expect("requests");
    assert_eq!(requests.len(), 2);
    assert!(requests[0].metadata.get("previous_model_usage").is_none());
    let last = &requests[1].metadata["previous_model_usage"];
    assert_eq!(last["inputTokens"], 120);
    assert_eq!(last["cachedInputTokens"], 96);
    assert_eq!(
        last["resultId"],
        json!(requests[1].messages.last().unwrap().id)
    );
    assert!(
        !requests[1]
            .client_metadata
            .contains_key("previous_model_usage")
    );
    assert!(
        requests
            .iter()
            .all(|request| request.limits.max_output_tokens.is_none())
    );
    assert_eq!(
        requests[0]
            .instructions
            .iter()
            .filter(|instruction| instruction.text == "runtime codex base instructions")
            .count(),
        1
    );
    assert!(
        requests[0]
            .tools
            .iter()
            .any(|tool| tool.name == dynamic_tools::TOOL_CALL)
    );
    assert!(requests[1].messages.iter().any(|message| {
        message.parts.iter().any(|part| match &part.payload {
            ContentPart::ToolResult { result } => result.output == "read_file ok",
            _ => false,
        })
    }));
    assert!(
        requests[1]
            .tools
            .iter()
            .any(|tool| tool.name == dynamic_tools::TOOL_CALL)
    );

    let compactions = host.compactions.lock().expect("compactions");
    assert_eq!(compactions.len(), 2);
    assert_eq!(compactions[0].reason.as_deref(), Some("codex_pre_turn"));
    assert_eq!(compactions[1].reason.as_deref(), Some("codex_loop"));
}

#[test]
fn codex_loop_returns_completed_tool_progress_when_the_next_model_call_fails() {
    let input = workflow_input("change code");
    let run_input = input.clone();
    let read_file = test_tool("read_file", "Read file", ToolSafety::ReadOnly);
    let call = ToolCall::new(new_call_id(), "read_file", json!({ "path": "src/lib.rs" }));
    let completed = CanonicalMessage::text(MessageRole::Assistant, "finished commentary")
        .with_phase(proteus_contracts::model_standard::MessagePhase::Commentary);
    let model_failure = proteus_contracts::model_standard::ModelFailure::other("provider failed")
        .with_completed_messages(vec![completed.clone()]);
    let mut host = FakeHost::with_responses(vec![tool_call_response(call.clone())])
        .with_tools(vec![read_file.clone()], vec![read_file])
        .with_model_failure(
            2,
            ProcessModuleError::from_model_failure(model_failure.clone()),
        );

    let failure = CodingCodexLoopWorkflow
        .run(run_input, &mut host)
        .expect_err("second model call must fail");

    assert_eq!(failure.model_failure, Some(model_failure));
    let history = failure.history.expect("completed tool progress");
    assert!(history.history_replacement.is_none());
    assert_eq!(history.new_messages.len(), 3);
    assert_eq!(history.new_messages[2], completed);
    assert_eq!(history.new_messages[0].role, MessageRole::Assistant);
    assert!(history.new_messages[0].parts.iter().any(|part| {
        matches!(&part.payload, ContentPart::ToolCall { call: persisted } if persisted.id == call.id)
    }));
    assert_eq!(history.new_messages[1].role, MessageRole::Tool);
    assert_eq!(
        history.new_messages[1].tool_call_id.as_ref(),
        Some(&call.id)
    );
    assert!(history.new_messages[1].parts.iter().any(|part| {
        matches!(&part.payload, ContentPart::ToolResult { result } if result.call_id == call.id && result.output == "read_file ok")
    }));
    assert!(
        host.events
            .lock()
            .expect("events")
            .iter()
            .all(|event| !matches!(event, Event::TurnFinished { .. }))
    );
}

#[test]
fn codex_loop_omits_history_when_the_first_model_call_fails() {
    let input = workflow_input("change code");
    let run_input = input.clone();
    let mut host = FakeHost::default().with_model_failure(
        1,
        ProcessModuleError::from_model_failure(
            proteus_contracts::model_standard::ModelFailure::other("provider failed"),
        ),
    );

    let failure = CodingCodexLoopWorkflow
        .run(run_input, &mut host)
        .expect_err("first model call must fail");

    assert!(failure.history.is_none());
    assert!(failure.model_failure.is_some());
}

#[test]
fn codex_loop_does_not_preserve_summary_output_from_a_failed_compactor() {
    let run_input = workflow_input("change code");
    let summary = CanonicalMessage::text(MessageRole::Assistant, "internal summary");
    let summary_tool = tool_call_response(ToolCall::new("summary_call", "read_file", json!({})))
        .messages
        .remove(0);
    let mut host = FakeHost {
        compaction_failure: Some(ProcessModuleError::from_model_failure(
            proteus_contracts::model_standard::ModelFailure::other("summary stream broke")
                .with_completed_messages(vec![summary, summary_tool]),
        )),
        ..FakeHost::default()
    };

    let failure = CodingCodexLoopWorkflow
        .run(run_input, &mut host)
        .unwrap_err();
    assert!(
        failure.history.is_none(),
        "summary output is not workflow history"
    );
    assert!(host.requests.lock().unwrap().is_empty());
    assert_no_executed_calls(&host);
}

#[test]
fn codex_loop_returns_applied_compaction_when_model_call_fails() {
    let mut input = workflow_input("change code");
    input
        .history
        .insert(0, CanonicalMessage::text(MessageRole::User, "prior task"));
    let current_user = input.history.last().expect("current user").clone();
    let generated_summary = CanonicalMessage::text(MessageRole::User, "compacted summary")
        .with_metadata(json!({ "generated": true, "summary": true }));
    let compacted_history = vec![generated_summary.clone(), current_user];
    let compacted_output = proteus_contracts::contracts::ContextPreparationOutput::changed(
        vec![generated_summary],
        Some("compacted summary".to_owned()),
    );
    let run_input = input.clone();
    let mut host = FakeHost::default()
        .with_compaction_outputs(vec![compacted_output])
        .with_model_failure(1, ProcessModuleError::new("provider failed"));

    let failure = CodingCodexLoopWorkflow
        .run(run_input, &mut host)
        .expect_err("model call must fail");

    let history = failure.history.expect("applied compaction state");
    assert_eq!(history.history_replacement, Some(compacted_history));
    assert!(history.new_messages.is_empty());
    assert_eq!(history.compactions.len(), 1);
    assert!(history.compactions[0].changed);
}

#[test]
fn codex_loop_continues_when_provider_sets_end_turn_false() {
    let input = workflow_input("continue until the provider ends the turn");
    let run_input = input.clone();
    let earlier = CanonicalMessage::text(MessageRole::Assistant, "earlier");
    let mut host = FakeHost::with_responses(vec![
        CanonicalModelResponse::from_messages(
            vec![
                earlier.clone(),
                CanonicalMessage::text(MessageRole::Assistant, "intermediate"),
            ],
            Vec::new(),
            FinishReason::Stop,
        )
        .with_end_turn(false),
        CanonicalModelResponse::new(
            CanonicalMessage::text(MessageRole::Assistant, "final answer"),
            Vec::new(),
            FinishReason::Stop,
        )
        .with_end_turn(true),
    ]);
    host.stream_items.lock().unwrap().push_back(
        proteus_contracts::contracts::WorkflowModelStreamItem::MessageCompleted {
            message: earlier,
        },
    );

    let run_output = CodingCodexLoopWorkflow
        .run(run_input, &mut host)
        .expect("workflow succeeds");
    let output: WorkflowModuleOutput = run_output;

    assert_eq!(output.output.text, "final answer");
    let requests = host.requests.lock().expect("requests");
    assert_eq!(requests.len(), 2);
    assert!(requests[1].messages.ends_with(&output.new_messages[..2]));
    let assistant_texts = output
        .new_messages
        .iter()
        .filter(|message| message.role == MessageRole::Assistant)
        .map(message_text)
        .collect::<Vec<_>>();
    assert_eq!(assistant_texts, ["earlier", "intermediate", "final answer"]);
    assert_no_executed_calls(&host);
}

#[test]
fn codex_loop_preserves_all_items_and_uses_the_last_visible_message_as_output() {
    let input = workflow_input("preserve Codex response item phases");
    let run_input = input.clone();
    let response = CanonicalModelResponse::from_messages(
        vec![
            CanonicalMessage::text(MessageRole::Assistant, "checking files")
                .with_phase(MessagePhase::Commentary),
            CanonicalMessage::text(MessageRole::Assistant, "done")
                .with_phase(MessagePhase::FinalAnswer),
            CanonicalMessage::new(
                MessageRole::Assistant,
                vec![ContentPart::Opaque {
                    format: "fixture".into(),
                    data: json!({"state":"for next turn"}),
                }],
            ),
        ],
        Vec::new(),
        FinishReason::Stop,
    );
    let mut host = FakeHost::with_responses(vec![response]);

    let run_output = CodingCodexLoopWorkflow
        .run(run_input, &mut host)
        .expect("workflow succeeds");
    let output: WorkflowModuleOutput = run_output;

    assert_eq!(output.output.text, "done");
    let assistant_messages = output
        .new_messages
        .iter()
        .filter(|message| message.role == MessageRole::Assistant)
        .collect::<Vec<_>>();
    assert_eq!(assistant_messages.len(), 3);
    assert!(matches!(
        &assistant_messages[2].parts[0].payload,
        ContentPart::Opaque { data, .. } if data["state"] == "for next turn"
    ));
    assert_eq!(assistant_messages[0].phase, Some(MessagePhase::Commentary));
    assert_eq!(assistant_messages[1].phase, Some(MessagePhase::FinalAnswer));
}

#[test]
fn codex_loop_checkpoints_terminal_history_once_after_the_response() {
    use proteus_contracts::contracts::WorkflowModelStreamItem;

    let messages = vec![
        CanonicalMessage::text(MessageRole::Assistant, "working")
            .with_phase(MessagePhase::Commentary),
        CanonicalMessage::text(MessageRole::Assistant, "done")
            .with_phase(MessagePhase::FinalAnswer),
    ];
    for streamed_count in 0..=messages.len() {
        let input = workflow_input("finish");
        let mut host = FakeHost::with_responses(vec![CanonicalModelResponse::from_messages(
            messages.clone(),
            Vec::new(),
            FinishReason::Stop,
        )]);
        host.checkpoint_prefix = Some(input.history.clone());
        host.stream_items.lock().unwrap().extend(
            messages[..streamed_count]
                .iter()
                .cloned()
                .map(|message| WorkflowModelStreamItem::MessageCompleted { message }),
        );

        let output = CodingCodexLoopWorkflow.run(input, &mut host).unwrap();

        assert_eq!(output.output.text, "done");
        assert_eq!(output.new_messages, messages);
        // Even when every item streamed earlier, retain a checkpoint after the
        // terminal response to handle steering anchors settled by that response.
        let checkpoint_count = streamed_count + 1;
        let checkpoints = host.checkpoints.lock().unwrap();
        assert_eq!(checkpoints.len(), checkpoint_count);
        assert_eq!(
            *host.checkpoints_at_finish.lock().unwrap(),
            [checkpoint_count]
        );
        let final_history = &checkpoints.last().unwrap().history;
        assert_eq!(final_history.new_messages, output.new_messages);
        assert_eq!(final_history.compactions, output.compactions);
    }
}

#[test]
fn streamed_terminal_duplicate_reuses_only_the_final_text_allocation() {
    use proteus_contracts::contracts::WorkflowModelStreamItem;

    let terminal_content = "final λ 🌲\r\n"
        .repeat(100_000)
        .into_boxed_str()
        .into_string();
    let pointer = terminal_content.as_ptr();
    let terminal = CanonicalMessage::text(MessageRole::Assistant, terminal_content);
    let streamed = CanonicalMessage::text(MessageRole::Assistant, "earlier immutable result")
        .with_id(terminal.id);
    let reasoning_tail = CanonicalMessage::new(
        MessageRole::Assistant,
        vec![ContentPart::ReasoningSummary {
            text: "not the final text".to_owned(),
        }],
    );
    let input = workflow_input("finish");
    let mut host = FakeHost::with_responses(vec![CanonicalModelResponse::from_messages(
        vec![terminal, reasoning_tail.clone()],
        Vec::new(),
        FinishReason::Stop,
    )]);
    host.checkpoint_prefix = Some(input.history.clone());
    host.stream_items
        .lock()
        .unwrap()
        .push_back(WorkflowModelStreamItem::MessageCompleted {
            message: streamed.clone(),
        });

    let output = CodingCodexLoopWorkflow.run(input, &mut host).unwrap();
    assert_eq!(output.output.text, "final λ 🌲\r\n".repeat(100_000));
    assert_eq!(output.output.text.as_ptr(), pointer);
    assert_eq!(output.new_messages, [streamed, reasoning_tail]);
    assert_eq!(host.checkpoints.lock().unwrap().len(), 2);
}

#[test]
fn codex_loop_empty_final_response_stays_strict_by_default() {
    let input = workflow_input("change code");
    let run_input = input.clone();
    let read_file = test_tool("read_file", "Read file", ToolSafety::ReadOnly);
    let call = ToolCall::new(new_call_id(), "read_file", json!({ "path": "src/lib.rs" }));
    let mut host = FakeHost::with_responses(vec![
        tool_call_response(call),
        CanonicalModelResponse::new(
            CanonicalMessage::text(MessageRole::Assistant, ""),
            Vec::new(),
            FinishReason::Stop,
        ),
    ])
    .with_tools(vec![read_file.clone()], vec![read_file]);

    let run_output = CodingCodexLoopWorkflow
        .run(run_input, &mut host)
        .expect("workflow succeeds");
    let output: WorkflowModuleOutput = run_output;

    assert_eq!(output.output.text, "<empty model response>");
    assert!(!output.output.text.contains("read_file ok"));
    assert!(
        !output.new_messages.is_empty(),
        "even an empty final response must persist the completed turn"
    );
    assert_eq!(
        output.new_messages.last().map(|message| &message.role),
        Some(&MessageRole::Assistant)
    );
}

#[test]
fn codex_loop_errors_on_tool_finish_without_tool_calls() {
    let input = workflow_input("change code");
    let run_input = input.clone();
    let mut host = FakeHost::with_responses(vec![CanonicalModelResponse::new(
        CanonicalMessage::text(MessageRole::Assistant, ""),
        Vec::new(),
        FinishReason::ToolCalls,
    )]);

    let error = CodingCodexLoopWorkflow
        .run(run_input, &mut host)
        .expect_err("workflow must fail");

    assert!(
        error
            .message
            .as_str()
            .contains("ToolCalls without tool calls")
    );
    assert!(
        host.executed_calls
            .lock()
            .expect("executed calls")
            .is_empty()
    );
    assert!(
        host.events
            .lock()
            .expect("events")
            .iter()
            .all(|event| !matches!(event, Event::TurnFinished { .. }))
    );
}

#[test]
fn codex_loop_errors_on_length_response() {
    let input = workflow_input("change code");
    let run_input = input.clone();
    let mut host = FakeHost::with_responses(vec![CanonicalModelResponse::new(
        CanonicalMessage::text(MessageRole::Assistant, "partial"),
        Vec::new(),
        FinishReason::Length,
    )]);

    let error = CodingCodexLoopWorkflow
        .run(run_input, &mut host)
        .expect_err("workflow must fail");

    assert!(error.message.as_str().contains("length limit"));
    assert!(
        host.executed_calls
            .lock()
            .expect("executed calls")
            .is_empty()
    );
}

#[test]
fn codex_loop_errors_when_tool_calls_do_not_match_message_parts() {
    let input = workflow_input("change code");
    let progress = CanonicalMessage::text(MessageRole::Assistant, "progress");
    let read_file = test_tool("read_file", "Read file", ToolSafety::ReadOnly);
    let call = ToolCall::new(new_call_id(), "read_file", json!({ "path": "src/lib.rs" }));
    let mut host = FakeHost::with_responses(vec![CanonicalModelResponse::new(
        CanonicalMessage::text(MessageRole::Assistant, "calling tool"),
        vec![call],
        FinishReason::ToolCalls,
    )])
    .with_tools(vec![read_file.clone()], vec![read_file]);

    host.stream_items.lock().unwrap().push_back(
        proteus_contracts::contracts::WorkflowModelStreamItem::MessageCompleted {
            message: progress.clone(),
        },
    );

    let error = CodingCodexLoopWorkflow
        .run(input, &mut host)
        .expect_err("workflow must fail");

    assert!(
        error
            .message
            .as_str()
            .contains("does not match assistant message")
    );
    assert_no_executed_calls(&host);
    assert_eq!(error.history.unwrap().new_messages, vec![progress]);
    assert!(!host.events.lock().unwrap().iter().any(|event| matches!(
        event,
        Event::TokenUsageUpdated { .. } | Event::ModelResponseReceived { .. }
    )));
}

#[test]
fn codex_loop_rejects_message_only_tool_call_before_finishing() {
    let input = workflow_input("change code");
    let run_input = input.clone();
    let hidden_call = ToolCall::new(
        new_call_id(),
        "hidden_write",
        json!({ "path": "outside.txt" }),
    );
    let mut host = FakeHost::with_responses(vec![CanonicalModelResponse::new(
        CanonicalMessage::new(
            MessageRole::Assistant,
            vec![ContentPart::ToolCall { call: hidden_call }],
        ),
        Vec::new(),
        FinishReason::Stop,
    )]);

    let error = CodingCodexLoopWorkflow
        .run(run_input, &mut host)
        .expect_err("workflow must fail");

    assert!(
        error
            .message
            .as_str()
            .contains("does not match assistant message")
    );
    assert_no_executed_calls(&host);
}

#[test]
fn codex_loop_returns_unrequested_tool_error_to_model_without_execution() {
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
        tool_call_response(call.clone()),
        CanonicalModelResponse::new(
            CanonicalMessage::text(MessageRole::Assistant, "recovered final"),
            Vec::new(),
            FinishReason::Stop,
        ),
    ])
    .with_tools(vec![read_file.clone(), apply_patch], vec![read_file]);

    let run_output = CodingCodexLoopWorkflow
        .run(run_input, &mut host)
        .expect("workflow succeeds");
    let output: WorkflowModuleOutput = run_output;

    assert_eq!(output.output.text, "recovered final");
    assert!(
        host.executed_calls
            .lock()
            .expect("executed calls")
            .is_empty()
    );
    let requests = host.requests.lock().expect("requests");
    assert_eq!(requests.len(), 2);
    let returned_error = requests[1]
        .messages
        .iter()
        .flat_map(|message| &message.parts)
        .find_map(|part| match &part.payload {
            ContentPart::ToolResult { result } if result.call_id == call.id => Some(result),
            _ => None,
        })
        .expect("unsupported tool result in follow-up request");
    assert!(!returned_error.ok);
    assert_eq!(
        returned_error.error.as_deref(),
        Some("unsupported call: apply_patch")
    );
}

#[test]
fn codex_loop_errors_when_changed_compaction_drops_current_user_message() {
    let input = workflow_input("change code");
    let run_input = input.clone();
    let mut bad_output = proteus_contracts::contracts::ContextPreparationOutput::changed(
        vec![CanonicalMessage::text(MessageRole::User, "summary only")],
        Some("summary only".to_owned()),
    );
    bad_output.original_token_estimate = Some(100);
    bad_output.token_estimate = Some(10);
    let mut host = FakeHost::with_responses(vec![
        CanonicalModelResponse::new(
            CanonicalMessage::text(MessageRole::Assistant, "continue"),
            Vec::new(),
            FinishReason::Stop,
        )
        .with_end_turn(false),
    ])
    .with_compaction_outputs(vec![
        proteus_contracts::contracts::ContextPreparationOutput::unchanged(Vec::new()),
        bad_output,
    ]);

    let error = CodingCodexLoopWorkflow
        .run(run_input, &mut host)
        .expect_err("workflow must fail");

    assert!(
        error
            .message
            .as_str()
            .contains("dropped the current user message")
    );
    assert_eq!(host.requests.lock().expect("requests").len(), 1);
    assert!(
        host.events
            .lock()
            .expect("events")
            .iter()
            .all(|event| !matches!(event, Event::TurnFinished { .. }))
    );
}

#[test]
fn codex_loop_separates_compacted_history_from_new_turn_messages() {
    let mut input = workflow_input(&"incoming large task ".repeat(6_000));
    input.runtime.model_context = vec![ModelContextObservation::Usage {
        total_tokens: 300_000,
        last_tokens: 93_000,
    }];
    input
        .history
        .insert(0, CanonicalMessage::text(MessageRole::User, "prior task"));
    let current_user = input.history.last().expect("current user").clone();
    let generated_summary = CanonicalMessage::text(MessageRole::User, "compacted summary")
        .with_metadata(json!({ "generated": true, "summary": true }));
    let compacted_history = vec![generated_summary.clone(), current_user.clone()];
    let compacted_output = proteus_contracts::contracts::ContextPreparationOutput::changed(
        vec![generated_summary],
        Some("compacted summary".to_owned()),
    );
    let run_input = input.clone();
    let mut host = FakeHost::default().with_compaction_outputs(vec![compacted_output]);

    let run_output = CodingCodexLoopWorkflow
        .run(run_input, &mut host)
        .expect("workflow succeeds");
    let output: WorkflowModuleOutput = run_output;

    let compactions = host.compactions.lock().unwrap();
    assert_eq!(
        compactions.len(),
        1,
        "no second compaction before first sampling"
    );
    assert_eq!(
        compactions[0].messages,
        input.history[..input.history.len() - 1]
    );
    assert_eq!(
        compactions[0].token_estimate,
        Some(93_000),
        "latest usage, not session total"
    );
    let requests = host.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].messages.last(), Some(&current_user));
    assert_eq!(
        requests[0]
            .messages
            .iter()
            .filter(|message| message.id == current_user.id)
            .count(),
        1
    );
    assert_eq!(requests[0].messages[0].display_text(), "compacted summary");
    assert!(
        requests[0].messages[1]
            .parts
            .iter()
            .all(|part| part.scope == proteus_contracts::model_standard::PartScope::Request)
    );
    assert_eq!(output.history_replacement, Some(compacted_history));
    assert_eq!(output.new_messages.len(), 1);
    assert_eq!(output.new_messages[0].role, MessageRole::Assistant);
    assert_eq!(message_text(&output.new_messages[0]), "done");
}
