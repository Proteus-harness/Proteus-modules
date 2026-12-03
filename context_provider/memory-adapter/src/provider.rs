use proteus_contracts::{
    contracts::ProcessContextProviderRequest,
    domain::{ContextChunk, MemoryQuery},
    process_module::{ContextProviderModule, ProcessModuleError, ProcessModuleResult},
};
use std::sync::Arc;

pub(super) struct MemoryProvider<S> {
    pub store: Arc<S>,
}

impl<S: super::MemoryStore> ContextProviderModule for MemoryProvider<S> {
    fn provide_json(&self, input_json: String) -> ProcessModuleResult<String> {
        let query: MemoryQuery = {
            let request: ProcessContextProviderRequest = serde_json::from_str(&input_json)
                .map_err(|error| ProcessModuleError::new(error.to_string()))?;
            drop(input_json);
            // The validated task envelope is not needed by the storage lookup.
            serde_json::from_value(request.input.metadata).map_err(|error| {
                ProcessModuleError::new(format!("invalid memory provider query: {error}"))
            })?
        };
        let chunks = self
            .store
            .recall(&query)?
            .into_iter()
            .map(|item| {
                ContextChunk::new(format!("memory:{}", item.kind), item.content)
                    .with_metadata(item.metadata)
            })
            .collect::<Vec<_>>();
        serde_json::to_string(&chunks).map_err(|error| ProcessModuleError::new(error.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proteus_contracts::{
        contracts::{ExecutionAttribution, ProcessContextProviderInput},
        domain::{AgentTask, MemoryItem, new_execution_id},
    };
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    struct ProbeStore(AtomicUsize);

    impl super::super::MemoryStore for ProbeStore {
        fn remember(&self, _: &MemoryItem) -> ProcessModuleResult<()> {
            unreachable!("this provider only recalls")
        }

        fn recall(&self, query: &MemoryQuery) -> ProcessModuleResult<Vec<MemoryItem>> {
            assert_eq!(query, &MemoryQuery::new("release review", 5));
            self.0.fetch_add(1, Ordering::Relaxed);
            Ok(vec![MemoryItem::new(
                "fact",
                "контекст 🙂",
                json!({"source": "test"}),
            )])
        }
    }

    #[test]
    fn recall_uses_validated_query_without_skipping_envelope_validation() {
        let provider = MemoryProvider {
            store: Arc::new(ProbeStore::default()),
        };
        let request = ProcessContextProviderRequest {
            input: ProcessContextProviderInput {
                provider_id: "jsonl_memory".into(),
                task: AgentTask::new("validated independently of query", ".".into()),
                metadata: serde_json::to_value(MemoryQuery::new("release review", 5)).unwrap(),
            },
            attribution: ExecutionAttribution::detached(new_execution_id()),
            skills: Default::default(),
        };
        let mut bad_task = serde_json::to_value(&request).unwrap();
        bad_task["input"]["task"]["cwd"] = json!({});
        assert!(provider.provide_json(bad_task.to_string()).is_err());
        let mut bad_query = serde_json::to_value(&request).unwrap();
        bad_query["input"]["metadata"]["limit"] = json!("invalid");
        let error = provider.provide_json(bad_query.to_string()).unwrap_err();
        assert!(error.message.starts_with("invalid memory provider query:"));
        assert_eq!(provider.store.0.load(Ordering::Relaxed), 0);

        let expected = [ContextChunk::new("memory:fact", "контекст 🙂")
            .with_metadata(json!({"source": "test"}))];
        assert_eq!(
            provider
                .provide_json(serde_json::to_string(&request).unwrap())
                .unwrap(),
            serde_json::to_string(&expected).unwrap()
        );
        assert_eq!(provider.store.0.load(Ordering::Relaxed), 1);
    }
}
