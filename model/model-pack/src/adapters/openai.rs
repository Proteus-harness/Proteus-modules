use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use futures_util::stream as futures_stream;
use proteus_contracts::contracts::{ModelCatalog, ModelQuotaSnapshot};
use serde_json::Value;
#[cfg(test)]
use serde_json::json;

use crate::{
    adapters::{codex_auth::CodexAuth, secrets::read_base_url},
    contracts::{Model, ModelEventStream},
    domain::ModelRef,
    model_standard::{
        CanonicalModelRequest, CanonicalModelResponse, ModelCapabilities, ModelFailure,
        ModelFailureKind, ModelOperation, ModelStreamEvent,
    },
};

#[cfg(test)]
use crate::{
    domain::{ToolCall, ToolCallSurface, ToolChoice, ToolSpec, ToolSurface},
    model_standard::{CanonicalMessage, ContentPart, FinishReason, MessageRole},
};

mod api_identity;
mod codex_catalog;
#[cfg(test)]
mod codex_catalog_tests;
mod codex_config;
#[cfg(test)]
mod codex_effort_tests;
mod codex_metadata;
mod codex_quota;
mod compaction;
pub(super) use compaction::default_support as default_compaction_support;
#[cfg(test)]
mod codex_quota_tests;
#[cfg(test)]
mod codex_tests;
#[cfg(test)]
mod compaction_tests;
mod errors;
pub(crate) mod go;
mod hosted_tools;
pub(super) use hosted_tools::checked_supported_kinds;
mod http_retry;
#[cfg(test)]
mod image_tests;
mod input_estimate;
mod model_profile;
pub(super) use model_profile::configured_bool as configured_capability_bool;
mod request;
#[cfg(test)]
mod request_tests;
mod response;
#[cfg(test)]
mod round_trip_tests;
mod sse_idle;
mod stream;
#[cfg(test)]
mod stream_fallback_tests;
mod stream_state;
#[cfg(test)]
mod tests;
mod transport;

pub(super) const OPENAI_BASE_URL: &str = "https://api.openai.com/v1";

/// One source for the settings form and the adapter's absent-value defaults.
pub(super) struct TransportCount {
    pub(super) key: &'static str,
    pub(super) default: u64,
}

pub(super) const REQUEST_MAX_RETRIES: TransportCount = TransportCount {
    key: "request_max_retries",
    default: 4,
};
pub(super) const STREAM_IDLE_TIMEOUT_MS: TransportCount = TransportCount {
    key: "stream_idle_timeout_ms",
    default: 300_000,
};

impl TransportCount {
    fn read(&self, config: &Value) -> Result<u64> {
        match config.get(self.key) {
            None => Ok(self.default),
            Some(value) => value.as_u64().ok_or_else(|| {
                anyhow::anyhow!("openai {} must be a non-negative integer", self.key)
            }),
        }
    }
}

use http_retry::RequestRetry;
use model_profile::OpenAiModelProfile;
#[cfg(test)]
use request::{to_openai_request, to_openai_request_with_cache};
use response::from_openai_response;
use sse_idle::SseIdleTimeout;
#[cfg(test)]
use stream::finalize_completed_event;
use stream_state::OpenAiStreamState;
#[cfg(test)]
use stream_state::translate_sse_event;

// A catalog name is presentation only; keep usable provider spelling verbatim.
fn catalog_display_name(label: Option<String>, model_id: &str) -> String {
    label
        .filter(|label| !label.trim().is_empty())
        .unwrap_or_else(|| model_id.to_owned())
}

#[derive(Debug, Clone)]
pub struct OpenAiResponsesClient {
    http: reqwest::Client,
    api_identity: api_identity::ApiIdentity,
    secret_config: Value,
    codex_auth: Option<CodexAuth>,
    go: Option<Arc<go::Go>>,
    catalog_cache: Arc<codex_metadata::Cache<Arc<codex_catalog::Catalog>>>,
    quota_cache: Arc<codex_metadata::Cache<ModelQuotaSnapshot>>,
    quota_url: Option<String>,
    base_url: String,
    /// Включает SSE-стрим на `/responses`. Управляется через поле
    /// `stream` в provider config. Provider profiles по умолчанию включают
    /// streaming; `stream = false` оставляет non-stream fallback.
    stream_enabled: bool,
    /// Explicit diagnostic recovery mode for endpoints that corrupt SSE bodies.
    /// Strict Codex-shaped profiles leave this disabled: replaying a full
    /// inference request after partial output can duplicate side effects.
    stream_error_fallback: bool,
    prompt_cache: OpenAiPromptCacheConfig,
    model_profile: OpenAiModelProfile,
    request_retry: RequestRetry,
    stream_idle_timeout: SseIdleTimeout,
}

#[derive(Debug, Clone, Default)]
struct OpenAiPromptCacheConfig {
    enabled: bool,
    key: Option<String>,
    retention: Option<String>,
}

