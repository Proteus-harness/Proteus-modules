use proteus_contracts::{
    contracts::{
        ContextPreparationInput, ContextPreparationOutput, ContextPreparationResult,
        ContextPreparationTarget, ToolSelectionOutput, ToolSelectionRequest,
    },
    domain::{
        AgentTask, CacheHints, ContextBundle, Event, HistoryCompactionReport, ToolCall, ToolResult,
    },
    model_standard::{
        CanonicalMessage, CanonicalModelRequest, CanonicalModelResponse, InstructionBlock,
        InstructionKind, TokenUsage, input_estimates::ModelInputEstimate,
    },
    process_module::{ProcessModuleError, WorkflowModuleHostMut, WorkflowModuleInput},
};

use super::{
    dynamic_tools,
    history::is_history_ref,
    metadata::{cache_routing_key, insert_metadata},
    token_accounting::{LastModelUsage, preflight_token_estimate, request_token_usage_snapshot},
};

pub(super) struct RequestHistory<'a> {
    pub(super) messages: &'a mut Vec<CanonicalMessage>,
    pub(super) continuation_estimate: Option<&'a ModelInputEstimate>,
    pub(super) instructions: Vec<InstructionBlock>,
}

impl<'a> RequestHistory<'a> {
    pub(super) fn fresh(
        messages: &'a mut Vec<CanonicalMessage>,
        instructions: Vec<InstructionBlock>,
    ) -> Self {
        Self {
            messages,
            continuation_estimate: None,
            instructions,
        }
    }
}

pub(super) struct PreparedRequest {
    pub(super) request: CanonicalModelRequest,
    pub(super) compaction: Option<HistoryCompactionReport>,
    pub(super) preparation_target: Option<ContextPreparationTarget>,
}

// A resumed first sample uses the accepted history. Only preparation stages
// can pass estimates to the compactor; only the first sample can bypass it.
pub(super) enum RequestStage<'a> {
    Workflow {
        phase: &'a str,
        system: &'a str,
        developer: Option<&'a str>,
        last_usage: Option<&'a LastModelUsage>,
    },
    CodexPreTurn {
        context_hint: Option<u32>,
    },
    ManualCompact {
        context_hint: Option<u32>,
    },
    CodexFirst {
        trigger_tokens: Option<u32>,
    },
    CodexFollowUp {
        last_usage: Option<&'a LastModelUsage>,
        context_hint: Option<u32>,
    },
}

