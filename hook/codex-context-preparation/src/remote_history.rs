//! Remote V2 retained history, adapted from Codex 67cc3c3
//! compact_remote_v2.rs and compact_remote_v2_images.rs (Apache-2.0).
use proteus_contracts::model_standard::input_estimates::ModelInputEstimate;
use proteus_contracts::{
    domain::{CompactionUserMessageReplacement, ToolContent},
    model_standard::{CanonicalMessage, CanonicalPart, ContentPart, PartProvenance, PartScope},
};

use crate::{
    budget::{estimate_text_bytes, estimate_text_tokens, truncate_to_tokens},
    history::{SelectedUserMessages, is_real_user_message},
    message_text::{part_text, part_text_len, wide_flat_json_len},
};

// All current OpenAI ImageRef inputs are encoded with detail:auto. Pinned Codex
// estimates those as 7373 bytes, independently of the local file's byte length.
const AUTO_IMAGE_TOKENS: usize = 7373usize.div_ceil(4);

pub(crate) fn estimate_messages(messages: &[CanonicalMessage]) -> u32 {
    estimate_messages_with_estimates(messages, &ModelInputEstimate::default())
}

pub(crate) fn estimate_messages_with_estimates(
    messages: &[CanonicalMessage],
    estimates: &ModelInputEstimate,
) -> u32 {
    estimate_messages_and_tail(messages, estimates, &mut [])
}

/// Store the per-row estimates requested by the caller, in conversation order.
/// Estimates for tool-only rows are independent of the opaque provider hints.
pub(crate) fn estimate_messages_and_tail(
    messages: &[CanonicalMessage],
    estimates: &ModelInputEstimate,
    tail_tokens: &mut [u32],
) -> u32 {
    let (prefix, tail) = messages.split_at(messages.len() - tail_tokens.len());
    let mut total = prefix.iter().fold(0usize, |total, message| {
        total.saturating_add(estimated_message_tokens(message, estimates))
    });
    for (message, tokens) in tail.iter().zip(tail_tokens) {
        let estimate = estimated_message_tokens(message, estimates);
        *tokens = u32::try_from(estimate).unwrap_or(u32::MAX);
        total = total.saturating_add(estimate);
    }
    u32::try_from(if messages.is_empty() { 1 } else { total }).unwrap_or(u32::MAX)
}

fn estimated_message_tokens(message: &CanonicalMessage, estimates: &ModelInputEstimate) -> usize {
    let mut fully_estimated_opaque = !message.parts.is_empty();
    let tokens = message.parts.iter().fold(0usize, |sum, part| {
        let estimate = estimates.tokens_for(part);
        fully_estimated_opaque &=
            estimate.is_some() && matches!(part.payload, ContentPart::Opaque { .. });
        sum.saturating_add(
            estimate.map_or_else(|| part_tokens(&part.payload), |tokens| tokens as usize),
        )
    });
    if fully_estimated_opaque {
        tokens
    } else {
        tokens.max(1)
    }
}

fn message_tokens(message: &CanonicalMessage) -> usize {
    message.parts.iter().fold(0usize, |total, part| {
        total.saturating_add(part_tokens(&part.payload))
    })
}

/// The preview has no provider estimates. Replacements consist of one
/// nonempty text-only tool result, so the byte count gives its exact score.
pub(crate) fn estimate_excerpt_projection(
    messages: &[CanonicalMessage],
    mut lengths: Vec<(usize, usize)>,
) -> Option<u32> {
    if lengths.is_empty() {
        return None;
    }
    lengths.sort_unstable_by_key(|&(index, _)| index);
    let mut lengths = lengths.into_iter().peekable();
    let total = messages.iter().enumerate().fold(0usize, |total, (i, row)| {
        let tokens = if lengths.peek().is_some_and(|&(index, _)| index == i) {
            estimate_text_bytes(lengths.next().unwrap().1)
        } else {
            message_tokens(row)
        };
        total.saturating_add(tokens.max(1))
    });
    Some(u32::try_from(total).unwrap_or(u32::MAX))
}

