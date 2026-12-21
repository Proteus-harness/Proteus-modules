use super::*;
use proteus_contracts::domain::Patch;
use serde_json::json;

fn text(text: &str) -> CanonicalMessage {
    CanonicalMessage::text(MessageRole::Assistant, text)
}

fn call(id: &str, name: &str, args: Value) -> ContentPart {
    ContentPart::ToolCall {
        call: ToolCall::new(id, name, args).with_raw_arguments("raw-private"),
    }
}

fn command(id: &str) -> CanonicalMessage {
    CanonicalMessage::new(
        MessageRole::Assistant,
        vec![call(
            id,
            "exec_command",
            json!({"cmd":"cargo test", "other":"private"}),
        )],
    )
}

fn output(id: &str, body: &str) -> CanonicalMessage {
    CanonicalMessage::new(
        MessageRole::Tool,
        vec![ContentPart::ToolResult {
            result: ToolResult::ok(id.into(), body),
        }],
    )
    .with_tool_call_id(id.into())
}

#[test]
fn parallel_items_and_out_of_order_results_are_one_indivisible_block() {
    let messages = vec![
        CanonicalMessage::text(MessageRole::User, "private-user"),
        command("a"),
        CanonicalMessage::new(
            MessageRole::Assistant,
            vec![
                call(
                    "b",
                    "apply_patch",
                    json!({"input":"*** Update File: src/lib.rs\n+body"}),
                ),
                call("c", "grep", json!({"pattern":"needle"})),
            ],
        ),
        output("b", "Success"),
        output("a", "test passed"),
        output("c", "src/lib.rs:4: needle"),
        text("done"),
    ];
    let blocks = scan(&messages);
    assert_eq!(blocks.len(), 1);
    assert_eq!(blocks[0].range, 1..6);
    let body = archive(&blocks[0], &messages);
    assert_eq!(blocks[0].bytes, body.len());
    for field in [
        "cargo test",
        "+body",
        "Success",
        "test passed",
        "src/lib.rs:4: needle",
    ] {
        assert!(body.contains(field));
        assert!(!blocks[0].label.contains(field));
    }
    assert!(!body.contains("private"));
    let all = scan_for_archive(&messages);
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].id, blocks[0].id);
    assert_eq!(all[1].range, 6..7);
}

#[test]
fn repeated_blocks_survive_new_transport_ids_context_and_more_turns() {
    let history = |a, b| {
        vec![
            command(a),
            output(a, "same"),
            command(b),
            output(b, "same"),
            text("done"),
        ]
    };
    let initial = history("a", "b");
    let mut replay = history("new-a", "new-b");
    assert_ne!(initial[0].id, replay[0].id);
    assert_ne!(initial[0].parts[0].part_id, replay[0].parts[0].part_id);
    replay[1].metadata = json!({"duration_ms": 90}).into();
    let mut injection = text("dynamic request");
    injection.parts[0].scope = PartScope::Request;
    replay.insert(0, injection);
    replay.push(CanonicalMessage::text(MessageRole::User, "next"));
    let first = scan(&initial);
    let second = scan(&replay);
    assert_eq!(first.len(), 2);
    assert_eq!(second.len(), 3);
    assert_eq!(first[0].id, second[0].id);
    assert_eq!(first[1].id, second[1].id);
    assert_ne!(first[0].id, first[1].id);
    assert_eq!(first[0].id.len(), 24);
    assert!(first[0].id.bytes().all(|byte| byte.is_ascii_hexdigit()));
    replay[4] = output("new-b", "changed");
    assert_ne!(first[1].id, scan(&replay)[1].id);
}

#[test]
fn a_request_only_suffix_never_unlocks_the_last_operation() {
    let mut injection = CanonicalMessage::text(MessageRole::User, "scaffold");
    injection.parts[0].scope = PartScope::Request;
    let mut messages = vec![command("a"), output("a", "last"), injection];
    assert!(scan(&messages).is_empty());
    assert_eq!(scan_for_archive(&messages)[0].range, 0..2);
    messages.push(CanonicalMessage::text(MessageRole::User, "real request"));
    assert_eq!(scan(&messages)[0].range, 0..2);
}

