use super::*;
use crate::{
    domain::{ToolCallSurface, new_message_id},
    model_standard::{CanonicalModelResponse, FinishReason, MessagePhase},
};
use serde_json::json;
use std::{collections::HashMap, iter};

fn terminal(output: Value) -> Value {
    json!({
        "type": "response.completed",
        "response": {
            "id": "response-id", "status": "completed", "output": output,
            "end_turn": false, "extra": {"preserve": ["provider", "metadata"]},
            "usage": {"input_tokens": 17, "output_tokens": 9,
                "input_tokens_details": {"cached_tokens": 5, "cache_write_tokens": 6},
                "output_tokens_details": {"reasoning_tokens": 3}},
        },
    })
}

fn response(events: &ModelStreamEvent) -> &CanonicalModelResponse {
    let ModelStreamEvent::Response { response } = events else {
        panic!("expected one terminal response: {events:?}");
    };
    response
}

#[test]
fn authoritative_terminal_or_completed_items_do_not_build_streamed_items() {
    for item in [
        json!({"id":"item", "type":"message", "role":"assistant", "phase":"final_answer",
            "content":[{"type":"output_text", "text":"authoritative"}]}),
        json!({"id":"item", "type":"message", "role":"assistant", "phase":"final_answer",
            "content":[{"type":"refusal", "refusal":"Cannot comply."}]}),
        json!({"id":"item", "type":"function_call", "call_id":"call", "name":"shell",
            "arguments":r#"{ "z": -0.0, "a": 1 }"#}),
        json!({"id":"item", "type":"custom_tool_call", "call_id":"call", "name":"apply_patch",
            "input":"*** Begin Patch\n*** End Patch"}),
    ] {
        for (completed_fallback, wrapped) in
            [(false, true), (true, true), (false, false), (true, false)]
        {
            let mut parsed = terminal(if completed_fallback {
                json!([])
            } else {
                json!([item])
            });
            // Only the envelope's request echo is disposable, not nested provider fields.
            parsed["response"]["extra"]["tools"] = json!(["preserve"]);
            parsed["response"]["attribution"] = json!("preserve");
            let mut expected = parsed["response"].clone();
            expected["output"] = json!([item]);
            parsed["response"]["input_transformations"] = json!([{"action":"none"}]);
            parsed["response"]["tools"] = json!([{"name":"shell"}]);
            parsed["response"]["instructions"] = json!("echo");
            parsed["response"]["usage"]["attribution"] = json!({"items":[{"input_tokens":17}]});
            if !wrapped {
                parsed = parsed["response"].take();
            }
            let fallback = if completed_fallback {
                vec![item.clone()]
            } else {
                vec![json!({"id":"ignored", "type":"message", "role":"assistant",
                    "content":[{"type":"output_text", "text":"stale fallback"}]})]
            };
            let id = new_message_id();
            let ids = HashMap::from([("item".to_owned(), id)]);
            let events = finalize_completed_event(
                parsed,
                fallback,
                |_| {
                    iter::from_fn(|| {
                        panic!("authoritative output must not reconstruct streamed items")
                    })
                },
                &ids,
            );
            let response = response(&events);
            assert_eq!(response.provider_metadata.to_string(), expected.to_string());
            assert_eq!(response.messages.len(), 1);
            assert_eq!(response.messages[0].id, id);
            assert_eq!(response.end_turn, Some(false));
            let usage = response.usage.as_ref().unwrap();
            assert_eq!((usage.input_tokens, usage.output_tokens), (17, 9));
            assert_eq!(usage.cached_input_tokens, Some(5));
            assert_eq!(usage.cache_creation_input_tokens, Some(6));
            assert_eq!(usage.reasoning_output_tokens, Some(3));
            match item["type"].as_str().unwrap() {
                "message" => {
                    assert_eq!(response.finish_reason, FinishReason::Stop);
                    assert_eq!(response.messages[0].phase, Some(MessagePhase::FinalAnswer));
                    if item["content"][0]["type"] == "refusal" {
                        assert_eq!(response.messages[0].display_text(), "Cannot comply.");
                        assert_eq!(
                            response.messages[0].metadata["refusal_part_indices"],
                            json!([0])
                        );
                    } else {
                        assert_eq!(response.messages[0].display_text(), "authoritative");
                    }
                }
                kind => {
                    assert_eq!(response.finish_reason, FinishReason::ToolCalls);
                    let [call] = response.tool_calls.as_slice() else {
                        panic!("one tool call");
                    };
                    assert_eq!(call.id, "call");
                    assert_eq!(call.name, item["name"].as_str().unwrap());
                    if kind == "function_call" {
                        assert_eq!(call.surface, ToolCallSurface::Function);
                        assert_eq!(call.raw_arguments.as_deref(), item["arguments"].as_str());
                    } else {
                        assert_eq!(call.surface, ToolCallSurface::Freeform);
                        assert_eq!(call.args["input"], item["input"]);
                    }
                }
            }
        }
    }
}

#[test]
fn terminal_cache_usage_preserves_missing_and_explicit_zero_independently() {
    use super::super::stream_state::OpenAiStreamState;
    for (details, cached, created) in [
        (None, None, None),
        (Some(json!({})), None, None),
        (
            Some(json!({"cached_tokens":0, "cache_write_tokens":0})),
            Some(0),
            Some(0),
        ),
        (Some(json!({"cached_tokens":12})), Some(12), None),
        (Some(json!({"cache_write_tokens":34})), None, Some(34)),
        (
            Some(json!({"cached_tokens":null, "cache_write_tokens":null})),
            None,
            None,
        ),
    ] {
        let mut event = terminal(json!([]));
        let usage = event["response"]["usage"].as_object_mut().unwrap();
        usage.remove("input_tokens_details");
        if let Some(details) = details {
            usage.insert("input_tokens_details".into(), details);
        }
        let events = OpenAiStreamState::default().translate(&event.to_string());
        let usage = response(events.as_ref().unwrap()).usage.as_ref().unwrap();
        assert_eq!(usage.cached_input_tokens, cached);
        assert_eq!(usage.cache_creation_input_tokens, created);
    }
}

#[test]
fn missing_or_nonemittable_output_builds_streamed_items_once() {
    for output in [
        None,
        Some(Value::Null),
        Some(json!({"not": "an array"})),
        Some(json!([])),
        Some(json!([{"id":"empty", "type":"message", "role":"assistant", "content":[]}])),
        Some(json!([{"id":"blank", "type":"message", "role":"assistant",
            "content":[{"type":"output_text", "text":" \n\t"}]}])),
        Some(json!([{"id":"blank", "type":"message", "role":"assistant",
            "content":[{"type":"refusal", "refusal":" \n\t"}]}])),
        Some(json!([{"id":"reasoning", "type":"reasoning", "summary":[],
            "encrypted_content":"opaque"}])),
    ] {
        let mut parsed = terminal(Value::Null);
        if let Some(output) = output {
            parsed["response"]["output"] = output;
        } else {
            parsed["response"].as_object_mut().unwrap().remove("output");
        }
        let recovered = json!({"id":"streamed", "type":"message", "role":"assistant",
            "phase":"commentary", "content":[{"type":"output_text", "text":"recovered"}]});
        let mut expected = parsed["response"].clone();
        let mut expected_output = expected
            .get("output")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        expected_output.push(recovered.clone());
        expected["output"] = Value::Array(expected_output);
        let id = new_message_id();
        let ids = HashMap::from([("streamed".to_owned(), id)]);
        let mut calls = 0;
        let events = finalize_completed_event(
            parsed,
            Vec::new(),
            |_| {
                iter::once_with(|| {
                    calls += 1;
                    recovered
                })
            },
            &ids,
        );
        assert_eq!(calls, 1);
        let response = response(&events);
        assert_eq!(response.provider_metadata.to_string(), expected.to_string());
        let message = response.messages.last().unwrap();
        assert_eq!(message.id, id);
        assert_eq!(message.phase, Some(MessagePhase::Commentary));
        assert_eq!(message.display_text(), "recovered");
    }
}

#[test]
fn streamed_repair_preserves_first_same_id_replacement_and_append_order() {
    let blank = json!({"id":"same", "type":"message", "role":"assistant", "content":[]});
    let reasoning =
        json!({"id":"same", "type":"reasoning", "summary":[], "encrypted_content":"opaque"});
    let unknown = json!({"type":"provider-specific", "untouched":true});
    let no_id = json!({"type":"provider-specific", "appended":true});
    let first = json!({"id":"same", "type":"message", "role":"assistant",
        "content":[{"type":"output_text", "text":"first"}]});
    let last = json!({"id":"same", "type":"message", "role":"assistant", "phase":"final_answer",
        "content":[{"type":"output_text", "text":"last"}]});
    let appended = json!({"id":"new", "type":"message", "role":"assistant",
        "content":[{"type":"refusal", "refusal":"No."}]});
    for completed_fallback in [false, true] {
        let initial = vec![blank.clone(), reasoning.clone(), unknown.clone()];
        let parsed = terminal(if completed_fallback {
            json!([])
        } else {
            json!(initial)
        });
        let mut expected = parsed["response"].clone();
        expected["output"] = json!([last, reasoning, unknown, appended, no_id]);
        let fallback = if completed_fallback {
            initial
        } else {
            Vec::new()
        };
        let mut calls = 0;
        let events = finalize_completed_event(
            parsed,
            fallback,
            |_| {
                [&first, &appended, &last, &no_id]
                    .into_iter()
                    .cloned()
                    .inspect(|_| calls += 1)
            },
            &HashMap::new(),
        );
        assert_eq!(calls, 4);
        let response = response(&events);
        assert_eq!(response.provider_metadata.to_string(), expected.to_string());
        assert_eq!(response.messages.len(), 3);
        assert_eq!(response.messages[0].display_text(), "last");
        assert_eq!(response.messages[0].phase, Some(MessagePhase::FinalAnswer));
        assert_eq!(response.messages[2].display_text(), "No.");
        assert_eq!(
            response.messages[2].metadata["refusal_part_indices"],
            json!([0])
        );
    }
}

#[test]
fn lazy_reconstruction_does_not_change_terminal_error_precedence() {
    let invalid = json!({"type":"message", "role":"assistant", "phase":"invalid",
        "content":[{"type":"output_text", "text":"visible"}]});
    for (fields, expected) in [
        (json!({}), "unknown OpenAI message phase 'invalid'"),
        (
            json!({"status":"incomplete", "incomplete_details":{"reason":"max_output_tokens"}}),
            "Incomplete response returned, reason: max_output_tokens",
        ),
        (
            json!({"error":"provider error", "status":"incomplete"}),
            "OpenAI API error: \"provider error\"",
        ),
    ] {
        let mut parsed = terminal(json!([invalid]));
        parsed["response"]
            .as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        let events = finalize_completed_event(
            parsed,
            Vec::new(),
            |_| {
                iter::from_fn(|| panic!("the unchanged emittable guard wins before parsing errors"))
            },
            &HashMap::new(),
        );
        let ModelStreamEvent::Error { failure } = events else {
            panic!("terminal error");
        };
        assert_eq!(
            failure.message,
            format!("failed to parse final response: {expected}")
        );
    }
    // An API error still does not bypass repair of nonemittable output.
    let mut parsed = terminal(json!([]));
    parsed["response"]["error"] = json!("provider error");
    let mut calls = 0;
    let events = finalize_completed_event(
        parsed,
        Vec::new(),
        |_| {
            iter::from_fn(|| {
                calls += 1;
                None
            })
        },
        &HashMap::new(),
    );
    assert_eq!(calls, 1);
    assert!(matches!(events, ModelStreamEvent::Error { failure }
        if failure.message == "failed to parse final response: OpenAI API error: \"provider error\""));
}

#[test]
fn terminal_repair_keeps_ordered_parts_across_streams() {
    // A live stream consumes its first terminal. Repeat the same trace
    // from a fresh decoder, checking delta identities within each run.
    let repair = || {
        use super::super::stream_state::OpenAiStreamState;
        let mut state = OpenAiStreamState::default();
        let _ = state.translate(&json!({"type":"response.output_item.added", "output_index":2,
            "item":{"id":"later", "type":"message", "role":"assistant", "phase":"commentary", "content":[]}
        }).to_string());
        let later = state.translate(
            &json!({"type":"response.refusal.delta", "output_index":2,
            "item_id":"later", "content_index":1, "delta":"No."})
            .to_string(),
        );
        let [
            ModelStreamEvent::TextDelta {
                message_id: later_id,
                ..
            },
        ] = later.as_slice()
        else {
            panic!("later delta");
        };
        let earlier = state.translate(
            &json!({"type":"response.output_text.delta", "output_index":0,
            "item_id":"earlier", "content_index":0, "delta":"first"})
            .to_string(),
        );
        let [
            ModelStreamEvent::TextDelta {
                message_id: earlier_id,
                ..
            },
        ] = earlier.as_slice()
        else {
            panic!("earlier delta");
        };
        let _ = state.translate(
            &json!({"type":"response.output_text.delta", "output_index":2,
            "item_id":"later", "content_index":0, "delta":"before refusal"})
            .to_string(),
        );
        let end = state.translate(&terminal(json!([])).to_string());
        let response = response(end.as_ref().unwrap());
        assert_eq!(response.messages.len(), 2);
        assert_eq!(response.messages[0].id, *earlier_id);
        assert_eq!(response.messages[0].display_text(), "first");
        assert_eq!(response.messages[1].id, *later_id);
        assert_eq!(response.messages[1].phase, Some(MessagePhase::Commentary));
        assert_eq!(response.messages[1].display_text(), "before refusal\nNo.");
        assert_eq!(
            response.messages[1].metadata["refusal_part_indices"],
            json!([1])
        );
        response.provider_metadata.to_string()
    };
    assert_eq!(repair(), repair());
}

#[test]
fn long_reconstruction_replaces_the_first_duplicate_and_keeps_non_string_ids() {
    let mut output = vec![
        json!({"id":"same","v":0}),
        json!({"id":"same","v":1}),
        json!({"id":null}),
    ];
    let mut incoming: Vec<_> = (0..40).map(|n| json!({"id":n.to_string(),"v":n})).collect();
    incoming.extend([
        json!({"id":"same","v":2}),
        json!({"id":null,"v":3}),
        json!({"v":4}),
        json!({"v":5}),
    ]);
    super::merge_reconstructed(&mut output, incoming);
    assert_eq!(output.len(), 45);
    assert_eq!(output[0]["v"], 2);
    assert_eq!(output[1]["v"], 1);
    assert_eq!(output[2]["v"], 3);
    assert_eq!(output[42]["id"], "39");
    assert_eq!(&output[43..], &[json!({"v":4}), json!({"v":5})]);
}
