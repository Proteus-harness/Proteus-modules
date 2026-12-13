use crate::{MAX_TOOL_ROUNDS, PLAN_EXECUTE_REVIEW_MODULE_ID};
use crate::{
    host::execute_or_handle_tool,
    metadata::{insert_metadata, output_metadata_with_extra, with_workflow_phase},
    output_text::{output_text_from_rendered, rendered_message_text},
    sampling::{SamplingStep, sample_step},
    scaffold::TurnScaffold,
    token_accounting::LastModelUsage,
    validation::response_output_message,
};
use proteus_contracts::{
    contracts::WorkflowFailure,
    model_standard::FinishReason,
    process_module::{
        ProcessModuleError, WorkflowModuleHostMut, WorkflowModuleInput, WorkflowModuleOutput,
    },
};
use serde_json::json;

/// Ограничение read-only tool loop в plan-фазе `coding.plan_execute_review`:
/// план имеет право посмотреть код, но не должен превращаться в execute.
const MAX_PLAN_TOOL_ROUNDS: usize = 3;
const PLAN_SYSTEM_INSTRUCTIONS: &str = "\
You are running inside a modular coding workflow. First form a concise internal \
plan, then use tools only when they are necessary, then produce a final answer \
after reviewing the result. If the user says they are testing the agent or tools, \
focus on the requested test and do not inspect the project unless asked. Do not \
call remember_fact for temporary test notes; use it only when the user explicitly \
asks you to remember a stable preference or durable project fact. Do not invent \
dates or times; omit them unless the user supplied them or you verified them with \
a tool.";
const PLAN_DEVELOPER_INSTRUCTIONS: &str = "\
Interview-first planning phase: clarify material requirements before writing \
the final plan. You may use read-only tools to discover facts. For broad or \
underspecified tasks, call request_user_input with one focused multiple-choice \
question before writing a staged plan; ask follow-up questions only after prior \
answers when the next question depends on them. If all material requirements \
are already clear, produce a concise actionable plan. Do not ask whether the \
plan is approved; the client handles approval after the final plan. Do not use \
write, shell, network, or mutation-oriented tools in this phase.";
const EXECUTE_DEVELOPER_INSTRUCTIONS: &str = "Execute phase: follow the plan, inspect relevant context, and use available tools when they are necessary. If you are ready to answer, provide a concise draft response without calling tools.";
const REVIEW_DEVELOPER_INSTRUCTIONS: &str = "Review phase: produce the final user-facing answer. Mention what changed or what you found, and call out verification gaps if no verification was possible. Do not request tools in this phase.";

pub(crate) fn run_plan_execute_review(
    mut input: WorkflowModuleInput,
    host: &mut WorkflowModuleHostMut<'_>,
) -> Result<WorkflowModuleOutput, WorkflowFailure> {
    crate::intents::reject(&input).map_err(WorkflowFailure::from)?;
    let mut turn = TurnScaffold::begin(host, &mut input).map_err(WorkflowFailure::from)?;
    run_loop(&input, host, &mut turn).map_err(|error| turn.failure(error))
}

enum DraftPhase {
    Plan,
    Execute,
}

