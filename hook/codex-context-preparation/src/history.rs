use std::{borrow::Cow, fmt::Write};

use crate::{
    budget::{estimate_text_bytes, estimate_text_tokens, truncate_to_tokens},
    message_text::{SUMMARY_PREFIX, message_text},
};
use proteus_contracts::model_standard::{
    CanonicalMessage, CanonicalPart, ContentPart, MessageRole, PartProvenance, PartScope,
};
use proteus_contracts::{
    contracts::ContextPreparationOutput, domain::CompactionUserMessageReplacement,
};

pub(crate) struct HistoryParts {
    /// Canonical workspace context is request-scoped. It is re-injected into
    /// the compacted model request, while `coding-workflow` filters it before
    /// persisting replacement history.
    pub(crate) ephemeral_context: Vec<CanonicalMessage>,
    /// Messages shown to the summary model, including canonical context.
    pub(crate) summary_history: Vec<CanonicalMessage>,
    /// Number of durable conversation items in the input history.
    pub(crate) compactable_message_count: usize,
}

impl HistoryParts {
    pub(crate) fn report(
        &self,
        original_tokens: u32,
        trigger_tokens: u32,
        preserved_users: usize,
    ) -> CompactionReport {
        CompactionReport {
            original_tokens,
            trigger_tokens,
            preserved_users,
            compacted_messages: self.compactable_message_count,
            ephemeral_messages: self.ephemeral_context.len(),
        }
    }
}

/// Shared report fields for model-generated local and remote compaction.
pub(crate) struct CompactionReport {
    original_tokens: u32,
    trigger_tokens: u32,
    preserved_users: usize,
    compacted_messages: usize,
    ephemeral_messages: usize,
}

impl CompactionReport {
    pub(crate) fn complete(
        self,
        messages: Vec<CanonicalMessage>,
        summary: Option<String>,
        replacements: Vec<CompactionUserMessageReplacement>,
        output_tokens: u32,
    ) -> ContextPreparationOutput {
        let mut output = ContextPreparationOutput::changed(messages, summary);
        output.user_message_replacements = replacements;
        output.token_estimate = Some(output_tokens);
        output.original_token_estimate = Some(self.original_tokens);
        output.trigger_tokens = Some(self.trigger_tokens);
        output.summary_source = Some("model".to_owned());
        output.metadata = serde_json::json!({
            "compacted_messages": self.compacted_messages,
            "preserved_user_messages": self.preserved_users,
            "ephemeral_context_messages": self.ephemeral_messages,
        });
        output
    }
}

pub(crate) fn split_history(messages: Vec<CanonicalMessage>) -> HistoryParts {
    let mut ephemeral_context = Vec::new();
    let mut compactable_message_count = 0;

    for message in &messages {
        if is_structured_ephemeral_context_message(message) {
            // Request scope alone does not make a message independent context.
            // Tool pairs belong in the summary input, but this replacement
            // retains only users and a summary, not the calls they refer to.
            if !message.parts.iter().any(|part| {
                matches!(
                    part.payload,
                    ContentPart::ToolCall { .. } | ContentPart::ToolResult { .. }
                )
            }) {
                ephemeral_context.push(message.clone());
            }
        } else {
            compactable_message_count += 1;
        }
    }

    HistoryParts {
        ephemeral_context,
        summary_history: messages,
        compactable_message_count,
    }
}

enum RealUserMessage<'a> {
    WithImages,
    Text(Cow<'a, str>),
}

const TURN_ABORTED_TAG: &str = "<turn_aborted>";

pub(crate) fn is_real_user_message(message: &CanonicalMessage) -> bool {
    if let Some(CanonicalPart {
        payload: ContentPart::Text { text },
        ..
    }) = message.parts.first()
    {
        if ordinary_leading_text(text) {
            return message.role == MessageRole::User
                && !is_structured_ephemeral_context_message(message);
        }
    }
    classify_user_message(message).is_some()
}

