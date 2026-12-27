use super::*;
use crate::model_standard::{ContentPart, ModelStreamEvent};

#[test]
fn compact_drops_completed_noncheckpoints_after_projecting_them() {
    let mut state = OpenAiStreamState::for_http_stream(true);
    let text = json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"visible"}]});
    let done = |item| json!({"type":"response.output_item.done","item":item}).to_string();
    assert!(matches!(state.translate(&done(text)).as_slice(),
        [ModelStreamEvent::MessageCompleted { message }] if message.display_text() == "visible"));
    assert!(matches!(
        state.completed,
        Completed::Compact(Checkpoint::Missing)
    ));
    let checkpoint = json!({"type":"compaction_summary","encrypted_content":"example"});
    assert!(state.translate(&done(checkpoint.clone())).is_none());
    assert!(
        matches!(&state.completed, Completed::Compact(Checkpoint::One(item)) if item == &checkpoint)
    );
    assert!(state.translate(&done(checkpoint)).is_none());
    assert!(matches!(
        state.completed,
        Completed::Compact(Checkpoint::Multiple)
    ));
}

#[test]
fn malformed_envelopes_and_multipart_deltas_preserve_terminal_text_and_identity() {
    let mut state = OpenAiStreamState::default();
    for malformed in ["{", "null", "{}", r#"{"type":"response.completed""#] {
        assert!(state.translate(malformed).is_none());
    }
    let mut id = None;
    for (part, delta, visible) in [
        (0, "Привет", "Привет"),
        (0, "!", "!"),
        (1, "next", "\nnext"),
    ] {
        let events = state.translate(
            &json!({
                "type":"response.output_text.delta", "item_id":"answer", "output_index":0,
                "content_index":part, "delta":delta,
            })
            .to_string(),
        );
        let [
            ModelStreamEvent::TextDelta {
                message_id, text, ..
            },
        ] = events.as_slice()
        else {
            panic!("one text delta expected: {events:?}");
        };
        assert_eq!(text, visible);
        assert_eq!(*id.get_or_insert(*message_id), *message_id);
    }
    let terminal = state
        .translate(&json!({"type":"response.completed", "response":{"output":[]}}).to_string());
    let [ModelStreamEvent::Response { response }] = terminal.as_slice() else {
        panic!("terminal expected");
    };
    assert_eq!(response.messages.len(), 1);
    assert_eq!(Some(response.messages[0].id), id);
    assert_eq!(response.messages[0].display_text(), "Привет!\nnext");
}

