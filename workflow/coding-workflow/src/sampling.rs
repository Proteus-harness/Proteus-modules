//! Shared sampling lifecycle for the non-streaming reference workflows.
//!
//! Phase selection and history/tool-result ownership remain with the caller.
use crate::{
    host::{complete_model, emit_event, request_from_state},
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
    let mut prepared = request_from_state(
        input,
        host,
        turn.request_history(),
        step.system_instructions,
        step.developer_instructions,
        step.phase,
        last_usage.as_ref(),
    )?;
    if turn.apply_compaction_report(
        prepared.compaction,
        prepared.preparation_target,
        &mut prepared.request.messages,
        PersistentRepair::Rebuild,
    )? {
        *last_usage = None;
        turn.checkpoint(host, &[])?;
        // Non-streaming sampling cannot update the turn during this call.
        // Lend the acknowledged projection, not the pre-checkpoint candidate.
        let mut loan = HistoryLoan {
            request: prepared.request,
            messages: &mut turn.model_messages,
        };
        loan.request.messages = std::mem::take(loan.messages);
        return sample_prepared(host, &mut loan.request, step);
    }
    sample_prepared(host, &mut prepared.request, step)
}

struct HistoryLoan<'a> {
    request: CanonicalModelRequest,
    messages: &'a mut Vec<CanonicalMessage>,
}

impl Drop for HistoryLoan<'_> {
    fn drop(&mut self) {
        *self.messages = std::mem::take(&mut self.request.messages);
    }
}

fn sample_prepared(
    host: &mut WorkflowModuleHostMut<'_>,
    request: &mut CanonicalModelRequest,
    step: SamplingStep<'_>,
) -> Result<CanonicalModelResponse, ProcessModuleError> {
    // Preserve preparation's selected-tool budget. Suppress tools only after
    // any history replacement has been acknowledged, as in the original loops.
    if step.disable_tools {
        request.tools.clear();
        request.tool_choice = ToolChoice::None;
    }
    emit_event(
        host,
        &Event::ModelRequestPrepared {
            model: request.model.clone(),
        },
    )?;
    let response = complete_model(host, request, step.phase)?;
    emit_event(
        host,
        &Event::ModelResponseReceived {
            finish_reason: response.finish_reason.clone(),
        },
    )?;
    validate_model_response(step.phase, request, &response)?;
    // Both loops need the validated messages, calls and usage, not the
    // raw provider envelope. Release it before projecting or saving history.
    Ok(response.with_provider_metadata(serde_json::Value::Null))
}
