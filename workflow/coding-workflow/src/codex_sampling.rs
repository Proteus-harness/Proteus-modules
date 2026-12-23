//! Reconnect an established model stream using the accepted conversation.
//! HTTP request retries remain owned by the model adapter.

use std::time::Duration;

use proteus_codex_retry::{retry_delay, wait_for_retry};
use proteus_contracts::{
    domain::Event,
    model_standard::{CanonicalModelRequest, ModelFailureKind},
    process_module::{ProcessModuleError, WorkflowModuleHostMut, WorkflowModuleInput},
};

use crate::{
    codex_stream::Sample,
    codex_tools::CodexToolRun,
    config::CodexLoopConfig,
    host::{emit_event, ensure_not_cancelled},
    sampling::with_sampling_history,
    scaffold::TurnScaffold,
    token_accounting::{finish_usage, request_token_usage_snapshot},
};

pub(crate) fn complete_sampling_request(
    host: &mut WorkflowModuleHostMut<'_>,
    input: &WorkflowModuleInput,
    turn: &mut TurnScaffold,
    request: &mut CanonicalModelRequest,
    config: CodexLoopConfig,
    tools: &mut CodexToolRun,
) -> Result<Sample, ProcessModuleError> {
    // Budget belongs to this sampling request, not to the whole turn and not
    // to each completed item emitted by an unsuccessful stream.
    let mut retries = 0;
    loop {
        ensure_not_cancelled(host)?;
        emit_event(
            host,
            &Event::ModelRequestPrepared {
                model: request.model.clone(),
            },
        )?;
        let started = turn.with_model(|messages| {
            with_sampling_history(request, messages, |request| {
                host.start_model_stream(request).map(|cursor| {
                    // A rejected start cannot emit usage. Keep the exact loaned
                    // request for accounting, but only traverse it after admission.
                    let estimate = request_token_usage_snapshot(request, None, "codex_loop");
                    (cursor, estimate)
                })
            })
        });
        let error = match started.and_then(|(cursor, estimate)| {
            let response = crate::codex_stream::sample(host, input, turn, request, tools, cursor)?;
            Ok((response, estimate))
        }) {
            Ok((response, estimate)) => {
                emit_event(
                    host,
                    &Event::TokenUsageUpdated {
                        usage: finish_usage(estimate, response.usage()),
                    },
                )?;
                return Ok(response);
            }
            Err(error) => error,
        };
        let advice = match error.model_failure.as_ref().map(|failure| failure.kind) {
            Some(ModelFailureKind::StreamDisconnected) => None,
            Some(ModelFailureKind::Retryable { retry_delay_ms }) => retry_delay_ms,
            _ => return Err(error),
        };
        if !config.allows_retry(retries) {
            return Err(error);
        }
        drop(error);
        // Persist accepted progress before waiting: a canceled reconnect must
        // leave the same completed history available to a cold reader.
        turn.checkpoint(host, &[])?;
        retries += 1;
        let delay = advice
            .map(Duration::from_millis)
            .unwrap_or_else(|| retry_delay(retries));
        wait_for_retry(delay, || ensure_not_cancelled(host))?;
    }
}