fn part_tokens(part: &ContentPart) -> usize {
    match part {
        ContentPart::Text { text } | ContentPart::ReasoningSummary { text } => {
            estimate_text_tokens(text)
        }
        ContentPart::Context { chunk } => estimate_text_tokens(&chunk.content),
        ContentPart::FileRef {
            path,
            content: Some(content),
        } => path
            .to_string_lossy()
            .len()
            .saturating_add(2)
            .saturating_add(content.len())
            .div_ceil(4),
        ContentPart::ToolResult { result } => {
            let text = result
                .error
                .as_deref()
                .filter(|text| !text.is_empty())
                .or_else(|| (!result.output.is_empty()).then_some(result.output.as_str()));
            let (text_tokens, images) = if let Some(text) = text {
                let images = result
                    .content
                    .iter()
                    .filter(|content| matches!(content, ToolContent::Image { .. }))
                    .count();
                (estimate_text_tokens(text), images)
            } else if result.content.is_empty() {
                (estimate_text_tokens("(no output)"), 0)
            } else {
                // Count each media label and image surcharge in the same
                // pass. The caption's byte length does not need formatting.
                result
                    .content
                    .iter()
                    .fold((0usize, 0usize), |(total, images), content| {
                        let (tokens, add_image) = match content {
                            ToolContent::Text { text } => (estimate_text_tokens(text), 0),
                            ToolContent::Json { value } => (serialized_tokens(value), 0),
                            ToolContent::Image { mime_type, .. } => (
                                estimate_text_bytes(
                                    "[image tool content: ]"
                                        .len()
                                        .saturating_add(mime_type.len()),
                                ),
                                1,
                            ),
                            ToolContent::Binary { mime_type, .. } => (
                                estimate_text_bytes(
                                    "[binary tool content: ]"
                                        .len()
                                        .saturating_add(mime_type.len()),
                                ),
                                0,
                            ),
                            _ => (0, 0),
                        };
                        (
                            total.saturating_add(tokens),
                            images.saturating_add(add_image),
                        )
                    })
            };
            text_tokens.saturating_add(images.saturating_mul(AUTO_IMAGE_TOKENS))
        }
        ContentPart::Image { .. } => AUTO_IMAGE_TOKENS,
        // The format is opaque to this hook. Count its serialized payload
        // conservatively rather than treating a checkpoint as zero context.
        ContentPart::Opaque { data, .. } => serialized_tokens(data),
        // This is only a count. Large edit arguments and hosted search
        // results do not need a second rendered body in memory.
        _ => part_text_len(part).map_or(0, estimate_text_bytes),
    }
}

