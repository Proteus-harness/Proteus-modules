//! Shared history loans and the lifecycle of non-streaming reference workflows.
//!
//! Phase selection and history/tool-result ownership remain with the caller.
use crate::{
    host::{RequestStage, complete_model, emit_event, ensure_not_cancelled},
    output_text::fallback_text_from_reversed_messages,
    scaffold::{PersistentRepair, TurnScaffold},
    token_accounting::LastModelUsage,
    validation::validate_model_response,
};
use proteus_contracts::{
    domain::{Event, ToolChoice},
    model_standard::{CanonicalMessage, CanonicalModelRequest, CanonicalModelResponse},
    process_module::{ProcessModuleError, WorkflowModuleHostMut, WorkflowModuleInput},
};

pub(crate) struct SamplingStep<'a> {
    pub phase: &'a str,
    pub system_instructions: &'a str,
    pub developer_instructions: Option<&'a str>,
    pub disable_tools: bool,
}

pub(crate) fn sample_step(
    input: &WorkflowModuleInput,
    host: &mut WorkflowModuleHostMut<'_>,
    turn: &mut TurnScaffold,
    last_usage: &mut Option<LastModelUsage>,
    step: SamplingStep<'_>,
) -> Result<CanonicalModelResponse, ProcessModuleError> {
    let sample = |request: &mut CanonicalModelRequest| {
        // Disable tools only after any history replacement is acknowledged.
        if step.disable_tools {
            request.tools.clear();
            request.tool_choice = ToolChoice::None;
        }
        sample_prepared(host, request, step.phase)
    };
    let runtime_blocks = turn.instructions.len();
    let mut prepared = turn.prepare_request(
        input,
        host,
        RequestStage::Workflow {
            phase: step.phase,
            system: step.system_instructions,
            developer: step.developer_instructions,
            last_usage: last_usage.as_ref(),
        },
    )?;
    if turn.apply_compaction_report(
        prepared.compaction,
        prepared.preparation_target,
        &mut prepared.request.messages,
        PersistentRepair::Rebuild,
    )? {
        *last_usage = None;
        turn.checkpoint(host, &[])?;
    }
    let response =
        turn.with_model(|messages| with_sampling_history(&mut prepared.request, messages, sample))?;
    // Workflow stages put their system block before the runtime instructions.
    turn.instructions = prepared.request.instructions;
    turn.instructions.truncate(runtime_blocks + 1);
    turn.instructions.remove(0);
    Ok(response)
}

/// Every sample, including reconnects, borrows the latest acknowledged view.
/// Stream dispatch only needs controls and tools once startup completes.
pub(super) fn with_sampling_history<T>(
    request: &mut CanonicalModelRequest,
    messages: &mut Vec<CanonicalMessage>,
    sample: impl FnOnce(&mut CanonicalModelRequest) -> T,
) -> T {
    debug_assert!(request.messages.is_empty());
    request.messages = std::mem::take(messages);
    let loan = HistoryLoan { request, messages };
    sample(loan.request)
}

struct HistoryLoan<'a> {
    request: &'a mut CanonicalModelRequest,
    messages: &'a mut Vec<CanonicalMessage>,
}

impl Drop for HistoryLoan<'_> {
    fn drop(&mut self) {
        *self.messages = std::mem::take(&mut self.request.messages);
    }
}

pub(crate) fn sample_prepared(
    host: &WorkflowModuleHostMut<'_>,
    request: &CanonicalModelRequest,
    phase: &str,
) -> Result<CanonicalModelResponse, ProcessModuleError> {
    emit_event(
        host,
        &Event::ModelRequestPrepared {
            model: request.model.clone(),
        },
    )?;
    let response = complete_model(host, request, phase)?;
    // A non-streaming completion may return after Stop. Its usage is still
    // accounted for, but the answer must not reach validation or history.
    ensure_not_cancelled(host)?;
    emit_event(
        host,
        &Event::ModelResponseReceived {
            finish_reason: response.finish_reason.clone(),
        },
    )?;
    validate_model_response(phase, request, &response)?;
    // Callers consume the validated response, not the raw provider envelope.
    Ok(response.with_provider_metadata(serde_json::Value::Null))
}

/// Persist the final response before rendering a fallback from acknowledged history.
/// Callers choose whether a display-selection error precedes the checkpoint.
pub(crate) fn checkpoint_output_text(
    turn: &mut TurnScaffold,
    host: &WorkflowModuleHostMut<'_>,
    response: CanonicalModelResponse,
    rendered: Result<Option<String>, ProcessModuleError>,
) -> Result<String, ProcessModuleError> {
    turn.append_shared_messages(response.messages);
    turn.checkpoint(host, &[])?;
    if let Some(text) = rendered? {
        return Ok(text);
    }
    let start = turn.current_turn_messages_start;
    Ok(fallback_text_from_reversed_messages(
        turn.model_suffix_rev(start),
    ))
}
