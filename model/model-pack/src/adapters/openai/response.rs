use std::{borrow::Cow, collections::HashMap};

use anyhow::{Result, anyhow};
use serde_json::Value;

use super::errors::incomplete_response_message;
use crate::{
    adapters::token_counter,
    model_standard::{
        CanonicalMessage, CanonicalModelResponse, FinishReason, MessageRole, TokenUsage,
    },
};

#[path = "response/item.rs"]
mod item;
pub(super) use item::{ItemPhase, parse_message_phase, parse_output_item};

pub(super) fn indexed_item_key(index: usize) -> String {
    format!("output:{index}")
}

pub(super) fn item_key(item: &Value, index: usize) -> Cow<'_, str> {
    item.get("id")
        .and_then(Value::as_str)
        .map_or_else(|| Cow::Owned(indexed_item_key(index)), Cow::Borrowed)
}

// Responses echoes the request and adds per-item reports which grow with the
// input. Nothing reads them back, but every process and the permanent journal
// would carry them for each answer.
fn drop_request_echo(response: &mut Value) {
    let Some(fields) = response.as_object_mut() else {
        return;
    };
    fields.retain(|key, _| {
        !matches!(
            key.as_str(),
            "input_transformations" | "tools" | "instructions"
        )
    });
    if let Some(usage) = fields.get_mut("usage").and_then(Value::as_object_mut) {
        usage.retain(|key, _| key != "attribution");
    }
}

pub(super) fn from_openai_response(
    mut response: Value,
    ids: Option<&HashMap<String, crate::domain::MessageId>>,
) -> Result<CanonicalModelResponse> {
    if let Some(error) = response.get("error").filter(|error| !error.is_null()) {
        return Err(anyhow!("OpenAI API error: {error}"));
    }
    if response.get("status").and_then(Value::as_str) == Some("incomplete") {
        return Err(anyhow!(incomplete_response_message(&response)));
    }

    // Echoes are not part of the canonical response. Release them before
    // building any owned answer text, hosted results, or tool arguments.
    drop_request_echo(&mut response);
    let ids = ids.filter(|map| !map.is_empty());
    let mut messages = Vec::new();
    let mut tool_calls = Vec::new();

    for (index, item) in response
        .get("output")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("OpenAI response did not contain output array"))?
        .iter()
        .enumerate()
    {
        if let Some(mut message) =
            parse_output_item(item, Some(&mut tool_calls), ItemPhase::FromMessage)?
        {
            if let Some(id) = ids.and_then(|map| map.get(item_key(item, index).as_ref())) {
                message.id = *id;
            }
            messages.push(message);
        }
    }

    let finish_reason = if tool_calls.is_empty() {
        FinishReason::Stop
    } else {
        FinishReason::ToolCalls
    };
    if messages.is_empty() {
        messages.push(CanonicalMessage::new(MessageRole::Assistant, Vec::new()));
    }
    let mut resp = CanonicalModelResponse::from_messages(messages, tool_calls, finish_reason);
    resp.usage = response.get("usage").and_then(parse_usage);
    resp.end_turn = response.get("end_turn").and_then(Value::as_bool);
    Ok(resp.with_provider_metadata(response))
}

fn parse_usage(usage: &Value) -> Option<TokenUsage> {
    let input_tokens = token_counter(usage.get("input_tokens"))?;
    let output_tokens = token_counter(usage.get("output_tokens"))?;
    // Responses already counts cached input in its total, unlike Messages.
    let input = &usage["input_tokens_details"];
    let output = &usage["output_tokens_details"];
    Some(
        TokenUsage::new(input_tokens, output_tokens)
            .with_cached_input_tokens(token_counter(input.get("cached_tokens")))
            .with_cache_creation_input_tokens(token_counter(input.get("cache_write_tokens")))
            .with_reasoning_output_tokens(token_counter(output.get("reasoning_tokens"))),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn metadata_keeps_the_answer_without_the_echoed_request() {
        let output = json!([{"type":"message","role":"assistant",
            "content":[{"type":"output_text","text":"hi"}]}]);
        let response = from_openai_response(
            json!({
                "id": "resp", "status": "completed", "output": output,
                "tools": [{"name": "shell"}], "instructions": "long",
                "input_transformations": [{"id": "item", "action": "none"}],
                "usage": {"input_tokens": 3, "output_tokens": 2,
                    "attribution": {"items": [{"input_tokens": 3}]}}
            }),
            None,
        )
        .unwrap();
        assert_eq!(response.usage.unwrap().input_tokens, 3);
        assert_eq!(
            response.provider_metadata,
            json!({"id": "resp", "status": "completed", "output": output,
                "usage": {"input_tokens": 3, "output_tokens": 2}})
        );
    }

    #[test]
    fn removing_echoes_keeps_canonical_answer_and_failure_diagnostics() {
        let answer = "Пример 🦀".repeat(8192);
        let raw = json!({
            "id": "provider-answer",
            "end_turn": true,
            "tools": [{"description": "schema text".repeat(32768)}],
            "instructions": "setup".repeat(65536),
            "input_transformations": [{"id":"prior","action":"none"}],
            "output":[{"type":"message","role":"assistant","phase":"final_answer",
                "content":[{"type":"output_text","text":&answer}]}],
            "usage":{"input_tokens":9,"output_tokens":2,"input_tokens_details":{"cached_tokens":4},
                "attribution": {"details":"large diagnostic".repeat(8192)}}
        });
        let mut ids = HashMap::new();
        let message_id = crate::domain::new_message_id();
        ids.insert(indexed_item_key(0), message_id);
        let response = from_openai_response(raw.clone(), Some(&ids)).unwrap();
        assert_eq!(response.messages[0].id, message_id);
        assert_eq!(response.end_turn, Some(true));
        assert_eq!(
            response.messages[0].phase,
            Some(crate::model_standard::MessagePhase::FinalAnswer)
        );
        assert!(matches!(&response.messages[0].parts[0].payload,
            crate::model_standard::ContentPart::Text { text } if *text == answer));
        assert_eq!(response.provider_metadata["output"], raw["output"]);
        let usage = response.usage.unwrap();
        assert_eq!(usage.cached_input_tokens, Some(4));
        assert_eq!(
            response.provider_metadata["usage"],
            json!({
                "input_tokens":9,"output_tokens":2,"input_tokens_details":{"cached_tokens":4}
            })
        );

        let mut failed = raw;
        failed["status"] = json!("incomplete");
        failed["error"] = json!({"code":"fixture_failure","message":"provider refused"});
        assert_eq!(
            from_openai_response(failed, None).unwrap_err().to_string(),
            "OpenAI API error: {\"code\":\"fixture_failure\",\"message\":\"provider refused\"}",
        );
    }
}
