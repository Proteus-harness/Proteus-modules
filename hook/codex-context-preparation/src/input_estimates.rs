//! Provider-owned local sizing. No checkpoint schema or ciphertext parsing here.
use proteus_contracts::{
    domain::ModelRef,
    model_standard::{
        CanonicalMessage, ContentPart,
        input_estimates::{ModelInputEstimate, ModelInputEstimateRequest},
    },
    process_module::{HookModuleHost, ProcessModuleError},
};

pub(crate) fn for_messages(
    model: &ModelRef,
    messages: &[CanonicalMessage],
    host: &mut dyn HookModuleHost,
) -> Result<ModelInputEstimate, ProcessModuleError> {
    // Only the IDs and the wire string need to survive the host call.
    let (request_json, validation) = {
        let parts = messages
            .iter()
            .flat_map(|message| &message.parts)
            .filter(|part| matches!(part.payload, ContentPart::Opaque { .. }))
            .collect::<Vec<_>>();
        if parts.is_empty() {
            return Ok(ModelInputEstimate::default());
        }
        crate::host_call::ensure_not_cancelled(host)?;
        let (wire, validation) =
            ModelInputEstimateRequest::validated_borrowed(model, &parts).map_err(super::error)?;
        (
            serde_json::to_string(&wire).map_err(super::error)?,
            validation,
        )
    };
    let result = host.estimate_model_input_json(request_json)?;
    crate::host_call::ensure_not_cancelled(host)?;
    let estimate: Option<ModelInputEstimate> =
        serde_json::from_str(&result).map_err(super::error)?;
    let estimate = estimate.unwrap_or_default();
    validation
        .validate_response(&estimate)
        .map_err(super::error)?;
    Ok(estimate)
}
