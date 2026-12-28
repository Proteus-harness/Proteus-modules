use proteus_contracts::{
    domain::{TokenUsageCategory, TokenUsageSnapshot, TokenUsageSource, ToolContent, ToolResult},
    model_standard::{
        CanonicalMessage, CanonicalModelRequest, ContentPart, MessageMetadata, MessageRole,
        TokenUsage,
        input_estimates::{ContextTokenEstimateSource, ModelInputEstimate},
    },
};
use proteus_json_byte_count::{ByteCounter, serialized_json_len, serialized_json_str_len};
use serde_json::Value;

#[cfg(test)]
std::thread_local! {
    pub(crate) static REQUEST_ESTIMATES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(crate) fn request_token_usage_snapshot(
    request: &CanonicalModelRequest,
    actual: Option<TokenUsage>,
    phase: &str,
) -> TokenUsageSnapshot {
    #[cfg(test)]
    REQUEST_ESTIMATES.with(|count| count.set(count.get() + 1));
    let categories = estimate_request_categories(request);
    let estimated_input_tokens = categories
        .iter()
        .fold(0u32, |sum, category| sum.saturating_add(category.tokens));
    // Порог автокомпакта кладёт в metadata request_from_state по отчёту
    // компактора — берём его, чтобы метка в клиентах совпадала с триггером.
    let compaction_trigger_tokens = request
        .metadata
        .get("compaction_trigger_tokens")
        .and_then(Value::as_u64)
        .and_then(|value| u32::try_from(value).ok());
    let estimate =
        TokenUsageSnapshot::new(request.model.clone(), estimated_input_tokens, categories)
            .with_phase(phase)
            .with_max_input_tokens(request.limits.max_input_tokens)
            .with_compaction_trigger_tokens(compaction_trigger_tokens);
    finish_usage(estimate, actual)
}

/// The streamed request can release its messages once the host has taken
/// them. Only the small input estimate and terminal provider usage are needed.
pub(crate) fn finish_usage(
    mut estimate: TokenUsageSnapshot,
    actual: Option<TokenUsage>,
) -> TokenUsageSnapshot {
    if let Some(usage) = actual.as_ref() {
        append_provider_cache_categories(&mut estimate.categories, usage);
        estimate.source = TokenUsageSource::Mixed;
    } else {
        estimate.source = TokenUsageSource::Estimated;
    }
    estimate.with_actual(actual)
}

fn estimate_request_categories(request: &CanonicalModelRequest) -> Vec<TokenUsageCategory> {
    let mut bytes = RequestCategoryBytes {
        instructions: request
            .instructions
            .iter()
            .map(|instruction| instruction.text.len())
            .sum::<usize>(),
        ..Default::default()
    };
    if !request.instructions.is_empty() {
        bytes.instructions += request.instructions.len() * 8;
    }

    // This metadata supplies only opaque-part hints. A request without
    // opaque input never needs the decode or duplicate-ID check.
    let mut estimates = None;
    let mut opaque_tokens = 0u32;
    for message in &request.messages {
        let mut estimated_opaque_parts = 0;
        for part in &message.parts {
            match &part.payload {
                ContentPart::Text { text }
                | ContentPart::ReasoningSummary { text }
                | ContentPart::Reasoning { text, .. } => {
                    bytes.messages += text.len();
                }
                ContentPart::Context { chunk } => {
                    bytes.context += chunk.source.len()
                        + chunk
                            .path
                            .as_deref()
                            .map(displayed_path_bytes)
                            .unwrap_or_default()
                        + chunk.content.len()
                        + json_value_bytes(&chunk.metadata);
                }
                ContentPart::FileRef { path, content } => {
                    bytes.files +=
                        displayed_path_bytes(path) + content.as_deref().unwrap_or_default().len();
                }
                ContentPart::ToolCall { call } => {
                    bytes.tool_calls +=
                        call.id.as_str().len() + call.name.len() + json_value_bytes(&call.args);
                }
                ContentPart::ToolResult { result } => {
                    let text_bytes = tool_result_text_bytes(result);
                    bytes.tool_results += result.call_id.as_str().len()
                        + text_bytes
                        + json_value_bytes(&result.metadata);
                }
                ContentPart::Patch { patch } => {
                    bytes.patches += patch.content.len();
                }
                ContentPart::Opaque { data, .. } => {
                    let hint = estimates
                        .get_or_insert_with(|| ModelInputEstimate::from_metadata(&request.metadata))
                        .as_ref()
                        .and_then(|estimates| estimates.tokens_for(part));
                    // Zero still identifies a provider-estimated checkpoint.
                    estimated_opaque_parts += usize::from(hint.is_some());
                    let tokens =
                        hint.unwrap_or_else(|| estimate_tokens_from_bytes(json_value_bytes(data)));
                    opaque_tokens = opaque_tokens.saturating_add(tokens);
                }
                // OpenAI/other adapters replay the assistant text, not hosted
                // activity records or source annotations, on the next request.
                ContentPart::HostedToolActivity { .. } | ContentPart::Citation { .. } => {}
                _ => {}
            }
        }
        if estimated_opaque_parts == 0 || estimated_opaque_parts != message.parts.len() {
            bytes.messages += message_envelope_bytes(message);
        }
    }

    bytes.tool_schemas = request
        .tools
        .iter()
        .map(|tool| serialized_json_len(tool).unwrap_or(0))
        .sum::<usize>();

    [
        ("instructions", bytes.instructions),
        ("messages", bytes.messages),
        ("context", bytes.context),
        ("tool_calls", bytes.tool_calls),
        ("tool_results", bytes.tool_results),
        ("files", bytes.files),
        ("patches", bytes.patches),
        ("tool_schemas", bytes.tool_schemas),
    ]
    .into_iter()
    .filter_map(|(name, bytes)| {
        let tokens = estimate_tokens_from_bytes(bytes).saturating_add(if name == "context" {
            opaque_tokens
        } else {
            0
        });
        (tokens > 0)
            .then(|| TokenUsageCategory::new(name, tokens).with_source(TokenUsageSource::Estimated))
    })
    .collect()
}

fn displayed_path_bytes(path: &std::path::Path) -> usize {
    path.to_str()
        .map(str::len)
        .unwrap_or_else(|| path.display().to_string().len())
}

#[cfg(test)]
std::thread_local! {
    static JSON_VALUE_SERIALIZATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn json_value_bytes(value: &Value) -> usize {
    compact_value_len(value)
}

// Count known punctuation once per collection rather than visiting a
// serializer and its writer for every delimiter. Reuse the shared compact
// string size counter and leave number spelling to serde_json.
fn compact_value_len(value: &Value) -> usize {
    fn add(left: usize, right: usize) -> usize {
        left.checked_add(right)
            .filter(|length| *length <= isize::MAX as usize)
            .expect("capacity overflow")
    }

    match value {
        Value::Null => 4,
        Value::Bool(true) => 4,
        Value::Bool(false) => 5,
        Value::String(text) => serialized_json_str_len(text),
        Value::Array(array) => array
            .iter()
            .fold(2 + array.len().saturating_sub(1), |bytes, value| {
                add(bytes, compact_value_len(value))
            }),
        Value::Object(object) => object.iter().fold(
            2 + object.len() + object.len().saturating_sub(1),
            |bytes, (key, value)| {
                let key = serialized_json_str_len(key);
                add(add(bytes, key), compact_value_len(value))
            },
        ),
        Value::Number(number) => compact_number_len(number),
    }
}

fn compact_number_len(number: &serde_json::Number) -> usize {
    if !number.is_f64()
        && let Some(n) = number.as_i128()
        && let Ok(magnitude) = u64::try_from(n.unsigned_abs())
        && serde_json::Number::from_i128(n).as_ref() == Some(number)
    {
        return 1 + magnitude.checked_ilog10().unwrap_or(0) as usize + usize::from(n < 0);
    }
    // Keep serde's float spelling and any noncanonical integer
    // spellings preserved by its arbitrary_precision feature.
    serialized_json_len(number).expect("JSON number is serializable")
}

#[test]
fn compact_number_measure_keeps_decimal_boundaries_and_serde_fallbacks() {
    use serde_json::Number;

    let exact = |number: Number| {
        assert_eq!(
            compact_number_len(&number),
            serde_json::to_vec(&Value::Number(number)).unwrap().len()
        );
    };
    for exponent in 0..=19 {
        let center = 10u64.pow(exponent);
        for n in [center - 1, center, center + 1] {
            exact(Number::from(n));
            if let Ok(n) = i64::try_from(n) {
                exact(Number::from(-n));
            }
        }
    }
    for integer in [i64::MIN, i64::MAX] {
        exact(Number::from(integer));
    }
    exact(Number::from(u64::MAX));
    for literal in [
        "-0",
        "-0.0",
        "1.25e-97",
        "1.00",
        "1E+200",
        "-2.2250738585072014e-308",
        "-9223372036854775809",
        "18446744073709551616",
    ] {
        exact(serde_json::from_str(literal).unwrap());
    }
}

#[test]
fn compact_value_measure_keeps_serde_punctuation_and_scalar_spelling() {
    use serde_json::json;
    let escaped = "\n\r\t\u{0}\"\\ // 😀Ж";
    let cases = [
        Value::Null,
        json!(true),
        json!(false),
        json!(-0.0_f64),
        json!(u64::MAX),
        json!(i64::MIN),
        json!(1.25e-97_f64),
        json!(escaped),
        json!({(escaped.repeat(64)): escaped.repeat(4096)}),
        json!([]),
        json!({}),
        json!({(escaped): [[], {}, [3, null, ""]], "nested": {"a": true, "b": -94}}),
    ];
    for value in cases {
        assert_eq!(
            compact_value_len(&value),
            serialized_json_len(&value).unwrap()
        );
    }
}

fn message_metadata_bytes(metadata: &MessageMetadata) -> usize {
    if metadata.is_null() {
        return "null".len();
    }
    if let Some(reference) = metadata.history_ref_digest() {
        // Compact references serialize as one ASCII field with a fixed-width
        // hex value. Count its bytes without rendering or materializing JSON.
        return proteus_contracts::contracts::HISTORY_REF_KEY.len()
            + reference.len() * 2
            + r#"{"":""}"#.len();
    }
    #[cfg(test)]
    JSON_VALUE_SERIALIZATIONS.with(|count| count.set(count.get() + 1));
    serialized_json_len(metadata).expect("message metadata is serializable")
}

fn tool_result_text_bytes(result: &ToolResult) -> usize {
    match result.error.as_deref().filter(|error| !error.is_empty()) {
        Some(error) => error.len(),
        None if !result.output.is_empty() => result.output.len(),
        None => {
            // A lone JSON item renders as compact JSON, with no separator
            // or fallback status. Count it without formatting through a
            // display adapter for each escaped byte or collection item.
            if let [ToolContent::Json { value }] = result.content.as_slice() {
                return json_value_bytes(value);
            }
            // Empty direct fields use the canonical joined text/status
            // formatter, but accounting needs no owned rendering.
            let mut bytes = ByteCounter::default();
            result
                .write_text_or_status(&mut bytes)
                .expect("tool result text can always be counted");
            bytes.into_count()
        }
    }
}

#[derive(Default)]
struct RequestCategoryBytes {
    instructions: usize,
    messages: usize,
    context: usize,
    tool_calls: usize,
    tool_results: usize,
    files: usize,
    patches: usize,
    tool_schemas: usize,
}

fn append_provider_cache_categories(categories: &mut Vec<TokenUsageCategory>, usage: &TokenUsage) {
    [
        ("provider_cache_read", usage.cached_input_tokens),
        ("provider_cache_write", usage.cache_creation_input_tokens),
    ]
    .into_iter()
    .filter_map(|(name, tokens)| {
        tokens
            .filter(|tokens| *tokens > 0)
            .map(|tokens| (name, tokens))
    })
    .for_each(|(name, tokens)| {
        categories
            .push(TokenUsageCategory::new(name, tokens).with_source(TokenUsageSource::Provider));
    });
}

fn message_envelope_bytes(message: &CanonicalMessage) -> usize {
    let role_bytes = match message.role {
        MessageRole::System => "system".len(),
        MessageRole::Developer => "developer".len(),
        MessageRole::User => "user".len(),
        MessageRole::Assistant => "assistant".len(),
        MessageRole::Tool => "tool".len(),
        _ => 0,
    };
    role_bytes
        + message.name.as_deref().map(str::len).unwrap_or_default()
        + message
            .tool_call_id
            .as_ref()
            .map(|id| id.as_str().len())
            .unwrap_or_default()
        + message_metadata_bytes(&message.metadata)
        + 4
}

fn estimate_tokens_from_bytes(bytes: usize) -> u32 {
    if bytes == 0 {
        0
    } else {
        (bytes / 4).max(1).min(u32::MAX as usize) as u32
    }
}

/// Реальный usage последнего model-ответа — точка отсчёта для оценки давления
/// на контекст в следующем compaction-чеке (как inline auto-compact в Codex).
pub(crate) struct LastModelUsage {
    pub(crate) usage: TokenUsage,
    /// Сколько сообщений model_messages покрывал этот usage (включая
    /// assistant-ответ). Всё, что добавлено позже, оценивается по chars/4.
    pub(crate) message_count: usize,
}

/// Оценка токенов истории для триггера компактора: если есть реальный usage
/// прошлого запроса, берём его (input+output) плюс chars/4-дельту новых
/// сообщений; chars/4 по всей истории остаётся нижней границей и fallback-ом.
pub(crate) fn preflight_token_estimate(
    messages: &[CanonicalMessage],
    last_usage: Option<&LastModelUsage>,
    context_hint: Option<u32>,
) -> (u32, ContextTokenEstimateSource) {
    let last = last_usage.filter(|last| last.message_count <= messages.len());
    if last.is_none() && context_hint.is_none() {
        return (
            estimate_message_tokens(messages),
            ContextTokenEstimateSource::Estimated,
        );
    }

    let has_opaque = messages
        .iter()
        .flat_map(|message| &message.parts)
        .any(|part| matches!(part.payload, ContentPart::Opaque { .. }));
    let estimate = match (last, context_hint, has_opaque) {
        (Some(last), _, _) => effective_token_estimate(messages, last, has_opaque),
        // A restored hint covers this checkpoint, including a valid zero.
        (None, Some(hint), true) => hint,
        (None, _, _) => estimate_message_tokens(messages),
    };
    (
        if has_opaque {
            estimate
        } else {
            estimate.max(context_hint.unwrap_or_default())
        },
        ContextTokenEstimateSource::Observed,
    )
}

fn effective_token_estimate(
    messages: &[CanonicalMessage],
    last: &LastModelUsage,
    has_opaque: bool,
) -> u32 {
    let known = last
        .usage
        .input_tokens
        .saturating_add(last.usage.output_tokens);
    let (covered, uncovered) = messages.split_at(last.message_count);
    // With an opaque checkpoint and valid prior usage, only the uncovered
    // tail needs an estimate. The whole-history fallback would be discarded.
    if has_opaque {
        let delta = if uncovered.is_empty() {
            0
        } else {
            tokens_from_message_bytes(message_text_bytes(uncovered), uncovered.len())
        };
        return known.saturating_add(delta);
    }

    // Floor and clamp the whole request and the tail independently. Reuse
    // raw byte totals, not estimated tokens, because rounding is not additive.
    let covered_bytes = message_text_bytes(covered);
    let uncovered_bytes = message_text_bytes(uncovered);
    let whole = tokens_from_message_bytes(
        covered_bytes.saturating_add(uncovered_bytes),
        messages.len(),
    );
    let delta = tokens_from_message_bytes(uncovered_bytes, uncovered.len());
    whole.max(known.saturating_add(delta))
}

pub(crate) fn estimate_message_tokens(messages: &[CanonicalMessage]) -> u32 {
    tokens_from_message_bytes(message_text_bytes(messages), messages.len())
}

fn message_text_bytes(messages: &[CanonicalMessage]) -> usize {
    row_bytes(messages.iter())
}

pub(crate) fn estimate_rows<'a>(
    messages: impl Iterator<Item = &'a CanonicalMessage>,
    len: usize,
) -> u32 {
    tokens_from_message_bytes(row_bytes(messages), len)
}

fn row_bytes<'a>(messages: impl Iterator<Item = &'a CanonicalMessage>) -> usize {
    messages
        .flat_map(|message| &message.parts)
        .fold(0usize, |total, part| {
            total.saturating_add(part_text_len(&part.payload))
        })
}

