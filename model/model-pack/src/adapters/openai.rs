use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use proteus_contracts::contracts::{ModelCatalog, ModelQuotaSnapshot};
use serde_json::{Value, json};

use crate::{
    adapters::{codex_auth::CodexAuth, secrets::read_base_url},
    contracts::{Model, ModelEventStream},
    domain::ModelRef,
    model_standard::{
        CanonicalModelRequest, CanonicalModelResponse, MessagePhase, ModelCapabilities,
        ModelFailure, ModelFailureKind, ModelOperation, ModelStreamEvent,
    },
};

#[cfg(test)]
use crate::{
    domain::{ToolCall, ToolCallSurface, ToolChoice, ToolSpec, ToolSurface},
    model_standard::{CanonicalMessage, ContentPart, FinishReason, MessageRole},
};

mod api_catalog;
mod api_identity;
mod codex_catalog;
#[cfg(test)]
mod codex_catalog_tests;
mod codex_config;
#[cfg(test)]
mod codex_effort_tests;
mod codex_metadata;
mod codex_quota;
#[cfg(test)]
mod codex_quota_tests;
#[cfg(test)]
mod codex_tests;
mod compaction;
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
pub(super) use model_profile::effective_capability;
mod reasoning;
mod request;
#[cfg(test)]
mod request_tests;
mod response;
#[cfg(test)]
mod round_trip_tests;
mod service_option;
mod sse_idle;
mod stream;
#[cfg(test)]
mod stream_fallback_tests;
mod stream_state;
#[cfg(test)]
mod tests;
mod transport;
mod video;
mod websocket;
use transport::Transport;

pub(super) const OPENAI_BASE_URL: &str = "https://api.openai.com/v1";

fn is_public_api(base: &str) -> bool {
    reqwest::Url::parse(base).is_ok_and(|url| {
        url.scheme() == "https"
            && url.host_str() == Some("api.openai.com")
            && url.path().trim_end_matches('/') == "/v1"
    })
}

/// One source for the settings form and the adapter's absent-value defaults.
pub(super) struct TransportCount {
    pub(super) key: &'static str,
    pub(super) default: u64,
}