pub(super) fn request_from_state(
    input: &WorkflowModuleInput,
    host: &WorkflowModuleHostMut<'_>,
    history: RequestHistory<'_>,
    stage: RequestStage<'_>,
) -> Result<PreparedRequest, ProcessModuleError> {
    let mut instructions = history.instructions;
    let (phase, developer_instructions) = match stage {
        RequestStage::Workflow {
            phase,
            system,
            developer,
            ..
        } => {
            // Runtime blocks keep their order between the workflow base and phase instructions.
            instructions.insert(
                0,
                InstructionBlock::new(InstructionKind::System, system, 100),
            );
            (phase, developer)
        }
        _ => ("codex_loop", None),
    };
    if let Some(text) = super::intents::instructions(input)? {
        instructions.push(InstructionBlock::new(InstructionKind::Developer, text, 95));
    }
    let (selection, dynamic_tools_enabled) = select_request_tools(host, input, phase)?;
    if let Some(developer_instructions) = developer_instructions {
        instructions.push(InstructionBlock::new(
            InstructionKind::Developer,
            developer_instructions,
            90,
        ));
    }
    if dynamic_tools_enabled {
        instructions.push(InstructionBlock::new(
            InstructionKind::Developer,
            dynamic_tools::INSTRUCTIONS,
            80,
        ));
    }
    let mut request = CanonicalModelRequest::new(
        input
            .runtime
            .model_ref
            .clone()
            .ok_or_else(|| ProcessModuleError::new("this workflow requires a model"))?,
        Vec::new(),
    )
    .with_instructions(instructions)
    .with_tools(selection.tools)
    .with_reasoning(input.runtime.reasoning.clone())
    .with_cache(CacheHints::new(true, true).with_routing_key(cache_routing_key(input)));
    // Прокидываем потолок окна из capabilities в лимиты запроса, чтобы снимок
    // TokenUsageUpdated нёс max_input_tokens (хост-шейпер правит свою копию
    // уже после того, как module собрал снимок, поэтому делаем это здесь).
    request.limits.max_input_tokens = input.runtime.max_input_tokens;
    let mut prepare = |request, reason, last_usage, hint| {
        compact_messages(
            input,
            host,
            request,
            history.messages,
            reason,
            last_usage,
            hint,
        )
    };
    let PreparedRequest {
        mut request,
        compaction,
        preparation_target,
    } = match stage {
        RequestStage::Workflow { last_usage, .. } => prepare(request, phase, last_usage, None)?,
        RequestStage::CodexPreTurn { context_hint } => {
            prepare(request, "codex_pre_turn", None, context_hint)?
        }
        RequestStage::ManualCompact { context_hint } => {
            prepare(request, "manual", None, context_hint)?
        }
        RequestStage::CodexFirst { .. } => PreparedRequest {
            request,
            compaction: None,
            preparation_target: None,
        },
        RequestStage::CodexFollowUp {
            last_usage,
            context_hint,
        } => prepare(request, phase, last_usage, context_hint)?,
    };
    // Advisory estimates travel with the preparation report, never the durable
    // canonical payload. Continuations reuse their recorded report without a new
    // provider callback or another context preparation.
    let changed = compaction.as_ref().is_some_and(|report| report.changed);
    let estimates = compaction
        .as_ref()
        .and_then(|report| ModelInputEstimate::from_metadata(&report.metadata))
        .or_else(|| history.continuation_estimate.cloned());
    if let Some(mut estimates) = estimates {
        if !estimates.parts.is_empty() {
            estimates.retain_for(if changed {
                &request.messages
            } else {
                history.messages
            });
        }
        estimates.write_metadata(&mut request.metadata);
    }
    // Порог автокомпакта считает компактор (он владеет конфигом), а возвращает
    // его в отчёте. Кладём в metadata запроса, чтобы снимок взял именно его —
    // тогда метка на индикаторе контекста совпадает с реальным триггером.
    let trigger = match stage {
        RequestStage::CodexFirst { trigger_tokens } => trigger_tokens,
        _ => compaction.as_ref().and_then(|report| report.trigger_tokens),
    };
    if let Some(trigger) = trigger {
        insert_metadata(
            &mut request.metadata,
            [("compaction_trigger_tokens", trigger.into())],
        );
    }
    // Keep counters off the provider's client metadata. A compaction or a
    // follow-up without usage can leave an older estimate in last_usage;
    // only bind a sample to a result when its entire suffix is still here.
    if let RequestStage::CodexFollowUp {
        last_usage: Some(last),
        ..
    } = stage
        && !changed
        && let Some(suffix) = history.messages.get(last.message_count..)
        && suffix
            .iter()
            .all(|m| m.role == proteus_contracts::model_standard::MessageRole::Tool)
    {
        insert_metadata(
            &mut request.metadata,
            [(
                "previous_model_usage",
                serde_json::json!({
                    "resultId": suffix.last().map(|message| message.id),
                    "inputTokens": last.usage.input_tokens,
                    "outputTokens": last.usage.output_tokens,
                    "cachedInputTokens": last.usage.cached_input_tokens,
                    "reasoningOutputTokens": last.usage.reasoning_output_tokens,
                }),
            )],
        );
    }
    // Telemetry селектора (hidden count, saved schema tokens и т.п.) не должна
    // теряться на workflow-границе: кладём её в metadata запроса, откуда её
    // видят снимки usage и event log.
    if !selection.metadata.is_null() {
        insert_metadata(
            &mut request.metadata,
            [("tool_selection", selection.metadata)],
        );
    }
    Ok(PreparedRequest {
        request,
        compaction,
        preparation_target,
    })
}

