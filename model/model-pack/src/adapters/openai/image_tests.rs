use super::{
    OpenAiPromptCacheConfig,
    model_profile::OpenAiModelProfile,
    request::{encode_request, to_openai_request},
};
use crate::{
    adapters::test_images::{self, TOOL_GIF, TOOL_PNG},
    domain::{ModelRef, ToolCall, ToolCallSurface, ToolResult},
    model_standard::{CanonicalMessage, CanonicalModelRequest, ContentPart, MessageRole},
};

#[test]
fn local_image_is_encoded_as_image_input_and_missing_file_fails_explicitly() {
    let (folder, request) = test_images::local_image("openai");
    let body = to_openai_request(&request).unwrap();
    assert_eq!(body["input"][0]["content"][0]["type"], "input_image");
    assert_eq!(
        body["input"][0]["content"][0]["image_url"],
        format!("data:image/png;base64,{TOOL_PNG}")
    );
    assert_eq!(body["input"][0]["content"][1]["text"], "Describe");
    // A saved assistant caption keeps its phase when the image precedes the text.
    let mut assistant = request.clone();
    assistant.messages[0].role = MessageRole::Assistant;
    assistant.messages[0].phase = Some(crate::model_standard::MessagePhase::Commentary);
    let body = to_openai_request(&assistant).unwrap();
    assert_eq!(body["input"][0]["phase"], "commentary");
    folder.close().unwrap();
    assert!(
        format!("{:#}", to_openai_request(&request).unwrap_err())
            .contains("cannot read attached image")
    );
}

fn tool_result_body(
    result: ToolResult,
    surface: ToolCallSurface,
    supports_image_input: bool,
) -> anyhow::Result<serde_json::Value> {
    let profile = OpenAiModelProfile::from_provider_config(&serde_json::json!({
        "capabilities": { "supports_image_input": supports_image_input, "supports_freeform_tools": true }
    }))?;
    let request = CanonicalModelRequest::new(
        ModelRef::new("openai", "vision"),
        vec![
            CanonicalMessage::new(
                MessageRole::Assistant,
                vec![ContentPart::ToolCall {
                    call: ToolCall::new(
                        "image-call",
                        "inspect",
                        serde_json::json!({ "input": "inspect" }),
                    )
                    .with_surface(surface),
                }],
            ),
            CanonicalMessage::new(MessageRole::Tool, vec![ContentPart::ToolResult { result }]),
        ],
    );
    let cache = OpenAiPromptCacheConfig::default();
    let mut replayable = request.clone();
    let first = encode_request(&mut replayable, &cache, &profile, true);
    assert_eq!(replayable, request);
    let owned = encode_request(&mut replayable, &cache, &profile, false);
    let wire = |result: &anyhow::Result<serde_json::Value>| {
        result
            .as_ref()
            .map(ToString::to_string)
            .map_err(ToString::to_string)
    };
    assert_eq!(wire(&first), wire(&owned));
    owned
}

#[test]
fn function_and_custom_outputs_keep_text_and_image_order() {
    for (surface, output_type) in [
        (ToolCallSurface::Function, "function_call_output"),
        (ToolCallSurface::Freeform, "custom_tool_call_output"),
    ] {
        let result = test_images::mixed_images();
        let result = result.with_metadata(serde_json::json!({"private": "not for the model"}));
        let body = tool_result_body(result, surface, true).unwrap();
        assert_eq!(body["input"].as_array().unwrap().len(), 2);
        assert_eq!(
            body["input"][1],
            serde_json::json!({
                "type": output_type, "call_id": "image-call",
                "output": [
                    { "type": "input_text", "text": "Tool caption" },
                    { "type": "input_image", "image_url": format!("data:image/png;base64,{TOOL_PNG}"), "detail": "auto" },
                    { "type": "input_image", "image_url": format!("data:image/gif;base64,{TOOL_GIF}"), "detail": "auto" }
                ]
            })
        );
    }
}

#[test]
fn image_results_keep_error_precedence_and_content_only_fallback() {
    for surface in [ToolCallSurface::Function, ToolCallSurface::Freeform] {
        for (result, expected) in test_images::image_status_cases() {
            assert_eq!(result.text_or_status(), expected);
            let body = tool_result_body(result, surface, true).unwrap();
            let output = &body["input"][1]["output"];
            assert_eq!(
                output[0],
                serde_json::json!({ "type": "input_text", "text": expected })
            );
            assert_eq!(
                output[1]["image_url"],
                format!("data:image/png;base64,{TOOL_PNG}")
            );
            assert_eq!(output.as_array().unwrap().len(), 2);
        }
    }
}

#[test]
fn disabled_image_capability_rejects_both_tool_output_surfaces() {
    for surface in [ToolCallSurface::Function, ToolCallSurface::Freeform] {
        let result = ToolResult::ok("image-call".into(), "Tool caption")
            .with_content(vec![test_images::png()]);
        let error = tool_result_body(result, surface, false).unwrap_err();
        assert!(error.to_string().contains("image input is disabled"));
    }
}

#[test]
fn non_image_results_keep_string_wire_shape_without_image_capability() {
    for (surface, output_type) in [
        (ToolCallSurface::Function, "function_call_output"),
        (ToolCallSurface::Freeform, "custom_tool_call_output"),
    ] {
        for result in test_images::non_image_results() {
            let expected = result.text_or_status();
            let body = tool_result_body(result, surface, false).unwrap();
            assert_eq!(
                body["input"][1],
                serde_json::json!({
                    "type": output_type, "call_id": "image-call", "output": expected,
                })
            );
        }
    }
}
