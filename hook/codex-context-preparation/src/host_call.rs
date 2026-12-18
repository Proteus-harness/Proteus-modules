//! Shared host-call controls for compaction and input estimates.

use proteus_contracts::{
    model_standard::CanonicalModelRequest,
    process_module::{HookModuleHost, ProcessModuleError},
};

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
