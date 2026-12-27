use super::*;
use crate::model_standard::{InstructionBlock, InstructionKind};

#[test]
fn request_rejects_opaque_parts_instead_of_silently_dropping_them() {
    for format in [
        "anthropic.messages.redacted_thinking",
        "other.provider.block",
    ] {
        let request = CanonicalModelRequest::new(
            ModelRef::new("openai", "fixture"),
            vec![CanonicalMessage::new(
                MessageRole::Assistant,
                vec![ContentPart::Opaque {
                    format: format.to_owned(),
                    data: json!({"type": "redacted_thinking", "data": "opaque+/="}),
                }],
            )],
        );
        let error = to_openai_request(&request).unwrap_err().to_string();
        assert!(
            error.contains("openai.responses does not support opaque format"),
            "{error}"
        );
        assert!(error.contains(format), "{error}");
    }
}

#[test]
fn moved_input_array_preserves_provider_json_bytes_and_order() {
    let mut request = CanonicalModelRequest::new(
        ModelRef::new("openai", "fixture"),
        vec![
            CanonicalMessage::new(
                MessageRole::User,
                vec![
                    ContentPart::Text {
                        text: " first\n".into(),
                    },
                    ContentPart::Text {
                        text: "second".into(),
                    },
                ],
            ),
            CanonicalMessage::text(MessageRole::Assistant, "reply"),
        ],
    );
    request.tool_choice = ToolChoice::None;
    request.limits.max_output_tokens = None;
    let expected = json!({
        "model": "fixture",
        "input": [
            {"type": "message", "role": "user", "content": [
                {"type": "input_text", "text": " first\n"},
                {"type": "input_text", "text": "second"},
            ]},
            {"type": "message", "role": "assistant", "content": [
                {"type": "output_text", "text": "reply"},
            ]},
        ],
        "tool_choice": "none",
        "parallel_tool_calls": true,
        "store": false,
        "temperature": 0.0,
        "include": [],
    });
    let body = to_openai_request(&request).unwrap();
    assert_eq!(body, expected);
    // Value equality alone does not check key order with preserve_order enabled.
    assert_eq!(body.to_string(), expected.to_string());
}

#[test]
fn client_metadata_keeps_sorted_keys_and_request_overrides_profile() {
    let profile = OpenAiModelProfile::from_provider_config(&json!({
        "client_metadata": {"z_profile":"profile", "a_shared":"original"}
    }))
    .unwrap();
    let mut request = CanonicalModelRequest::new(ModelRef::new("openai", "fixture"), vec![]);

    let rendered = |request: &CanonicalModelRequest, profile: &OpenAiModelProfile| {
        crate::adapters::openai::request::to_openai_request_with_cache(
            request,
            &OpenAiPromptCacheConfig::default(),
            profile,
        )
        .unwrap()
    };
    let empty_profile = OpenAiModelProfile::from_provider_config(&json!({})).unwrap();
    assert!(
        rendered(&request, &empty_profile)
            .get("client_metadata")
            .is_none()
    );
    assert_eq!(
        rendered(&request, &profile)["client_metadata"].to_string(),
        r#"{"a_shared":"original","z_profile":"profile"}"#
    );

    request
        .client_metadata
        .insert("c_request".into(), "запрос 🦀".into());
    request
        .client_metadata
        .insert("a_shared".into(), String::new());
    assert_eq!(
        rendered(&request, &empty_profile)["client_metadata"].to_string(),
        r#"{"a_shared":"","c_request":"запрос 🦀"}"#
    );
    assert_eq!(
        rendered(&request, &profile)["client_metadata"].to_string(),
        r#"{"a_shared":"","c_request":"запрос 🦀","z_profile":"profile"}"#
    );
    assert_eq!(profile.client_metadata["a_shared"], "original");
}

