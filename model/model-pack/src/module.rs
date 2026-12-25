use std::time::Duration;

use futures_util::StreamExt;
use proteus_contracts::{
    contracts::{
        Model, ModelCatalog, ModelEventStream, ModelQuotaSnapshot, ProcessModelDescriptor,
        ProcessModelEvent, ProcessModelInput, ProcessModelOutput, ProcessModelTerminal,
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
        Implementation,
        anthropic::AnthropicMessagesClient,
        openai::{OpenAiResponsesClient, go::Go},
    },
    fake::FakeModelClient,
};

mod reasoning;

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
    let fields = config
        .as_object()
        .ok_or_else(|| ProcessModuleError::new("model module_config must be an object"))?;
    // Only these transport constructors own and override a config. The fake
    // reads one scalar and Go receives its stream mode as a separate argument.
    let streaming_config = || {
        let mut fields = fields.clone();
        fields.insert("stream".into(), true.into());
        Value::Object(fields)
    };
    match Implementation::find(id).map(|(_, selected)| selected) {
        Some(Implementation::OpenAi | Implementation::Compatible) => {
            Ok(Provider::Responses(Box::new(
                OpenAiResponsesClient::from_provider_config(streaming_config()).map_err(error)?,
            )))
        }
        Some(Implementation::Codex) => Ok(Provider::Responses(Box::new(
            OpenAiResponsesClient::from_codex_config(streaming_config()).map_err(error)?,
        ))),
        Some(Implementation::OpenCodeGo) => {
            let go = Go::new().map_err(error)?;
            Ok(Provider::Responses(Box::new(
                OpenAiResponsesClient::from_opencode_go_config(&go, config.clone(), true)
                    .map_err(error)?,
            )))
        }
        Some(Implementation::Anthropic) => Ok(Provider::Messages(Box::new(
            AnthropicMessagesClient::from_provider_config(streaming_config()).map_err(error)?,
        ))),
        Some(Implementation::Fake) => Ok(Provider::Fake(FakeModelClient::with_streaming(
            fields.get("stream_delay_ms").and_then(Value::as_u64),
        ))),
        None => Err(ProcessModuleError::new(format!(
            "unknown reference model {id}"
        ))),
    }
}

impl ProviderModule {
    // Create the query inside the runtime. Unlike stream, metadata reads are unbiased.
    fn metadata<T, F: Future<Output = anyhow::Result<T>>>(
        &self,
        host: &dyn ModelModuleHost,
        canceled: &'static str,
        query: impl FnOnce() -> F,
    ) -> ProcessModuleResult<T> {
        self.runtime.block_on(async {
            tokio::select! {
                result = query() => result.map_err(error),
                _ = wait_for_cancellation(host) => Err(ProcessModuleError::new(canceled)),
            }
        })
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
        let estimate = match &self.provider {
            Provider::Responses(client) => client.local_input_estimate(&request).map_err(error)?,
            Provider::Messages(_) | Provider::Fake(_) => None,
        };
        // Unlike direct Model calls, the module also rejects malformed input
        // when no estimator is available. Supported input was checked above.
        if estimate.is_none() {
            request.validate().map_err(error)?;
        }
        Ok(estimate)
    }

    fn describe(&self, model: ModelRef) -> ProcessModuleResult<ProcessModelDescriptor> {
        let client = self.provider.model();
        Ok(ProcessModelDescriptor {
            adapter_id: client.id().into_owned(),
            capabilities: client.capabilities(&model).map_err(error)?,
            hosted_tools: client.provider_hosted_tools(&model).map_err(error)?,
            session_options: match &self.provider {
                Provider::Responses(client) => client.service_options(&model.model),
                Provider::Messages(_) | Provider::Fake(_) => vec![],
            },
        })
    }

    fn catalog(&self, host: &dyn ModelModuleHost) -> ProcessModuleResult<Option<ModelCatalog>> {
        self.metadata(host, "model catalog canceled", || {
            self.provider.model().catalog()
        })
    }

    fn quota(&self, host: &dyn ModelModuleHost) -> ProcessModuleResult<Option<ModelQuotaSnapshot>> {
        self.metadata(host, "model quota canceled", || {
            self.provider.model().quota()
        })
    }

    fn stream(
        &self,
        mut input: ProcessModelInput,
        host: &dyn ModelModuleHost,
    ) -> ProcessModuleResult<ProcessModelOutput> {
        self.runtime.block_on(async {
            let mut count = 0;
            let origin = reasoning::Origin::new(&self.provider, &input.request.model);
            let mut terminal = tokio::select! {
                biased;
                _ = wait_for_cancellation(host) => return Err(ProcessModuleError::new("model invocation canceled")),
                result = async {
                    origin.prepare(&mut input.request.messages);
                    let mut stream = match self.provider.stream(input).await {
                        Ok(stream) => stream,
                        Err(err) => return Ok(ProcessModelTerminal::RequestError { failure: ModelFailure::from_error(&err) }),
                    };
                    while let Some(event) = stream.next().await {
                        match event {
                            Ok(ModelStreamEvent::Response { response }) => return Ok(ProcessModelTerminal::Response { response }),
                            Ok(ModelStreamEvent::Error { failure }) => return Ok(ProcessModelTerminal::StreamError { failure }),
                            Err(err) => return Ok(ProcessModelTerminal::RequestError { failure: ModelFailure::from_error(&err) }),
                            Ok(mut event) => {
                                if let ModelStreamEvent::MessageCompleted { message } = &mut event {
                                    origin.record(message);
                                }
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
            origin.record_terminal(&mut terminal);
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
