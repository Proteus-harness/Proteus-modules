use std::{sync::Arc, time::Duration};

use futures_util::StreamExt;
use proteus_contracts::{
    contracts::{
        Model, ProcessModelDescriptor, ProcessModelEvent, ProcessModelInput, ProcessModelOutput,
        ProcessModelTerminal,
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
        build_anthropic_messages_adapter, build_codex_responses_adapter,
        build_openai_responses_adapter,
        openai::{OpenAiResponsesClient, go::Go},
    },
    fake::FakeModelClient,
};

struct ProviderModule {
    go: Option<Arc<Go>>,
    runtime: tokio::runtime::Runtime,
    streaming: Arc<dyn Model>,
    complete: Arc<dyn Model>,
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
    let go = (implementation == "opencode_go")
        .then(Go::new)
        .transpose()
        .map_err(error)?;
    let (streaming, complete): (Arc<dyn Model>, Arc<dyn Model>) = {
        let _guard = runtime.enter();
        match &go {
            Some(g) => (
                Arc::new(
                    OpenAiResponsesClient::from_opencode_go_config(
                        g,
                        registry.module_config().clone(),
                        true,
                    )
                    .map_err(error)?,
                ),
                Arc::new(
                    OpenAiResponsesClient::from_opencode_go_config(
                        g,
                        registry.module_config().clone(),
                        false,
                    )
                    .map_err(error)?,
                ),
            ),
            None => (
                build(implementation, registry.module_config(), true)?,
                build(implementation, registry.module_config(), false)?,
            ),
        }
    };
    registry.register_model(
        id.to_owned(),
        Box::new(ProviderModule {
            go,
            runtime,
            streaming,
            complete,
        }),
    )
}

fn build(id: &str, config: &Value, stream: bool) -> ProcessModuleResult<Arc<dyn Model>> {
    let mut config = config
        .as_object()
        .cloned()
        .ok_or_else(|| ProcessModuleError::new("model module_config must be an object"))?;
    config.insert("stream".into(), stream.into());
    let config = Value::Object(config);
    match id {
        "openai" | "openai_compatible" => build_openai_responses_adapter(config).map_err(error),
        "openai_codex" => build_codex_responses_adapter(config).map_err(error),
        "anthropic" => build_anthropic_messages_adapter(config).map_err(error),
        "fake" => Ok(if stream {
            Arc::new(FakeModelClient::with_streaming(
                config.get("stream_delay_ms").and_then(Value::as_u64),
            ))
        } else {
            Arc::new(FakeModelClient::default())
        }),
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
            .block_on(self.streaming.estimate_input(request))
            .map_err(error)
    }

    fn describe(&self, model: ModelRef) -> ProcessModuleResult<ProcessModelDescriptor> {
        if let Some(go) = &self.go
            && !go.contains(&model.model)
        {
            self.runtime.block_on(go.catalog()).map_err(error)?;
        }
        Ok(ProcessModelDescriptor {
            adapter_id: self.streaming.id().into_owned(),
            capabilities: self.streaming.capabilities(&model).map_err(error)?,
            hosted_tools: self
                .streaming
                .provider_hosted_tools(&model)
                .map_err(error)?,
        })
    }

    fn catalog(
        &self,
        host: &dyn ModelModuleHost,
    ) -> ProcessModuleResult<Option<proteus_contracts::contracts::ModelCatalog>> {
        self.runtime.block_on(async {
            tokio::select! {
                result = self.streaming.catalog() => result.map_err(error),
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
                result = self.streaming.quota() => result.map_err(error),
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
            let adapter = if input.stream { &self.streaming } else { &self.complete };
            let mut count = 0;
            let terminal = tokio::select! {
                biased;
                _ = wait_for_cancellation(host) => return Err(ProcessModuleError::new("model invocation canceled")),
                result = async {
                    let mut stream = match adapter.stream(input.request).await {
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