pub(super) fn execute_or_handle_tool(
    host: &WorkflowModuleHostMut<'_>,
    input: &WorkflowModuleInput,
    call: &ToolCall,
    phase: &str,
) -> Result<ToolResult, ProcessModuleError> {
    if dynamic_tools::is_meta_tool(&call.name) {
        dynamic_tools::handle_meta_tool_call(host, input, call, phase)
    } else {
        execute_tool(host, input, call)
    }
}

fn compact_messages(
    input: &WorkflowModuleInput,
    host: &WorkflowModuleHostMut<'_>,
    mut request: CanonicalModelRequest,
    messages: &mut Vec<CanonicalMessage>,
    reason: &str,
    last_usage: Option<&LastModelUsage>,
    context_hint: Option<u32>,
) -> Result<PreparedRequest, ProcessModuleError> {
    ensure_not_cancelled(host)?;
    let (token_estimate, source) = preflight_token_estimate(messages, last_usage, context_hint);
    // Move the model controls through preparation. Only metadata needs a copy
    // because the estimate source is private to the preparation request.
    let original_metadata = std::mem::take(&mut request.metadata);
    request.metadata = original_metadata.clone();
    source.write_metadata(&mut request.metadata);
    request.messages = std::mem::take(messages);
    let compaction_input = ContextPreparationInput::from_request(request)
        .with_reason(reason)
        .with_token_estimate(Some(token_estimate))
        .with_window_tokens(input.runtime.max_input_tokens);
    // The input and output must coexist for validation. Lend the original
    // vector only until the report is built, including on host errors.
    let mut loan = PreparationLoan {
        input: compaction_input,
        messages,
    };
    let (result, report) = prepare_and_validate(host, &mut loan.input)?;
    let mut request = loan
        .input
        .request
        .take()
        .expect("owned preparation request");
    request.metadata = original_metadata;
    // Validation proved exact equality on unchanged results. Release that
    // duplicate here, before any metadata processing, checkpoint or sampling.
    if report.changed {
        request.messages = result.output.messages;
    }
    Ok(PreparedRequest {
        request,
        compaction: Some(report),
        preparation_target: result.target,
    })
}

struct PreparationLoan<'a> {
    input: ContextPreparationInput,
    messages: &'a mut Vec<CanonicalMessage>,
}

impl Drop for PreparationLoan<'_> {
    fn drop(&mut self) {
        *self.messages = std::mem::take(&mut self.input.messages);
    }
}

fn prepare_and_validate(
    host: &WorkflowModuleHostMut<'_>,
    compaction_input: &mut ContextPreparationInput,
) -> Result<(ContextPreparationResult, HistoryCompactionReport), ProcessModuleError> {
    let mut result = host.prepare_context(compaction_input)?;
    // Stop can arrive while the host is preparing a replacement. Discard
    // that candidate before scanning archived history or making a report.
    ensure_not_cancelled(host)?;
    let output = &mut result.output;
    {
        let source = ArchivedValidation::begin(compaction_input, output)?;
        proteus_contracts::contracts::validate_context_preparation_output(source.input, output)
            .map_err(|error| ProcessModuleError::new(error.to_string()))?;
    }
    if output.messages.is_empty() && !compaction_input.messages.is_empty() {
        return Err(ProcessModuleError::new(
            "compactor returned empty messages for non-empty history",
        ));
    }
    // The report owns the potentially large summary and diagnostics after
    // validation. Let the contract derive the counts and estimates as usual.
    let metadata = std::mem::take(&mut output.metadata);
    let summary = output.summary.take();
    let replacements = std::mem::take(&mut output.user_message_replacements);
    let mut report =
        HistoryCompactionReport::from_context_preparation_output(compaction_input, output);
    report.metadata = metadata;
    report.summary = summary;
    report.user_message_replacements = replacements;
    // Local validation can also take time on a long chat. Do not hand an
    // abandoned candidate to the caller for a history checkpoint.
    ensure_not_cancelled(host)?;
    Ok((result, report))
}

