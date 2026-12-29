//! Responses authentication and transport differences stay inside model-pack.
use anyhow::{Context, Result, bail, ensure};
use futures_util::StreamExt;
use reqwest::{
    StatusCode,
    header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderValue},
};
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::Arc};

use super::{
    Endpoint, OpenAiResponsesClient, ResponseMode, errors::ensure_success, go::Go,
    request::encode_request,
};
use crate::{
    adapters::{
        codex_auth::{CodexAuth, validate_endpoint},
        secrets::read_secret_from_config,
    },
    model_standard::{
        CanonicalModelRequest, CanonicalModelResponse, ModelFailure, ModelStreamEvent,
    },
};

const OPENCODE_GO_RESPONSES_BASE: &str = "https://opencode.ai/inference/go/openai/v1";

/// Metadata reads refresh once after 401, but never use inference retries.
/// Callers own their deadline, cache lock, response decoding and publication.
pub(super) async fn send_metadata_request<F>(
    auth: &CodexAuth,
    operation: &str,
    mut build: F,
) -> Result<reqwest::Response>
where
    F: FnMut() -> reqwest::RequestBuilder,
{
    let mut access = auth.access(None).await?;
    for attempt in 0..2 {
        let response = build()
            .headers(access.headers.clone())
            .send()
            .await
            .map_err(|error| metadata_request_error(operation, error))?;
        if response.status() == StatusCode::UNAUTHORIZED && attempt == 0 {
            access = auth.access(Some(access.token)).await?;
            continue;
        }
        if !response.status().is_success() {
            bail!("ChatGPT {operation} returned HTTP {}", response.status());
        }
        return Ok(response);
    }
    unreachable!()
}

fn metadata_request_error(operation: &str, error: reqwest::Error) -> anyhow::Error {
    // Metadata failures cross the worker boundary as a message, not an error
    // chain. Keep the transport cause, but never its URL or response payload.
    let cause = anyhow::Error::new(error.without_url());
    anyhow::anyhow!("ChatGPT {operation} request failed: {cause:#}")
}

enum MetadataBody<B> {
    Single(B),
    Buffered(Vec<u8>),
}

impl<B: AsRef<[u8]>> std::ops::Deref for MetadataBody<B> {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        match self {
            Self::Single(bytes) => bytes.as_ref(),
            Self::Buffered(bytes) => bytes,
        }
    }
}

pub(super) async fn metadata_bytes(
    operation: &str,
    response: reqwest::Response,
    limit: usize,
) -> Result<impl std::ops::Deref<Target = [u8]>> {
    ensure!(
        response.status().is_success(),
        "{operation} returned HTTP {}",
        response.status().as_u16()
    );
    let mut chunks = response.bytes_stream();
    let Some(first) = chunks
        .next()
        .await
        .transpose()
        .map_err(|e| e.without_url())?
    else {
        return Ok(MetadataBody::Buffered(Vec::new()));
    };
    ensure!(first.len() <= limit, "{operation} exceeds size limit");
    let Some(second) = chunks
        .next()
        .await
        .transpose()
        .map_err(|e| e.without_url())?
    else {
        return Ok(MetadataBody::Single(first));
    };
    ensure!(
        second.len() <= limit - first.len(),
        "{operation} exceeds size limit"
    );
    let mut raw = Vec::with_capacity(first.len() + second.len());
    raw.extend_from_slice(&first);
    raw.extend_from_slice(&second);
    drop((first, second));
    while let Some(chunk) = chunks.next().await {
        let chunk = chunk.map_err(|e| e.without_url())?;
        ensure!(
            chunk.len() <= limit - raw.len(),
            "{operation} exceeds size limit"
        );
        raw.extend_from_slice(&chunk);
    }
    Ok(MetadataBody::Buffered(raw))
}

pub(super) enum Transport {
    Http(reqwest::Response, Option<Box<CanonicalModelRequest>>),
    Events(crate::contracts::ModelEventStream),
}

impl OpenAiResponsesClient {
    pub(super) fn api_key(&self) -> Result<String> {
        read_secret_from_config(&self.secret_config, "OPENAI_API_KEY", "openai_api_key")
    }