#[test]
fn request_preserves_instruction_order_and_file_content_without_mutating_source() {
    use crate::domain::{ContextChunk, ContextRenderMode};
    let search_context = "hit é🦀\n\"quoted\"\r\n".repeat(16_384);
    let request = CanonicalModelRequest::new(
        ModelRef::new("openai", "fixture"),
        vec![CanonicalMessage::new(
            MessageRole::User,
            vec![
                ContentPart::FileRef {
                    path: "src/пример.rs".into(),
                    content: Some("  fn main() {}\n\n".into()),
                },
                ContentPart::FileRef {
                    path: "missing.txt".into(),
                    content: None,
                },
                ContentPart::Context {
                    chunk: ContextChunk::new("repo", "  exact\n")
                        .with_render_mode(ContextRenderMode::Verbatim),
                },
                ContentPart::Context {
                    chunk: ContextChunk::new("search", &search_context)
                        .with_path("src/lib.rs".into()),
                },
            ],
        )],
    )
    .with_instructions(vec![
        InstructionBlock::new(InstructionKind::System, "low", 1),
        InstructionBlock::new(InstructionKind::Developer, " high first\n", 100),
        InstructionBlock::new(InstructionKind::System, " \n\t", 255),
        InstructionBlock::new(InstructionKind::Project, "high second", 100),
    ]);
    let source = serde_json::to_value(&request).unwrap();
    let body = to_openai_request(&request).unwrap();
    assert_eq!(body["instructions"], " high first\n\n\nhigh second\n\nlow");
    assert_eq!(body["input"][2]["content"][0]["text"], "  exact\n");
    assert_eq!(
        body["input"][3]["content"][0]["text"],
        format!("Context from search (src/lib.rs):\n{search_context}")
    );
    assert_eq!(
        body["input"][0]["content"][0]["text"],
        "File reference: src/пример.rs\n  fn main() {}\n\n"
    );
    assert_eq!(
        body["input"][1]["content"][0]["text"],
        "File reference: missing.txt\n"
    );
    assert_eq!(serde_json::to_value(&request).unwrap(), source);

    // A diagnostic fallback must see exactly the same instruction prefix.
    let profile = OpenAiModelProfile::from_provider_config(&json!({})).unwrap();
    let mut retried = request.clone();
    let encode = |req: &mut CanonicalModelRequest, keep| {
        request::encode_request(req, &OpenAiPromptCacheConfig::default(), &profile, keep).unwrap()
    };
    let first = encode(&mut retried, true);
    assert_eq!(serde_json::to_value(&retried).unwrap(), source);
    assert_eq!(first["instructions"], body["instructions"]);
    assert_eq!(encode(&mut retried, false).to_string(), first.to_string());

    let blank = request.with_instructions(vec![InstructionBlock::new(
        InstructionKind::System,
        " \n\t",
        255,
    )]);
    assert!(
        to_openai_request(&blank)
            .unwrap()
            .get("instructions")
            .is_none()
    );
}

#[test]
fn reasoning_history_keeps_wire_bytes_on_fallback_and_owned_requests() {
    let mut request = CanonicalModelRequest::new(
        ModelRef::new("openai", "fixture"),
        vec![CanonicalMessage::new(
            MessageRole::Assistant,
            vec![
                ContentPart::ReasoningSummary {
                    text: "  Шаг 1\n".into(),
                },
                ContentPart::Reasoning {
                    text: "\t ".into(),
                    signature: Some("opaque+/=".into()),
                },
                ContentPart::Reasoning {
                    text: "ok".into(),
                    signature: Some(String::new()),
                },
            ],
        )],
    );
    let original = serde_json::to_vec(&request).unwrap();
    let profile = OpenAiModelProfile::from_provider_config(&json!({})).unwrap();
    let encode = |req: &mut CanonicalModelRequest, keep| {
        request::encode_request(req, &OpenAiPromptCacheConfig::default(), &profile, keep).unwrap()
    };
    let first = encode(&mut request, true);
    let expected = json!([
        {"type":"reasoning","summary":[{"type":"summary_text","text":"  Шаг 1\n"}],"encrypted_content":null},
        {"type":"reasoning","summary":[],"encrypted_content":"opaque+/="},
        {"type":"reasoning","summary":[{"type":"summary_text","text":"ok"}],"encrypted_content":""}
    ]);
    assert_eq!(first["input"].to_string(), expected.to_string());
    assert_eq!(serde_json::to_vec(&request).unwrap(), original);
    assert_eq!(encode(&mut request, false).to_string(), first.to_string());
}

#[test]
fn rendered_tool_calls_keep_argument_bytes_and_wire_key_order() {
    // Replay preserves even malformed raw provider arguments, byte for byte.
    let raw = " {bad \"пример\"\n";
    let args = json!({"z": [42], "a": "строка\t"});
    let encoded = args.to_string();
    let freeform = "  заметка\n🦀 ";
    let req = |calls: Vec<ToolCall>| {
        CanonicalModelRequest::new(
            ModelRef::new("openai", "fixture"),
            vec![CanonicalMessage::new(
                MessageRole::Assistant,
                calls
                    .into_iter()
                    .map(|call| ContentPart::ToolCall { call })
                    .collect(),
            )],
        )
    };
    let large = json!({"text": format!(" {}\n🦀\t", "x".repeat(512 * 1024))});
    let encoded_large = large.to_string();
    let request = req(vec![
        ToolCall::new("call_raw", "fixture_fn", json!({"ignored":true})).with_raw_arguments(raw),
        ToolCall::new("call_json", "fixture_fn", args),
        ToolCall::new("call_large", "fixture_fn", large),
        ToolCall::new("call_note", "fixture_note", json!({"input":freeform}))
            .with_surface(ToolCallSurface::Freeform),
    ]);
    let expected = json!([
        {"type":"function_call","call_id":"call_raw","name":"fixture_fn","arguments":raw},
        {"type":"function_call","call_id":"call_json","name":"fixture_fn","arguments":encoded},
        {"type":"function_call","call_id":"call_large","name":"fixture_fn","arguments":encoded_large},
        {"type":"custom_tool_call","call_id":"call_note","name":"fixture_note","input":freeform},
    ]);
    let client = OpenAiResponsesClient::from_provider_config(json!({})).unwrap();
    let mut retry = request.clone();
    let streamed = client
        .encode_body(&mut retry, ResponseMode::StreamWithFallback)
        .unwrap();
    assert_eq!(retry, request);
    assert_eq!(streamed["input"], expected);
    let body = client
        .encode_body(&mut retry, ResponseMode::Complete)
        .unwrap();
    assert!(
        body["input"].to_string() == expected.to_string(),
        "tool argument bytes or wire order changed"
    );

    let invalid = req(vec![
        ToolCall::new("bad", "fixture_note", json!({"input":42}))
            .with_surface(ToolCallSurface::Freeform),
    ]);
    assert_eq!(
        to_openai_request(&invalid).unwrap_err().to_string(),
        "freeform tool call 'fixture_note' requires string arg 'input'"
    );
}