fn tokens_from_message_bytes(bytes: usize, message_count: usize) -> u32 {
    (bytes / 4)
        .saturating_add(message_count)
        .max(1)
        .min(u32::MAX as usize) as u32
}

fn part_text_len(part: &ContentPart) -> usize {
    match part {
        ContentPart::Text { text } => text.len(),
        ContentPart::Context { chunk } => chunk.content.len(),
        ContentPart::FileRef { content, .. } => content.as_deref().unwrap_or_default().len(),
        ContentPart::ToolCall { call } => call.name.len() + json_value_bytes(&call.args),
        ContentPart::ToolResult { result } => {
            tool_result_text_bytes(result) + json_value_bytes(&result.metadata)
        }
        ContentPart::Patch { patch } => patch.content.len(),
        ContentPart::Opaque { data, .. } => json_value_bytes(data),
        ContentPart::ReasoningSummary { text } | ContentPart::Reasoning { text, .. } => text.len(),
        ContentPart::HostedToolActivity { .. } | ContentPart::Citation { .. } => 0,
        _ => 0,
    }
}

#[cfg(test)]
mod effective_estimate_tests {
    use super::*;

    fn text_message(text: &str) -> CanonicalMessage {
        CanonicalMessage::text(MessageRole::User, text.to_owned())
    }

