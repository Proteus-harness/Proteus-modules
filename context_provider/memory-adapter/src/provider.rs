use proteus_contracts::{
    contracts::ProcessContextProviderRequest,
    domain::{ContextChunk, MemoryItem, MemoryQuery},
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
        recalled_chunks_json(self.store.recall(&query)?)
    }
}

fn recalled_chunks_json(items: Vec<MemoryItem>) -> ProcessModuleResult<String> {
    let mut json = Vec::new();
    json.push(b'[');
    for (index, item) in items.into_iter().enumerate() {
        if index != 0 {
            json.push(b',');
        }
        // Encode and drop each owned chunk instead of holding the entire
        // projected batch alongside its final response bytes.
        let chunk = ContextChunk::new(format!("memory:{}", item.kind), item.content)
            .with_metadata(item.metadata);
        serde_json::to_writer(&mut json, &chunk)
            .map_err(|error| ProcessModuleError::new(error.to_string()))?;
    }
    json.push(b']');
    String::from_utf8(json).map_err(|error| ProcessModuleError::new(error.to_string()))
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
    fn recalled_chunks_keep_exact_wire_order_and_metadata() {
        let items = vec![
            MemoryItem::new(
                "факт",
                "текст 🦀\n\"",
                json!({"source": ["fixture", 0, null]}),
            ),
            MemoryItem::new("", "", serde_json::Value::Null),
            MemoryItem::new("note", "second", json!(false)),
        ];
        let expected = [
            ContextChunk::new("memory:факт", "текст 🦀\n\"")
                .with_metadata(json!({"source": ["fixture", 0, null]})),
            ContextChunk::new("memory:", ""),
            ContextChunk::new("memory:note", "second").with_metadata(json!(false)),
        ];
        assert_eq!(
            recalled_chunks_json(items).unwrap(),
            serde_json::to_string(&expected).unwrap()
        );
        assert_eq!(recalled_chunks_json(Vec::new()).unwrap(), "[]");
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
