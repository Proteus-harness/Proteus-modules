use std::sync::Arc;

use anyhow::{Result, anyhow};
use async_trait::async_trait;
use eventsource_stream::Eventsource;
use futures_util::{StreamExt, stream as futures_stream};
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE};
use serde_json::{Value, json};

use crate::{
    adapters::{
        http_retry::send_with_transport_retry,
        secrets::{read_config_string_or_default, read_secret_from_config},
    },
    contracts::{Model, ModelEventStream},
    domain::ModelRef,
    model_standard::{
        CanonicalModelRequest, CanonicalModelResponse, ModelCapabilities, ModelFailure,
        ModelFailureKind, ModelStreamEvent,
    },
};

#[cfg(test)]
use crate::{
    domain::{ToolCall, ToolCallSurface, ToolSpec, ToolSurface},
    model_standard::{CanonicalMessage, ContentPart, FinishReason, MessageRole},
};

mod errors;
#[cfg(test)]
mod image_tests;
mod request;
#[cfg(test)]
mod request_tests;
mod response;
mod sanitize;
mod stop;
mod stream;
#[cfg(test)]
mod transport_tests;
mod usage;

const REDACTED_THINKING_FORMAT: &str = "anthropic.messages.redacted_thinking";

#[cfg(test)]
mod opaque_tests;

#[cfg(test)]
use request::to_anthropic_request;
use request::to_anthropic_request_with_cache;
use response::from_anthropic_response;
#[cfg(test)]
use sanitize::sanitize_provider_text;
use stream::AnthropicStreamState;

#[derive(Debug, Clone)]
pub struct AnthropicMessagesClient {
    http: reqwest::Client,
    secret_config: Value,
    base_url: String,
    api_version: String,
    auth: AnthropicAuth,
    /// Включает SSE-стрим через `"stream": true` в body. Управляется
    /// полем `stream` в provider config; provider profiles включают его
    /// по умолчанию, `stream = false` оставляет non-stream fallback.
    stream_enabled: bool,
    prompt_cache: AnthropicPromptCacheConfig,
}

impl AnthropicMessagesClient {
    pub fn from_provider_config(config: Value) -> Result<Self> {
        let base_url = read_config_string_or_default(
            &config,
            "base_url",
            "https://api.anthropic.com",
            "base_url",
        )?
        .trim_end_matches('/')
        .to_owned();
        let api_version = config
            .get("api_version")
            .and_then(Value::as_str)
            .unwrap_or("2023-06-01")
            .to_owned();
        let auth = AnthropicAuth::from_config(
            config
                .get("auth")
                .and_then(Value::as_str)
                .unwrap_or("x-api-key"),
        )?;
        let stream_enabled = config
            .get("stream")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let prompt_cache = AnthropicPromptCacheConfig::from_provider_config(&config);

        Ok(Self {
            http: reqwest::Client::new(),
            secret_config: config,
            base_url,
            api_version,
            auth,
            stream_enabled,
            prompt_cache,
        })
    }
}

pub fn build_anthropic_messages_adapter(config: Value) -> Result<Arc<dyn Model>> {
    Ok(Arc::new(AnthropicMessagesClient::from_provider_config(
        config,
    )?))
}

#[derive(Debug, Clone, Default)]
struct AnthropicPromptCacheConfig {
    enabled: bool,
    ttl: Option<String>,
}

// The editable field and the adapter use the same fallback when the canonical key is absent.
pub(super) fn prompt_cache_default(config: &Value) -> bool {
    config
        .get("prompt_caching")
        .and_then(Value::as_bool)
        .unwrap_or(true)
}

impl AnthropicPromptCacheConfig {
    fn from_provider_config(config: &Value) -> Self {
        Self {
            enabled: match config.get("prompt_cache") {
                Some(value) => value.as_bool().unwrap_or(true),
                None => prompt_cache_default(config),
            },
            ttl: non_empty_config_string(config, "prompt_cache_ttl"),
        }
    }
}

fn non_empty_config_string(config: &Value, key: &str) -> Option<String> {
    config
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

#[derive(Debug, Clone, Copy)]
enum AnthropicAuth {
    XApiKey,
    Bearer,
}

impl AnthropicAuth {
    fn from_config(value: &str) -> Result<Self> {
        match value {
            "x-api-key" | "x_api_key" | "anthropic" => Ok(Self::XApiKey),
            "bearer" | "authorization_bearer" => Ok(Self::Bearer),
            other => Err(anyhow!("unsupported Anthropic auth mode: {other}")),
        }
    }
}

#[async_trait]
impl Model for AnthropicMessagesClient {
    fn id(&self) -> std::borrow::Cow<'static, str> {
        "anthropic.messages".into()
    }

    fn capabilities(&self, _model: &ModelRef) -> anyhow::Result<ModelCapabilities> {
        Ok(ModelCapabilities::empty()
            .with_tools(true)
            .with_image_input(true)
            .with_parallel_tool_calls(true)
            .with_system_role(true)
            .with_cache_hints(true)
            .with_reasoning_config(true)
            .with_streaming(true)
            .with_max_input_tokens(Some(200_000))
            .with_max_output_tokens(Some(64_000)))
    }

    async fn stream(&self, request: CanonicalModelRequest) -> Result<ModelEventStream> {
        self.stream_with_mode(request, self.stream_enabled).await
    }
}