// Only the validator may see restored archived rows. The original private
// input, including its reference placeholders, stays authoritative for the
// report, cancellation/rollback and the rest of the workflow.
struct ArchivedValidation<'a> {
    input: &'a mut ContextPreparationInput,
    // Consecutive positions share one range; a dense retained section need
    // not store an extra index alongside every original row.
    ranges: Vec<std::ops::Range<usize>>,
    replaced: Vec<CanonicalMessage>,
}

impl<'a> ArchivedValidation<'a> {
    fn begin(
        input: &'a mut ContextPreparationInput,
        output: &ContextPreparationOutput,
    ) -> Result<Self, ProcessModuleError> {
        let mut validation = Self {
            input,
            ranges: Vec::new(),
            replaced: Vec::new(),
        };
        if !output.changed || !validation.input.messages.iter().any(is_history_ref) {
            return Ok(validation);
        }
        let returned: std::collections::HashMap<_, _> =
            output.messages.iter().map(|m| (m.id, m)).collect();
        let total = validation.input.messages.len();
        for (index, row) in validation
            .input
            .messages
            .iter_mut()
            .enumerate()
            .filter(|(_, row)| is_history_ref(row))
        {
            if let Some(&original) = returned.get(&row.id) {
                let digest =
                    proteus_contracts::contracts::HistoryRowIdentity::from_message(original)
                        .map_err(|error| ProcessModuleError::new(error.to_string()))?;
                if row.metadata[proteus_contracts::contracts::HISTORY_REF_KEY] != digest.sha256 {
                    return Err(ProcessModuleError::new(
                        "compaction changed an archived message",
                    ));
                }
                // Borrow unchanged material and model controls. The rollback
                // list only holds authenticated placeholders interposed here.
                let saved = &mut validation.replaced;
                if saved.len() == saved.capacity() {
                    // Establish the rollback capacity only after finding one
                    // retained reference. Distinct returned IDs bound it for
                    // valid history; even duplicate source IDs stay bounded.
                    let limit = saved
                        .capacity()
                        .saturating_mul(2)
                        .max(returned.len())
                        .max(4)
                        .min(total);
                    saved.reserve_exact(limit - saved.len());
                }
                let replacement = original.clone();
                if let Some(range) = validation.ranges.last_mut()
                    && range.end == index
                {
                    range.end += 1;
                } else {
                    validation.ranges.push(index..index + 1);
                }
                // Potential allocations are done before temporarily replacing
                // a row, so rollback always knows where it belongs.
                saved.push(std::mem::replace(row, replacement));
            }
        }
        Ok(validation)
    }
}

impl Drop for ArchivedValidation<'_> {
    fn drop(&mut self) {
        let positions = self.ranges.drain(..).flatten();
        for (index, reference) in positions.zip(self.replaced.drain(..)) {
            self.input.messages[index] = reference;
        }
    }
}

#[test]
fn compaction_dropping_archived_rows_borrows_original_history_and_model_controls() {
    use proteus_contracts::{
        contracts::HISTORY_REF_KEY,
        domain::{ModelRef, ToolSafety, ToolSpec},
        model_standard::MessageRole,
    };
    let history: Vec<_> = (0..8_192)
        .map(|_| {
            CanonicalMessage::new(MessageRole::Assistant, vec![])
                .with_metadata(serde_json::json!({(HISTORY_REF_KEY): "a".repeat(64)}))
        })
        .collect();
    let request = CanonicalModelRequest::new(ModelRef::new("fixture", "model"), Vec::new())
        .with_tools(vec![ToolSpec::new(
            "example",
            "fixture tool",
            serde_json::json!({"type":"object", "description": "x".repeat(4 * 1024 * 1024)}),
            ToolSafety::ReadOnly,
        )]);
    let mut input = ContextPreparationInput::new(history, Some(request));
    let output = ContextPreparationOutput::changed(
        vec![CanonicalMessage::text(
            MessageRole::Assistant,
            "fresh summary",
        )],
        None,
    );
    let original = input.messages.as_ptr();
    let source = ArchivedValidation::begin(&mut input, &output).unwrap();
    assert!(source.replaced.is_empty());
    assert_eq!(source.input.messages.as_ptr(), original);
    proteus_contracts::contracts::validate_context_preparation_output(source.input, &output)
        .unwrap();
}

