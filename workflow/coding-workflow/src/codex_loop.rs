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
    host::{PreparedRequest, RequestStage, emit_event, emit_token_usage, request_from_state},
    metadata::{output_metadata_with_extra, with_workflow_phase},
    model_context::preflight_estimate_hint,
    sampling::with_sampling_history,
    scaffold::{PersistentRepair, TurnScaffold},
    token_accounting::LastModelUsage,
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
    turn.recover(&input.runtime.interrupted_turns);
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
    let runtime_blocks = turn.instructions.len();

    let (mut first_request, context_position) = if input.runtime.continuation.is_some() {
        // Resume the full preceding candidate; the original user is already anchored.
        (None, 0)
    } else {
        // Admission already persisted the current user. It must not participate in
        // the pre-turn summary or be truncated before the first coding request.
        let user_id = turn.current_user_message_id;
        let instructions = std::mem::take(&mut turn.instructions);
        let (mut prepared, manual, empty) = turn.with_model(|messages| {
            let position =
                crate::history::current_user_index(messages, user_id).ok_or_else(|| {
                    ProcessModuleError::new("pre-turn history dropped the current user message")
                })?;
            let manual = config.manual_compact
                && input.runtime.intent.is_none()
                && is_compact_command(&messages[position]);
            let stage = if manual {
                RequestStage::ManualCompact { context_hint }
            } else {
                RequestStage::CodexPreTurn { context_hint }
            };
            // Normally only the admitted user is excluded. No tail allocation
            // unless recovery also inserted later rows.
            let prefix = PreTurnPrefix::new(messages, position);
            let mut prepared = request_from_state(
                input,
                host,
                crate::host::RequestHistory::fresh(prefix.messages, instructions),
                stage,
            )?;
            if prepared
                .compaction
                .as_ref()
                .is_some_and(|report| report.changed)
            {
                // Both the pending replacement and rollback own this anchor until ACK.
                prepared.request.messages.reserve_exact(1);
                prepared
                    .request
                    .messages
                    .push(prefix.current.as_ref().unwrap().clone());
            }
            Ok::<_, ProcessModuleError>((prepared, manual, position == 0))
        })?;
        let changed = turn.apply_compaction_report(
            prepared.compaction,
            prepared.preparation_target,
            &mut prepared.request.messages,
            PersistentRepair::ReplaceAfter,
        )?;
        if changed {
            context_hint = None;
            turn.checkpoint(host, &[])?;
        }
        if manual {
            // The preparation ACK is the durability boundary. Never include
            // the receipt in the replacement or send another model request.
            let receipt = compact_receipt(input, module_id, turn, changed, empty);
            if changed {
                // No sample follows /compact. Estimate the acknowledged history
                // plus the receipt, using the same controls and opaque-part
                // estimates as a normal request. Never charge provider usage.
                turn.with_model(|messages| {
                    with_sampling_history(&mut prepared.request, messages, |request| {
                        emit_token_usage(host, request, None, "manual_compact")
                    })
                })?;
            }
            return Ok(receipt);
        }
        let context_position = if changed {
            turn.current_turn_messages_start - 1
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
                turn.prepare_request(
                    input,
                    host,
                    RequestStage::CodexFirst {
                        trigger_tokens: None,
                    },
                )?
            }
        } else {
            turn.prepare_request(
                input,
                host,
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
        // Keep only the original runtime blocks. Intent and dynamic tool
        // instructions are selected anew for the next sampling request.
        turn.instructions = std::mem::take(&mut request.instructions);
        turn.instructions.truncate(runtime_blocks);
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
                        message_count: turn.model_len().saturating_sub(tool_count),
                    });
                }
                (None, false)
            }
            Sample::Final {
                text,
                history_checkpointed,
                ..
            } => (Some(text), history_checkpointed),
        };
        if !history_checkpointed {
            turn.checkpoint(host, &[])?;
        }
        let Some(text) = text else { continue };
        let mut metadata = output_metadata_with_extra(
            module_id,
            input,
            turn.model_token_estimate(),
            turn.context_chunks,
            turn.context_token_estimate,
            json!({
                "tool_rounds": tools.tool_rounds,
                "phases": ["turn_loop"],
            }),
        );
        metadata["executed_tools"] = Value::Array(tools.executed_tools);
        return Ok((text, metadata));
    }
}

struct PreTurnPrefix<'a> {
    messages: &'a mut Vec<CanonicalMessage>,
    current: Option<CanonicalMessage>,
    later: Vec<CanonicalMessage>,
}

impl<'a> PreTurnPrefix<'a> {
    fn new(messages: &'a mut Vec<CanonicalMessage>, position: usize) -> Self {
        let later = messages.split_off(position + 1);
        let current = messages.pop();
        Self {
            messages,
            current,
            later,
        }
    }
}

impl Drop for PreTurnPrefix<'_> {
    fn drop(&mut self) {
        self.messages.push(self.current.take().unwrap());
        self.messages.append(&mut self.later);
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
    turn.append_shared_messages([with_workflow_phase(receipt, module_id, "manual_compact")]);
    let metadata = output_metadata_with_extra(
        module_id,
        input,
        crate::token_accounting::estimate_message_tokens(&turn.persistent_messages),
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