fn ordinary_leading_text(text: &str) -> bool {
    let text = text.trim_start();
    // A non-matching first piece rules out generated messages. Leave ambiguous
    // prefixes to the renderer, including markers split across pieces.
    !text.is_empty()
        && [TURN_ABORTED_TAG, SUMMARY_PREFIX]
            .into_iter()
            .all(|marker| !text.starts_with(marker) && !marker.starts_with(text))
}

fn excerpt_spans<'a>(part: &'a ContentPart, separator: &'static str) -> Option<[&'a str; 4]> {
    match part {
        ContentPart::Text { text } if !text.is_empty() => Some([separator, text, "", ""]),
        ContentPart::FileRef {
            path,
            content: Some(body),
        } => {
            // A valid path borrows the exact Path::display spelling. The
            // original lossy display handles paths that are not UTF-8.
            Some([separator, path.to_str()?, ":\n", body])
        }
        ContentPart::Text { .. } | ContentPart::FileRef { content: None, .. } => Some([""; 4]),
        _ => None,
    }
}

// Gate on the common bulky attachment shape before calling the projection.
fn has_wide_file_tail(message: &CanonicalMessage, remaining: usize) -> bool {
    message.parts.len() > 1
        && matches!(&message.parts[message.parts.len()-1].payload,
            ContentPart::FileRef { content: Some(body), .. }
                if body.len() >= 96 * 1024 && body.len() > remaining.saturating_mul(4))
}

#[cold]
fn large_user_excerpt(message: &CanonicalMessage, remaining: usize) -> Option<(String, usize)> {
    let ContentPart::Text { text } = &message.parts[0].payload else {
        return None;
    };
    if !ordinary_leading_text(text) || is_structured_ephemeral_context_message(message) {
        return None;
    }
    // Only called for a verified wide file tail.
    let max_bytes = remaining.saturating_mul(4);
    let spans = || {
        message
            .parts
            .iter()
            .enumerate()
            .map(|(i, part)| excerpt_spans(&part.payload, if i == 0 { "" } else { "\n" }))
    };
    let total = spans().try_fold(0usize, |sum, spans| {
        spans?
            .iter()
            .try_fold(sum, |sum, part| sum.checked_add(part.len()))
    })?;
    let left = max_bytes / 2;
    let right = total - (max_bytes - left);
    let omitted = estimate_text_bytes(total - max_bytes);
    let marker_bytes = "… tokens truncated…".len() + omitted.ilog10() as usize + 1;
    let mut excerpt = String::with_capacity(max_bytes.checked_add(marker_bytes)?);
    let mut offset = 0usize;
    for span in spans().flatten().flatten() {
        let end = offset + span.len();
        if offset < left {
            excerpt.push_str(&span[..span.floor_char_boundary((left - offset).min(span.len()))]);
        }
        if end > right {
            if offset <= right {
                write!(excerpt, "…{omitted} tokens truncated…").expect("writing to String");
            }
            excerpt.push_str(&span[span.ceil_char_boundary(right.saturating_sub(offset))..]);
        }
        offset = end;
    }
    Some((excerpt, estimate_text_bytes(total)))
}

// A fitting, ordinary text + file user survives unchanged. Determine its
// budget from the same two render spans without copying either file body.
fn fitting_file_user_tokens(message: &CanonicalMessage, remaining: usize) -> Option<usize> {
    let [leading, attachment] = message.parts.as_slice() else {
        return None;
    };
    let ContentPart::FileRef {
        path,
        content: Some(body),
    } = &attachment.payload
    else {
        return None;
    };
    if !(16 * 1024..=remaining.saturating_mul(4)).contains(&body.len()) {
        return None;
    }
    let ContentPart::Text { text } = &leading.payload else {
        return None;
    };
    if !ordinary_leading_text(text) || is_structured_ephemeral_context_message(message) {
        return None;
    }
    // This UTF-8 path has the exact normal display spelling. The three
    // delimiter bytes are the joining LF and the FileRef's ":\n".
    let bytes = text
        .len()
        .checked_add(path.to_str()?.len())?
        .checked_add(body.len())?
        .checked_add(3)?;
    let tokens = estimate_text_bytes(bytes);
    (tokens <= remaining).then_some(tokens)
}