    #[test]
    fn actual_usage_covers_checkpoint_once_and_only_new_tail_grows() {
        let mut messages = vec![CanonicalMessage::new(
            MessageRole::Assistant,
            vec![ContentPart::Opaque {
                format: "fixture.v1".into(),
                data: serde_json::json!({"ciphertext": "x".repeat(3172)}),
            }],
        )];
        let last = LastModelUsage {
            usage: TokenUsage::new(200, 14),
            message_count: 1,
        };
        assert_eq!(
            preflight_token_estimate(&messages, Some(&last), None).0,
            214
        );
        messages.push(text_message(&"x".repeat(400)));
        assert_eq!(
            preflight_token_estimate(&messages, Some(&last), None).0,
            315
        );
    }

    #[test]
    fn restored_checkpoint_hint_is_observed_even_when_zero_or_usage_is_stale() {
        let messages = [CanonicalMessage::new(
            MessageRole::Assistant,
            vec![ContentPart::Opaque {
                format: "fixture.v1".into(),
                data: serde_json::json!({"ciphertext": "fixture"}),
            }],
        )];
        let stale = LastModelUsage {
            usage: TokenUsage::new(400, 10),
            message_count: 2,
        };
        for usage in [None, Some(&stale)] {
            assert_eq!(
                preflight_token_estimate(&messages, usage, Some(0)),
                (0, ContextTokenEstimateSource::Observed),
            );
            assert_eq!(
                preflight_token_estimate(&messages, usage, None),
                (
                    estimate_message_tokens(&messages),
                    ContextTokenEstimateSource::Estimated
                ),
            );
        }
    }