// Return the number of tool rounds and the private text's finish reason, if any.
// Plan gets a final text-only attempt; execute may exhaust its budget without a draft.
fn run_phase(
    input: &WorkflowModuleInput,
    host: &mut WorkflowModuleHostMut<'_>,
    turn: &mut TurnScaffold,
    last_usage: &mut Option<LastModelUsage>,
    stage: DraftPhase,
) -> Result<(usize, Option<FinishReason>), ProcessModuleError> {
    let (phase, developer, attempts) = match stage {
        DraftPhase::Plan => (
            "plan",
            PLAN_DEVELOPER_INSTRUCTIONS,
            MAX_PLAN_TOOL_ROUNDS + 1,
        ),
        DraftPhase::Execute => ("execute", EXECUTE_DEVELOPER_INSTRUCTIONS, MAX_TOOL_ROUNDS),
    };
    let planning = matches!(stage, DraftPhase::Plan);
    for round in 0..attempts {
        let force_text = planning && round == MAX_PLAN_TOOL_ROUNDS;
        let response = sample_step(
            input,
            host,
            turn,
            last_usage,
            SamplingStep {
                phase,
                system_instructions: PLAN_SYSTEM_INSTRUCTIONS,
                developer_instructions: Some(developer),
                disable_tools: force_text,
            },
        )?;
        let run_tools = !force_text
            && response.finish_reason == FinishReason::ToolCalls
            && !response.tool_calls.is_empty();
        let messages = response.messages.into_iter().map(|message| {
            if planning {
                with_workflow_phase(message, PLAN_EXECUTE_REVIEW_MODULE_ID, phase)
            } else {
                message
            }
        });
        let start = turn.model_messages.len();
        if run_tools {
            let saved = turn.persistent_messages.len();
            turn.persistent_messages.extend(messages);
            turn.model_messages
                .extend_from_slice(&turn.persistent_messages[saved..]);
        } else {
            turn.model_messages.extend(messages);
        }
        if let Some(usage) = response.usage {
            *last_usage = Some(LastModelUsage {
                usage,
                message_count: turn.model_messages.len(),
            });
        }
        if !run_tools {
            // Both private phases survive durable ACKs without entering public history.
            make_private_projection(&mut turn.model_messages[start..]);
            return Ok((round, Some(response.finish_reason)));
        }
        turn.checkpoint_tools(host, input, &response.tool_calls, phase)?;
        for call in response.tool_calls {
            let result = execute_or_handle_tool(host, input, &call, phase)?;
            turn.append_tool_results(std::iter::once(result))?;
            turn.checkpoint(host, &[])?;
        }
    }
    Ok((attempts, None))
}

fn run_loop(
    input: &WorkflowModuleInput,
    host: &mut WorkflowModuleHostMut<'_>,
    turn: &mut TurnScaffold,
) -> Result<WorkflowModuleOutput, ProcessModuleError> {
    let mut last_usage = None;
    let (plan_tool_rounds_used, _) =
        run_phase(input, host, turn, &mut last_usage, DraftPhase::Plan)?;
    let (_, draft_finish_reason) =
        run_phase(input, host, turn, &mut last_usage, DraftPhase::Execute)?;

    let final_response = sample_step(
        input,
        host,
        turn,
        &mut last_usage,
        SamplingStep {
            phase: "review",
            system_instructions: PLAN_SYSTEM_INSTRUCTIONS,
            developer_instructions: Some(REVIEW_DEVELOPER_INSTRUCTIONS),
            disable_tools: true,
        },
    )?;

    // Keep the provider's answer across the checkpoint without copying its
    // entire message. The fallback still uses the acknowledged history.
    let text = rendered_message_text(response_output_message("review", &final_response)?);
    turn.model_messages
        .extend(final_response.messages.iter().cloned());
    turn.persistent_messages.extend(final_response.messages);
    turn.checkpoint(host, &[])?;
    let text = output_text_from_rendered(
        text,
        &turn.model_messages[turn.current_turn_messages_start..],
    );
    let metadata = output_metadata_with_extra(
        PLAN_EXECUTE_REVIEW_MODULE_ID,
        input,
        &turn.model_messages,
        turn.context_chunks,
        turn.context_token_estimate,
        json!({
            "max_tool_rounds": MAX_TOOL_ROUNDS,
            "tool_round_limit_reached": draft_finish_reason.is_none(),
            "draft_finish_reason": draft_finish_reason,
            "max_plan_tool_rounds": MAX_PLAN_TOOL_ROUNDS,
            "plan_tool_rounds_used": plan_tool_rounds_used,
            "phases": ["plan", "execute", "review"],
        }),
    );
    turn.finish(host, text, metadata)
}

/// A private phase projection must not reuse the provider's durable identities.
/// Empty-part messages retain the existing ACK/compaction classification limit.
fn make_private_projection(messages: &mut [proteus_contracts::model_standard::CanonicalMessage]) {
    use proteus_contracts::model_standard::{PartProvenance, PartScope};

    for message in messages {
        let source = message.id;
        message.id = proteus_contracts::domain::new_message_id();
        insert_metadata(
            &mut message.metadata,
            [("workflow_private_source_message", json!(source))],
        );
        for part in &mut message.parts {
            part.part_id = proteus_contracts::domain::new_part_id();
            part.provenance = PartProvenance::Runtime;
            part.scope = PartScope::Request;
        }
    }
}
