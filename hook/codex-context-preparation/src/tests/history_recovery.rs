use super::*;
use proteus_contracts::model_standard::PartScope;

#[test]
fn above_trigger_with_only_request_context_returns_original_messages_without_sampling() {
    let mut messages = vec![
        CanonicalMessage::text(MessageRole::User, "workspace instructions"),
        CanonicalMessage::text(MessageRole::Tool, "request-only result")
            .with_tool_call_id("call".into()),
    ];
    for message in &mut messages {
        message.parts[0].scope = PartScope::Request;
    }
    for remote in [false, true] {
        let mut host = TestHost::unavailable();
        let prepared = input(messages.clone(), 500).preparation();
        let config =
            crate::config::CompactorConfig::parse(&json!({"trigger_tokens": 100})).unwrap();
        let output = compact_algorithm(prepared, &config, remote, &mut host).unwrap();
        assert!(!output.changed);
        assert_eq!(output.messages, messages);
        assert_eq!(
            output.skipped_reason.as_deref(),
            Some("no_persistent_history_to_compact")
        );
        assert_eq!(output.token_estimate, Some(500));
        assert!(host.requests.lock().unwrap().is_empty());
    }
}

#[test]
fn request_tool_pairs_are_summarized_not_reinjected_without_their_calls() {
    for call_scope in [PartScope::Conversation, PartScope::Request] {
        for compact in [false, true] {
            let mut context = CanonicalMessage::text(MessageRole::User, "workspace context");
            context.parts[0].scope = PartScope::Request;
            let mut marker = CanonicalMessage::text(
                MessageRole::User,
                "<turn_aborted>interrupted</turn_aborted>",
            );
            marker.parts[0].scope = PartScope::Request;
            let mut call = CanonicalMessage::new(
                MessageRole::Assistant,
                vec![ContentPart::ToolCall {
                    call: ToolCall::new("old-call", "read_file", json!({"path":"old"})),
                }],
            );
            call.parts[0].scope = call_scope;
            let mut result = CanonicalMessage::new(
                MessageRole::Tool,
                vec![ContentPart::ToolResult {
                    result: ToolResult::error("old-call".into(), "aborted"),
                }],
            )
            .with_tool_call_id("old-call".into());
            result.parts[0].scope = PartScope::Request;
            let messages = vec![
                context.clone(),
                CanonicalMessage::text(MessageRole::User, "previous request"),
                call.clone(),
                result.clone(),
                marker.clone(),
                CanonicalMessage::text(MessageRole::User, "continue"),
            ];
            let mut host = TestHost::with_response("summary");
            let prepared = input(messages.clone(), if compact { 500 } else { 0 });
            let original = prepared.clone().preparation();
            let output = compact_with_host(prepared, &mut host);
            proteus_contracts::contracts::validate_context_preparation_output(&original, &output)
                .unwrap();
            assert_eq!(output.changed, compact);
            if compact {
                assert!(
                    !output
                        .messages
                        .iter()
                        .flat_map(|message| &message.parts)
                        .any(|part| matches!(
                            part.payload,
                            ContentPart::ToolCall { .. } | ContentPart::ToolResult { .. }
                        ))
                );
                assert!(output.messages.contains(&context));
                assert!(output.messages.contains(&marker));
                let requests = host.requests.lock().unwrap();
                assert_eq!(requests.len(), 1);
                assert!(requests[0].messages.contains(&call));
                assert!(requests[0].messages.contains(&result));
            } else {
                assert_eq!(output.messages, messages);
                assert!(host.requests.lock().unwrap().is_empty());
            }
        }
    }
}