    #[test]
    fn without_usage_falls_back_to_char_estimate() {
        let messages = vec![text_message(&"x".repeat(400))];
        assert_eq!(
            preflight_token_estimate(&messages, None, None).0,
            estimate_message_tokens(&messages)
        );
    }

    #[test]
    fn usage_dominates_char_estimate_for_covered_history() {
        // Реальный usage сильно выше chars/4 (thinking, schemas, плотный код).
        let messages = vec![text_message("short"), text_message("reply")];
        let last = LastModelUsage {
            usage: TokenUsage::new(50_000, 2_000),
            message_count: 2,
        };

        let estimate = preflight_token_estimate(&messages, Some(&last), None).0;

        assert!(estimate >= 52_000, "{estimate}");
    }

    #[test]
    fn new_messages_after_usage_add_char_delta() {
        let mut messages = vec![text_message("short"), text_message("reply")];
        let last = LastModelUsage {
            usage: TokenUsage::new(10_000, 500),
            message_count: 2,
        };
        let base = preflight_token_estimate(&messages, Some(&last), None).0;

        messages.push(text_message(&"y".repeat(4_000)));
        let grown = preflight_token_estimate(&messages, Some(&last), None).0;

        assert!(grown >= base + 900, "base={base}, grown={grown}");
    }