    pub(crate) fn from_codex_config(mut config: Value) -> Result<Self> {
        let base_url = validate_endpoint(super::codex_config::prepare(&mut config)?)?;
        let auth = CodexAuth::from_config(&config)?;
        let quota_url = validate_endpoint(match config.get("quota_url") {
            Some(value) => value
                .as_str()
                .context("openai_codex quota_url must be a string")?,
            None => super::codex_quota::DEFAULT_QUOTA_URL,
        })?;
        let client_version = super::codex_catalog::take_client_version(&mut config)?;
        let mut client = Self::from_provider_config_with_http(
            config,
            reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()),
            Endpoint::Codex(Arc::new(super::Subscription {
                auth,
                quota_url,
                client_version,
                catalog: Default::default(),
                quota: Default::default(),
            })),
        )?;
        client.base_url = base_url;
        client.secret_config = Value::Null;
        Ok(client)
    }

    pub(crate) fn from_opencode_go_config(
        go: &Arc<Go>,
        config: Value,
        stream: bool,
    ) -> Result<Self> {
        ensure!(
            config
                .as_object()
                .is_some_and(|m| m.keys().all(|k| matches!(
                    k.as_str(),
                    "implementation" | "provider" | "api_key" | "database_path"
                ))),
            "unknown native OpenCode Go configuration field"
        );
        ensure!(
            config
                .get("provider")
                .is_none_or(|provider| provider == "opencode-go"),
            "native OpenCode Go requires the opencode-go provider"
        );
        // Transport defaults belong to the typed client, not the saved Go profile.
        let transport = json!({
            "base_url": OPENCODE_GO_RESPONSES_BASE,
            "stream": stream,
            "supports_compaction": false,
            "session_header": "x-opencode-session",
            "user_agent": concat!("Proteus/", env!("CARGO_PKG_VERSION")),
            "supports_image_input": true,
            "supports_parallel_tool_calls": true,
            "supports_reasoning_config": true
        });
        let mut client = Self::from_provider_config_with_http(
            transport,
            reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()),
            Endpoint::Go(Arc::clone(go)),
        )?;
        client.secret_config = config;
        // Go resolves these inputs per request. An explicit null is not absence.
        if let Some(fields) = client.secret_config.as_object_mut() {
            fields.retain(|key, _| matches!(key.as_str(), "api_key" | "database_path"));
            if fields.is_empty() {
                client.secret_config = Value::Null;
            }
        }
        Ok(client)
    }

    #[cfg(test)]
    pub(super) fn request_body(
        &self,
        request: &CanonicalModelRequest,
        stream: bool,
    ) -> Result<Value> {
        let mode = if stream {
            ResponseMode::Stream
        } else {
            ResponseMode::Complete
        };
        self.encode_body(&mut request.clone(), mode)
    }

    pub(super) fn encode_body(
        &self,
        request: &mut CanonicalModelRequest,
        mode: ResponseMode,
    ) -> Result<Value> {
        let mut body = encode_request(
            request,
            &self.prompt_cache,
            &self.model_profile,
            mode == ResponseMode::StreamWithFallback,
        )?;
        let codex = matches!(self.endpoint, Endpoint::Codex(_));
        if codex || self.model_profile.public_api || self.model_profile.codex_gateway {
            super::reasoning::apply_mode(&mut body, codex)?;
        }
        if let Endpoint::Go(go) = &self.endpoint {
            go.filter_sampling(&request.model.model, &mut body)?;
        }
        if mode != ResponseMode::Complete {
            body["stream"] = json!(true);
        }
        if codex {
            body.as_object_mut().unwrap().remove("temperature");
            body.as_object_mut().unwrap().remove("top_p");
            // Codex's subscription Responses endpoint is streaming-only and
            // doesn't accept max_output_tokens. Match its request surface,
            // including internal complete calls (collected from the same SSE).
            body["stream"] = json!(true);
            body.as_object_mut().unwrap().remove("max_output_tokens");
            body.as_object_mut()
                .unwrap()
                .entry("instructions")
                .or_insert_with(|| json!(""));
        }
        Ok(body)
    }

    pub(super) fn request_identity_headers(
        &self,
        client_metadata: &BTreeMap<String, String>,
    ) -> Result<HeaderMap> {
        if !matches!(self.endpoint, Endpoint::Codex(_)) {
            let mut headers = self.api_identity.headers(client_metadata)?;
            if matches!(self.endpoint, Endpoint::Go(_)) {
                let session = headers["x-opencode-session"].clone();
                for name in [
                    "x-opencode-session-id",
                    "x-session-affinity",
                    "x-session-id",
                ] {
                    headers.insert(name, session.clone());
                }
                headers.insert("x-opencode-client", HeaderValue::from_static("proteus"));
            }
            return Ok(headers);
        }
        let mut headers = HeaderMap::new();
        // ChatGPT cache affinity uses the conversation identity independently
        // of the body's configurable prompt_cache_key. Only the canonical
        // per-request metadata carries this identity; provider defaults must
        // not bind unrelated sessions to the same transport headers.
        for (metadata_key, header_name) in
            [("session_id", "session-id"), ("thread_id", "thread-id")]
        {
            if let Some(value) = client_metadata.get(metadata_key) {
                let mut value = HeaderValue::from_str(value)
                    .map_err(|_| anyhow::anyhow!("invalid ChatGPT {header_name} header"))?;
                value.set_sensitive(true);
                headers.insert(header_name, value);
            }
        }
        Ok(headers)
    }

    pub(super) async fn send_response(
        &self,
        mut input: CanonicalModelRequest,
        mode: ResponseMode,
    ) -> Result<Transport> {
        let mut body = self.encode_body(&mut input, mode)?;
        let identity_headers = &self.request_identity_headers(&input.client_metadata)?;
        // Retain canonical inputs across network waits only for diagnostic replay.
        let scope = (mode == ResponseMode::Stream
            && input.operation == crate::model_standard::ModelOperation::Complete)
            .then(|| super::websocket::Scope::new(&input.client_metadata))
            .flatten();
        let fallback = (mode == ResponseMode::StreamWithFallback).then(|| Box::new(input));
        let url = format!("{}/responses", self.base_url);
        let bearer_headers = |key: String| -> Result<HeaderMap> {
            let mut bearer = HeaderValue::from_str(&format!("Bearer {key}"))?;
            bearer.set_sensitive(true);
            let mut headers = HeaderMap::new();
            headers.insert(AUTHORIZATION, bearer);
            Ok(headers)
        };
        let (headers, refresh) = match &self.endpoint {
            Endpoint::Api => (bearer_headers(self.api_key()?)?, None),
            Endpoint::Go(_) => (bearer_headers(super::go::key(&self.secret_config)?)?, None),
            Endpoint::Codex(codex) => {
                let auth = &codex.auth;
                // Only this mode needs asynchronous subscription metadata.
                if body["reasoning"]["effort"] == "ultra" {
                    let model = body["model"].as_str().context("missing Codex model")?;
                    let catalog = self.subscription_catalog(codex).await?;
                    body["reasoning"]["effort"] = json!(catalog.ultra_effort(model));
                }
                let access = auth.access(None).await?;
                (access.headers, Some((auth, access.token)))
            }
        };
        if let (Some(pool), Some(scope)) = (&self.websocket, scope)
            && let Some(socket) = pool.acquire(self, scope, &headers, identity_headers).await
        {
            return Ok(Transport::Events(socket.start(self, body).await?));
        }
        let mut request = self
            .http
            .post(url)
            .header(CONTENT_TYPE, "application/json")
            .json(&body);
        if body.get("stream").and_then(Value::as_bool) == Some(true) {
            request = request.header(ACCEPT, "text/event-stream");
        }
        let request = request.build()?;
        // Reuse the encoded bytes across both credential phases, rather than
        // keeping the rendered Value alive during network waits and backoff.
        drop(body);
        let send = |headers: HeaderMap| {
            let request = &request;
            self.request_retry.send(move || {
                let request = request.try_clone().expect("JSON request body is reusable");
                reqwest::RequestBuilder::from_parts(self.http.clone(), request)
                    .headers(headers.clone())
                    .headers(identity_headers.clone())
            })
        };
        let mut response = send(headers).await?;
        // A rejected request has no accepted model output. Refresh once; all
        // 429s and other 4xx retain the ordinary error path, without API fallback.
        if response.status() == StatusCode::UNAUTHORIZED
            && let Some((auth, token)) = refresh
        {
            drop(response);
            let access = auth.access(Some(token)).await?;
            response = send(access.headers).await?;
        }
        // Neither retries nor credential refresh can reuse the upload now.
        // A slow error body must not keep the encoded request alive.
        drop(request);
        Ok(Transport::Http(ensure_success(response).await?, fallback))
    }

    pub(super) async fn collect_codex_response(
        &self,
        request: CanonicalModelRequest,
    ) -> Result<CanonicalModelResponse> {
        let mut stream = self.stream_response(request).await?;
        let mut completed = Vec::new();
        while let Some(event) = stream.next().await {
            match event? {
                ModelStreamEvent::Response { response } => return Ok(response),
                ModelStreamEvent::MessageCompleted { message } => completed.push(message),
                ModelStreamEvent::Error { mut failure } => {
                    failure.completed_messages = completed;
                    return Err(failure.into());
                }
                _ => {}
            }
        }
        Err(ModelFailure::other("ChatGPT response ended without a terminal event").into())
    }
}

#[cfg(test)]
#[path = "transport_tests.rs"]
mod tests;
