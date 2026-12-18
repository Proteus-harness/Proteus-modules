//! Reconnect an established model stream using the accepted conversation.
//! HTTP request retries remain owned by the model adapter.

use std::time::Duration;

use proteus_contracts::{
    domain::Event,
    model_standard::{CanonicalModelRequest, ModelFailureKind},
    process_module::{ProcessModuleError, WorkflowModuleHostMut, WorkflowModuleInput},
};
use rand::Rng;

use crate::{
    codex_stream::Sample,
    codex_tools::CodexToolRun,
    config::CodexLoopConfig,
    host::{emit_event, ensure_not_cancelled},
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
        let estimate = request_token_usage_snapshot(request, None, "codex_loop");
        let error = match crate::codex_stream::sample(host, input, turn, request, tools) {
            Ok(response) => {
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
        // The turn already owns accepted progress. Keep only the reusable slots
        // of the failed request during checkpoint I/O and backoff.
        drop(error);
        request.messages.clear();
        // Persist accepted progress before waiting: a canceled reconnect must
        // leave the same completed history available to a cold reader.
        turn.checkpoint(host, &[])?;
        retries += 1;
        let delay = advice
            .map(Duration::from_millis)
            .unwrap_or_else(|| retry_delay(retries));
        wait_for_retry(host, delay)?;
        request.messages.clone_from(&turn.model_messages);
    }
}

fn retry_delay(attempt: u64) -> Duration {
    let exponent = attempt.saturating_sub(1).min(63);
    let base = 200u64.saturating_mul(1u64 << exponent);
    let jitter = rand::rng().random_range(0.9..1.1);
    Duration::from_millis((base as f64 * jitter) as u64)
}

fn wait_for_retry(
    host: &mut WorkflowModuleHostMut<'_>,
    delay: Duration,
) -> Result<(), ProcessModuleError> {
    let mut remaining = delay;
    let slice = Duration::from_millis(20);
    while !remaining.is_zero() {
        ensure_not_cancelled(host)?;
        let current = remaining.min(slice);
        std::thread::sleep(current);
        remaining = remaining.saturating_sub(current);
    }
    ensure_not_cancelled(host)
}
