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
    replay[1].metadata = json!({"duration_ms": 90});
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
