//! Pinned remote preflight only rewrites a trailing run of tool outputs when
//! the request is already over the known context window. It never drops calls.
//! Adapted from OpenAI Codex 67cc3c3 compact_remote.rs (Apache-2.0).
use proteus_contracts::{
    domain::{ToolResult, new_message_id},
    model_standard::{CanonicalMessage, CanonicalPart, ContentPart, InstructionBlock},
};

use crate::{
    budget::estimate_text_tokens,
    remote_history::{estimate_messages, estimate_messages_and_tail},
};
use proteus_contracts::model_standard::input_estimates::ModelInputEstimate;

// The nearest results are the first candidates for trimming; this needs no heap
// allocation even for a very long history. Farther rows keep the original path.
const RECENT_ESTIMATES: usize = 16;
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
    let mut recent = [0; RECENT_ESTIMATES];
    let counts = &mut recent[..messages.len().min(RECENT_ESTIMATES)];
    let mut estimate = usize::try_from(estimate_messages_and_tail(messages, estimates, counts))
        .unwrap_or(usize::MAX)
        .saturating_add(base_tokens);
    let mut counts = counts.iter().rev();
    for message in messages.iter_mut().rev() {
        if estimate <= window as usize {
            break;
        }
        if message.parts.is_empty() || !message.parts.iter().all(is_tool_result) {
            break;
        }
        let before = counts
            .next()
            .copied()
            .unwrap_or_else(|| estimate_messages(std::slice::from_ref(message)))
            as usize;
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

#[cfg(test)]
#[test]
fn structured_tool_suffix_is_counted_once_up_to_the_small_cache() {
    use crate::remote_history::SERIALIZED_TOKEN_COUNTS;
    use proteus_contracts::{domain::ToolContent, model_standard::MessageRole};
    use serde_json::json;

    fn tool_row(call: String) -> CanonicalMessage {
        CanonicalMessage::new(
            MessageRole::Tool,
            vec![ContentPart::ToolResult {
                result: ToolResult::ok(call, "").with_content(vec![ToolContent::Json {
                    value: json!({"body": "путь \\ \n \t 🦀".repeat(1024)}),
                }]),
            }],
        )
    }

    // A mixed row containing a tool result is not a trimmable tool-only row.
    let mut mixed = tool_row("older".into());
    mixed
        .parts
        .extend(CanonicalMessage::text(MessageRole::Assistant, "retain me").parts);
    for n in [1, RECENT_ESTIMATES, RECENT_ESTIMATES + 3] {
        let mut rows = vec![mixed.clone()];
        rows.extend((0..n).map(|i| tool_row(format!("call-{i}"))));
        let original_ids: Vec<_> = rows.iter().map(|row| row.id).collect();

        SERIALIZED_TOKEN_COUNTS.set(0);
        let mut fits = rows.clone();
        trim_trailing_tool_outputs(&mut fits, &[], Some(u32::MAX));
        assert_eq!(fits, rows);
        assert_eq!(SERIALIZED_TOKEN_COUNTS.get(), n + 1);

        SERIALIZED_TOKEN_COUNTS.set(0);
        trim_trailing_tool_outputs(&mut rows, &[], Some(1));
        assert_eq!(rows[0], mixed);
        assert_eq!(
            SERIALIZED_TOKEN_COUNTS.get(),
            n + 1 + n.saturating_sub(RECENT_ESTIMATES),
        );
        for (i, row) in rows.iter().enumerate().skip(1) {
            assert_ne!(row.id, original_ids[i]);
            let ContentPart::ToolResult { result } = &row.parts[0].payload else {
                panic!("expected tool result");
            };
            assert_eq!(result.call_id, format!("call-{}", i - 1));
            assert_eq!(result.output, TRUNCATED_OUTPUT);
            assert!(result.content.is_empty());
        }
    }
}
