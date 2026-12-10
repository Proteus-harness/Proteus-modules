use std::{borrow::Cow, time::Duration};

use anyhow::Result;
use async_trait::async_trait;
use futures_util::stream;
use serde_json::json;

use crate::{
    contracts::{Model, ModelEventStream},
    domain::{ModelRef, ToolCall, ToolResult, new_call_id},
    model_standard::{
        CanonicalMessage, CanonicalModelRequest, CanonicalModelResponse, ContentPart, FinishReason,
        MessageRole, ModelCapabilities, ModelStreamEvent,
    },
};

/// Фейковая модель для тестов и локальной разработки.
///
/// По умолчанию возвращает ответ "одним чанком" — совместимо со старым
/// поведением. Если создана через `with_streaming(delay_ms)`, режим
/// `stream()` разбивает final text на слова и эмитит их как
/// `ModelStreamEvent::TextDelta` с опциональной задержкой между ними,
/// чтобы intergration-тесты могли проверить UI-цикл стрима.
#[derive(Debug, Default, Clone)]
pub struct FakeModelClient {
    stream_chunking: Option<StreamChunking>,
}

#[derive(Debug, Clone)]
struct StreamChunking {
    delay: Option<Duration>,
}

impl FakeModelClient {
    /// Возвращает фейковый клиент, который в режиме stream разбивает
    /// ответ на слова. `delay_ms = None` — эмитит дельты без задержек
    /// (для unit-тестов). `Some(n)` — `tokio::time::sleep(n)` между
    /// чанками (для ручного UX-теста).
    pub fn with_streaming(delay_ms: Option<u64>) -> Self {
        Self {
            stream_chunking: Some(StreamChunking {
                delay: delay_ms.map(Duration::from_millis),
            }),
        }
    }
}

#[async_trait]
impl Model for FakeModelClient {
    fn id(&self) -> std::borrow::Cow<'static, str> {
        "fake".into()
    }

    fn capabilities(&self, _model: &ModelRef) -> anyhow::Result<ModelCapabilities> {
        Ok(
            ModelCapabilities::basic_text_and_tools()
                .with_streaming(self.stream_chunking.is_some()),
        )
    }

    async fn stream(&self, request: CanonicalModelRequest) -> Result<ModelEventStream> {
        self.stream_with_mode(request, true)
    }
}

impl FakeModelClient {
    pub(crate) fn stream_with_mode(
        &self,
        request: CanonicalModelRequest,
        stream: bool,
    ) -> Result<ModelEventStream> {
        let response = self.complete_response(request)?;
        let Some(chunking) = self.stream_chunking.as_ref().filter(|_| stream) else {
            // Обычное поведение: всё одним Response-event'ом.
            return Ok(Box::pin(stream::once(async move {
                Ok(ModelStreamEvent::Response { response })
            })));
        };
        let delay = chunking.delay;

        // Split only as the consumer asks for each delta.
        let stream = async_stream::stream! {
            for message in &response.messages {
                let text = text_for_deltas(message);
                for word in text.split_inclusive(char::is_whitespace) {
                    if let Some(delay) = delay {
                        tokio::time::sleep(delay).await;
                    }
                    yield Ok(ModelStreamEvent::TextDelta {
                        message_id: message.id,
                        phase: message.phase,
                        text: word.to_owned(),
                    });
                }
            }
            yield Ok(ModelStreamEvent::Response { response });
        };
        Ok(Box::pin(stream))
    }
}

// A normal fake reply has one visible text part. Borrow it across polls rather
// than keeping a second complete answer alive while emitting individual words.
// Delegate multipart and non-text content to the canonical display projection.
fn text_for_deltas(message: &CanonicalMessage) -> Cow<'_, str> {
    if let [part] = message.parts.as_slice()
        && let ContentPart::Text { text } = &part.payload
    {
        return Cow::Borrowed(if text.trim_start().is_empty() {
            ""
        } else {
            text
        });
    }
    Cow::Owned(message.display_text())
}