fn classify_user_message(message: &CanonicalMessage) -> Option<RealUserMessage<'_>> {
    if message.role != MessageRole::User || is_structured_ephemeral_context_message(message) {
        return None;
    }
    if message
        .parts
        .iter()
        .any(|part| matches!(part.payload, ContentPart::Image { .. }))
    {
        return Some(RealUserMessage::WithImages);
    }
    match message_text(message) {
        Some(text) => {
            (!is_generated_user_message(text.trim_start())).then_some(RealUserMessage::Text(text))
        }
        // Upstream reconstructs image-only users as empty InputText. They
        // remain real user anchors in later compactions, with no image payload.
        None => message
            .parts
            .iter()
            .any(|part| matches!(&part.payload, ContentPart::Text { text } if text.is_empty()))
            .then_some(RealUserMessage::Text(Cow::Borrowed(""))),
    }
}

fn is_generated_user_message(text: &str) -> bool {
    text.starts_with(TURN_ABORTED_TAG) || is_summary_message(text)
}

fn is_summary_message(text: &str) -> bool {
    text.strip_prefix(SUMMARY_PREFIX)
        .is_some_and(|suffix| suffix.starts_with('\n'))
}

fn is_structured_ephemeral_context_message(message: &CanonicalMessage) -> bool {
    !message.parts.is_empty()
        && message
            .parts
            .iter()
            .all(|part| part.scope == PartScope::Request)
}

#[derive(Default)]
pub(crate) struct SelectedUserMessages {
    pub(crate) messages: Vec<CanonicalMessage>,
    pub(crate) replacements: Vec<CompactionUserMessageReplacement>,
}

pub(crate) fn select_recent_user_messages(
    messages: &[CanonicalMessage],
    budget_tokens: usize,
) -> SelectedUserMessages {
    if budget_tokens == 0 {
        return SelectedUserMessages::default();
    }

    let mut selected = Vec::new();
    let mut replacements = Vec::new();
    let mut remaining = budget_tokens;
    for message in messages.iter().rev() {
        if remaining == 0 {
            break;
        }
        if message.role != MessageRole::User {
            continue;
        }
        let (replacement_text, tokens) =
            if let Some(tokens) = fitting_file_user_tokens(message, remaining) {
                (None, tokens)
            } else if let Some((text, tokens)) = has_wide_file_tail(message, remaining)
                .then(|| large_user_excerpt(message, remaining))
                .flatten()
            {
                (Some(text), tokens)
            } else {
                let (text, has_images) = match classify_user_message(message) {
                    Some(RealUserMessage::Text(text)) => (text, false),
                    Some(RealUserMessage::WithImages) => {
                        (message_text(message).unwrap_or_default(), true)
                    }
                    None => continue,
                };
                let tokens = estimate_text_tokens(&text);
                let replacement = (has_images || tokens > remaining)
                    .then(|| truncate_to_tokens(&text, remaining));
                (replacement, tokens)
            };
        if let Some(text) = replacement_text {
            // Pinned Codex compact.rs::build_compacted_history_with_limit
            // rebuilds retained users as InputText only. Original image refs
            // remain in durable source history/store, outside this working
            // replacement. Even an image-only user keeps an explicit mapping
            // to its empty textual replacement so the active anchor survives.
            let mut replacement = CanonicalMessage::from_parts(message.role.clone(), Vec::new());
            replacement.phase = message.phase;
            replacement.name = message.name.clone();
            replacement.tool_call_id = message.tool_call_id.clone();
            replacement.metadata = message.metadata.clone();
            replacement.parts.push(CanonicalPart::new(
                PartProvenance::Compactor,
                PartScope::Conversation,
                ContentPart::Text { text },
            ));
            replacements.push(CompactionUserMessageReplacement {
                source_message_id: message.id,
                replacement_message_id: replacement.id,
            });
            selected.push(replacement);
        } else {
            selected.push(message.clone());
        }
        if tokens > remaining {
            break;
        }
        remaining = remaining.saturating_sub(tokens);
    }
    selected.reverse();
    replacements.reverse();
    SelectedUserMessages {
        messages: selected,
        replacements,
    }
}

