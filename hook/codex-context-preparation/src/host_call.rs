//! Shared host-call controls for compaction and input estimates.

use std::time::Duration;

use proteus_contracts::{
    model_standard::CanonicalModelRequest,
    process_module::{HookModuleHost, ProcessModuleError},
};
use rand::Rng;

/// The core-only marker prevents the invisible compaction completion from
/// producing ordinary assistant stream events. It is not sent by adapters as
/// prompt content and preserves every caller-provided metadata entry.
pub(crate) fn suppress_stream_deltas(request: &mut CanonicalModelRequest) {
    if request.metadata.is_null() {
        request.metadata = serde_json::json!({ "suppress_stream_deltas": true });
    } else if let Some(metadata) = request.metadata.as_object_mut() {
        metadata.insert(
            "suppress_stream_deltas".to_owned(),
            serde_json::Value::Bool(true),
        );
    }
}

pub(crate) fn ensure_not_cancelled(
    host: &mut dyn HookModuleHost,
) -> Result<(), ProcessModuleError> {
    match host.is_cancelled() {
        Ok(false) => Ok(()),
        Ok(true) => Err(ProcessModuleError::from_model_failure(
            proteus_contracts::model_standard::ModelFailure::new(
                proteus_contracts::model_standard::ModelFailureKind::Interrupted,
                "turn canceled by client",
            ),
        )),
        Err(error) => Err(error),
    }
}

// Pinned Codex uses a 200ms exponential reconnect backoff (factor 2) plus a
// random multiplier in [0.9, 1.1).
pub(crate) fn retry_delay(attempt: u64) -> Duration {
    let exponent = attempt.saturating_sub(1).min(63);
    let base = 200u64.saturating_mul(1u64 << exponent);
    let jitter = rand::rng().random_range(0.9..1.1);
    Duration::from_millis((base as f64 * jitter) as u64)
}

pub(crate) fn wait_for_retry(
    host: &mut dyn HookModuleHost,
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