impl FakeModelClient {
    fn complete_response(&self, request: CanonicalModelRequest) -> Result<CanonicalModelResponse> {
        let user_text = match latest_turn_input(&request) {
            LatestTurnInput::User(text) => text,
            LatestTurnInput::ToolResult(result) => {
                let result_text = result.text_or_status();
                let message = CanonicalMessage::text(
                    MessageRole::Assistant,
                    format!("Fake final answer after tool result:\n{result_text}"),
                );
                return Ok(
                    CanonicalModelResponse::new(message, Vec::new(), FinishReason::Stop)
                        .with_provider_metadata(json!({"provider": "fake"})),
                );
            }
            LatestTurnInput::Other => "",
        };

        // Trigger pattern `remember_fact <content>` emits a real tool call into
        // the remember_fact builtin. This lets integration tests exercise the
        // full tool-call round trip without depending on an external worker.
        // Historical "read_file <path>" trigger was retired when file tools
        // moved to the reference process worker. It is now available again
        // only when the request explicitly exposes that process tool, which
        // makes it useful for installed/component integration evidence without
        // inventing a hidden builtin fallback.
        let trigger = user_text.trim();
        if let Some(path) = parse_read_file_request(trigger)
            && request.tools.iter().any(|tool| tool.name == "read_file")
        {
            let call = ToolCall::new(new_call_id(), "read_file", json!({ "path": path }));
            let message = CanonicalMessage::new(
                MessageRole::Assistant,
                vec![ContentPart::ToolCall { call: call.clone() }],
            );
            return Ok(
                CanonicalModelResponse::new(message, vec![call], FinishReason::ToolCalls)
                    .with_provider_metadata(json!({"provider": "fake"})),
            );
        }
        if is_apply_patch_request(trigger) {
            let call = ToolCall::new(
                new_call_id(),
                "apply_patch",
                json!({ "patch": "*** Begin Patch\n*** Add File: smoke.txt\n+smoke\n*** End Patch" }),
            );
            let message = CanonicalMessage::new(
                MessageRole::Assistant,
                vec![ContentPart::ToolCall { call: call.clone() }],
            );
            return Ok(
                CanonicalModelResponse::new(message, vec![call], FinishReason::ToolCalls)
                    .with_provider_metadata(json!({"provider": "fake"})),
            );
        }
        if is_request_user_input_request(trigger) {
            let call = ToolCall::new(
                new_call_id(),
                "request_user_input",
                json!({
                    "title": "Smoke input",
                    "header": "Choice",
                    "question": "Which smoke path should continue?",
                    "options": [
                        { "label": "Approve", "description": "approve the smoke request" },
                        { "label": "Deny", "description": "deny the smoke request" }
                    ]
                }),
            );
            let message = CanonicalMessage::new(
                MessageRole::Assistant,
                vec![ContentPart::ToolCall { call: call.clone() }],
            );
            return Ok(
                CanonicalModelResponse::new(message, vec![call], FinishReason::ToolCalls)
                    .with_provider_metadata(json!({"provider": "fake"})),
            );
        }
        if let Some(fact) = parse_remember_fact_request(trigger) {
            let call = ToolCall::new(
                new_call_id(),
                "remember_fact",
                json!({ "kind": "fact", "content": fact }),
            );
            let message = CanonicalMessage::new(
                MessageRole::Assistant,
                vec![ContentPart::ToolCall { call: call.clone() }],
            );
            return Ok(
                CanonicalModelResponse::new(message, vec![call], FinishReason::ToolCalls)
                    .with_provider_metadata(json!({"provider": "fake"})),
            );
        }

        let context_chunks = request
            .messages
            .iter()
            .flat_map(|message| &message.parts)
            .filter(|part| matches!(&part.payload, ContentPart::Context { .. }))
            .count();
        let message = CanonicalMessage::text(
            MessageRole::Assistant,
            format!(
                "Fake final answer. task={user_text:?}; context_chunks={context_chunks}; tools={}",
                request.tools.len()
            ),
        );
        Ok(
            CanonicalModelResponse::new(message, Vec::new(), FinishReason::Stop)
                .with_provider_metadata(json!({"provider": "fake"})),
        )
    }
}

enum LatestTurnInput<'a> {
    User(&'a str),
    ToolResult(&'a ToolResult),
    Other,
}

fn latest_turn_input(request: &CanonicalModelRequest) -> LatestTurnInput<'_> {
    for message in request.messages.iter().rev() {
        // The first user text in a row wins even if a later part is a tool result.
        if message.role == MessageRole::User
            && let Some(text) = message.parts.iter().find_map(|part| match &part.payload {
                ContentPart::Text { text } => Some(text.as_str()),
                _ => None,
            })
        {
            return LatestTurnInput::User(text);
        }
        if let Some(result) = message
            .parts
            .iter()
            .rev()
            .find_map(|part| match &part.payload {
                ContentPart::ToolResult { result } => Some(result),
                _ => None,
            })
        {
            return LatestTurnInput::ToolResult(result);
        }
    }
    LatestTurnInput::Other
}

fn parse_remember_fact_request(trimmed: &str) -> Option<&str> {
    trimmed
        .strip_prefix("remember_fact ")
        .or_else(|| trimmed.strip_prefix("remember_fact:"))
        .map(str::trim)
        .filter(|content| !content.is_empty())
}

