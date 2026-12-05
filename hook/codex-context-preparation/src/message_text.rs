//! Shared text representation for compaction, independent of selection and model calls.
use std::borrow::Cow;

use proteus_contracts::model_standard::{CanonicalMessage, ContentPart};

/// OpenAI Codex summary prefix, pinned at 67cc3c318dc8b5532db6ade4182b1dc6f3870889.
pub(crate) const SUMMARY_PREFIX: &str = include_str!("upstream/summary_prefix.md");

fn message_text_pieces(
    message: &CanonicalMessage,
) -> impl Iterator<Item = std::borrow::Cow<'_, str>> + '_ {
    message
        .parts
        .iter()
        .filter_map(|part| part_text(&part.payload))
        .filter(|text| !text.is_empty())
        .map(Into::into)
}

fn joined_message_len(mut lengths: impl Iterator<Item = usize>) -> Option<usize> {
    let first = lengths.next()?;
    // Visit every piece just as the owned renderer does before joining.
    let length = lengths
        .fold(Some(first), |total, len| {
            total.and_then(|total| total.checked_add(1)?.checked_add(len))
        })
        .expect("attempt to join into collection with len > usize::MAX");
    assert!(length <= isize::MAX as usize, "capacity overflow");
    Some(length)
}

pub(crate) fn message_text_len(message: &CanonicalMessage) -> Option<usize> {
    joined_message_len(message_text_pieces(message).map(|text| text.len()))
}

pub(crate) fn message_text(message: &CanonicalMessage) -> Option<Cow<'_, str>> {
    let mut pieces = message_text_pieces(message);
    if message.parts.len() <= 1 {
        return pieces.next();
    }
    let pieces = pieces.collect::<Vec<_>>();
    if pieces.is_empty() {
        None
    } else {
        Some(Cow::Owned(pieces.join("\n")))
    }
}

pub(crate) fn summary_text(message: Option<&CanonicalMessage>) -> String {
    let mut parts = message.into_iter().flat_map(message_text_pieces);
    let Some(first) = parts.next() else {
        // Keep one newline even when the assistant suffix is empty.
        return format!("{SUMMARY_PREFIX}\n");
    };
    let mut pieces = vec![Cow::Borrowed(SUMMARY_PREFIX), first];
    pieces.extend(parts);
    pieces.join("\n")
}

pub(crate) fn part_text(part: &ContentPart) -> Option<Cow<'_, str>> {
    match part {
        ContentPart::Text { text } => Some(Cow::Borrowed(text.as_str())),
        ContentPart::Context { chunk } => Some(Cow::Borrowed(chunk.content.as_str())),
        ContentPart::FileRef { path, content } => content
            .as_ref()
            .map(|content| Cow::Owned(format!("{}:\n{content}", path.display()))),
        ContentPart::ToolCall { call } => {
            Some(Cow::Owned(format!("tool call {} {}", call.name, call.args)))
        }
        ContentPart::ToolResult { result } => Some(Cow::Owned(result.text_or_status())),
        ContentPart::Patch { patch } => Some(Cow::Borrowed(patch.content.as_str())),
        ContentPart::ReasoningSummary { text } => Some(Cow::Borrowed(text.as_str())),
        ContentPart::Reasoning { .. } => None,
        ContentPart::HostedToolActivity { activity } => Some(Cow::Owned(format!(
            "provider-hosted tool {}: {}",
            activity.kind().as_str(),
            serde_json::to_string(activity).unwrap_or_else(|_| "<unavailable>".to_owned())
        ))),
        // The cited assistant text is already present in the adjacent Text
        // part; annotations do not add model-visible prose to summarize.
        ContentPart::Citation { .. } => None,
        _ => None,
    }
}