#[test]
fn unresolved_reused_or_mismatched_ids_and_prompt_only_repairs_are_not_eligible() {
    let mut aborted = output("a", "aborted");
    aborted.parts[0].scope = PartScope::Request;
    for messages in [
        vec![command("a")],
        vec![command("a"), aborted],
        vec![command("a"), output("b", "wrong")],
        vec![
            command("a"),
            output("a", "wrong").with_tool_call_id("b".into()),
        ],
        vec![command("a"), command("b"), output("b", "partial")],
        vec![command("a"), output("a", "first"), output("a", "second")],
        vec![
            command("a"),
            output("a", "first"),
            command("a"),
            output("a", "second"),
        ],
        vec![
            command("a"),
            CanonicalMessage::text(MessageRole::Developer, "boundary"),
            output("a", "late"),
        ],
    ] {
        assert!(scan_for_archive(&messages).is_empty());
    }
}

#[test]
fn only_visible_conversation_parts_reach_text_archives() {
    let answer = CanonicalMessage::new(
        MessageRole::Assistant,
        vec![
            ContentPart::Reasoning {
                text: "private-reasoning".into(),
                signature: Some("private-signature".into()),
            },
            ContentPart::ReasoningSummary {
                text: "private-summary".into(),
            },
            ContentPart::Text {
                text: "Видимый ответ".into(),
            },
        ],
    )
    .with_metadata(json!({"header":"private-metadata"}));
    let result = ToolResult::ok("a".into(), "")
        .with_content(vec![
            ToolContent::Text {
                text: "readable".into(),
            },
            ToolContent::Json {
                value: json!({"match":"matched"}),
            },
            ToolContent::Json {
                value: json!({"metadata":{"nested":"private"}}),
            },
            ToolContent::Image {
                mime_type: "image/png".into(),
                data: "private-image".into(),
            },
            ToolContent::Binary {
                mime_type: "application/octet-stream".into(),
                data: "private-binary".into(),
            },
        ])
        .with_metadata(json!({"detail":"private-receipt"}));
    let messages = vec![
        answer,
        command("a"),
        CanonicalMessage::new(
            MessageRole::Tool,
            vec![
                ContentPart::ToolResult { result },
                ContentPart::Patch {
                    patch: Patch::new("+visible diff"),
                },
            ],
        ),
    ];
    let blocks = scan_for_archive(&messages);
    assert_eq!(blocks.len(), 2);
    let answer = archive(&blocks[0], &messages);
    assert!(answer.contains("Видимый ответ"));
    assert!(!answer.contains("private"));
    assert!(!blocks[0].label.contains("ответ"));
    let body = archive(&blocks[1], &messages);
    assert!(body.contains("readable"));
    assert!(body.contains("matched"));
    assert!(body.contains("+visible diff"));
    assert!(!body.contains("private"));
}

#[test]
fn checkpoint_runtime_trace_and_question_payloads_are_never_archived() {
    let mut checkpoint = text("checkpoint");
    checkpoint.parts[0].provenance = PartProvenance::Compactor;
    let mut runtime = text("runtime");
    runtime.parts[0].provenance = PartProvenance::Runtime;
    let mut trace = text("trace");
    trace.parts[0].scope = PartScope::Trace;
    let messages = vec![
        CanonicalMessage::text(MessageRole::System, "system"),
        CanonicalMessage::text(MessageRole::Developer, "developer"),
        CanonicalMessage::text(MessageRole::User, "user"),
        checkpoint,
        runtime,
        trace,
        text("   "),
        CanonicalMessage::new(
            MessageRole::Assistant,
            vec![
                ContentPart::Opaque {
                    format: "provider".into(),
                    data: json!({"checkpoint":"private"}),
                },
                ContentPart::Text {
                    text: "attached".into(),
                },
            ],
        ),
        CanonicalMessage::new(
            MessageRole::Assistant,
            vec![
                call(
                    "one",
                    "request_user_input",
                    json!({"questions":[{"is_secret":true}]}),
                ),
                call("two", "shell", json!({"command":"ls"})),
            ],
        ),
        output("one", "secret answer"),
        output("two", "other result"),
    ];
    assert!(scan_for_archive(&messages).is_empty());
}