#[test]
fn archived_validation_restores_the_same_rows_and_model_controls() {
    use proteus_contracts::{
        contracts::{HISTORY_REF_KEY, HistoryRowIdentity},
        domain::{ModelRef, ToolSafety, ToolSpec},
        model_standard::MessageRole,
    };
    let original = CanonicalMessage::text(MessageRole::Assistant, "verified archived body");
    let hash = HistoryRowIdentity::from_message(&original).unwrap().sha256;
    let placeholder = CanonicalMessage::new(MessageRole::Assistant, vec![])
        .with_id(original.id)
        .with_metadata(serde_json::json!({(HISTORY_REF_KEY):hash}));
    let request = CanonicalModelRequest::new(ModelRef::new("fixture", "model"), Vec::new())
        .with_tools(vec![ToolSpec::new(
            "example",
            "fixture tool",
            serde_json::json!({"type":"object", "description": "x".repeat(512 * 1024)}),
            ToolSafety::ReadOnly,
        )]);
    let mut input = ContextPreparationInput::new(vec![placeholder.clone()], Some(request));
    let messages = input.messages.as_ptr();
    let tools = input.request.as_ref().unwrap().tools.as_ptr();

    for duplicate_row in [false, true] {
        let output = ContextPreparationOutput::changed(
            if duplicate_row {
                vec![original.clone(), original.clone()]
            } else {
                vec![original.clone()]
            },
            None,
        );
        {
            let validation = ArchivedValidation::begin(&mut input, &output).unwrap();
            assert_eq!(validation.replaced, [placeholder.clone()]);
            assert_eq!(validation.ranges, [0..1]);
            assert_eq!(validation.input.messages.as_ptr(), messages);
            assert_eq!(
                validation.input.request.as_ref().unwrap().tools.as_ptr(),
                tools
            );
            assert_eq!(
                validation.input.messages[0].parts.as_ptr(),
                original.parts.as_ptr()
            );
            let checked = proteus_contracts::contracts::validate_context_preparation_output(
                validation.input,
                &output,
            );
            if duplicate_row {
                assert_eq!(
                    checked.unwrap_err().to_string(),
                    "compaction duplicated a message identity"
                );
            } else {
                checked.unwrap();
            }
        }
        assert_eq!(input.messages, [placeholder.clone()]);
        assert_eq!(input.messages.as_ptr(), messages);
        assert_eq!(input.request.as_ref().unwrap().tools.as_ptr(), tools);
    }
}

pub(super) fn build_context(
    host: &WorkflowModuleHostMut<'_>,
    input: &WorkflowModuleInput,
) -> Result<ContextBundle, ProcessModuleError> {
    ensure_not_cancelled(host)?;
    host.build_context(&input.task)
        .map_err(|error| ProcessModuleError::new(error.message))
}

pub(super) fn complete_model(
    host: &WorkflowModuleHostMut<'_>,
    request: &CanonicalModelRequest,
    phase: &str,
) -> Result<CanonicalModelResponse, ProcessModuleError> {
    ensure_not_cancelled(host)?;
    let response = host.complete_model(request)?;
    emit_token_usage(host, request, response.usage.clone(), phase)?;
    Ok(response)
}