    #[test]
    fn stale_usage_after_history_shrink_is_ignored() {
        let messages = vec![text_message("short")];
        let last = LastModelUsage {
            usage: TokenUsage::new(90_000, 1_000),
            message_count: 5,
        };

        assert_eq!(
            preflight_token_estimate(&messages, Some(&last), None).0,
            estimate_message_tokens(&messages)
        );
    }
}

#[cfg(test)]
mod tool_result_text_tests {
    use super::*;
    use proteus_contracts::domain::ToolContent;
    use serde_json::json;

    #[test]
    fn one_json_tool_result_counts_the_exact_display_bytes() {
        for value in [
            Value::Null,
            Value::Bool(false),
            Value::from("    Пример 文🙂\t\r\n\u{0000}\u{000b}\"".repeat(1_024)),
            json!({"rows": [null, [], {}, "𐐷\t\n", 1.25, -42, u64::MAX]}),
            serde_json::from_str(
                r#"[1E+17,-0,-0.0,9223372036854775808,18446744073709551616,1.00]"#,
            )
            .unwrap(),
        ] {
            for (output, error) in [
                ("", None),
                ("", Some("")),
                ("plain output", Some("")),
                ("plain output", Some("error first")),
            ] {
                let result = ToolResult::new(
                    "fixture".into(),
                    error.is_none(),
                    output.into(),
                    vec![ToolContent::Json {
                        value: value.clone(),
                    }],
                    error.map(str::to_owned),
                    Value::Null,
                );
                assert_eq!(
                    tool_result_text_bytes(&result),
                    result.text_or_status().len()
                );
            }
        }
    }