pub(super) const REQUEST_MAX_RETRIES: TransportCount = TransportCount {
    key: "request_max_retries",
    default: 5,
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

fn responses_capabilities() -> ModelCapabilities {
    ModelCapabilities::empty()
        .with_streaming(true)
        .with_system_role(true)
        .with_developer_role(true)
        .with_cache_hints(true)
}

// Repairs keep an explicit phase slot (including null) before their content.
fn message_item(
    role: &str,
    blocks: Vec<Value>,
    phase: Option<MessagePhase>,
    recovered_id: Option<String>,
) -> Value {
    let recovered = recovered_id.is_some();
    // Every row writes three fields. Reserve the phase and recovered ID
    // slots up front rather than growing each history item's map.
    let fields = 3 + usize::from(recovered) + usize::from(recovered || phase.is_some());
    let mut item = serde_json::Map::with_capacity(fields);
    if let Some(id) = recovered_id {
        item.insert("id".into(), id.into());
    }
    item.insert("type".into(), "message".into());
    item.insert("role".into(), role.into());
    if recovered {
        item.insert("phase".into(), json!(phase));
    }
    item.insert("content".into(), Value::Array(blocks));
    if !recovered && phase.is_some() {
        item.insert("phase".into(), json!(phase));
    }
    Value::Object(item)
}

#[cfg(test)]
#[test]
fn responses_message_rows_keep_phase_presence_and_original_wire_order() {
    use MessagePhase::{Commentary, FinalAnswer};

    let blocks = vec![json!({"type":"output_text","text":"строка 🦀\n"})];
    for (phase, recovered, expected) in [
        (
            None,
            false,
            json!({"type":"message","role":"assistant","content":blocks}),
        ),
        (
            Some(Commentary),
            false,
            json!({"type":"message","role":"assistant","content":blocks,"phase":"commentary"}),
        ),
        (
            None,
            true,
            json!({"id":"msg-old","type":"message","role":"assistant","phase":null,"content":blocks}),
        ),
        (
            Some(FinalAnswer),
            true,
            json!({"id":"msg-old","type":"message","role":"assistant","phase":"final_answer","content":blocks}),
        ),
    ] {
        let row = message_item(
            "assistant",
            blocks.clone(),
            phase,
            recovered.then(|| "msg-old".into()),
        );
        assert_eq!(
            serde_json::to_string(&row).unwrap(),
            serde_json::to_string(&expected).unwrap(),
        );
    }
}

// A catalog name is presentation only; keep usable provider spelling verbatim.
fn catalog_display_name(labels: impl IntoIterator<Item = String>, model_id: &str) -> String {
    labels
        .into_iter()
        .find(|label| !label.trim().is_empty())
        .unwrap_or_else(|| model_id.to_owned())
}

// Only a subscription owns Codex metadata. Clones share its identity;
// catalog and quota still have independent locks, deadlines and lifetimes.
#[derive(Debug)]
struct Subscription {
    auth: CodexAuth,
    quota_url: String,
    client_version: std::borrow::Cow<'static, str>,
    catalog: codex_metadata::Cache<Arc<codex_catalog::Catalog>>,
    quota: codex_metadata::Cache<ModelQuotaSnapshot>,
}

// A Responses connection has exactly one routing and metadata owner.
#[derive(Debug, Clone)]
enum Endpoint {
    Api,
    Codex(Arc<Subscription>),
    Go(Arc<go::Go>),
}

#[derive(Debug, Clone)]
pub struct OpenAiResponsesClient {
    http: reqwest::Client,
    websocket: Option<Arc<websocket::Pool>>,
    api_identity: api_identity::ApiIdentity,
    secret_config: Value,
    endpoint: Endpoint,
    #[cfg(test)]
    client_lifetime: Arc<()>,
    pub(crate) base_url: String,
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
    #[cfg(test)]
    fn subscription(&self) -> &Subscription {
        let Endpoint::Codex(subscription) = &self.endpoint else {
            panic!("expected a Codex client");
        };
        subscription
    }

    pub fn from_provider_config(config: Value) -> Result<Self> {
        let mut client = Self::from_provider_config_with_http(
            config,
            reqwest::Client::builder(),
            Endpoint::Api,
        )?;
        client.secret_config = super::secrets::request_config(client.secret_config);
        Ok(client)
    }

    fn from_provider_config_with_http(
        mut config: Value,
        mut http: reqwest::ClientBuilder,
        endpoint: Endpoint,
    ) -> Result<Self> {
        if config.get("prompt_caching").is_some() {
            anyhow::bail!("unknown openai setting prompt_caching; use prompt_cache");
        }
        let base_url = read_base_url(&config, OPENAI_BASE_URL)?;
        let stream_enabled = config
            .get("stream")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let stream_error_fallback =
            model_profile::optional_bool(&config, "stream_error_fallback")?.unwrap_or(false);
        let prompt_cache = OpenAiPromptCacheConfig::from_provider_config(&config);
        let model_profile = OpenAiModelProfile::take_from_config(&mut config, &base_url)?;
        let request_retry = RequestRetry::from_config(&config)?;
        let stream_idle_timeout = SseIdleTimeout::from_config(&config)?;
        // The caller selects the final transport policy before this single build.
        // Codex must not construct and discard an ordinary API client first.
        if model_profile::optional_bool(&config, "http1_only")?.unwrap_or(false) {
            http = http.http1_only();
        }

        let websocket = model_profile::optional_bool(&config, "responses_websocket")?
            .unwrap_or_else(|| match endpoint {
                Endpoint::Codex(_) => base_url == super::codex_auth::CODEX_BASE_URL,
                Endpoint::Api => base_url == OPENAI_BASE_URL,
                Endpoint::Go(_) => false,
            });
        Ok(Self {
            http: http.build()?,
            websocket: websocket.then(|| Arc::new(websocket::Pool::default())),
            api_identity: api_identity::ApiIdentity::from_config(&config)?,
            secret_config: config,
            endpoint,
            #[cfg(test)]
            client_lifetime: Arc::default(),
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

impl OpenAiPromptCacheConfig {
    fn from_provider_config(config: &Value) -> Self {
        Self {
            enabled: super::cache_hint_enabled(config.get("prompt_cache")),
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
        self.local_input_estimate(&request)
    }

    async fn quota(&self) -> Result<Option<ModelQuotaSnapshot>> {
        match &self.endpoint {
            Endpoint::Api => Ok(None),
            Endpoint::Codex(codex) => self.codex_quota(codex).await.map(Some),
            Endpoint::Go(go) => go.quota(&self.http, &self.secret_config).await.map(Some),
        }
    }

    async fn catalog(&self) -> Result<Option<ModelCatalog>> {
        match &self.endpoint {
            Endpoint::Api => self.api_catalog().await,
            Endpoint::Codex(codex) => {
                Ok(Some(self.subscription_catalog(codex).await?.public.clone()))
            }
            Endpoint::Go(go) => Ok(Some(go.catalog(&self.http).await)),
        }
    }

    fn id(&self) -> std::borrow::Cow<'static, str> {
        match self.endpoint {
            Endpoint::Api => "openai.responses",
            Endpoint::Codex(_) => "openai.codex_subscription",
            Endpoint::Go(_) => "opencode",
        }
        .into()
    }

    fn capabilities(&self, model: &ModelRef) -> anyhow::Result<ModelCapabilities> {
        match &self.endpoint {
            Endpoint::Go(go) => go.capabilities(&model.model),
            Endpoint::Api | Endpoint::Codex(_) => Ok(self.model_profile.capabilities.clone()),
        }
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
            let response = if matches!(self.endpoint, Endpoint::Codex(_)) {
                self.collect_codex_response(request).await?
            } else {
                self.complete_response(request).await?
            };
            Ok(crate::response_once(response))
        }
    }

    async fn complete_response(
        &self,
        request: CanonicalModelRequest,
    ) -> Result<CanonicalModelResponse> {
        let Transport::Http(response, _) =
            self.send_response(request, ResponseMode::Complete).await?
        else {
            unreachable!("complete is always HTTP")
        };
        let response: Value = response.json().await?;

        from_openai_response(response, None)
    }

    async fn stream_response(&self, request: CanonicalModelRequest) -> Result<ModelEventStream> {
        let compact = request.operation == ModelOperation::Compact;
        let mode = if self.stream_error_fallback && !compact {
            ResponseMode::StreamWithFallback
        } else {
            ResponseMode::Stream
        };
        let (response, fallback_request) = match self.send_response(request, mode).await? {
            Transport::Events(stream) => return Ok(stream),
            Transport::Http(response, fallback) => (response, fallback),
        };

        // reqwest bytes_stream → eventsource-stream Event → наши ModelStreamEvent.
        // State-parser хранит накопленные text parts / tool_calls / usage и
        // выплёвывает финальный `Response` на event `response.completed`.
        let idle_timeout = self.stream_idle_timeout;
        // Don't reserve space for the diagnostic client and request in ordinary streams.
        let fallback = fallback_request.map(|request| Box::new((self.clone(), *request)));
        let mut sse = super::sse::events(response);
        let events = async_stream::stream! {
            let mut state = OpenAiStreamState::for_http_stream(compact);
            // Only a transport error may enter the diagnostic retry path.
            // EOF, timeouts and provider errors are already terminal events.
            let outcome = loop {
                let data = match idle_timeout.next(&mut sse).await {
                    Ok(Some(Ok(frame))) => frame.data,
                    Ok(Some(Err(error))) => break Err(error),
                    Err(failure) => break Ok(ModelStreamEvent::Error { failure }),
                    Ok(None) => break Ok(ModelStreamEvent::Error {
                        failure: ModelFailure::new(
                            ModelFailureKind::StreamDisconnected,
                            "openai responses stream ended without a terminal event",
                        ),
                    }),
                };
                match state.translate_frame(data) {
                    Some(event @ (ModelStreamEvent::Response { .. } | ModelStreamEvent::Error { .. })) => {
                        break Ok(event);
                    }
                    Some(delta) if !compact => yield Ok(delta),
                    _ => {}
                }
            };
            // Release decoder and response before retrying or handing off the terminal event.
            drop(state);
            drop(sse);
            let outcome = outcome.map_err(|error| format!("sse transport error: {error}"));
            let terminal = match (outcome, fallback) {
                (Ok(event), _) => event,
                (Err(message), None) => ModelStreamEvent::Error {
                    failure: ModelFailure::new(ModelFailureKind::StreamDisconnected, message),
                },
                (Err(message), Some(fallback)) => Box::pin(async move {
                    let (client, request) = *fallback;
                    match client.complete_response(request).await {
                        Ok(response) => ModelStreamEvent::Response { response },
                        Err(error) => ModelStreamEvent::Error {
                            failure: ModelFailure::new(
                                ModelFailure::from_error(&error).kind,
                                format!("{message}; non-stream fallback failed: {error}"),
                            ),
                        },
                    }
                }).await,
            };
            yield Ok(terminal);
        };
        Ok(Box::pin(events))
    }
}