impl OpenAiResponsesClient {
    pub fn from_provider_config(config: Value) -> Result<Self> {
        let mut client = Self::from_provider_config_with_http(config, reqwest::Client::builder())?;
        client.secret_config = super::secrets::request_config(client.secret_config);
        Ok(client)
    }

    fn from_provider_config_with_http(
        mut config: Value,
        mut http: reqwest::ClientBuilder,
    ) -> Result<Self> {
        if config.get("prompt_caching").is_some() {
            anyhow::bail!("unknown openai setting prompt_caching; use prompt_cache");
        }
        let base_url = read_base_url(&config, OPENAI_BASE_URL)?;
        let stream_enabled = config
            .get("stream")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let stream_error_fallback = config
            .get("stream_error_fallback")
            .map(|value| {
                value.as_bool().ok_or_else(|| {
                    anyhow::anyhow!("openai stream_error_fallback must be a boolean")
                })
            })
            .transpose()?
            .unwrap_or(false);
        let prompt_cache = OpenAiPromptCacheConfig::from_provider_config(&config);
        let model_profile = OpenAiModelProfile::take_from_config(&mut config)?;
        let request_retry = RequestRetry::from_config(&config)?;
        let stream_idle_timeout = SseIdleTimeout::from_config(&config)?;
        let http1_only = config
            .get("http1_only")
            .map(|value| {
                value
                    .as_bool()
                    .ok_or_else(|| anyhow::anyhow!("openai http1_only must be a boolean"))
            })
            .transpose()?
            .unwrap_or(false);
        // The caller selects the final transport policy before this single build.
        // Codex must not construct and discard an ordinary API client first.
        if http1_only {
            http = http.http1_only();
        }

        Ok(Self {
            http: http.build()?,
            api_identity: api_identity::ApiIdentity::from_config(&config)?,
            secret_config: config,
            codex_auth: None,
            go: None,
            catalog_cache: Arc::default(),
            quota_cache: Arc::default(),
            quota_url: None,
            base_url,
            stream_enabled,
            stream_error_fallback,
            prompt_cache,
            model_profile,
            request_retry,
            stream_idle_timeout,
        })
    }
}

pub fn build_codex_responses_adapter(config: Value) -> Result<Arc<dyn Model>> {
    Ok(Arc::new(OpenAiResponsesClient::from_codex_config(config)?))
}

pub fn build_openai_responses_adapter(config: Value) -> Result<Arc<dyn Model>> {
    Ok(Arc::new(OpenAiResponsesClient::from_provider_config(
        config,
    )?))
}

impl OpenAiPromptCacheConfig {
    fn from_provider_config(config: &Value) -> Self {
        Self {
            enabled: config
                .get("prompt_cache")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            key: super::cache_hint_text(config.get("prompt_cache_key")),
            retention: super::cache_hint_text(config.get("prompt_cache_retention")),
        }
    }
}

#[async_trait]
impl Model for OpenAiResponsesClient {
    async fn estimate_input(
        &self,
        request: crate::contracts::ModelInputEstimateRequest,
    ) -> Result<Option<crate::contracts::ModelInputEstimate>> {
        if !self.model_profile.supports_compaction {
            return Ok(None);
        }
        request.validate().map_err(anyhow::Error::msg)?;
        Ok(Some(input_estimate::estimate(&request.parts)?))
    }

    async fn quota(&self) -> Result<Option<ModelQuotaSnapshot>> {
        if let Some(go) = &self.go {
            return Ok(Some(go.quota(&self.http, &self.secret_config).await?));
        }
        self.codex_quota().await
    }

    async fn catalog(&self) -> Result<Option<ModelCatalog>> {
        if let Some(go) = &self.go {
            return Ok(Some(go.catalog(&self.http).await?));
        }
        self.codex_catalog().await
    }

