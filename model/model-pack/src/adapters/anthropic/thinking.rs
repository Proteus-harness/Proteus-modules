//! Model-facing thinking blocks, independent of the batch and SSE envelopes.
use std::borrow::Cow;

use serde_json::Value;

use crate::model_standard::ContentPart;

// A signature, even an empty one, preserves the block independently of its text.
// The JSON response borrows its fields; the streaming collector hands them over.
pub(super) fn thinking_part<S: AsRef<str> + Into<String>>(
    text: S,
    signature: Option<S>,
) -> Option<ContentPart> {
    if signature.is_none() && text.as_ref().trim_start().is_empty() {
        return None;
    }
    Some(ContentPart::Reasoning {
        text: text.into(),
        signature: signature.map(Into::into),
    })
}

#[derive(Debug)]
pub(super) struct RedactedThinking(Value);

impl RedactedThinking {
    pub(super) fn validate(block: &Value) -> Result<(), &'static str> {
        if block.get("data").and_then(Value::as_str).is_none() {
            return Err("redacted_thinking missing opaque data");
        }
        Ok(())
    }

    pub(super) fn parse(block: Cow<'_, Value>) -> Result<Self, &'static str> {
        Self::validate(&block)?;
        Ok(Self(block.into_owned()))
    }

    pub(super) fn into_part(self) -> ContentPart {
        ContentPart::Opaque {
            format: super::REDACTED_THINKING_FORMAT.into(),
            data: self.0,
        }
    }
}