    #[test]
    fn counts_the_canonical_tool_result_text_without_changing_precedence() {
        let mixed = vec![
            ToolContent::Text {
                text: String::new(),
            },
            ToolContent::Text {
                text: "  hé界🙂\n ".into(),
            },
            ToolContent::Json {
                value: json!({"escaped": "\"\n\u{0000}", "numbers": [null, -5, 1.5]}),
            },
            ToolContent::Image {
                mime_type: "image/png".into(),
                data: "private image payload".into(),
            },
            ToolContent::Binary {
                mime_type: "application/octet-stream".into(),
                data: "private binary payload".into(),
            },
        ];
        for (ok, output, error, content) in [
            (true, "", None, vec![]),
            (false, "", None, vec![]),
            (
                true,
                "",
                None,
                vec![ToolContent::Text {
                    text: String::new(),
                }],
            ),
            (true, "", Some(""), mixed.clone()),
            (true, "ordinary output", Some(""), mixed.clone()),
            (false, "ordinary output", Some("  specific error\n"), mixed),
        ] {
            let result = ToolResult::new(
                "fixture".into(),
                ok,
                output.into(),
                vec![],
                error.map(str::to_owned),
                json!({}),
            )
            .with_content(content);
            assert_eq!(
                tool_result_text_bytes(&result),
                result.text_or_status().len()
            );
        }
    }
}

