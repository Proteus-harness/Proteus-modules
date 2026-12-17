//! Success settlement borrows the canonical wire shape, not its payloads.
use anyhow::Result;
use proteus_contracts::contracts::{ProcessWorkflowResponse, WorkflowOutput};
use serde_json::Value;
use std::mem;

#[path = "../../../../support/canonical-wire.rs"]
mod canonical_wire;
use canonical_wire::{restore_messages, restore_string, slot_at, take_compact_string};

pub(super) fn finish(mut result: WorkflowOutput) -> Result<Value> {
    let messages = mem::take(&mut result.new_messages);
    // Keep the Option tag: Some([]) is a deliberate replacement.
    let replacement = result.history_replacement.as_mut().map(mem::take);
    let text = take_compact_string(&mut result.output.text);
    let mut envelope = serde_json::to_value(ProcessWorkflowResponse::new(result))?;
    if let Some(text) = text {
        restore_string(
            slot_at(&mut envelope, &["result", "output", "text"]),
            text,
            "serialized workflow output omitted its text",
            "serialized workflow output text slot changed",
        )?;
    }
    restore_messages(
        &mut envelope,
        (
            messages,
            &["result", "new_messages"],
            "serialized workflow result omitted its appended messages",
        ),
    )?;
    if let Some(replacement) = replacement {
        restore_messages(
            &mut envelope,
            (
                replacement,
                &["result", "history_replacement"],
                "serialized workflow result omitted its replacement messages",
            ),
        )?;
    }
    Ok(envelope)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proteus_contracts::{
        domain::AgentOutput,
        model_standard::{CanonicalMessage, ContentPart, MessageRole},
    };
    use serde_json::json;

    #[test]
    fn workflow_reply_preserves_terminal_text_and_append_or_replacement_shape() {
        let compact = || "Привет🧪\"\n".repeat(700).into_boxed_str().into_string();
        for replacement in [None, Some(false), Some(true)] {
            let text = compact();
            let text_ptr = text.as_ptr();
            let row = CanonicalMessage::text(MessageRole::Assistant, compact());
            let ContentPart::Text { text: original } = &row.parts[0].payload else {
                panic!("fixture text");
            };
            let original_ptr = original.as_ptr();
            let mut result = WorkflowOutput::new(
                AgentOutput::new(text, json!({"z":"unknown", "nested":[null, false], "a":1})),
                vec![row],
            );
            result.history_replacement = replacement.map(|nonempty| {
                if nonempty {
                    vec![CanonicalMessage::text(MessageRole::User, "replacement")]
                } else {
                    vec![]
                }
            });
            let expected =
                serde_json::to_value(ProcessWorkflowResponse::new(result.clone())).unwrap();
            let actual = finish(result).unwrap();
            assert_eq!(
                serde_json::to_vec(&actual).unwrap(),
                serde_json::to_vec(&expected).unwrap()
            );
            assert_eq!(
                actual["result"]["output"]["text"]
                    .as_str()
                    .unwrap()
                    .as_ptr(),
                text_ptr
            );
            assert_eq!(
                actual["result"]["new_messages"][0]["parts"][0]["payload"]["Text"]["text"]
                    .as_str()
                    .unwrap()
                    .as_ptr(),
                original_ptr,
            );
        }
    }
}