#[test]
fn invalid_phase_keeps_the_indexed_identity_for_the_next_delta() {
    let mut state = OpenAiStreamState::default();
    let event = state.translate(
        r#"{"type":"response.output_item.added","output_index":7,"item":{"type":"message","phase":"?"}}"#,
    );
    assert!(matches!(event, Some(ModelStreamEvent::Error { .. })));
    let id = state.ids["output:7"];
    assert!(state.text_positions.is_empty());
    let delta =
        state.translate(r#"{"type":"response.output_text.delta","output_index":7,"delta":"text"}"#);
    assert!(matches!(delta, Some(ModelStreamEvent::TextDelta {
        message_id, phase: None, ..
    }) if message_id == id));
}

#[test]
fn phase_updates_preserve_last_visible_part_and_empty_deltas_do_not_move_it() {
    let mut state = OpenAiStreamState::default();
    let mut id = None;
    let phase = |phase| {
        json!({
            "type":"response.output_item.added",
            "output_index":0,
            "item":{"id":"answer", "type":"message", "phase":phase},
        })
    };
    let delta = |part, text| {
        json!({
            "type":"response.output_text.delta", "item_id":"answer",
            "output_index":0, "content_index":part, "delta":text,
        })
    };

    for (input, expected) in [
        (delta(0, "A"), Some((None, "A"))),
        (phase(json!("commentary")), None),
        (delta(1, "B"), Some((Some(MessagePhase::Commentary), "\nB"))),
        (delta(0, ""), None),
        (delta(1, "C"), Some((Some(MessagePhase::Commentary), "C"))),
        (phase(Value::Null), None),
        (delta(0, "D"), Some((None, "\nD"))),
        (phase(json!("final_answer")), None),
        (delta(0, "E"), Some((Some(MessagePhase::FinalAnswer), "E"))),
    ] {
        let events = state.translate(&input.to_string());
        let Some((expected_phase, expected_text)) = expected else {
            assert!(events.is_none(), "{events:?}");
            continue;
        };
        let [
            ModelStreamEvent::TextDelta {
                message_id,
                text,
                phase,
            },
        ] = events.as_slice()
        else {
            panic!("expected one text delta: {events:?}");
        };
        assert_eq!(*id.get_or_insert(*message_id), *message_id);
        assert_eq!(*phase, expected_phase);
        assert_eq!(text, expected_text);
    }

    let terminal = state
        .translate(&json!({"type":"response.completed", "response":{"output":[]}}).to_string());
    let [ModelStreamEvent::Response { response }] = terminal.as_slice() else {
        panic!("terminal expected");
    };
    assert_eq!(response.messages.len(), 1);
    assert_eq!(Some(response.messages[0].id), id);
    assert_eq!(response.messages[0].phase, Some(MessagePhase::FinalAnswer));
    assert_eq!(response.messages[0].display_text(), "ADE\nBC");
}

#[test]
fn completed_tool_items_preserve_call_surface_and_terminal_message_identity() {
    for item in [
        json!({"type": "function_call", "id": "function-item", "call_id": "function-call",
            "name": "shell", "arguments": "{ \"command\": \"true\" }"}),
        json!({"type": "custom_tool_call", "id": "custom-item", "call_id": "custom-call",
            "name": "apply_patch", "input": "*** Begin Patch\n*** End Patch"}),
    ] {
        let mut state = OpenAiStreamState::default();
        assert!(
            state.translate("{}").is_none(),
            "missing JSON type is not a Responses envelope"
        );
        let mut payload =
            json!({"type": "response.output_item.added", "output_index": 2, "item": item});
        assert!(state.translate(&payload.to_string()).is_none());
        payload["type"] = json!("response.output_item.done");
        let events = state.translate(&payload.to_string());
        let [ModelStreamEvent::MessageCompleted { message }] = events.as_slice() else {
            panic!("expected a complete tool item: {events:?}");
        };
        let [part] = message.parts.as_slice() else {
            panic!("one tool part")
        };
        let ContentPart::ToolCall { call } = &part.payload else {
            panic!("tool call")
        };
        assert_eq!(call.id, item["call_id"].as_str().unwrap());
        if item["type"] == "function_call" {
            assert_eq!(call.raw_arguments.as_deref(), item["arguments"].as_str());
            assert_eq!(call.surface, crate::domain::ToolCallSurface::Function);
        } else {
            assert_eq!(call.args["input"], item["input"]);
            assert_eq!(call.surface, crate::domain::ToolCallSurface::Freeform);
        }
        // Empty terminal output is reconstructed only by the provider adapter.
        let terminal = state.translate(
            &json!({"type": "response.completed", "response": {"output": []}}).to_string(),
        );
        let [ModelStreamEvent::Response { response }] = terminal.as_slice() else {
            panic!("terminal response")
        };
        assert_eq!(response.messages[0].id, message.id);
        assert_eq!(response.tool_calls, [call.clone()]);
    }
}

#[test]
fn refusal_delta_done_and_terminal_preserve_visible_text_and_metadata() {
    let mut state = OpenAiStreamState::default();
    let delta = state.translate(
        &json!({"type":"response.refusal.delta","item_id":"refusal","delta":"Cannot comply."})
            .to_string(),
    );
    assert!(
        matches!(delta.as_ref().unwrap(), ModelStreamEvent::TextDelta {text,..} if text == "Cannot comply.")
    );
    assert!(state.translate(&json!({"type":"response.refusal.done","item_id":"refusal","refusal":"Cannot comply."}).to_string()).is_none());
    let item = json!({"id":"refusal","type":"message","role":"assistant","content":[{"type":"refusal","refusal":"Cannot comply."}]});
    let completed =
        state.translate(&json!({"type":"response.output_item.done","item":item}).to_string());
    let [ModelStreamEvent::MessageCompleted { message }] = completed.as_slice() else {
        panic!("missing completed refusal");
    };
    assert_eq!(message.display_text(), "Cannot comply.");
    assert_eq!(message.metadata["refusal_part_indices"], json!([0]));
    let terminal = state
        .translate(&json!({"type":"response.completed","response":{"output":[item]}}).to_string());
    let [ModelStreamEvent::Response { response }] = terminal.as_slice() else {
        panic!("missing terminal refusal");
    };
    assert_eq!(response.messages[0].id, message.id);
    assert_eq!(response.messages[0].display_text(), "Cannot comply.");
    assert_eq!(response.messages[0].metadata, message.metadata);
}

#[test]
fn refusal_deltas_repair_terminal_output_without_done_items() {
    let mut state = OpenAiStreamState::default();
    let _ = state.translate(
        &json!({"type":"response.refusal.delta","item_id":"refusal","delta":"No."}).to_string(),
    );
    let terminal =
        state.translate(&json!({"type":"response.completed","response":{"output":[]}}).to_string());
    let [ModelStreamEvent::Response { response }] = terminal.as_slice() else {
        panic!("missing refusal terminal");
    };
    assert_eq!(response.messages[0].display_text(), "No.");
    assert_eq!(
        response.messages[0].metadata["refusal_part_indices"],
        json!([0])
    );
}

#[test]
fn http_terminal_releases_streamed_items_with_or_without_authoritative_output() {
    let item = json!({"id":"answer", "type":"message", "role":"assistant", "phase":null,
        "content":[{"type":"output_text","text":"authoritative"}]});
    for (output, expected) in [
        (json!([]), "recent delta"),
        (json!([item]), "authoritative"),
    ] {
        let mut state = OpenAiStreamState::for_http_stream(false);
        let _ = state.translate(
            r#"{"type":"response.output_item.added","output_index":1,"item":{"type":"function_call","id":"item","call_id":"call"}}"#,
        );
        let delta = state.translate(
            &json!({"type":"response.output_text.delta","item_id":"answer","delta":"recent delta"})
                .to_string(),
        );
        let Some(ModelStreamEvent::TextDelta { message_id, .. }) = delta else {
            panic!("expected text delta");
        };
        assert!(!state.streamed_items.is_empty());
        assert!(!state.call_ids.is_empty());
        assert!(!state.text_positions.is_empty());
        let terminal = state.translate(
            &json!({"type":"response.completed","response":{"output":output}}).to_string(),
        );
        let Some(ModelStreamEvent::Response { response }) = terminal else {
            panic!("expected terminal response");
        };
        let [message] = response.messages.as_slice() else {
            panic!("expected one assistant message");
        };
        assert_eq!(message.id, message_id);
        assert_eq!(message.display_text(), expected);
        assert!(state.streamed_items.is_empty());
        assert_eq!(state.call_ids.capacity(), 0);
        assert_eq!(state.text_positions.capacity(), 0);
    }
}

#[tokio::test]
async fn empty_reasoning_does_not_create_a_phantom_completed_prefix_through_bound_model() {
    use crate::{domain::ModelRef, model_standard::CanonicalModelRequest};
    use proteus_contracts::contracts::{CancellationToken, ExecutionScope, ProcessModelDescriptor};
    use proteus_core::core::{
        AppConfig, HeadlessApprovalTransport, ModelExecutionBinding, RuntimeRegistry,
    };
    use std::sync::Arc;
    for last in [
        json!({"id":"text","type":"message","role":"assistant","content":[{"type":"output_text","text":"done"}]}),
        json!({"id":"tool","type":"function_call","name":"read_file","call_id":"call","arguments":"{}"}),
    ] {
        for reasoning in [
            json!({"id":"reasoning","type":"reasoning","summary":[]}),
            json!({"id":"reasoning","type":"reasoning","summary":[],"encrypted_content":"opaque"}),
            json!({"id":"reasoning","type":"reasoning","summary":[{"type":"summary_text","text":"thinking"}]}),
        ] {
            let mut state = OpenAiStreamState::default();
            let mut events = state
                .translate(
                    &json!({"type":"response.output_item.done","output_index":0,"item":reasoning})
                        .to_string(),
                )
                .into_iter()
                .collect::<Vec<_>>();
            let represented = reasoning["encrypted_content"].is_string()
                || !reasoning["summary"].as_array().unwrap().is_empty();
            assert_eq!(events.len(), usize::from(represented));
            events.extend(
                state.translate(
                    &json!({"type":"response.output_item.done","output_index":1,"item":last})
                        .to_string(),
                ),
            );
            events.extend(
                state.translate(
                    &json!({"type":"response.completed","response":{"output":[reasoning,last]}})
                        .to_string(),
                ),
            );
            let ModelStreamEvent::Response { response } = events.pop().unwrap() else {
                panic!("terminal missing");
            };
            let fixture = std::path::PathBuf::from(
                std::env::var_os("PROTEUS_TEST_HARNESS_ROOT").expect("run python3 scripts/test.py"),
            )
            .join("crates/proteus-core/tests/fixtures/process_model.py");
            let config: AppConfig = serde_json::from_value(json!({
                "active_provider":"fixture", "providers":{"fixture":{"provider":"translated","model":"fixture","stream":true}},
                "components":{"translated":{"command":"python3","args":["-B",fixture],"exports":{"model":{"translated":{}}}}},
                "module_config":{"model":{"translated":{
                    "descriptor":ProcessModelDescriptor { adapter_id:"translated".into(), capabilities:crate::model_standard::ModelCapabilities::basic_text_and_tools().with_streaming(true),hosted_tools:vec![], session_options: vec![], },
                    "events":events,"terminal":{"kind":"response","response":response}
                }}}
            })).unwrap();
            let workspace = tempfile::tempdir().unwrap();
            let registry = RuntimeRegistry::from_config(&config, workspace.path().into()).unwrap();
            let execution = registry
                .execution_context(
                    ModelExecutionBinding::detached(
                        ExecutionScope::fresh(CancellationToken::new()),
                    ),
                    Arc::new(HeadlessApprovalTransport),
                    crate::domain::PermissionMode::Normal,
                )
                .unwrap();
            let response = execution
                .require_model()
                .unwrap()
                .complete(CanonicalModelRequest::new(
                    ModelRef::new("translated", "fixture"),
                    vec![],
                ))
                .await
                .unwrap();
            assert_eq!(response.messages.len(), 1 + usize::from(represented));
        }
    }
}

#[test]
fn delta_uses_same_call_identity_as_completed_item() {
    let mut state = OpenAiStreamState::default();
    let _ = state.translate(&json!({"type":"response.output_item.added", "item":{"type":"function_call", "id":"fc_1", "call_id":"call_1", "name":"shell", "arguments":""}}).to_string());
    let events = state.translate(
        &json!({"type":"response.function_call_arguments.delta", "item_id":"fc_1", "delta":"{}"})
            .to_string(),
    );
    assert!(
        matches!(events.as_ref().unwrap(), ModelStreamEvent::ToolCallDelta { call_id, .. } if call_id == "call_1")
    );
}

#[test]
fn terminal_fallback_retains_only_done_items_including_unknown_provider_fields() {
    let mut state = OpenAiStreamState::default();
    let added_only = json!({"type":"future_type","payload":"not completed"});
    let unknown = json!({"type":"future_type","id":"x","payload":{"nested":[true,null,"кино"]}});
    let message =
        json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]});
    for (name, item) in [
        ("response.output_item.added", &added_only),
        ("response.output_item.done", &unknown),
        ("response.output_item.done", &message),
    ] {
        let _ = state.translate(&json!({"type":name, "item":item}).to_string());
    }
    let events = state.translate(r#"{"type":"response.completed","response":{"output":[]}}"#);
    let [ModelStreamEvent::Response { response }] = events.as_slice() else {
        panic!("terminal response expected");
    };
    assert_eq!(
        response.provider_metadata["output"],
        json!([unknown, message])
    );
    assert_eq!(response.messages[0].display_text(), "ok");
}

