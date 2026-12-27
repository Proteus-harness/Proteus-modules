use std::collections::HashSet;

use proteus_contracts::{
    domain::{ToolCall, ToolSpec},
    model_standard::{
        CanonicalMessage, CanonicalModelRequest, CanonicalModelResponse, ContentPart,
        validate_model_response_against_request,
    },
    process_module::ProcessModuleError,
};

pub(crate) fn validate_model_response(
    workflow: &str,
    request: &CanonicalModelRequest,
    response: &CanonicalModelResponse,
) -> Result<(), ProcessModuleError> {
    validate_model_response_impl(workflow, request, response, true)
}

pub(crate) fn response_output_message<'a>(
    workflow: &str,
    response: &'a CanonicalModelResponse,
) -> Result<&'a CanonicalMessage, ProcessModuleError> {
    Ok(&response.messages[response_output_index(workflow, response)?])
}

pub(crate) fn into_response_output_message(
    workflow: &str,
    mut response: CanonicalModelResponse,
) -> Result<CanonicalMessage, ProcessModuleError> {
    let index = response_output_index(workflow, &response)?;
    Ok(response.messages.swap_remove(index))
}

pub(crate) fn response_output_index(
    workflow: &str,
    response: &CanonicalModelResponse,
) -> Result<usize, ProcessModuleError> {
    response
        .messages
        .iter()
        .rposition(|message| {
            message.parts.iter().any(|part| {
                matches!(&part.payload, ContentPart::Text { text } if !text.trim().is_empty())
            })
        })
        .or_else(|| response.messages.len().checked_sub(1))
        .ok_or_else(|| ProcessModuleError::new(format!("{workflow} returned no model messages")))
}

/// Upstream Codex turns an unsupported tool call into a failed tool output and
/// lets the model recover on the next sampling round. Structural protocol
/// errors stay fatal, but request visibility is handled by the Codex loop at
/// execution time so hidden tools are never invoked.
pub(crate) fn validate_codex_model_response(
    workflow: &str,
    request: &CanonicalModelRequest,
    response: &CanonicalModelResponse,
) -> Result<(), ProcessModuleError> {
    validate_model_response_impl(workflow, request, response, false)
}

fn validate_model_response_impl(
    workflow: &str,
    request: &CanonicalModelRequest,
    response: &CanonicalModelResponse,
    require_request_visible_tools: bool,
) -> Result<(), ProcessModuleError> {
    validate_model_response_against_request(request, response)
        .map_err(|error| ProcessModuleError::new(format!("{workflow} {error}")))?;
    if require_request_visible_tools && !response.tool_calls.is_empty() {
        validate_tool_calls_are_request_visible(workflow, &request.tools, &response.tool_calls)?;
    }
    Ok(())
}

fn validate_tool_calls_are_request_visible(
    workflow: &str,
    request_tools: &[ToolSpec],
    tool_calls: &[ToolCall],
) -> Result<(), ProcessModuleError> {
    let names = request_tools.iter().map(|tool| tool.name.as_str());
    if let Some(call) = first_invisible_call(names, tool_calls) {
        return Err(ProcessModuleError::new(format!(
            "{workflow} model requested tool '{}' that was not present in the model request",
            call.name
        )));
    }
    Ok(())
}

