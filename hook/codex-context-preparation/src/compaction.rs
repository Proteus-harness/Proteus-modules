use proteus_contracts::model_standard::{
    CanonicalMessage, ContentPart,
    input_estimates::{ContextTokenEstimateSource, ModelInputEstimate},
};
use proteus_contracts::{
    contracts::{ContextPreparationInput, ContextPreparationOutput},
    process_module::{HookModuleHost, ProcessModuleError},
};

use crate::{
    budget::{estimate_messages_tokens, resolve_trigger_tokens, user_message_budget_tokens},
    history::{replacement_messages, select_recent_user_messages, split_history},
    recovery::complete_summary_with_recovery,
};

pub(crate) fn compact(
    input: ContextPreparationInput,
    config: &crate::config::CompactorConfig,
    remote: bool,
    host: &mut dyn HookModuleHost,
) -> Result<ContextPreparationOutput, ProcessModuleError> {
    compact_with_archive(input, None, config, remote, host, |_| Ok(()))
}

/// Allow an opt-in working set to archive visible blocks just before a
/// checkpoint. Ordinary codex_compact profiles never touch the filesystem.
///
/// For a borrowed projection the caller only consumes diagnostics if unchanged.
/// Acquire an owned history only after crossing the actual compaction threshold.
pub(crate) fn compact_with_archive(
    mut input: ContextPreparationInput,
    projection: Option<&[CanonicalMessage]>,
    config: &crate::config::CompactorConfig,
    remote: bool,
    host: &mut dyn HookModuleHost,
    archive: impl FnOnce(&[CanonicalMessage]) -> Result<(), ProcessModuleError>,
) -> Result<ContextPreparationOutput, ProcessModuleError> {
    debug_assert!(projection.is_none() || input.messages.is_empty());
    let messages = projection.unwrap_or(&input.messages);
    let estimates = if remote {
        match input.request.as_ref() {
            Some(request) => crate::input_estimates::for_messages(&request.model, messages, host)?,
            None => ModelInputEstimate::default(),
        }
    } else {
        ModelInputEstimate::default()
    };
    let has_remote_opaque = remote
        && messages
            .iter()
            .flat_map(|message| &message.parts)
            .any(|part| matches!(part.payload, ContentPart::Opaque { .. }));
    let token_estimate = if has_remote_opaque {
        let fallback =
            || crate::remote_history::estimate_messages_with_estimates(messages, &estimates);
        match input
            .request
            .as_ref()
            .and_then(|request| ContextTokenEstimateSource::from_metadata(&request.metadata))
        {
            Some(ContextTokenEstimateSource::Observed) => {
                input.token_estimate.unwrap_or_else(fallback)
            }
            Some(ContextTokenEstimateSource::Estimated) => fallback(),
            None => input.token_estimate.unwrap_or(0).max(fallback()),
        }
    } else {
        input
            .token_estimate
            .unwrap_or_else(|| estimate_messages_tokens(messages))
    };
    let skipped = |messages, trigger_tokens, reason: &str| {
        let mut output = ContextPreparationOutput::unchanged(messages);
        output.token_estimate = Some(token_estimate);
        output.original_token_estimate = Some(token_estimate);
        output.trigger_tokens = trigger_tokens;
        output.skipped_reason = Some(reason.to_owned());
        if remote {
            estimates.write_metadata(&mut output.metadata);
        }
        output
    };
    let Some(trigger_tokens) = resolve_trigger_tokens(&input, config) else {
        return Ok(skipped(input.messages, None, "no_trigger_threshold"));
    };
    if messages.is_empty() {
        return Ok(skipped(
            input.messages,
            Some(trigger_tokens),
            "no_persistent_history_to_compact",
        ));
    }
    if token_estimate < trigger_tokens {
        return Ok(skipped(
            input.messages,
            Some(trigger_tokens),
            "below_trigger_threshold",
        ));
    }

    archive(messages)?;
    let history = split_history(match projection {
        Some(rows) => rows.to_vec(),
        None => std::mem::take(&mut input.messages),
    });
    if history.compactable_message_count == 0 {
        return Ok(skipped(
            history.summary_history,
            Some(trigger_tokens),
            "no_persistent_history_to_compact",
        ));
    }

    if remote {
        return crate::remote::compact(
            input,
            config,
            history,
            token_estimate,
            trigger_tokens,
            &estimates,
            host,
        );
    }

    // Filter newest-first so exhausted budgets never classify or clone older users.
    let preserved_user_messages =
        select_recent_user_messages(&history.summary_history, user_message_budget_tokens());
    let report = history.report(
        token_estimate,
        trigger_tokens,
        preserved_user_messages.messages.len(),
    );
    let summary = complete_summary_with_recovery(
        input.request.as_ref(),
        config.stream_max_retries,
        history.summary_history,
        host,
    )?;
    let replacement = replacement_messages(
        history.ephemeral_context,
        preserved_user_messages.messages,
        &summary,
    );
    let output_token_estimate = estimate_messages_tokens(&replacement);

    Ok(report.complete(
        replacement,
        Some(summary),
        preserved_user_messages.replacements,
        output_token_estimate,
    ))
}
