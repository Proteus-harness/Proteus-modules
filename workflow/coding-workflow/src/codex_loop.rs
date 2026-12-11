use proteus_contracts::{
    contracts::WorkflowFailure,
    domain::Event,
    model_standard::FinishReason,
    process_module::{
        ProcessModuleError, WorkflowModuleHostMut, WorkflowModuleInput, WorkflowModuleOutput,
    },
};
use serde_json::{Value, json};

use crate::{
    codex_sampling::complete_sampling_request,
    codex_tools::CodexToolRun,
    config::StreamRetryConfig,
    host::{
        PreparedRequest, emit_event, first_sampling_request, pre_turn_request,
        request_from_state_with_instruction_blocks,
    },
    metadata::output_metadata_with_extra,
    model_context::preflight_estimate_hint,
    output_text::message_text,
    scaffold::{PersistentRepair, TurnScaffold},
    token_accounting::LastModelUsage,
    validation::{response_output_message, validate_codex_model_response},
};

pub(crate) fn run_codex_loop(
    mut input: WorkflowModuleInput,
    host: &mut WorkflowModuleHostMut<'_>,
    module_id: &str,
) -> Result<WorkflowModuleOutput, WorkflowFailure> {
    super::intents::instructions(&input).map_err(WorkflowFailure::from)?;
    let stream_retry = StreamRetryConfig::from_config(&input.config)?;
    let mut turn =
        TurnScaffold::begin_without_context(host, &mut input).map_err(WorkflowFailure::from)?;
    super::codex_recovery::prepare_interrupted_turns(
        &mut turn.model_messages,
        &input.runtime.interrupted_turns,
    );
    super::history::normalize_missing_tool_outputs(&mut turn.model_messages);
    match run_loop(&input, host, module_id, &mut turn, stream_retry) {
        Ok((text, metadata)) => turn
            .finish(host, text, metadata)
            .map_err(|error| turn.failure(error)),
        Err(error) => Err(turn.failure(error)),
    }
}

fn run_loop(
    input: &WorkflowModuleInput,
    host: &mut WorkflowModuleHostMut<'_>,
    module_id: &str,
    turn: &mut TurnScaffold,
    stream_retry: StreamRetryConfig,
) -> Result<(String, Value), ProcessModuleError> {
    let mut tools = CodexToolRun::default();
    let mut last_usage: Option<LastModelUsage> = None;
    let mut context_hint = preflight_estimate_hint(&input.runtime.model_context);

    let (mut first_request, context_position) = if input.runtime.continuation.is_some() {
        // Resume the full preceding candidate; the original user is already anchored.
        (None, 0)
    } else {
        // Admission already persisted the current user. It must not participate in
        // the pre-turn summary or be truncated before the first coding request.
        let current_user_position =
            crate::history::current_user_index(&turn.model_messages, turn.current_user_message_id)
                .ok_or_else(|| {
                    ProcessModuleError::new("pre-turn history dropped the current user message")
                })?;
        let mut prepared = pre_turn_request(
            input,
            host,
            &turn.model_messages[..current_user_position],
            context_hint,
        )?;
        let mut compacted = std::mem::take(&mut prepared.request.messages);
        if prepared
            .compaction
            .as_ref()
            .is_some_and(|report| report.changed)
        {
            compacted.push(turn.model_messages[current_user_position].clone());
        }
        let changed = turn.apply_compaction_report(
            prepared.compaction.as_ref(),
            prepared.preparation_target.as_ref(),
            &mut compacted,
            PersistentRepair::ReplaceAfter,
        )?;
        if changed {
            context_hint = None;
            turn.checkpoint(host, &[])?;
        }
        let context_position = if changed {
            crate::history::current_user_index(&turn.model_messages, turn.current_user_message_id)
                .unwrap()
        } else {
            0
        };
        // Native compaction needs the same model-visible tools as sampling.
        // Keep that selection and its controls; only messages change after
        // appending the current user and injecting fresh request context.
        (Some(prepared.request), context_position)
    };
    turn.inject_context(host, input, context_position)?;
    let mut first_sampling = true;

    loop {
        let mut prepared = if first_sampling {
            first_sampling = false;
            if let Some(mut request) = first_request.take() {
                request.messages = turn.model_messages.clone();
                PreparedRequest {
                    request,
                    compaction: None,
                    preparation_target: None,
                }
            } else {
                first_sampling_request(input, host, &turn.model_messages, None)?
            }
        } else {
            request_from_state_with_instruction_blocks(
                input,
                host,
                &turn.model_messages,
                input.runtime.instructions.clone(),
                None,
                "codex_loop",
                last_usage.as_ref(),
                context_hint,
            )?
        };
        if turn.apply_compaction_report(
            prepared.compaction.as_ref(),
            prepared.preparation_target.as_ref(),
            &mut prepared.request.messages,
            PersistentRepair::ReplaceAfter,
        )? {
            last_usage = None;
            context_hint = None;
            turn.checkpoint(host, &[])?;
            prepared.request.messages = turn.model_messages.clone();
        }
        let mut request = prepared.request;
        let response =
            complete_sampling_request(host, input, turn, &mut request, stream_retry, &mut tools)?;
        emit_event(
            host,
            &Event::ModelResponseReceived {
                finish_reason: response.finish_reason.clone(),
            },
        )?;
        validate_codex_model_response("codex_loop", &request, &response)?;
        // Streaming, usage accounting, and response validation have finished.
        drop(request);

        let should_run_tools =
            response.finish_reason == FinishReason::ToolCalls && !response.tool_calls.is_empty();
        let model_requests_follow_up = response.end_turn == Some(false);
        let assistant_message = response_output_message("codex_loop", &response)?;
        if let Some(usage) = response.usage.clone() {
            context_hint = None;
            last_usage = Some(LastModelUsage {
                usage,
                message_count: turn
                    .model_messages
                    .len()
                    .saturating_sub(response.tool_calls.len()),
            });
        }

        if should_run_tools {
            turn.checkpoint(host, &[])?;
            continue;
        }
        turn.checkpoint(host, &[])?;
        if model_requests_follow_up {
            continue;
        }

        let text = message_text(assistant_message);
        let metadata = output_metadata_with_extra(
            module_id,
            input,
            &turn.model_messages,
            turn.context_chunks,
            turn.context_token_estimate,
            json!({
                "tool_rounds": tools.tool_rounds,
                "phases": ["turn_loop"],
                "executed_tools": tools.executed_tools,
            }),
        );
        return Ok((text, metadata));
    }
}
