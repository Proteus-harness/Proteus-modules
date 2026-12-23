use std::borrow::Cow;

use crate::{
    budget::truncate_to_tokens,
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
        let text = text.trim_start();
        // An ordinary leading text already rules out generated messages.
        // Do not join later pieces (which may include entire attached files)
        // merely to classify a retained user anchor. Defer ambiguous prefixes
        // to the original renderer, including markers split across pieces.
        if !text.is_empty()
            && [TURN_ABORTED_TAG, SUMMARY_PREFIX]
                .into_iter()
                .all(|marker| !text.starts_with(marker) && !marker.starts_with(text))
        {
            return message.role == MessageRole::User
                && !is_structured_ephemeral_context_message(message);
        }
    }
    classify_user_message(message).is_some()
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
        let (text, has_images) = match classify_user_message(message) {
            Some(RealUserMessage::Text(text)) => (text, false),
            Some(RealUserMessage::WithImages) => (message_text(message).unwrap_or_default(), true),
            None => continue,
        };
        let tokens = crate::budget::estimate_text_tokens(&text);
        if has_images || tokens > remaining {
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
                ContentPart::Text {
                    text: truncate_to_tokens(&text, remaining),
                },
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
