use std::time::Duration;

use futures_util::StreamExt;
use proteus_contracts::{
    contracts::{
        Model, ModelEventStream, ProcessModelDescriptor, ProcessModelEvent, ProcessModelInput,
        ProcessModelOutput, ProcessModelTerminal,
    },
    domain::ModelRef,
    model_standard::{ModelFailure, ModelStreamEvent},
    process_module::{
        ModelModule, ModelModuleHost, ModuleRegistry, ProcessModuleError, ProcessModuleResult,
    },
};
use serde_json::Value;

use crate::{
    adapters::{
        anthropic::AnthropicMessagesClient,
        openai::{OpenAiResponsesClient, go::Go},
    },
    fake::FakeModelClient,
};

struct ProviderModule {
    runtime: tokio::runtime::Runtime,
    provider: Provider,
}

enum Provider {
    Responses(Box<OpenAiResponsesClient>),
    Messages(Box<AnthropicMessagesClient>),
    Fake(FakeModelClient),
}

impl Provider {
    fn model(&self) -> &dyn Model {
        match self {
            Self::Responses(client) => client.as_ref(),
            Self::Messages(client) => client.as_ref(),
            Self::Fake(client) => client,
        }
    }

    async fn stream(&self, input: ProcessModelInput) -> anyhow::Result<ModelEventStream> {
        match self {
            Self::Responses(client) => client.stream_with_mode(input.request, input.stream).await,
            Self::Messages(client) => client.stream_with_mode(input.request, input.stream).await,
            Self::Fake(client) => client.stream_with_mode(input.request, input.stream),
        }
    }
}

pub fn register_model(registry: &mut dyn ModuleRegistry, id: &str) -> ProcessModuleResult<()> {
    let implementation = registry
        .module_config()
        .get("implementation")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            ProcessModuleError::new("reference model requires module_config.implementation")
        })?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(error)?;
    let provider = {
        let _guard = runtime.enter();
        build(implementation, registry.module_config())?
    };
    registry.register_model(
        id.to_owned(),
        Box::new(ProviderModule { runtime, provider }),
    )
}

fn build(id: &str, config: &Value) -> ProcessModuleResult<Provider> {
    let mut config = config
        .as_object()
        .cloned()
        .ok_or_else(|| ProcessModuleError::new("model module_config must be an object"))?;
    // The worker always follows ProcessModelInput.stream. The default in the
    // provider configuration is only used by the standalone Model interface.
    if id != "opencode_go" {
        config.insert("stream".into(), true.into());
    }
    let config = Value::Object(config);
    match id {
        "openai" | "openai_compatible" => Ok(Provider::Responses(Box::new(
            OpenAiResponsesClient::from_provider_config(config).map_err(error)?,
        ))),
        "openai_codex" => Ok(Provider::Responses(Box::new(
            OpenAiResponsesClient::from_codex_config(config).map_err(error)?,
        ))),
        "opencode_go" => {
            let go = Go::new().map_err(error)?;
            Ok(Provider::Responses(Box::new(
                OpenAiResponsesClient::from_opencode_go_config(&go, config, true).map_err(error)?,
            )))
        }
        "anthropic" => Ok(Provider::Messages(Box::new(
            AnthropicMessagesClient::from_provider_config(config).map_err(error)?,
        ))),
        "fake" => Ok(Provider::Fake(FakeModelClient::with_streaming(
            config.get("stream_delay_ms").and_then(Value::as_u64),
        ))),
        _ => Err(ProcessModuleError::new(format!(
            "unknown reference model {id}"
        ))),
    }
}

impl ModelModule for ProviderModule {
    fn supports_input_estimate(&self) -> bool {
        // Advertise the optional method handler; unsupported providers return None.
        true
    }

    fn estimate_input_json(&self, request_json: String) -> ProcessModuleResult<String> {
        let request: proteus_contracts::contracts::ModelInputEstimateRequest =
            serde_json::from_str(&request_json).map_err(error)?;
        serde_json::to_string(&self.estimate_input(request)?).map_err(error)
    }

    fn estimate_input(
        &self,
        request: proteus_contracts::contracts::ModelInputEstimateRequest,
    ) -> ProcessModuleResult<Option<proteus_contracts::contracts::ModelInputEstimate>> {
        request.validate().map_err(error)?;
        self.runtime
            .block_on(self.provider.model().estimate_input(request))
            .map_err(error)
    }

    fn describe(&self, model: ModelRef) -> ProcessModuleResult<ProcessModelDescriptor> {
        if let Provider::Responses(client) = &self.provider
            && let Some(go) = client.go_catalog_to_refresh(&model)
        {
            self.runtime
                .block_on(go.refresh_model_catalog(&model.model));
        }
        let client = self.provider.model();
        Ok(ProcessModelDescriptor {
            adapter_id: client.id().into_owned(),
            capabilities: client.capabilities(&model).map_err(error)?,
            hosted_tools: client.provider_hosted_tools(&model).map_err(error)?,
        })
    }