#[test]
fn active_processes_agent_coordination_and_plans_are_protected() {
    for metadata in [
        json!({"exited":false}),
        json!({"session_id":55}),
        json!({"status":"running"}),
        json!({"background":true}),
    ] {
        let result = ToolResult::ok("a".into(), "pending").with_metadata(metadata);
        let messages = [
            command("a"),
            CanonicalMessage::new(MessageRole::Tool, vec![ContentPart::ToolResult { result }]),
        ];
        assert!(scan_for_archive(&messages).is_empty());
    }
    for name in [
        "spawn_agent",
        "update_plan",
        "followup_task",
        "request_user_input",
    ] {
        let messages = [
            CanonicalMessage::new(MessageRole::Assistant, vec![call("a", name, json!({}))]),
            output("a", "pending"),
        ];
        assert!(scan_for_archive(&messages).is_empty());
    }
}

#[test]
fn only_terminal_polls_can_archive_output_and_never_stdin() {
    let poll = |exited: bool| {
        let result =
            ToolResult::ok("a".into(), "completed output").with_metadata(json!({"exited":exited}));
        [
            CanonicalMessage::new(
                MessageRole::Assistant,
                vec![call(
                    "a",
                    "write_stdin",
                    json!({"session_id":42, "chars":"private"}),
                )],
            ),
            CanonicalMessage::new(MessageRole::Tool, vec![ContentPart::ToolResult { result }]),
        ]
    };
    assert!(scan_for_archive(&poll(false)).is_empty());
    let finished = poll(true);
    let body = archive(&scan_for_archive(&finished)[0], &finished);
    assert!(body.contains("completed output"));
    assert!(!body.contains("private"));
    let live = [
        command("a"),
        output(
            "a",
            "Wall time: 1 second\nProcess running with session ID 10",
        ),
    ];
    assert!(scan_for_archive(&live).is_empty());
}

fn pair(id: &str, name: &str, args: Value, output: &str, meta: Value) -> [CanonicalMessage; 2] {
    let result = ToolResult::ok(id.into(), output).with_metadata(meta);
    [
        CanonicalMessage::new(MessageRole::Assistant, vec![call(id, name, args)]),
        CanonicalMessage::new(MessageRole::Tool, vec![ContentPart::ToolResult { result }])
            .with_tool_call_id(id.into()),
    ]
}

#[test]
fn a_closed_process_retires_its_launch_and_polls_but_not_stdin_or_an_unrelated_handle() {
    let generation = proteus_contracts::domain::new_execution_id();
    let live = json!({"session_id":42,"exited":false,"exec_generation":generation});
    let launch = pair(
        "start",
        "exec_command",
        json!({"cmd":"cargo test"}),
        "Wall time: 0.1 seconds\nProcess running with session ID 42",
        live.clone(),
    );
    let poll = pair(
        "poll",
        "write_stdin",
        json!({"session_id":42,"chars":"private"}),
        "partial",
        live.clone(),
    );
    let mut messages = Vec::from(launch);
    messages.extend(poll);
    assert!(scan_for_archive(&messages).is_empty());
    let done = json!({"session_id":null,"exited":true,"exec_generation":generation});
    for wrong in [
        json!({"exited":true}),
        json!({"exec_generation":proteus_contracts::domain::new_execution_id(),"exited":true}),
        json!({"exec_generation":generation,"exited":true,"secret":true}),
        json!({"exec_generation":generation,"exited":true,"pending":true}),
    ] {
        let mut history = messages.clone();
        history.extend(pair(
            "end",
            "write_stdin",
            json!({"session_id":42}),
            "ok",
            wrong,
        ));
        assert!(
            scan_for_archive(&history)
                .iter()
                .all(|block| block.range.start >= 4)
        );
    }
    let mut wrong = messages.clone();
    wrong.extend(pair(
        "end",
        "write_stdin",
        json!({"session_id":43}),
        "ok",
        done.clone(),
    ));
    assert!(scan_for_archive(&wrong).iter().all(|b| b.range.start >= 4));
    messages.extend(pair(
        "end",
        "write_stdin",
        json!({"session_id":42}),
        "ok",
        done,
    ));
    assert!(
        scan(&messages).is_empty(),
        "protect the fresh terminal exchange"
    );
    messages.push(text("next"));
    let blocks = scan(&messages);
    assert_eq!(blocks.len(), 3);
    assert_eq!(
        blocks.iter().map(|b| b.range.clone()).collect::<Vec<_>>(),
        [0..2, 2..4, 4..6]
    );
    let body = blocks
        .iter()
        .map(|b| archive(b, &messages))
        .collect::<String>();
    assert!(body.contains("cargo test") && body.contains("partial"));
    assert!(!body.contains("private") && !body.contains(&generation.to_string()));
    messages.extend(pair(
        "duplicate",
        "exec_command",
        json!({"cmd":"echo"}),
        "running",
        live,
    ));
    assert!(
        scan_for_archive(&messages)
            .iter()
            .all(|b| b.range.start >= 4 && b.range.start < 7)
    );
}