    fn id(&self) -> std::borrow::Cow<'static, str> {
        if self.go.is_some() {
            return "opencode".into();
        }
        if self.codex_auth.is_some() {
            "openai.codex_subscription".into()
        } else {
            "openai.responses".into()
        }
    }

    fn capabilities(&self, model: &ModelRef) -> anyhow::Result<ModelCapabilities> {
        if let Some(go) = &self.go {
            return go.capabilities(&model.model);
        }
        Ok(self.model_profile.capabilities())
    }

    fn provider_hosted_tools(
        &self,
        _model: &ModelRef,
    ) -> anyhow::Result<Vec<crate::domain::ToolSpec>> {
        Ok(self.model_profile.hosted_tools.specs())
    }

    async fn stream(&self, request: CanonicalModelRequest) -> Result<ModelEventStream> {
        self.stream_with_mode(request, self.stream_enabled).await
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ResponseMode {
    Complete,
    Stream,
    StreamWithFallback,
}

impl OpenAiResponsesClient {
    pub(crate) async fn stream_with_mode(
        &self,
        request: CanonicalModelRequest,
        stream: bool,
    ) -> Result<ModelEventStream> {
        // Native compaction is a strict streaming operation even when ordinary
        // generation uses a non-streaming provider configuration.
        if stream || request.operation == ModelOperation::Compact {
            self.stream_response(request).await
        } else {
            let response = if self.codex_auth.is_some() {
                self.collect_codex_response(request).await?
            } else {
                self.complete_response(request).await?
            };
            Ok(Box::pin(futures_stream::once(async move {
                Ok(ModelStreamEvent::Response { response })
            })))
        }
    }

    async fn complete_response(
        &self,
        mut request: CanonicalModelRequest,
    ) -> Result<CanonicalModelResponse> {
        let body = self.encode_body(&mut request, ResponseMode::Complete)?;
        let identity_headers = self.request_identity_headers(&request.client_metadata)?;
        drop(request);
        let response = self.send_response(body, &identity_headers).await?;
        let response: Value = response.json().await?;

        from_openai_response(response)
    }

    async fn stream_response(
        &self,
        mut request: CanonicalModelRequest,
    ) -> Result<ModelEventStream> {
        let compact = request.operation == ModelOperation::Compact;
        let mode = if self.stream_error_fallback && !compact {
            ResponseMode::StreamWithFallback
        } else {
            ResponseMode::Stream
        };
        let body = self.encode_body(&mut request, mode)?;
        let identity_headers = self.request_identity_headers(&request.client_metadata)?;
        // Only diagnostic fallback needs the canonical request after encoding.
        // Drop it before network waits when replay is disabled (including Codex).
        let fallback_request = (mode == ResponseMode::StreamWithFallback).then_some(request);
        let response = self.send_response(body, &identity_headers).await?;

        // reqwest bytes_stream → eventsource-stream Event → наши ModelStreamEvent.
        // State-parser хранит накопленные text parts / tool_calls / usage и
        // выплёвывает финальный `Response` на event `response.completed`.
        let idle_timeout = self.stream_idle_timeout;
        // Don't reserve space for the diagnostic client and request in ordinary streams.
        let fallback = fallback_request.map(|request| Box::new((self.clone(), request)));
        let mut sse = super::sse::events(response);
        let events = async_stream::stream! {
            let mut state = OpenAiStreamState::for_http_stream(compact);
            let mut saw_terminal_event = false;
            loop {
                let chunk = match idle_timeout.next(&mut sse).await {
                    Ok(Some(chunk)) => chunk,
                    end => {
                        // Neither EOF nor an idle timeout can trigger a retry.
                        drop(state);
                        drop(fallback);
                        drop(sse);
                        if let Err(failure) = end {
                            yield Ok(ModelStreamEvent::Error { failure });
                            saw_terminal_event = true;
                        }
                        break;
                    }
                };
                match chunk.map(|event| event.data) {
                    Ok(data) => {
                        let Some(mapped) = state.translate_frame(data) else {
                            continue;
                        };
                        if matches!(
                            mapped,
                            ModelStreamEvent::Response { .. } | ModelStreamEvent::Error { .. }
                        ) {
                            // A mapped terminal event cannot need repair, another frame or a retry.
                            drop(state);
                            drop(fallback);
                            drop(sse);
                            saw_terminal_event = true;
                            yield Ok(mapped);
                            break;
                        }
                        if !compact {
                            yield Ok(mapped);
                        }
                    }
                    Err(error) => {
                        // A diagnostic retry reads a new response. Keep only the
                        // diagnostic text, not the decoder or invalid input bytes.
                        drop(state);
                        drop(sse);
                        let message = format!("sse transport error: {error}");
                        drop(error);
                        if let Some(fallback) = fallback {
                            let result = Box::pin(async move {
                                let (client, request) = *fallback;
                                client.complete_response(request).await
                            }).await;
                            match result {
                                Ok(response) => {
                                    drop(message);
                                    yield Ok(ModelStreamEvent::Response { response });
                                }
                                Err(fallback_error) => {
                                    let kind = ModelFailure::from_error(&fallback_error).kind;
                                    let diagnostic = format!(
                                        "{message}; non-stream fallback failed: {fallback_error}"
                                    );
                                    drop(message);
                                    drop(fallback_error);
                                    yield Ok(ModelStreamEvent::Error {
                                        failure: ModelFailure::new(kind, diagnostic),
                                    });
                                }
                            }
                        } else {
                            yield Ok(ModelStreamEvent::Error {
                                failure: ModelFailure::new(ModelFailureKind::StreamDisconnected, message),
                            });
                        }
                        saw_terminal_event = true;
                        break;
                    }
                }
            }
            if !saw_terminal_event {
                yield Ok(ModelStreamEvent::Error {
                    failure: ModelFailure::new(
                        ModelFailureKind::StreamDisconnected,
                        "openai responses stream ended without a terminal event",
                    ),
                });
            }
        };
        Ok(Box::pin(events))
    }
}
