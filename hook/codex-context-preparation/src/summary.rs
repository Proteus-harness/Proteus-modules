use proteus_contracts::{
    domain::{ResponseFormat, ToolChoice},
    model_standard::{
        CanonicalMessage, CanonicalModelRequest, CanonicalModelResponse, FinishReason, MessageRole,
    },
    process_module::{HookModuleHost, ProcessModuleError},
};

use crate::{
    host_call::{ensure_not_cancelled, suppress_stream_deltas},
    message_text::summary_text,
};

/// OpenAI Codex prompt template, pinned at 67cc3c318dc8b5532db6ade4182b1dc6f3870889.
pub(crate) const COMPACTION_PROMPT: &str = include_str!("upstream/compact_prompt.md");

pub(crate) fn try_model_summary(
    template: Option<&CanonicalModelRequest>,
    summary_history: &mut Vec<CanonicalMessage>,
    host: &mut dyn HookModuleHost,
) -> Result<String, ProcessModuleError> {
    ensure_not_cancelled(host)?;
    let template = template
        .ok_or_else(|| compaction_error("Codex summary requires a model request template"))?;
    let request_json = model_summary_request_json(template, summary_history)?;
    // Release the wire body before validating and rendering the owned response.
    let response: CanonicalModelResponse = {
        let response_json = host.complete_model_json(request_json)?;
        ensure_not_cancelled(host)?;
        serde_json::from_str(response_json.as_str()).map_err(|error| {
            compaction_error(format!(
                "codex compaction model returned invalid response JSON: {error}"
            ))
        })?
    };
    let message = validate_summary_response(&response).map_err(compaction_error)?;
    Ok(summary_text(message))
}

fn validate_summary_response(
    response: &CanonicalModelResponse,
) -> Result<Option<&CanonicalMessage>, String> {
    if response.finish_reason != FinishReason::Stop {
        return Err(format!(
            "codex compaction model must finish with Stop, got {:?}",
            response.finish_reason
        ));
    }
    if !response.tool_calls.is_empty() {
        return Err("codex compaction model must not request tools".to_owned());
    }

    // `get_last_assistant_message_from_turn` in the pinned Codex source walks
    // the completed turn backwards. The response is that completed turn here.
    Ok(response
        .messages
        .iter()
        .rev()
        .find(|message| message.role == MessageRole::Assistant))
}

fn model_summary_request_json(
    template: &CanonicalModelRequest,
    summary_history: &mut Vec<CanonicalMessage>,
) -> Result<String, ProcessModuleError> {
    // Preserve the pending model request's model, base instructions, reasoning,
    // cache, limits, sampling, metadata and client metadata. Local Codex builds
    // a default Prompt then replaces only its input and base instructions.
    // The summary replaces messages and excludes tools. Copy only the controls
    // it actually inherits, rather than cloning and then discarding both large
    // payloads from the pending request.
    let mut request = CanonicalModelRequest::new(template.model.clone(), Vec::new())
        .with_instructions(template.instructions.clone())
        .with_sampling(template.sampling.clone())
        .with_reasoning(template.reasoning.clone())
        .with_limits(template.limits.clone())
        .with_cache(template.cache.clone())
        .with_client_metadata(template.client_metadata.clone())
        .with_metadata(template.metadata.clone());
    request.tool_choice = ToolChoice::None;
    request.response_format = ResponseFormat::Text;
    request.limits.max_output_tokens = None;
    suppress_stream_deltas(&mut request);
    // Recovery owns the history for retries. Lend it to the exact wire request,
    // then restore it (even on a serialization error) before calling the host.
    request.messages = std::mem::take(summary_history);
    request.messages.reserve_exact(1);
    request
        .messages
        .push(CanonicalMessage::text(MessageRole::User, COMPACTION_PROMPT));
    let encoded = serde_json::to_string(&request);
    request.messages.pop();
    *summary_history = request.messages;
    encoded.map_err(|error| compaction_error(error.to_string()))
}

fn compaction_error(message: impl Into<String>) -> ProcessModuleError {
    ProcessModuleError::new(message)
}

#[cfg(test)]
pub(crate) fn validate_summary_response_for_test(
    response: &CanonicalModelResponse,
) -> Result<String, String> {
    validate_summary_response(response).map(|message| {
        message
            .and_then(crate::message_text::message_text)
            .unwrap_or_default()
            .into_owned()
    })
}