    fn catalog(
        &self,
        host: &dyn ModelModuleHost,
    ) -> ProcessModuleResult<Option<proteus_contracts::contracts::ModelCatalog>> {
        self.runtime.block_on(async {
            tokio::select! {
                result = self.provider.model().catalog() => result.map_err(error),
                _ = wait_for_cancellation(host) => {
                    Err(ProcessModuleError::new("model catalog canceled"))
                }
            }
        })
    }

    fn quota(
        &self,
        host: &dyn ModelModuleHost,
    ) -> ProcessModuleResult<Option<proteus_contracts::contracts::ModelQuotaSnapshot>> {
        self.runtime.block_on(async {
            tokio::select! {
                result = self.provider.model().quota() => result.map_err(error),
                _ = wait_for_cancellation(host) => {
                    Err(ProcessModuleError::new("model quota canceled"))
                }
            }
        })
    }

    fn stream(
        &self,
        input: ProcessModelInput,
        host: &dyn ModelModuleHost,
    ) -> ProcessModuleResult<ProcessModelOutput> {
        self.runtime.block_on(async {
            let mut count = 0;
            let terminal = tokio::select! {
                biased;
                _ = wait_for_cancellation(host) => return Err(ProcessModuleError::new("model invocation canceled")),
                result = async {
                    let mut stream = match self.provider.stream(input).await {
                        Ok(stream) => stream,
                        Err(err) => return Ok(ProcessModelTerminal::RequestError { failure: ModelFailure::from_error(&err) }),
                    };
                    while let Some(event) = stream.next().await {
                        match event {
                            Ok(ModelStreamEvent::Response { response }) => return Ok(ProcessModelTerminal::Response { response }),
                            Ok(ModelStreamEvent::Error { failure }) => return Ok(ProcessModelTerminal::StreamError { failure }),
                            Err(err) => return Ok(ProcessModelTerminal::RequestError { failure: ModelFailure::from_error(&err) }),
                            Ok(event) => {
                                host.emit(ProcessModelEvent { sequence: count, event })?;
                                count = count.checked_add(1).ok_or_else(|| ProcessModuleError::new("model event sequence overflow"))?;
                            }
                        }
                    }
                    Ok::<_, ProcessModuleError>(ProcessModelTerminal::RequestError {
                        failure: ModelFailure::other("model stream ended without a complete response"),
                    })
                } => result?,
            };
            Ok(ProcessModelOutput { event_count: count, terminal })
        })
    }
}

// The worker host exposes a flag, not an async subscription. All model
// methods use the same bridge; each select keeps its own completion policy.
async fn wait_for_cancellation(host: &dyn ModelModuleHost) {
    while !host.is_cancelled() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

fn error(value: impl std::fmt::Display) -> ProcessModuleError {
    ProcessModuleError::new(value.to_string())
}

#[cfg(test)]
mod input_estimate_tests;

#[cfg(test)]
#[tokio::test]
async fn one_provider_selects_streaming_for_each_invocation() {
    use crate::model_standard::{CanonicalMessage, CanonicalModelRequest, MessageRole};

    let provider = build("fake", &serde_json::json!({})).unwrap();
    for stream in [false, true, false] {
        let mut events = provider
            .stream(ProcessModelInput {
                request: CanonicalModelRequest::new(
                    ModelRef::new("fake", "fixture"),
                    vec![CanonicalMessage::text(MessageRole::User, "fixture")],
                ),
                stream,
            })
            .await
            .unwrap();
        let first = events.next().await.unwrap().unwrap();
        if stream {
            assert!(matches!(first, ModelStreamEvent::TextDelta { .. }));
        } else {
            assert!(matches!(first, ModelStreamEvent::Response { .. }));
            assert!(events.next().await.is_none());
        }
    }
}

#[cfg(test)]
mod cancellation_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[derive(Default)]
    struct Host(AtomicBool);

    impl ModelModuleHost for Host {
        fn is_cancelled(&self) -> bool {
            self.0.load(Ordering::Relaxed)
        }

        fn emit(&self, _: ProcessModelEvent) -> ProcessModuleResult<()> {
            panic!("the cancellation wait does not emit model events")
        }
    }

    #[tokio::test(start_paused = true)]
    async fn host_cancellation_checks_immediately_then_waits_on_the_same_interval() {
        use tokio::time::{Instant, sleep, timeout};

        let host = Host::default();
        let start = Instant::now();
        let ((), ()) = tokio::join!(wait_for_cancellation(&host), async {
            sleep(Duration::from_millis(2)).await;
            host.0.store(true, Ordering::Relaxed);
        });
        assert_eq!(start.elapsed(), Duration::from_millis(5));

        let start = Instant::now();
        timeout(Duration::ZERO, wait_for_cancellation(&host))
            .await
            .expect("an already cancelled host must not wait for the next tick");
        assert_eq!(start.elapsed(), Duration::ZERO);
    }
}