#[test]
fn compact_preserves_checkpoint_identity_without_buffering_partial_text() {
    let mut state = OpenAiStreamState::for_http_stream(true);
    for (kind, field, text) in [
        ("response.output_text.delta", "delta", "a"),
        ("response.refusal.delta", "delta", "b"),
        ("response.refusal.done", "refusal", "ab"),
    ] {
        let data = json!({"type":kind, "item_id":"same", field:text}).to_string();
        let _ = state.translate(&data);
    }
    assert!(state.streamed_items.is_empty());
    let id = state.ids["same"];
    let _ = state.translate(r#"{"type":"response.output_item.done","item":{"id":"same","type":"compaction","encrypted_content":"demo"}}"#);
    let events =
        state.translate(r#"{"type":"response.completed","response":{"status":"completed"}}"#);
    assert!(
        matches!(events.as_slice(), [ModelStreamEvent::Response { response }] if response.messages[0].id == id)
    );
}

#[test]
fn identified_summary_keeps_its_item_and_paragraphs_between_tools() {
    for name in [
        "response.reasoning_summary_text.delta",
        "response.reasoning_summary.delta",
    ] {
        let mut state = OpenAiStreamState::default();
        let mut ids = Vec::new();
        for id in ["first", "second"] {
            let mut body = String::new();
            let mut current = None;
            for (index, delta) in [(0, "Свер"), (0, "ка"), (1, "Итог")] {
                let event = state.translate(
                    &json!({"type": name, "item_id": id,
                    "summary_index":index, "delta": delta})
                    .to_string(),
                );
                let Some(ModelStreamEvent::ReasoningDelta { message_id, text }) = event else {
                    panic!("summary must carry an item id into the transcript: {event:?}");
                };
                assert_eq!(*current.get_or_insert(message_id), message_id);
                body.push_str(&text);
            }
            assert_eq!(body, "Сверка\n\nИтог");
            let item = json!({"type":"reasoning", "id":id, "encrypted_content":"opaque", "summary":[
                {"type":"summary_text","text":"Сверка"},{"type":"summary_text","text":"Итог"}]});
            let done = state
                .translate(&json!({"type":"response.output_item.done", "item":item}).to_string());
            let Some(ModelStreamEvent::MessageCompleted { message }) = done else {
                panic!("completion missing")
            };
            assert_eq!(message.reasoning_text(), body);
            assert_eq!(Some(message.id), current);
            ids.push(message.id);
            let tool = json!({"id":format!("tool-{id}"), "type":"function_call", "name":"read_file", "arguments":"{}", "call_id":id});
            state.translate(&json!({"type":"response.output_item.done", "item":tool}).to_string());
        }
        assert_ne!(ids[0], ids[1]);
        let terminal = state.translate(r#"{"type":"response.completed","response":{"output":[]}}"#);
        let Some(ModelStreamEvent::Response { response }) = terminal else {
            panic!("response missing")
        };
        assert_eq!(response.messages.len(), 4);
        assert_eq!(
            [response.messages[0].id, response.messages[2].id],
            ids.as_slice()
        );
    }
}

#[test]
fn summary_does_not_guess_an_item_or_project_non_summary_fields() {
    let mut state = OpenAiStreamState::default();
    let anonymous = state.translate(r#"{"type":"response.reasoning_summary_text.delta","output_index":1,"item_id":"","delta":"progress"}"#);
    assert!(matches!(
        anonymous,
        Some(ModelStreamEvent::ReasoningSummaryDelta { .. })
    ));
    assert!(
        state
            .translate(
                r#"{"type":"response.reasoning_summary_text.delta","item_id":"item","delta":""}"#
            )
            .is_none()
    );
    assert!(state.translate(r#"{"type":"response.reasoning_text.delta","item_id":"item","delta":"not a summary"}"#).is_none());
    assert!(state.ids.is_empty());
}

#[test]
fn long_text_closure_removes_slack_without_changing_terminal_repair() {
    let original = "текст 🧪 и конец\r\n".repeat(12_000);
    let mut roomy = String::with_capacity(original.len() * 2);
    roomy.push_str(&original);
    for use_text_done in [true, false] {
        let mut state = OpenAiStreamState::for_http_stream(false);
        let mut other = String::with_capacity(original.len() * 2);
        other.push_str(&original);
        state.streamed_items.insert(
            3,
            (
                "answer".into(),
                BTreeMap::from([(0, (roomy.clone(), false)), (1, (other, false))]),
            ),
        );
        // String::clone is tight; deliberately restore the realistic growth slack.
        state
            .streamed_items
            .get_mut(&3)
            .unwrap()
            .1
            .get_mut(&0)
            .unwrap()
            .0
            .reserve_exact(original.len());
        let before = state.streamed_items[&3].1[&0].0.capacity();
        assert!(before >= original.len() * 2);
        let mismatched = json!({"type":"response.output_text.done","output_index":3,"item_id":"other","content_index":0});
        assert!(state.translate(&mismatched.to_string()).is_none());
        assert_eq!(state.streamed_items[&3].1[&0].0.capacity(), before);
        if use_text_done {
            let done = json!({"type":"response.output_text.done","output_index":3,"item_id":"answer",
                "content_index":0,"text":"irrelevant; terminal repair uses the received deltas"});
            assert!(state.translate(&done.to_string()).is_none());
            assert!(state.streamed_items[&3].1[&1].0.capacity() > original.len());
        } else {
            let done = json!({"type":"response.output_item.done","output_index":3,
                "item":{"type":"message","role":"assistant","id":"answer","phase":"final_answer","content":[]}});
            let done = state.translate(&done.to_string());
            assert!(matches!(
                done,
                Some(ModelStreamEvent::MessageCompleted { .. })
            ));
            assert_eq!(state.streamed_items[&3].1[&1].0.capacity(), original.len());
        }
        assert_eq!(state.streamed_items[&3].1[&0].0.capacity(), original.len());
        let late = json!({"type":"response.output_text.delta","output_index":3,"item_id":"answer","content_index":0,"delta":"поздний текст"});
        let chunk = state.translate(&late.to_string());
        assert!(
            matches!(chunk,Some(ModelStreamEvent::TextDelta{text,..}) if text=="поздний текст")
        );
        let terminal = state.translate(r#"{"type":"response.completed","response":{"output":[]}}"#);
        let Some(ModelStreamEvent::Response { response }) = terminal else {
            panic!("terminal repair failed")
        };
        assert_eq!(
            response.messages[0].display_text(),
            format!("{original}поздний текст\n{original}")
        );
    }
}

#[test]
fn identical_closed_text_has_one_owner_and_repairs_only_when_needed() {
    let text = "ответ: параметры, 🧭\n".repeat(4_000);
    let item = json!({
        "id":"answer","type":"message","role":"assistant","phase":"final_answer",
        "content":[{"type":"output_text","text":text,"annotations":[]}]
    });
    let delta = json!({"type":"response.output_text.delta","item_id":"answer",
        "output_index":1,"content_index":0,"delta":text})
    .to_string();
    let done = json!({"type":"response.output_item.done","output_index":1,"item":item}).to_string();
    for mode in ["complete", "missing", "repaired", "late", "refusal_done"] {
        let mut state = OpenAiStreamState::default();
        let Some(ModelStreamEvent::TextDelta { message_id, .. }) = state.translate(&delta) else {
            panic!("missing visible delta");
        };
        assert!(matches!(state.translate(&done),
            Some(ModelStreamEvent::MessageCompleted { message }) if message.id == message_id
                && message.display_text() == text
        ));
        assert_eq!(state.closed_text.get(&(1, 0)), Some(&0));
        assert_eq!(state.streamed_items[&1].1[&0].0.capacity(), 0);
        let output = match mode {
            "complete" => json!([item]),
            "missing" => json!([]),
            _ => json!([{"id":"answer","type":"message","role":"assistant","content":[]}]),
        };
        let mut expected = text.clone();
        if matches!(mode, "late" | "refusal_done") {
            let suffix = "late 🧭";
            expected.push_str(suffix);
            let event = if mode == "late" {
                json!({"type":"response.output_text.delta","item_id":"answer",
                    "output_index":1,"content_index":0,"delta":suffix})
            } else {
                json!({"type":"response.refusal.done","item_id":"answer",
                    "output_index":1,"content_index":0,"refusal":expected})
            };
            assert!(matches!(state.translate(&event.to_string()),
                Some(ModelStreamEvent::TextDelta { text, .. }) if text == suffix));
            assert!(state.closed_text.is_empty());
        }
        let terminal = json!({"type":"response.completed","response":{"output":output}});
        let Some(ModelStreamEvent::Response { response }) = state.translate(&terminal.to_string())
        else {
            panic!("missing terminal response in {mode}");
        };
        assert_eq!(response.messages[0].id, message_id);
        assert!(response.messages[0].display_text() == expected, "{mode}");
        if matches!(mode, "complete" | "missing") {
            assert_eq!(
                &response.provider_metadata["output"][0]["content"][0]["annotations"],
                &json!([])
            );
        } else if mode == "refusal_done" {
            assert_eq!(
                response.messages[0].metadata["refusal_part_indices"],
                json!([0])
            );
        } else {
            assert!(response.provider_metadata["output"][0]["content"][0]["annotations"].is_null());
        }
        assert!(state.closed_text.is_empty());
    }
}

#[test]
fn closed_text_sharing_rejects_mismatches_sparse_parts_and_blank_text() {
    let text = "内容 🍃".repeat(9_000);
    let blank = " ".repeat(text.len());
    let mut state = OpenAiStreamState::default();
    for (part, delta) in [(0, &text), (1, &blank), (8, &text)] {
        let frame = json!({"type":"response.output_text.delta","item_id":"answer",
            "content_index":part,"delta":delta});
        assert!(state.translate(&frame.to_string()).is_some());
    }
    let done = json!({"type":"response.output_item.done","item":{
        "id":"answer", "type":"message", "role":"assistant",
        "content":[{"type":"output_text","text":"different"},{"type":"output_text","text":blank}]
    }});
    assert!(state.translate(&done.to_string()).is_some());
    assert!(state.closed_text.is_empty());
    assert_eq!(state.streamed_items[&0].1[&0].0, text);
    assert_eq!(state.streamed_items[&0].1[&1].0, blank);
    assert_eq!(state.streamed_items[&0].1[&8].0, text);
}