// The candidate inventory belongs to tool selection, not to history preparation.
fn select_request_tools(
    host: &WorkflowModuleHostMut<'_>,
    input: &WorkflowModuleInput,
    phase: &str,
) -> Result<(ToolSelectionOutput, bool), ProcessModuleError> {
    ensure_not_cancelled(host)?;
    let mut selection = {
        let request = ToolSelectionRequest::new(input.task.clone())
            .with_reason("before_model_request")
            .with_phase(phase);
        host.select_tools(&request)
            .map_err(|error| ProcessModuleError::new(error.message))?
    };
    if phase == "plan" {
        selection
            .output
            .tools
            .retain(|tool| matches!(tool.safety, proteus_contracts::domain::ToolSafety::ReadOnly));
    }
    let dynamic = phase != "review"
        && dynamic_tools::append_meta_tools_if_hidden(
            &mut selection.output.tools,
            &selection.candidates,
            phase,
        );
    Ok((selection.output, dynamic))
}

/// Выполняет батч tool calls одного ответа модели. Workflow-owned meta-tools
/// динамической экспозиции обрабатываются локально; зарегистрированные tools
/// (включая facade-tool `task`) уходят в host batch API, где core применяет
/// registry/policy/orchestrator и выбирает допустимую concurrency.
/// Dispatch owns the batch: retire serial arguments as each call finishes,
/// and release the remaining buffers before checkpointing the results.
pub(super) fn execute_tools(
    host: &WorkflowModuleHostMut<'_>,
    input: &WorkflowModuleInput,
    calls: Vec<ToolCall>,
    phase: &str,
) -> Result<Vec<ToolResult>, ProcessModuleError> {
    if calls.len() <= 1
        || calls
            .iter()
            .any(|call| dynamic_tools::is_meta_tool(&call.name))
    {
        return calls
            .into_iter()
            .map(|call| execute_or_handle_tool(host, input, &call, phase))
            .collect();
    }
    ensure_not_cancelled(host)?;
    host.execute_tools(&input.task, &calls)
        .map_err(|error| ProcessModuleError::new(error.message))
}

pub(super) fn execute_tool(
    host: &WorkflowModuleHostMut<'_>,
    input: &WorkflowModuleInput,
    call: &ToolCall,
) -> Result<ToolResult, ProcessModuleError> {
    ensure_not_cancelled(host)?;
    host.execute_tool(&input.task, call)
        .map_err(|error| ProcessModuleError::new(error.message))
}

pub(super) fn ensure_not_cancelled(
    host: &WorkflowModuleHostMut<'_>,
) -> Result<(), ProcessModuleError> {
    match host.is_cancelled() {
        Ok(false) => Ok(()),
        Ok(true) => Err(ProcessModuleError::new("turn canceled by client")),
        Err(error) => Err(ProcessModuleError::new(error.message)),
    }
}

pub(super) fn emit_event(
    host: &WorkflowModuleHostMut<'_>,
    event: &Event,
) -> Result<(), ProcessModuleError> {
    host.emit_event(event)
        .map_err(|error| ProcessModuleError::new(error.message))
}

pub(super) fn emit_task_received(
    host: &WorkflowModuleHostMut<'_>,
    task: &mut AgentTask,
) -> Result<(), ProcessModuleError> {
    // The host only borrows the event. Lend it the existing prompt and path
    // instead of cloning them for an event that cannot take ownership.
    let event = Event::TaskReceived {
        task: std::mem::replace(task, AgentTask::new(String::new(), Default::default())),
    };
    let loan = TaskEventLoan { task, event };
    emit_event(host, &loan.event)
}

struct TaskEventLoan<'a> {
    task: &'a mut AgentTask,
    event: Event,
}

impl Drop for TaskEventLoan<'_> {
    fn drop(&mut self) {
        let Event::TaskReceived { task } = &mut self.event else {
            unreachable!("the task loan owns only its receipt event");
        };
        std::mem::swap(self.task, task);
    }
}

pub(super) fn emit_token_usage(
    host: &WorkflowModuleHostMut<'_>,
    request: &CanonicalModelRequest,
    actual: Option<TokenUsage>,
    phase: &str,
) -> Result<(), ProcessModuleError> {
    let usage = request_token_usage_snapshot(request, actual, phase);
    emit_event(host, &Event::TokenUsageUpdated { usage })
}