#[cfg(test)]
mod opaque_estimate_metadata_tests {
    use super::*;
    use proteus_contracts::model_standard::input_estimates::ModelPartTokenEstimate;

    #[test]
    fn invalid_opaque_hint_metadata_falls_back_without_losing_valid_zero() {
        let message = CanonicalMessage::new(
            MessageRole::Assistant,
            vec![ContentPart::Opaque {
                format: "fixture".to_owned(),
                data: serde_json::json!({"blob": "content"}),
            }],
        );
        let part_id = message.parts[0].part_id;
        let mut request = CanonicalModelRequest::new(
            proteus_contracts::domain::ModelRef::new("fixture", "model"),
            vec![message],
        );
        let fallback = estimate_request_categories(&request);
        let estimate = ModelInputEstimate {
            parts: vec![ModelPartTokenEstimate { part_id, tokens: 0 }],
        };
        assert!(estimate.write_metadata(&mut request.metadata));
        assert!(estimate_request_categories(&request).is_empty());
        let key =
            proteus_contracts::model_standard::input_estimates::INPUT_TOKEN_ESTIMATES_METADATA_KEY;
        let duplicate = serde_json::json!({"parts": [{
            "part_id":part_id,"tokens":0
        },{
            "part_id":part_id,"tokens":0
        }]});
        request.metadata[key] = duplicate;
        assert_eq!(estimate_request_categories(&request), fallback);
    }
}

#[cfg(test)]
mod primitive_metadata_tests {
    use super::*;
    use proteus_contracts::domain::ModelRef;
    use serde_json::json;

    #[test]
    fn usage_snapshot_does_not_serialize_empty_or_archived_metadata_for_each_row() {
        let mut messages = (0..50_000)
            .map(|_| CanonicalMessage::text(MessageRole::User, "body"))
            .collect::<Vec<_>>();
        let history_ref = MessageMetadata::from(json!({
            (proteus_contracts::contracts::HISTORY_REF_KEY):
                "0123456789abcdef".repeat(4)
        }));
        assert!(history_ref.history_ref_digest().is_some());
        for row in messages.iter_mut().take(25_000) {
            row.metadata = history_ref.clone();
            row.parts.clear();
        }
        messages[0].metadata = json!({"nested": [0, false, "é🦀\n"]}).into();
        let metadata_bytes: usize = messages
            .iter()
            .map(|row| serialized_json_len(&row.metadata).unwrap())
            .sum();
        let expected = estimate_tokens_from_bytes(messages.len() * 8 + 25_000 * 4 + metadata_bytes);
        let request = CanonicalModelRequest::new(ModelRef::new("fixture", "model"), messages);
        JSON_VALUE_SERIALIZATIONS.with(|count| count.set(0));
        let snapshot = request_token_usage_snapshot(&request, None, "fixture");
        assert_eq!(snapshot.categories.len(), 1);
        assert_eq!(snapshot.categories[0].tokens, expected);
        JSON_VALUE_SERIALIZATIONS.with(|count| assert_eq!(count.get(), 1));
    }
}