#[cfg(test)]
std::thread_local! {
    pub(crate) static SERIALIZED_TOKEN_COUNTS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

fn serialized_tokens(value: &serde_json::Value) -> usize {
    #[cfg(test)]
    SERIALIZED_TOKEN_COUNTS.update(|n| n + 1);
    if let Some(bytes) = wide_flat_json_len(value) {
        return bytes.div_ceil(4);
    }
    struct ByteCount(usize);
    impl std::io::Write for ByteCount {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 = self.0.saturating_add(bytes.len());
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut count = ByteCount(0);
    if serde_json::to_writer(&mut count, value).is_err() {
        return usize::MAX;
    }
    count.0.div_ceil(4)
}

pub(crate) fn select_recent_users(
    messages: &[CanonicalMessage],
    max_tokens: usize,
) -> SelectedUserMessages {
    let mut remaining = max_tokens;
    let mut selected = SelectedUserMessages::default();
    for message in messages.iter().rev() {
        if remaining == 0 {
            break;
        }
        if !is_real_user_message(message) {
            continue;
        }
        let tokens = message_tokens(message).max(1);
        if tokens <= remaining {
            selected.messages.push(message.clone());
            remaining -= tokens;
            continue;
        }
        let has_images = message
            .parts
            .iter()
            .any(|part| matches!(part.payload, ContentPart::Image { .. }));
        let parts = if has_images {
            truncate_image_message(&message.parts, remaining)
        } else {
            truncate_text_message(&message.parts, remaining)
        };
        // The boundary consumes the rest even when an oversized image leaves
        // no content. Do not backfill with older user messages.
        remaining = 0;
        if parts.is_empty() {
            continue;
        }
        let mut replacement = CanonicalMessage::from_parts(message.role.clone(), parts);
        replacement.phase = message.phase;
        replacement.name = message.name.clone();
        replacement.tool_call_id = message.tool_call_id.clone();
        replacement.metadata = message.metadata.clone();
        selected
            .replacements
            .push(CompactionUserMessageReplacement {
                source_message_id: message.id,
                replacement_message_id: replacement.id,
            });
        selected.messages.push(replacement);
    }
    selected.messages.reverse();
    selected.replacements.reverse();
    selected
}

fn fresh(payload: ContentPart) -> CanonicalPart {
    CanonicalPart::new(PartProvenance::Compactor, PartScope::Conversation, payload)
}

fn truncate_text_message(parts: &[CanonicalPart], mut remaining: usize) -> Vec<CanonicalPart> {
    let mut retained = Vec::new();
    for part in parts {
        if remaining == 0 {
            break;
        }
        if let Some(payload) = truncate_text_part(&part.payload, &mut remaining) {
            retained.push(fresh(payload));
        }
    }
    retained
}

fn truncate_text_part(payload: &ContentPart, remaining: &mut usize) -> Option<ContentPart> {
    let text = part_text(payload)?;
    if text.is_empty() {
        return None;
    }
    let tokens = estimate_text_tokens(&text);
    if tokens <= *remaining {
        *remaining -= tokens;
        Some(payload.clone())
    } else {
        let text = truncate_to_tokens(&text, *remaining);
        *remaining = 0;
        Some(ContentPart::Text { text })
    }
}

fn truncate_image_message(parts: &[CanonicalPart], mut remaining: usize) -> Vec<CanonicalPart> {
    let mut end = parts.len();
    // Every retained piece consumes at least one token, including image markers.
    let mut reversed = Vec::with_capacity(parts.len().min(remaining));
    while end > 0 && remaining > 0 {
        let last = end - 1;
        let image = match &parts[last].payload {
            ContentPart::Image { .. } => Some(last),
            ContentPart::Text { text }
                if text == "</image>"
                    && last > 0
                    && matches!(parts[last - 1].payload, ContentPart::Image { .. }) =>
            {
                Some(last - 1)
            }
            _ => None,
        };
        if let Some(image) = image {
            let has_open = image > 0
                && matches!(&parts[image - 1].payload,
                ContentPart::Text { text } if text == "<image>" || (text.starts_with("<image name=") && text.ends_with('>')));
            let start = image - usize::from(has_open);
            let tokens = parts[start..end].iter().fold(0usize, |sum, part| {
                sum.saturating_add(part_tokens(&part.payload))
            });
            let fits = tokens <= remaining;
            remaining = if fits { remaining - tokens } else { 0 };
            if fits {
                reversed.extend(
                    parts[start..end]
                        .iter()
                        .rev()
                        .map(|part| fresh(part.payload.clone())),
                );
            }
            end = start;
        } else {
            if let Some(payload) = truncate_text_part(&parts[last].payload, &mut remaining) {
                reversed.push(fresh(payload));
            }
            end = last;
        }
    }
    reversed.reverse();
    reversed
}

#[cfg(test)]
#[test]
fn compact_tool_media_estimates_agree_with_rendered_label_lengths() {
    use proteus_contracts::domain::ToolResult;

    let image = "image/🧭";
    let binary = "application/octet-stream";
    let content = vec![
        ToolContent::Image {
            mime_type: image.into(),
            data: String::new(),
        },
        ToolContent::Binary {
            mime_type: binary.into(),
            data: String::new(),
        },
        ToolContent::Text {
            text: "plain text".into(),
        },
    ];
    let expected = AUTO_IMAGE_TOKENS
        + estimate_text_tokens(&format!("[image tool content: {image}]"))
        + estimate_text_tokens(&format!("[binary tool content: {binary}]"))
        + estimate_text_tokens("plain text");
    let payload = ContentPart::ToolResult {
        result: ToolResult::ok("call-1".into(), "").with_content(content),
    };
    assert_eq!(part_tokens(&payload), expected);
}
