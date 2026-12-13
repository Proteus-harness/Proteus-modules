use super::request::to_anthropic_request;
use crate::{
    adapters::test_images::{self, TOOL_GIF, TOOL_PNG},
    domain::{ModelRef, ToolCall, ToolResult},
    model_standard::{CanonicalMessage, CanonicalModelRequest, ContentPart, MessageRole},
};

#[test]
fn local_image_is_encoded_as_base64_image_block_before_text() {
    let (folder, request) = test_images::local_image("anthropic");
    let body = to_anthropic_request(&request).unwrap();
    assert_eq!(
        body["messages"][0]["content"][0],
        serde_json::json!({"type":"image", "source":{"type":"base64","media_type":"image/png","data":TOOL_PNG}})
    );
    assert_eq!(body["messages"][0]["content"][1]["text"], "Describe");
    folder.close().unwrap();
    assert!(
        format!("{:#}", to_anthropic_request(&request).unwrap_err())
            .contains("cannot read attached image")
    );
}

fn tool_result_request(result: ToolResult, role: MessageRole) -> CanonicalModelRequest {
    CanonicalModelRequest::new(
        ModelRef::new("anthropic", "vision"),
        vec![
            CanonicalMessage::new(
                MessageRole::Assistant,
                vec![ContentPart::ToolCall {
                    call: ToolCall::new("image-call", "inspect", serde_json::json!({})),
                }],
            ),
            CanonicalMessage::new(role, vec![ContentPart::ToolResult { result }]),
            CanonicalMessage::new(
                MessageRole::User,
                vec![ContentPart::Text {
                    text: "Continue".into(),
                }],
            ),
        ],
    )
}

#[test]
fn tool_images_preserve_text_order_and_result_grouping_in_both_message_paths() {
    for role in [MessageRole::Tool, MessageRole::User] {
        let result = test_images::mixed_images();
        let body = to_anthropic_request(&tool_result_request(result, role)).unwrap();
        assert_eq!(body["messages"].as_array().unwrap().len(), 2);
        assert_eq!(body["messages"][1]["role"], "user");
        assert_eq!(
            body["messages"][1]["content"],
            serde_json::json!([
                {
                    "type": "tool_result", "tool_use_id": "image-call", "is_error": false,
                    "content": [
                        { "type": "text", "text": "Tool caption" },
                        { "type": "image", "source": { "type": "base64", "media_type": "image/png", "data": TOOL_PNG } },
                        { "type": "image", "source": { "type": "base64", "media_type": "image/gif", "data": TOOL_GIF } }
                    ]
                },
                { "type": "text", "text": "Continue" }
            ])
        );
    }
}

#[test]
fn image_results_keep_error_precedence_and_content_only_fallback() {
    for (result, expected) in test_images::image_status_cases() {
        let is_error = !result.ok;
        assert_eq!(result.text_or_status(), expected);
        let body = to_anthropic_request(&tool_result_request(result, MessageRole::Tool)).unwrap();
        let block = &body["messages"][1]["content"][0];
        assert_eq!(block["is_error"], is_error);
        assert_eq!(
            block["content"][0],
            serde_json::json!({ "type": "text", "text": expected })
        );
        assert_eq!(block["content"][1]["source"]["data"], TOOL_PNG);
        assert_eq!(block["content"].as_array().unwrap().len(), 2);
    }
}

#[test]
fn non_image_results_keep_string_wire_shape_and_text_semantics() {
    for result in test_images::non_image_results() {
        let expected = result.text_or_status();
        let is_error = !result.ok;
        let body = to_anthropic_request(&tool_result_request(result, MessageRole::Tool)).unwrap();
        assert_eq!(
            body["messages"][1]["content"][0],
            serde_json::json!({
                "type": "tool_result", "tool_use_id": "image-call", "content": expected, "is_error": is_error,
            })
        );
    }
}
