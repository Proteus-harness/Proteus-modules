use proteus_contracts::{
    domain::ToolResult,
    model_standard::{CanonicalMessage, ContentPart},
};

const EMPTY_MODEL_RESPONSE: &str = "<empty model response>";

pub(crate) fn message_text(message: &CanonicalMessage) -> String {
    rendered_message_text(message).unwrap_or_else(|| EMPTY_MODEL_RESPONSE.to_owned())
}

/// The stream already retained the canonical items. Take the only text
/// buffer when possible, without retaining any spare provider capacity.
pub(crate) fn into_message_text(mut message: CanonicalMessage) -> String {
    let mut texts = message
        .parts
        .iter_mut()
        .filter_map(|part| match &mut part.payload {
            ContentPart::Text { text } => Some(text),
            _ => None,
        });
    if let (Some(text), None) = (texts.next(), texts.next())
        && !text.is_empty()
    {
        return std::mem::take(text).into_boxed_str().into_string();
    }
    message_text(&message)
}

/// Keep the absence of display text separate from text supplied by the model.
pub(crate) fn rendered_message_text(message: &CanonicalMessage) -> Option<String> {
    let mut text_parts = message.parts.iter().filter_map(|part| match &part.payload {
        ContentPart::Text { text } => Some(text.as_str()),
        _ => None,
    });
    let text = match text_parts.next() {
        None => String::new(),
        Some(first) => match text_parts.next() {
            None => first.to_owned(),
            Some(second) => {
                let tail = std::iter::once(second).chain(text_parts);
                let len = tail
                    .clone()
                    .try_fold(first.len(), |len, part| {
                        len.checked_add(1)?.checked_add(part.len())
                    })
                    .expect("joined text length overflow");
                let mut text = String::with_capacity(len);
                text.push_str(first);
                for part in tail {
                    text.push('\n');
                    text.push_str(part);
                }
                text
            }
        },
    };
    (!text.is_empty()).then_some(text)
}

#[cfg(test)]
pub(crate) fn output_text(message: &CanonicalMessage, messages: &[CanonicalMessage]) -> String {
    output_text_from_rendered(rendered_message_text(message), messages)
}

pub(crate) fn output_text_from_rendered(
    text: Option<String>,
    messages: &[CanonicalMessage],
) -> String {
    if let Some(text) = text {
        return text;
    }

    let Some(result) = latest_tool_result(messages) else {
        return EMPTY_MODEL_RESPONSE.to_owned();
    };
    let output = result.output.trim();
    let error = result.error.as_deref().unwrap_or_default().trim();
    if output.is_empty() && error.is_empty() {
        return EMPTY_MODEL_RESPONSE.to_owned();
    }

    // The separator counts toward the same scalar limit as the tool text.
    // Borrow both fields so an arbitrarily large result is never joined first.
    let separator = if output.is_empty() || error.is_empty() {
        ""
    } else {
        "\n"
    };
    let mut fallback = String::from(
        "Model returned an empty final response after the last tool call.\n\nLast tool result:\n",
    );
    let mut remaining = 2_000;
    for field in [output, separator, error] {
        if field.len() > remaining
            && let Some((end, _)) = field.char_indices().nth(remaining)
        {
            fallback.push_str(&field[..end]);
            fallback.push_str("\n[truncated]");
            break;
        }
        fallback.push_str(field);
        remaining -= field.chars().count();
    }
    fallback
}

fn latest_tool_result(messages: &[CanonicalMessage]) -> Option<&ToolResult> {
    messages.iter().rev().find_map(|message| {
        message
            .parts
            .iter()
            .rev()
            .find_map(|part| match &part.payload {
                ContentPart::ToolResult { result } => Some(result),
                _ => None,
            })
    })
}