#[test]
fn tool_result_type_uses_the_latest_preceding_call_or_function_default() {
    use crate::domain::ToolResult;
    let call = |id: &str, surface| {
        CanonicalMessage::new(
            MessageRole::Assistant,
            vec![ContentPart::ToolCall {
                call: ToolCall::new(id, "fixture", json!({"input":"data"})).with_surface(surface),
            }],
        )
    };
    let result = |id: &str| {
        CanonicalMessage::new(
            MessageRole::Tool,
            vec![ContentPart::ToolResult {
                result: ToolResult::ok(id.to_owned(), "done"),
            }],
        )
    };
    let request = CanonicalModelRequest::new(
        ModelRef::new("openai", "fixture"),
        vec![
            result("reused"),
            call("reused", ToolCallSurface::Freeform),
            call("stays-freeform", ToolCallSurface::Freeform),
            result("orphan"),
            result("reused"),
            call("reused", ToolCallSurface::Function),
            result("reused"),
            result("stays-freeform"),
            call("reused", ToolCallSurface::Freeform)
                .with_metadata(json!({"private":"not on the wire"})),
            result("reused"),
            result("stays-freeform"),
        ],
    );
    let profile = OpenAiModelProfile::from_provider_config(&json!({})).unwrap();
    let mut retry = request.clone();
    let encode = |req: &mut CanonicalModelRequest, keep| {
        request::encode_request(req, &OpenAiPromptCacheConfig::default(), &profile, keep).unwrap()
    };
    let body = encode(&mut retry, true);
    assert_eq!(
        serde_json::to_vec(&retry).unwrap(),
        serde_json::to_vec(&request).unwrap()
    );
    let owned = encode(&mut retry, false);
    assert_eq!(owned.to_string(), body.to_string());
    assert!(!owned.to_string().contains("not on the wire"));
    let projected = body["input"].as_array().unwrap();
    assert_eq!(projected.len(), request.messages.len());
    for (index, kind, id) in [
        (0, "function_call_output", "reused"),
        (3, "function_call_output", "orphan"),
        (4, "custom_tool_call_output", "reused"),
        (6, "function_call_output", "reused"),
        (7, "custom_tool_call_output", "stays-freeform"),
        (9, "custom_tool_call_output", "reused"),
        (10, "custom_tool_call_output", "stays-freeform"),
    ] {
        assert_eq!(
            projected[index].to_string(),
            json!({
                "type": kind, "call_id": id, "output": "done"
            })
            .to_string()
        );
    }
}

#[test]
fn owned_file_and_patch_items_match_retry_wire_and_move_patch_bytes() {
    use super::request::to_openai_input;
    use crate::domain::Patch;

    let content = "++ let αξία = \"проверка\"; 🌲\r\n"
        .repeat(32_768)
        .into_boxed_str()
        .into_string();
    let pointer = content.as_ptr();
    let mut messages = vec![CanonicalMessage::new(
        MessageRole::Assistant,
        vec![
            ContentPart::FileRef {
                path: "src/файл.rs".into(),
                content: Some("abc\r\nλ".repeat(130_000)),
            },
            ContentPart::Patch {
                patch: Patch::new(content),
            },
            ContentPart::FileRef {
                path: "absent.txt".into(),
                content: None,
            },
        ],
    )];
    let mut replay = messages.clone();
    let backup = serde_json::to_vec(&replay).unwrap();
    let retry_body = to_openai_input(&mut replay, true, true, true, true).unwrap();
    assert_eq!(serde_json::to_vec(&replay).unwrap(), backup);

    let body = to_openai_input(&mut messages, true, true, true, false).unwrap();
    assert_eq!(
        serde_json::to_vec(&body).unwrap(),
        serde_json::to_vec(&retry_body).unwrap()
    );
    assert!(messages[0].parts.is_empty());
    let patch = body[1]["content"][0]["text"].as_str().unwrap();
    assert_eq!(patch.as_ptr(), pointer);
    assert_eq!(
        body[2]["content"][0]["text"].as_str(),
        Some("File reference: absent.txt\n")
    );
}