fn first_invisible_call<'a, 'b>(
    mut request_names: impl ExactSizeIterator<Item = &'a str>,
    tool_calls: &'b [ToolCall],
) -> Option<&'b ToolCall> {
    match tool_calls {
        [] => return None,
        [call] => return (!request_names.any(|name| name == call.name)).then_some(call),
        _ => {}
    }
    // Index the smaller side. A short call batch can stop scanning a long
    // catalog as soon as all its names are found.
    if request_names.len() <= tool_calls.len() {
        let visible_names = request_names.collect::<HashSet<_>>();
        return tool_calls
            .iter()
            .find(|call| !visible_names.contains(call.name.as_str()));
    }
    let mut missing: HashSet<_> = tool_calls.iter().map(|call| call.name.as_str()).collect();
    for name in request_names {
        missing.remove(name);
        if missing.is_empty() {
            return None;
        }
    }
    // Preserve the exact first-error order, independent of set iteration.
    tool_calls
        .iter()
        .find(|call| missing.contains(call.name.as_str()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use proteus_contracts::{
        domain::{ModelRef, ToolSafety},
        model_standard::{FinishReason, MessageRole},
    };
    use serde_json::json;

    #[test]
    fn visibility_stops_once_the_calls_are_found_and_keeps_first_missing_order() {
        let names: Vec<_> = (0..4096).map(|i| format!("tool-{i}")).collect();
        let calls = |targets: &[&str]| {
            targets
                .iter()
                .enumerate()
                .map(|(i, name)| ToolCall::new(i.to_string(), *name, json!({})))
                .collect::<Vec<_>>()
        };
        for (targets, expected_visits) in [
            (&["tool-0"][..], 1),
            (&["tool-4", "tool-0", "tool-4"][..], 5),
        ] {
            let visited = std::cell::Cell::new(0);
            let answer = first_invisible_call(
                names
                    .iter()
                    .map(String::as_str)
                    .inspect(|_| visited.set(visited.get() + 1)),
                &calls(targets),
            )
            .is_none();
            assert!(answer);
            assert_eq!(visited.get(), expected_visits);
        }
        let calls = calls(&["tool-2", "unknown-first", "tool-4", "unknown-later"]);
        for request in [&names[..], &names[..3], &names[..0]] {
            let first_unknown =
                first_invisible_call(request.iter().map(String::as_str), &calls).unwrap();
            assert_eq!(
                first_unknown.name,
                if request.is_empty() {
                    "tool-2"
                } else {
                    "unknown-first"
                }
            );
        }
    }

    #[test]
    fn responses_without_calls_still_require_valid_assistant_messages() {
        let mut request = CanonicalModelRequest::new(
            ModelRef::new("fixture", "test"),
            vec![CanonicalMessage::text(MessageRole::User, "one answer")],
        );
        for tool_count in [0, 256] {
            request.tools = (0..tool_count)
                .map(|i| {
                    ToolSpec::new(
                        format!("visible_{i}"),
                        "fixture",
                        json!({"type": "object"}),
                        ToolSafety::ReadOnly,
                    )
                })
                .collect();
            let mut response = CanonicalModelResponse::new(
                CanonicalMessage::text(MessageRole::Assistant, "answered"),
                vec![],
                FinishReason::Stop,
            );
            assert!(validate_model_response("fixture", &request, &response).is_ok());

            response.finish_reason = FinishReason::ToolCalls;
            assert_eq!(
                validate_model_response("fixture", &request, &response)
                    .unwrap_err()
                    .message,
                "fixture model response used finish_reason=ToolCalls without tool calls",
            );
            response.messages.clear();
            assert_eq!(
                validate_model_response("fixture", &request, &response)
                    .unwrap_err()
                    .message,
                "fixture model response must contain at least one message",
            );
        }
    }

    #[test]
    fn visibility_checks_follow_structure_for_nonempty_calls() {
        let request = CanonicalModelRequest::new(
            ModelRef::new("fixture", "test"),
            vec![CanonicalMessage::text(MessageRole::User, "one answer")],
        );
        let call = ToolCall::new("id", "fixture_not_visible", json!({}));
        let mut response = CanonicalModelResponse::new(
            CanonicalMessage::new(
                MessageRole::Assistant,
                vec![ContentPart::ToolCall { call: call.clone() }],
            ),
            vec![call],
            FinishReason::Stop,
        );
        assert_eq!(
            validate_model_response("fixture", &request, &response)
                .unwrap_err()
                .message,
            "fixture model response included tool calls with finish_reason=Stop",
        );
        response.finish_reason = FinishReason::ToolCalls;
        assert_eq!(
            validate_model_response("fixture", &request, &response)
                .unwrap_err()
                .message,
            "fixture model requested tool 'fixture_not_visible' that was not present in the model request",
        );
        assert!(validate_codex_model_response("fixture", &request, &response).is_ok());
    }
}