fn is_apply_patch_request(trimmed: &str) -> bool {
    trimmed.eq_ignore_ascii_case("apply_patch")
        || trimmed.starts_with("apply_patch ")
        || trimmed.starts_with("apply_patch:")
}

fn parse_read_file_request(trimmed: &str) -> Option<&str> {
    let path = trimmed.strip_prefix("read_file ")?.trim();
    (!path.is_empty()).then_some(path)
}

fn is_request_user_input_request(trimmed: &str) -> bool {
    trimmed.eq_ignore_ascii_case("request_user_input")
        || trimmed.starts_with("request_user_input ")
        || trimmed.starts_with("request_user_input:")
        || trimmed.eq_ignore_ascii_case("ask_user_input")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        domain::{ToolResult, ToolSafety, ToolSpec},
        model_standard::{CanonicalMessage, MessageRole, ModelStreamEvent},
    };
    use futures_util::StreamExt;

    fn sample_request() -> CanonicalModelRequest {
        CanonicalModelRequest::new(
            ModelRef::new("fake", "x"),
            vec![CanonicalMessage::text(MessageRole::User, "explain tcp")],
        )
    }

    #[test]
    fn borrowed_delta_text_preserves_the_canonical_display_projection() {
        let single = CanonicalMessage::text(MessageRole::Assistant, "  visible 🦀  ");
        assert!(matches!(text_for_deltas(&single), Cow::Borrowed(_)));
        let mixed = CanonicalMessage::new(
            MessageRole::Assistant,
            vec![
                ContentPart::Text {
                    text: "first".into(),
                },
                ContentPart::ReasoningSummary {
                    text: "not visible".into(),
                },
                ContentPart::Text {
                    text: "second".into(),
                },
            ],
        );
        for message in [
            single,
            mixed,
            CanonicalMessage::text(MessageRole::Assistant, "\u{2003}"),
        ] {
            assert_eq!(text_for_deltas(&message).as_ref(), message.display_text());
        }
    }

    #[test]
    fn advertised_streaming_matches_the_fake_instance_mode() {
        let model = ModelRef::new("fake", "fixture");
        for (client, expected_streaming) in [
            (FakeModelClient::default(), false),
            (FakeModelClient::with_streaming(None), true),
            (FakeModelClient::with_streaming(Some(0)), true),
            (FakeModelClient::with_streaming(Some(17)), true),
        ] {
            assert_eq!(
                client.capabilities(&model).unwrap(),
                ModelCapabilities::basic_text_and_tools().with_streaming(expected_streaming)
            );
        }
    }

    #[tokio::test]
    async fn non_streaming_fake_emits_single_response() {
        let client = FakeModelClient::default();
        let mut stream = client.stream(sample_request()).await.unwrap();
        let first = stream.next().await.unwrap().unwrap();
        assert!(matches!(first, ModelStreamEvent::Response { .. }));
        assert!(stream.next().await.is_none());
    }

    #[tokio::test]
    async fn streaming_fake_emits_word_deltas_and_final_response() {
        let client = FakeModelClient::with_streaming(None);
        let mut stream = client.stream(sample_request()).await.unwrap();
        let mut deltas = Vec::new();
        let mut got_response = false;
        while let Some(event) = stream.next().await {
            match event.unwrap() {
                ModelStreamEvent::TextDelta { text, .. } => deltas.push(text),
                ModelStreamEvent::Response { .. } => {
                    got_response = true;
                    break;
                }
                _ => {}
            }
        }
        assert!(!deltas.is_empty(), "expected at least one TextDelta");
        assert!(got_response, "expected final Response");
        // Конкатенация всех дельт должна выдать весь текст.
        let joined = deltas.join("");
        assert!(
            joined.contains("Fake final answer"),
            "joined deltas should contain the full response text, got {joined:?}"
        );
    }

    #[tokio::test]
    async fn fake_model_triggers_apply_patch_tool_call() {
        let client = FakeModelClient::default();
        let request = CanonicalModelRequest::new(
            ModelRef::new("fake", "x"),
            vec![CanonicalMessage::text(MessageRole::User, "apply_patch")],
        );
        let mut stream = client.stream(request).await.unwrap();
        let event = stream.next().await.unwrap().unwrap();
        let response = match event {
            ModelStreamEvent::Response { response } => response,
            other => panic!("expected response event, got {other:?}"),
        };
        assert_eq!(response.tool_calls.len(), 1);
        assert_eq!(response.tool_calls[0].name, "apply_patch");
        assert_eq!(
            response.tool_calls[0].args["patch"].as_str(),
            Some("*** Begin Patch\n*** Add File: smoke.txt\n+smoke\n*** End Patch")
        );
    }

    #[tokio::test]
    async fn fake_model_triggers_read_file_only_when_the_process_tool_is_exposed() {
        let client = FakeModelClient::default();
        let request = CanonicalModelRequest::new(
            ModelRef::new("fake", "x"),
            vec![CanonicalMessage::text(
                MessageRole::User,
                "read_file probe.txt",
            )],
        )
        .with_tools(vec![ToolSpec::new(
            "read_file",
            "read a file",
            json!({"type": "object"}),
            ToolSafety::ReadOnly,
        )]);
        let mut stream = client.stream(request).await.unwrap();
        let response = match stream.next().await.unwrap().unwrap() {
            ModelStreamEvent::Response { response } => response,
            other => panic!("expected response event, got {other:?}"),
        };
        assert_eq!(response.tool_calls.len(), 1);
        assert_eq!(response.tool_calls[0].name, "read_file");
        assert_eq!(response.tool_calls[0].args["path"], "probe.txt");

        let padded = "  read_file probe.txt  ";
        let without_tool = CanonicalModelRequest::new(
            ModelRef::new("fake", "x"),
            vec![CanonicalMessage::text(MessageRole::User, padded)],
        );
        let mut stream = client.stream(without_tool).await.unwrap();
        let response = match stream.next().await.unwrap().unwrap() {
            ModelStreamEvent::Response { response } => response,
            other => panic!("expected response event, got {other:?}"),
        };
        assert!(response.tool_calls.is_empty());
        assert_eq!(
            response.messages[0].display_text(),
            format!("Fake final answer. task={padded:?}; context_chunks=0; tools=0"),
        );
    }

    #[tokio::test]
    async fn fake_model_triggers_request_user_input_tool_call() {
        let client = FakeModelClient::default();
        let request = CanonicalModelRequest::new(
            ModelRef::new("fake", "x"),
            vec![CanonicalMessage::text(
                MessageRole::User,
                "request_user_input",
            )],
        );
        let mut stream = client.stream(request).await.unwrap();
        let event = stream.next().await.unwrap().unwrap();
        let response = match event {
            ModelStreamEvent::Response { response } => response,
            other => panic!("expected response event, got {other:?}"),
        };
        assert_eq!(response.tool_calls.len(), 1);
        assert_eq!(response.tool_calls[0].name, "request_user_input");
        assert_eq!(
            response.tool_calls[0].args["question"].as_str(),
            Some("Which smoke path should continue?")
        );
    }

    #[test]
    fn latest_input_keeps_mixed_message_and_part_precedence() {
        let result = |text| ContentPart::ToolResult {
            result: ToolResult::ok(new_call_id(), text),
        };
        let text = |text: &str| ContentPart::Text {
            text: text.to_owned(),
        };
        let request = |rows| CanonicalModelRequest::new(ModelRef::new("fake", "x"), rows);

        let client = FakeModelClient::default();
        let user_wins = client
            .complete_response(request(vec![CanonicalMessage::new(
                MessageRole::User,
                vec![text(""), result("ignored"), text("also ignored")],
            )]))
            .unwrap();
        assert_eq!(
            user_wins.messages[0].display_text(),
            r#"Fake final answer. task=""; context_chunks=0; tools=0"#
        );

        let tool_wins = client
            .complete_response(request(vec![
                CanonicalMessage::text(MessageRole::User, "old prompt"),
                CanonicalMessage::new(
                    MessageRole::Assistant,
                    vec![result("first"), result("last")],
                ),
                CanonicalMessage::new(MessageRole::User, Vec::new()),
                CanonicalMessage::text(MessageRole::Assistant, "irrelevant"),
            ]))
            .unwrap();
        assert_eq!(
            tool_wins.messages[0].display_text(),
            "Fake final answer after tool result:\nlast"
        );
    }

    #[tokio::test]
    async fn later_user_prompt_overrides_previous_tool_result() {
        let client = FakeModelClient::default();
        let previous_result = ToolResult::error(
            new_call_id(),
            "approval request could not be delivered to any app-server client",
        );
        let request = CanonicalModelRequest::new(
            ModelRef::new("fake", "x"),
            vec![
                CanonicalMessage::text(MessageRole::User, "remember_fact old"),
                CanonicalMessage::new(
                    MessageRole::Tool,
                    vec![ContentPart::ToolResult {
                        result: previous_result,
                    }],
                ),
                CanonicalMessage::text(MessageRole::User, "request_user_input"),
            ],
        );
        let mut stream = client.stream(request).await.unwrap();
        let event = stream.next().await.unwrap().unwrap();
        let response = match event {
            ModelStreamEvent::Response { response } => response,
            other => panic!("expected response event, got {other:?}"),
        };
        assert_eq!(response.tool_calls.len(), 1);
        assert_eq!(response.tool_calls[0].name, "request_user_input");
    }
}