#[test]
fn completion_is_specific_to_a_child_and_generation_and_does_not_consume_the_report() {
    let launch = pair(
        "launch",
        "spawn_agent",
        json!({"agent_type":"explore","task_name":"child","message":"private"}),
        r#"{"schema_version":1,"path":"/root/child","task_name":"child","agent_type":"explore","generation":1,"status":"running"}"#,
        json!({"tool":"spawn_agent","path":"/root/child"}),
    );
    for (generation, status, timed_out, expected) in [
        (1, "running", false, 0),
        (1, "completed", true, 0),
        (2, "completed", false, 1),
        (1, "completed", false, 2),
    ] {
        let mut history = launch.to_vec();
        let report = json!({"timed_out":timed_out,"agents":[{"path":"/root/child","task_name":"child","agent_type":"explore","generation":generation,"status":status,"summary":"done"}]});
        history.extend(pair(
            "wait",
            "wait_agent",
            json!({}),
            &report.to_string(),
            json!({"tool":"wait_agent"}),
        ));
        history.push(text("tail"));
        let blocks = scan(&history);
        assert_eq!(blocks.len(), expected);
        if expected > 0 {
            let last = blocks.last().unwrap();
            assert_eq!(last.range, 2..4);
            assert!(archive(last, &history).contains("done"));
        }
        if expected == 2 {
            assert!(!archive(&blocks[0], &history).contains("private"));
        }
    }
}

#[test]
fn detached_requires_host_evidence_for_that_uuid_and_never_assumes_exit() {
    let id = "53b0b898-b69d-4c03-8872-8b5e7ee6c200";
    let live = "26fba8b5-976d-4ac7-ab2a-60081a6dfa95";
    let meta = |id: &str| json!({"tool_terminal":{"id":id,"tty":false,"title":"term"},"exited":false,"session_id":42});
    let launch = |n: &str, m: Value| pair(n, "exec_command", json!({"cmd":"build"}), "running", m);
    let mut history = Vec::from(launch("old", meta(id)));
    history.extend(launch("new", meta(live)));
    history.extend(pair(
        "poll",
        "write_stdin",
        json!({"session_id":42}),
        "polling",
        meta(id),
    ));
    history.push(text("tail"));
    assert!(scan(&history).is_empty());
    let retired = HashSet::from([id.to_owned()]);
    assert!(scan_request(&history[..2], &retired).is_empty());
    let blocks = scan_request(&history, &retired);
    assert_eq!(blocks.len(), 1);
    assert!(blocks[0].unbound);
    assert_eq!(blocks[0].range, 0..2);
    let body = archive(&blocks[0], &history);
    assert!(body.contains("running") && !body.contains(id) && !body.contains("polling"));
    for mut metadata in [meta(id), meta("invalid")] {
        metadata["secret"] = true.into();
        assert!(settled(&launch("a", metadata), &retired).is_empty());
    }
    let mut wrong = meta(id);
    wrong["session_id"] = json!(-1);
    assert!(settled(&launch("a", wrong), &retired).is_empty());
    assert!(
        settled(
            &launch("a", meta("invalid")),
            &HashSet::from(["invalid".to_string()])
        )
        .is_empty()
    );
}