impl AnthropicMessagesClient {
    pub(crate) async fn stream_with_mode(
        &self,
        request: CanonicalModelRequest,
        stream: bool,
    ) -> Result<ModelEventStream> {
        if stream {
            self.stream_response(request).await
        } else {
            let response = self.complete_response(request).await?;
            Ok(Box::pin(futures_stream::once(async move {
                Ok(ModelStreamEvent::Response { response })
            })))
        }
    }

    async fn complete_response(
        &self,
        request: CanonicalModelRequest,
    ) -> Result<CanonicalModelResponse> {
        let request = self.prepare_request(request, false)?;
        let response = send_with_transport_retry(request).await?;

        let status = response.status();
        let response_text = response.text().await?;
        if !status.is_success() {
            return Err(anyhow::Error::new(errors::http_failure(
                status,
                &response_text,
            )));
        }

        let response: Value = serde_json::from_str(&response_text)?;
        // The parsed Value owns provider metadata; drop the wire copy before projection.
        drop(response_text);
        let response = from_anthropic_response(response)?;
        if let Some(failure) = errors::context_window_stop_failure(
            status,
            response
                .provider_metadata
                .get("stop_reason")
                .and_then(Value::as_str),
        ) {
            return Err(failure.into());
        }
        Ok(response)
    }

    async fn stream_response(&self, request: CanonicalModelRequest) -> Result<ModelEventStream> {
        let request = self.prepare_request(request, true)?;
        let response = send_with_transport_retry(request).await?;
        let status = response.status();
        if matches!(status.as_u16(), 400 | 529) {
            let response_text = response.text().await?;
            return Err(anyhow::Error::new(errors::http_failure(
                status,
                &response_text,
            )));
        }
        // Preserve the existing handling of every other HTTP status.
        let response = response.error_for_status()?;

        // Anthropic SSE stateful: content_block_start открывает блок,
        // множество content_block_delta расширяют его, content_block_stop
        // закрывает. Для tool_use input_json_delta приходит инкрементально;
        // собираем всё в state и на message_stop отдаём Response.
        let mut state = AnthropicStreamState::new(status);
        let mut sse = response.bytes_stream().eventsource();
        let events = async_stream::stream! {
            let mut saw_terminal_event = false;
            while let Some(chunk) = sse.next().await {
                match chunk {
                    Ok(event) => {
                        let mapped = state.translate(&event.event, &event.data);
                        // The mapped events are owned; release the raw SSE frame before yielding.
                        drop(event);
                        for mut mapped in mapped {
                            if let ModelStreamEvent::Error { failure } = &mut mapped {
                                failure.kind = errors::stream_failure_kind(status, failure.kind);
                            }
                            if matches!(
                                mapped,
                                ModelStreamEvent::Response { .. } | ModelStreamEvent::Error { .. }
                            ) {
                                saw_terminal_event = true;
                            }
                            yield Ok(mapped);
                        }
                        if saw_terminal_event {
                            break;
                        }
                    }
                    Err(error) => {
                        yield Ok(ModelStreamEvent::Error {
                            failure: ModelFailure::other(format!("sse transport error: {error}")),
                        });
                        saw_terminal_event = true;
                        break;
                    }
                }
            }
            if !saw_terminal_event {
                yield Ok(ModelStreamEvent::Error {
                    failure: ModelFailure::new(
                        errors::stream_failure_kind(status, ModelFailureKind::StreamDisconnected),
                        "anthropic messages stream ended without a terminal event",
                    ),
                });
            }
        };
        Ok(Box::pin(events))
    }

    fn prepare_request(
        &self,
        request: CanonicalModelRequest,
        stream: bool,
    ) -> Result<reqwest::RequestBuilder> {
        let mut body = to_anthropic_request_with_cache(request, &self.prompt_cache)?;
        if stream {
            body["stream"] = json!(true);
        }
        let url = format!("{}/v1/messages", self.base_url);
        let api_key = self.api_key()?;
        // The builder owns reusable JSON bytes. Do not keep the rendered Value
        // alive while sending or waiting to retry.
        Ok(self.request_builder(&url, &body, &api_key))
    }

    fn api_key(&self) -> Result<String> {
        read_secret_from_config(
            &self.secret_config,
            "ANTHROPIC_API_KEY",
            "anthropic_api_key",
        )
    }

    fn request_builder(&self, url: &str, body: &Value, api_key: &str) -> reqwest::RequestBuilder {
        let builder = self
            .http
            .post(url)
            .header("anthropic-version", &self.api_version)
            .header(CONTENT_TYPE, "application/json")
            .json(body);
        match self.auth {
            AnthropicAuth::XApiKey => builder.header("x-api-key", api_key),
            AnthropicAuth::Bearer => builder.header(AUTHORIZATION, format!("Bearer {api_key}")),
        }
    }
}

#[cfg(test)]
mod tests;
