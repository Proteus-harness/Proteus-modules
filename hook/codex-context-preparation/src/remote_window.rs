//! Pinned remote preflight only rewrites a trailing run of tool outputs when
//! the request is already over the known context window. It never drops calls.
//! Adapted from OpenAI Codex 67cc3c3 compact_remote.rs (Apache-2.0).
use proteus_contracts::{
    domain::{ToolResult, new_message_id},
    model_standard::{CanonicalMessage, CanonicalPart, ContentPart, InstructionBlock},
};

use crate::{budget::estimate_text_tokens, remote_history::estimate_messages};
use proteus_contracts::model_standard::input_estimates::ModelInputEstimate;

const TRUNCATED_OUTPUT: &str = "Output exceeded the available model context and was truncated";

#[cfg(test)]
pub(crate) fn trim_trailing_tool_outputs(
    messages: &mut [CanonicalMessage],
    instructions: &[InstructionBlock],
    window_tokens: Option<u32>,
) {
    trim_trailing_tool_outputs_with_estimates(
        messages,
        instructions,
        window_tokens,
        &ModelInputEstimate::default(),
    );
}

pub(crate) fn trim_trailing_tool_outputs_with_estimates(
    messages: &mut [CanonicalMessage],
    instructions: &[InstructionBlock],
    window_tokens: Option<u32>,
    estimates: &ModelInputEstimate,
) {
    let Some(window) = window_tokens else { return };
    // If the tail cannot start a run of tool outputs, its token count cannot
    // change the result. Check only one part before estimating a large history.
    let is_tool_result =
        |part: &CanonicalPart| matches!(part.payload, ContentPart::ToolResult { .. });
    if !messages
        .last()
        .and_then(|message| message.parts.first())
        .is_some_and(is_tool_result)
    {
        return;
    }
    let base_tokens = instructions.iter().fold(0usize, |total, block| {
        total.saturating_add(estimate_text_tokens(&block.text))
    });
    let mut estimate = usize::try_from(crate::remote_history::estimate_messages_with_estimates(
        messages, estimates,
    ))
    .unwrap_or(usize::MAX)
    .saturating_add(base_tokens);
    for message in messages.iter_mut().rev() {
        if estimate <= window as usize {
            break;
        }
        if message.parts.is_empty() || !message.parts.iter().all(is_tool_result) {
            break;
        }
        let before = estimate_messages(std::slice::from_ref(message)) as usize;
        message.id = new_message_id();
        // The source and request may share an immutable part page. Mutating it
        // would clone the full results before discarding their large bodies.
        message.parts = message
            .parts
            .iter()
            .map(|part| {
                let ContentPart::ToolResult { result } = &part.payload else {
                    unreachable!("trailing row already checked to contain only tool results")
                };
                CanonicalPart::new(
                    part.provenance,
                    part.scope,
                    ContentPart::ToolResult {
                        result: ToolResult::new(
                            result.call_id.clone(),
                            result.ok,
                            TRUNCATED_OUTPUT.to_owned(),
                            Vec::new(),
                            result.error.as_ref().map(|_| TRUNCATED_OUTPUT.to_owned()),
                            result.metadata.clone(),
                        ),
                    },
                )
            })
            .collect();
        let after = estimate_messages(std::slice::from_ref(message)) as usize;
        estimate = estimate.saturating_sub(before).saturating_add(after);
    }
}
