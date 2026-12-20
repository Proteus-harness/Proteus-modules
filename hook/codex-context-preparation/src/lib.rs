//! Pinned Codex automatic compaction as an ordinary preparation hook.
mod budget;
mod compaction;
mod config;
mod config_schema;
pub use config_schema::config_schema;
mod base_instructions;
mod history;
mod host_call;
mod input_estimates;
mod message_text;
mod recovery;
mod remote;
mod remote_history;
mod remote_window;
mod summary;
mod working;

use proteus_contracts::{
    contracts::{
        ContextPreparationInput, ContextPreparationOutput, HookEvent, HookInput, HookResponse,
    },
    model_standard::input_estimates::{ContextTokenEstimateSource, ModelInputEstimate},
    process_module::{HookModule, HookModuleHost, ModuleRegistry, ProcessModuleError},
};

pub(crate) const MODULE_ID: &str = "codex_compact";

pub struct CodexPreparationHook(config::CompactorConfig);

impl HookModule for CodexPreparationHook {
    fn needs_conversation(&self) -> bool {
        false
    }

    fn invoke(
        &self,
        hook: &HookInput,
        host: &mut dyn HookModuleHost,
    ) -> Result<HookResponse, ProcessModuleError> {
        let HookEvent::BeforeContext {
            input,
            output,
            model_capabilities,
            ..
        } = &hook.event
        else {
            return Ok(HookResponse::Continue);
        };
        // Runtime has already decoded both histories. Only controls need a
        // mutable copy, and the preceding candidate is authoritative.
        let mut material = preparation_controls(input);
        align_estimate(&mut material, output);
        let remote = model_capabilities
            .as_ref()
            .is_some_and(|value| value.supports_compaction);
        let prepared = compaction::compact_with_archive(
            material,
            Some(&output.messages),
            &self.0,
            remote,
            host,
            |_| Ok(()),
        )?;
        Ok(preparation_response(prepared, output))
    }

    fn invoke_json(
        &self,
        input_json: String,
        host: &mut dyn HookModuleHost,
    ) -> Result<String, ProcessModuleError> {
        let event = serde_json::from_str::<HookInput>(&input_json)
            .map_err(error)?
            .event;
        // The owned event is authoritative after decoding; do not retain its wire copy
        // while compacting history or waiting for the summary model.
        drop(input_json);
        let response = match event {
            HookEvent::BeforeContext {
                mut input,
                mut output,
                model_capabilities,
                ..
            } => {
                // Every participant transforms the validated preceding candidate.
                input.messages = std::mem::take(&mut output.messages);
                align_estimate(&mut input, &output);
                let remote = model_capabilities.is_some_and(|value| value.supports_compaction);
                let prepared = compaction::compact(input, &self.0, remote, host)?;
                preparation_response(prepared, &output)
            }
            _ => HookResponse::Continue,
        };
        serde_json::to_string(&response).map_err(error)
    }
}

fn preparation_controls(input: &ContextPreparationInput) -> ContextPreparationInput {
    let mut controls = ContextPreparationInput::new(Vec::new(), input.request.clone())
        .with_token_estimate(input.token_estimate)
        .with_window_tokens(input.window_tokens);
    controls.reason = input.reason.clone();
    controls
}

fn align_estimate(input: &mut ContextPreparationInput, previous: &ContextPreparationOutput) {
    if previous.changed {
        input.token_estimate = previous.token_estimate;
        if let Some(request) = input.request.as_mut() {
            ContextTokenEstimateSource::Estimated.write_metadata(&mut request.metadata);
        }
    }
}

fn preparation_response(
    prepared: ContextPreparationOutput,
    previous: &ContextPreparationOutput,
) -> HookResponse {
    if prepared.changed {
        return HookResponse::ContextPreparation { output: prepared };
    }
    let diagnostics = if previous.changed {
        let Some(estimates) = ModelInputEstimate::from_metadata(&prepared.metadata) else {
            return HookResponse::Continue;
        };
        let mut diagnostics = previous.diagnostics();
        estimates.write_metadata(&mut diagnostics.metadata);
        diagnostics.token_estimate = prepared.token_estimate;
        diagnostics
    } else {
        prepared.diagnostics()
    };
    HookResponse::ContextPreparationDiagnostics { diagnostics }
}

fn error(error: impl std::fmt::Display) -> ProcessModuleError {
    ProcessModuleError::new(error.to_string())
}

pub fn register_modules(registry: &mut dyn ModuleRegistry) -> Result<(), ProcessModuleError> {
    let config = config::CompactorConfig::parse(registry.module_config()).map_err(error)?;
    registry.register_hook(MODULE_ID.to_owned(), Box::new(CodexPreparationHook(config)))
}

pub fn register_base_instructions(
    registry: &mut dyn ModuleRegistry,
) -> Result<(), ProcessModuleError> {
    registry.register_hook(
        "codex_base_instructions".to_owned(),
        Box::new(base_instructions::CodexBaseInstructions),
    )
}

pub fn register_working_context(
    registry: &mut dyn ModuleRegistry,
) -> Result<(), ProcessModuleError> {
    if !registry
        .module_config()
        .as_object()
        .is_some_and(|config| config.is_empty())
    {
        return Err(error("working_context expects an empty configuration"));
    }
    registry.register_hook(
        "working_context".to_owned(),
        Box::new(working::WorkingContext),
    )
}

#[cfg(test)]
mod tests;