pub(crate) fn replacement_messages(
    ephemeral_context: Vec<CanonicalMessage>,
    mut replacement: Vec<CanonicalMessage>,
    summary: &str,
) -> Vec<CanonicalMessage> {
    // Upstream Codex keeps the compaction summary last. For mid-turn
    // compaction it re-injects canonical initial context immediately before
    // the last real user message; if no user survives the budget, context is
    // placed before the summary instead.
    let context_insertion_index = replacement.len().saturating_sub(1);
    replacement.splice(
        context_insertion_index..context_insertion_index,
        ephemeral_context,
    );
    replacement.push(CanonicalMessage::from_parts(
        MessageRole::User,
        vec![CanonicalPart::new(
            PartProvenance::Compactor,
            PartScope::Conversation,
            ContentPart::Text {
                text: summary.to_owned(),
            },
        )],
    ));
    replacement
}

#[cfg(test)]
mod excerpt_tests {
    use super::*;

    #[test]
    fn wide_retained_user_excerpt_matches_the_joined_renderer() {
        let message = CanonicalMessage::new(
            MessageRole::User,
            vec![
                ContentPart::Text {
                    text: "Look here 🦀".into(),
                },
                ContentPart::Text {
                    text: String::new(),
                },
                ContentPart::FileRef {
                    path: "a/no-body.txt".into(),
                    content: None,
                },
                ContentPart::FileRef {
                    path: "".into(),
                    content: Some(String::new()),
                },
                ContentPart::FileRef {
                    path: "файлы/🧪.txt".into(),
                    content: Some("日本語 👩‍🔬 sample\r\n".repeat(8_000)),
                },
            ],
        )
        .with_name("sample");
        let rendered = message_text(&message).unwrap();
        for remaining in [1, 2, 3, 4, 5, 6, 10, 20, 101, 20_000, 30_000] {
            assert!(has_wide_file_tail(&message, remaining));
            let (text, tokens) = large_user_excerpt(&message, remaining).unwrap();
            let expected = truncate_to_tokens(&rendered, remaining);
            assert_eq!(text, expected, "budget {remaining}");
            assert_eq!(tokens, estimate_text_tokens(&rendered));
            let selected = select_recent_user_messages(std::slice::from_ref(&message), remaining);
            let replacement = &selected.messages[0];
            assert_eq!(selected.messages.len(), 1);
            assert_eq!(selected.replacements.len(), 1);
            assert_eq!(replacement.name, message.name);
            assert_ne!(replacement.id, message.id);
            assert_eq!(replacement.parts[0].provenance, PartProvenance::Compactor);
            assert_eq!(replacement.parts[0].scope, PartScope::Conversation);
            assert_eq!(selected.replacements[0].source_message_id, message.id);
            assert_eq!(
                selected.replacements[0].replacement_message_id,
                replacement.id
            );
            assert_eq!(
                message_text(replacement).as_deref(),
                Some(expected.as_str())
            );
        }
    }

