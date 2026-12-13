use crate::SINGLE_LOOP_MODULE_ID;
use crate::{
    host::execute_tools,
    metadata::output_metadata_with_extra,
    output_text::{output_text_from_rendered, rendered_message_text},
    sampling::{SamplingStep, sample_step},
    scaffold::TurnScaffold,
    token_accounting::LastModelUsage,
    validation::response_output_message,
};
use proteus_contracts::{
    contracts::WorkflowFailure,
    model_standard::{CanonicalModelResponse, FinishReason},
    process_module::{
        ProcessModuleError, WorkflowModuleHostMut, WorkflowModuleInput, WorkflowModuleOutput,
    },
};
use serde_json::json;

const SYSTEM_INSTRUCTIONS: &str = "\
You are running inside a modular v0 agent skeleton. Answer normal conversational \
questions directly. Use tools only when they are necessary and only if they are \
included in the current tool list. If the user says they are testing the agent \
or tools, focus on the requested test and do not inspect the project unless \
asked. Do not call remember_fact for temporary test notes; use it only when the \
user explicitly asks you to remember a stable preference or durable project fact. \
Do not invent dates or times; omit them unless the user supplied them or you \
verified them with a tool.";
pub(crate) fn run_single_loop(
    mut input: WorkflowModuleInput,
    host: &mut WorkflowModuleHostMut<'_>,
    max_tool_rounds: usize,
) -> Result<WorkflowModuleOutput, WorkflowFailure> {
    crate::intents::instructions(&input).map_err(WorkflowFailure::from)?;
    let mut turn = TurnScaffold::begin(host, &mut input).map_err(WorkflowFailure::from)?;
    run_loop(&input, host, max_tool_rounds, &mut turn).map_err(|error| turn.failure(error))
}

fn run_loop(
    input: &WorkflowModuleInput,
    host: &mut WorkflowModuleHostMut<'_>,
    max_tool_rounds: usize,
    turn: &mut TurnScaffold,
) -> Result<WorkflowModuleOutput, ProcessModuleError> {
    let mut last_usage: Option<LastModelUsage> = None;

    let mut remaining = max_tool_rounds;
    loop {
        let forced_final = remaining == 0;
        let phase = if forced_final {
            "single_loop_final"
        } else {
            "single_loop"
        };
        let response = sample_step(
            input,
            host,
            turn,
            &mut last_usage,
            SamplingStep {
                phase,
                system_instructions: SYSTEM_INSTRUCTIONS,
                developer_instructions: None,
                disable_tools: forced_final,
            },
        )?;

        turn.model_messages
            .extend(response.messages.iter().cloned());
        let should_run_tools =
            response.finish_reason == FinishReason::ToolCalls && !response.tool_calls.is_empty();
        if forced_final || !should_run_tools {
            let text = checkpoint_output_text(turn, host, phase, response)?;
            let extra = if forced_final {
                json!({
                    "max_tool_rounds": max_tool_rounds,
                    "tool_round_limit_reached": true,
                })
            } else {
                json!({})
            };
            let metadata = output_metadata_with_extra(
                SINGLE_LOOP_MODULE_ID,
                input,
                &turn.model_messages,
                turn.context_chunks,
                turn.context_token_estimate,
                extra,
            );
            return turn.finish(host, text, metadata);
        }

        turn.persistent_messages.extend(response.messages);
        if let Some(usage) = response.usage {
            last_usage = Some(LastModelUsage {
                usage,
                message_count: turn.model_messages.len(),
            });
        }
        turn.checkpoint_tools(host, input, &response.tool_calls, phase)?;
        let results = execute_tools(host, input, response.tool_calls, phase)?;
        turn.append_tool_results(results)?;
        turn.checkpoint(host, &[])?;
        remaining -= 1;
    }
}

fn checkpoint_output_text(
    turn: &mut TurnScaffold,
    host: &WorkflowModuleHostMut<'_>,
    phase: &str,
    response: CanonicalModelResponse,
) -> Result<String, ProcessModuleError> {
    // Keep only the provider's rendered answer. Report selection errors
    // after the checkpoint, and use its acknowledged history for fallback.
    let rendered = response_output_message(phase, &response).map(rendered_message_text);
    turn.persistent_messages.extend(response.messages);
    turn.checkpoint(host, &[])?;
    Ok(output_text_from_rendered(
        rendered?,
        &turn.model_messages[turn.current_turn_messages_start..],
    ))
}
