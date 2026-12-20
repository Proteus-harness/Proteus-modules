use proteus_contracts::{
    contracts::WorkflowFailure,
    domain::Event,
    model_standard::{
        CanonicalMessage, CanonicalPart, ContentPart, MessageRole, PartProvenance, PartScope,
    },
    process_module::{
        ProcessModuleError, WorkflowModuleHostMut, WorkflowModuleInput, WorkflowModuleOutput,
    },
};
use serde_json::{Value, json};

use crate::{
    codex_sampling::complete_sampling_request,
    codex_stream::Sample,
    codex_tools::CodexToolRun,
    config::CodexLoopConfig,
    host::{PreparedRequest, RequestStage, emit_event, request_from_state},
    metadata::{output_metadata_with_extra, with_workflow_phase},
    model_context::preflight_estimate_hint,
    output_text::into_message_text,
    scaffold::{PersistentRepair, TurnScaffold},
    token_accounting::LastModelUsage,
    validation::into_response_output_message,
};

pub(crate) fn run_codex_loop(
    mut input: WorkflowModuleInput,
    host: &mut WorkflowModuleHostMut<'_>,
    module_id: &str,
) -> Result<WorkflowModuleOutput, WorkflowFailure> {
    super::intents::instructions(&input).map_err(WorkflowFailure::from)?;
    let config = CodexLoopConfig::from_config(&input.config)?;
    let mut turn =
        TurnScaffold::begin_without_context(host, &mut input).map_err(WorkflowFailure::from)?;
    super::codex_recovery::prepare_interrupted_turns(
        &mut turn.model_messages,
        &input.runtime.interrupted_turns,
    );
    super::history::normalize_missing_tool_outputs(&mut turn.model_messages);
    match run_loop(&input, host, module_id, &mut turn, config) {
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
    config: CodexLoopConfig,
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
        let manual = config.manual_compact
            && input.runtime.intent.is_none()
            && is_compact_command(&turn.model_messages[current_user_position]);
        let stage = if manual {
            RequestStage::ManualCompact { context_hint }
        } else {
            RequestStage::CodexPreTurn { context_hint }
        };
        // Exclude the current user and any later rows without cloning the prefix.
        let current = turn.model_messages.split_off(current_user_position);
        let prepared = request_from_state(
            input,
            host,
            crate::host::RequestHistory::fresh(&mut turn.model_messages),
            stage,
        );
        turn.model_messages.extend(current);
        let mut prepared = prepared?;
        let mut compacted = std::mem::take(&mut prepared.request.messages);
        if prepared
            .compaction
            .as_ref()
            .is_some_and(|report| report.changed)
        {
            compacted.push(turn.model_messages[current_user_position].clone());
        }
        let changed = turn.apply_compaction_report(
            prepared.compaction,
            prepared.preparation_target,
            &mut compacted,
            PersistentRepair::ReplaceAfter,
        )?;
        if changed {
            context_hint = None;
            turn.checkpoint(host, &[])?;
        }
        if manual {
            // The preparation ACK is the durability boundary. Never include
            // the receipt in the replacement or send another model request.
            return Ok(compact_receipt(
                input,
                module_id,
                turn,
                changed,
                current_user_position == 0,
            ));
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
            if let Some(request) = first_request.take() {
                PreparedRequest {
                    request,
                    compaction: None,
                    preparation_target: None,
                }
            } else {
                request_from_state(
                    input,
                    host,
                    turn.request_history(),
                    RequestStage::CodexFirst {
                        trigger_tokens: None,
                    },
                )?
            }
        } else {
            request_from_state(
                input,
                host,
                turn.request_history(),
                RequestStage::CodexFollowUp {
                    last_usage: last_usage.as_ref(),
                    context_hint,
                },
            )?
        };
        if turn.apply_compaction_report(
            prepared.compaction,
            prepared.preparation_target,
            &mut prepared.request.messages,
            PersistentRepair::ReplaceAfter,
        )? {
            last_usage = None;
            context_hint = None;
            turn.checkpoint(host, &[])?;
            // Stream startup will borrow the acknowledged projection.
        }
        let mut request = prepared.request;
        let response =
            complete_sampling_request(host, input, turn, &mut request, config, &mut tools)?;
        // The stream validated the terminal response before accepting it;
        // usage accounting was the last consumer of the request.
        drop(request);
        emit_event(
            host,
            &Event::ModelResponseReceived {
                finish_reason: response.finish_reason(),
            },
        )?;

        let (text, history_checkpointed) = match response {
            Sample::FollowUp {
                usage, tool_count, ..
            } => {
                if let Some(usage) = usage {
                    context_hint = None;
                    last_usage = Some(LastModelUsage {
                        usage,
                        message_count: turn.model_messages.len().saturating_sub(tool_count),
                    });
                }
                (None, false)
            }
            Sample::Final {
                response,
                history_checkpointed,
            } => {
                // Never publish the display text if the checkpoint fails.
                let message = into_response_output_message("codex_loop", response)?;
                (Some(into_message_text(message)), history_checkpointed)
            }
        };
        if !history_checkpointed {
            turn.checkpoint(host, &[])?;
        }
        let Some(text) = text else { continue };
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

fn is_compact_command(message: &CanonicalMessage) -> bool {
    matches!(message.parts.as_slice(), [part] if
        message.role == MessageRole::User
            && part.provenance == PartProvenance::User
            && part.scope == PartScope::Conversation
            && matches!(&part.payload, ContentPart::Text { text } if text == "/compact"))
}

fn compact_receipt(
    input: &WorkflowModuleInput,
    module_id: &str,
    turn: &mut TurnScaffold,
    changed: bool,
    empty: bool,
) -> (String, Value) {
    let text = match (changed, empty) {
        (true, _) => "Контекст сжат и сохранён.",
        (false, true) => "Пока нечего сжимать.",
        (false, false) => "Контекст остался без изменений.",
    };
    // As with other deterministic workflows, finish commits a normal assistant
    // suffix. Mark its author explicitly so later scans can identify it.
    let receipt = CanonicalMessage::from_parts(
        MessageRole::Assistant,
        vec![CanonicalPart::new(
            PartProvenance::Runtime,
            PartScope::Conversation,
            ContentPart::Text { text: text.into() },
        )],
    );
    turn.persistent_messages
        .push(with_workflow_phase(receipt, module_id, "manual_compact"));
    let metadata = output_metadata_with_extra(
        module_id,
        input,
        &turn.persistent_messages,
        0,
        None,
        json!({
            "tool_rounds": 0,
            "phases": ["manual_compact"],
            "executed_tools": [],
            "compacted": changed,
        }),
    );
    (text.into(), metadata)
}