    #[test]
    fn fitting_wide_file_counts_exact_join_and_preserves_history_identity() {
        let make = |prefix: &str, body: String| {
            CanonicalMessage::new(
                MessageRole::User,
                vec![
                    ContentPart::Text {
                        text: prefix.to_owned(),
                    },
                    ContentPart::FileRef {
                        path: "файлы/🧪.txt".into(),
                        content: Some(body),
                    },
                ],
            )
        };
        let body = "строка 🦀\r\n".repeat(4_000);
        let message = make("Посмотри эту правку", body.clone());
        let text = message_text(&message).unwrap();
        let expected = estimate_text_tokens(&text);
        assert_eq!(fitting_file_user_tokens(&message, expected), Some(expected));
        assert_eq!(fitting_file_user_tokens(&message, expected - 1), None);
        let kept = select_recent_user_messages(std::slice::from_ref(&message), expected);
        assert_eq!(kept.messages, std::slice::from_ref(&message));
        assert!(kept.replacements.is_empty());
        let cropped = select_recent_user_messages(std::slice::from_ref(&message), expected - 1);
        assert_eq!(cropped.replacements[0].source_message_id, message.id);
        assert_eq!(
            message_text(&cropped.messages[0]).as_deref(),
            Some(truncate_to_tokens(&text, expected - 1).as_str())
        );
        for prefix in ["", " ", "<turn_", "<turn_aborted>", SUMMARY_PREFIX] {
            assert_eq!(
                fitting_file_user_tokens(&make(prefix, body.clone()), expected + 100),
                None
            );
        }
        let request_scoped = CanonicalMessage::from_parts(
            MessageRole::User,
            message
                .parts
                .iter()
                .map(|part| {
                    CanonicalPart::new(
                        PartProvenance::User,
                        PartScope::Request,
                        part.payload.clone(),
                    )
                })
                .collect(),
        );
        assert_eq!(fitting_file_user_tokens(&request_scoped, expected), None);
        assert!(
            select_recent_user_messages(&[request_scoped], expected)
                .messages
                .is_empty()
        );

        #[cfg(unix)]
        {
            use std::{ffi::OsString, os::unix::ffi::OsStringExt};
            let mut opaque_path = message.clone();
            let ContentPart::FileRef { path, .. } = &mut opaque_path.parts[1].payload else {
                unreachable!();
            };
            *path = OsString::from_vec(vec![b'a', 0xff, b'b']).into();
            assert_eq!(fitting_file_user_tokens(&opaque_path, expected + 100), None);
            assert_eq!(
                select_recent_user_messages(std::slice::from_ref(&opaque_path), expected + 100)
                    .messages,
                vec![opaque_path]
            );
        }
    }

    #[test]
    fn excerpt_leaves_small_generated_and_uncertain_shapes_to_the_renderer() {
        let file = ContentPart::FileRef {
            path: "notes.txt".into(),
            content: Some("é".repeat(52_000)),
        };
        for prefix in ["", "\u{2003}", "<turn_", "<turn_aborted>", SUMMARY_PREFIX] {
            let user = CanonicalMessage::new(
                MessageRole::User,
                vec![
                    ContentPart::Text {
                        text: prefix.into(),
                    },
                    file.clone(),
                ],
            );
            assert!(large_user_excerpt(&user, 20_000).is_none());
        }
        let user = CanonicalMessage::new(
            MessageRole::User,
            vec![ContentPart::Text { text: "one".into() }, file.clone()],
        );
        assert!(!has_wide_file_tail(&user, 30_000));
        assert!(
            select_recent_user_messages(std::slice::from_ref(&user), 0)
                .messages
                .is_empty()
        );
        let request_only = CanonicalMessage::from_parts(
            MessageRole::User,
            user.parts
                .iter()
                .map(|part| {
                    CanonicalPart::new(
                        PartProvenance::User,
                        PartScope::Request,
                        part.payload.clone(),
                    )
                })
                .collect::<Vec<_>>(),
        );
        assert!(large_user_excerpt(&request_only, 20_000).is_none());
        assert!(
            select_recent_user_messages(&[request_only], 20_000)
                .messages
                .is_empty()
        );
    }
}
