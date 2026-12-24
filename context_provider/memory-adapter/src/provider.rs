use proteus_contracts::{
    contracts::ProcessContextProviderRequest,
    domain::{ContextChunk, MemoryItem, MemoryQuery},
    process_module::{
        ContextProviderModule, ModuleInvocation, ProcessModuleError, ProcessModuleResult,
    },
};
use serde::Serializer as _;
use std::sync::Arc;

pub(super) struct MemoryProvider<S> {
    pub store: Arc<S>,
}

impl<S: super::MemoryStore> ContextProviderModule for MemoryProvider<S> {
    fn provide_json(&self, input_json: String) -> ProcessModuleResult<String> {
        let request = serde_json::from_str(&input_json)
            .map_err(|error| ProcessModuleError::new(error.to_string()))?;
        drop(input_json);
        recalled_chunks_json(self.store.recall(&memory_query(request)?)?)
    }

    fn provide(
        &self,
        request: ProcessContextProviderRequest,
    ) -> ProcessModuleResult<Vec<ContextChunk>> {
        let query = memory_query(request)?;
        Ok(self
            .store
            .recall(&query)?
            .into_iter()
            .map(recalled_chunk)
            .collect())
    }

    fn provide_for_invocation(
        &self,
        request: ProcessContextProviderRequest,
        invocation: &dyn ModuleInvocation,
    ) -> ProcessModuleResult<Vec<ContextChunk>> {
        let check = || {
            if invocation.is_cancelled() {
                Err(ProcessModuleError::new("context provider canceled"))
            } else {
                Ok(())
            }
        };
        check()?;
        let query = memory_query(request)?;
        check()?;
        let items = self
            .store
            .recall_cancellable(&query, &|| Ok(invocation.is_cancelled()))?;
        check()?;
        let mut chunks = Vec::with_capacity(items.len());
        for (index, item) in items.into_iter().enumerate() {
            if index != 0 && index % 128 == 0 {
                check()?;
            }
            chunks.push(recalled_chunk(item));
        }
        check()?;
        Ok(chunks)
    }
}

fn memory_query(request: ProcessContextProviderRequest) -> ProcessModuleResult<MemoryQuery> {
    serde_json::from_value(request.input.metadata)
        .map_err(|error| ProcessModuleError::new(format!("invalid memory provider query: {error}")))
}

fn recalled_chunk(item: MemoryItem) -> ContextChunk {
    ContextChunk::new(format!("memory:{}", item.kind), item.content).with_metadata(item.metadata)
}

fn recalled_chunks_json(items: Vec<MemoryItem>) -> ProcessModuleResult<String> {
    // Reserve from already-owned lengths before copying large plain payloads.
    // JSON escaping and metadata may add bytes, so this is only a hint.
    let body_bytes = items.iter().map(|item| item.content.len()).sum::<usize>();
    let mut json = Vec::new();
    if body_bytes >= 64 * 1024 {
        let hint = items.iter().fold(body_bytes, |bytes, item| {
            bytes.saturating_add(item.kind.len()).saturating_add(128)
        });
        // Preserve serializer growth as a fallback if the hint cannot be allocated.
        let _ = json.try_reserve_exact(hint);
    }
    // Move one row at a time into the sequence serializer; no projected batch.
    let chunks = items.into_iter().map(recalled_chunk);
    serde_json::Serializer::new(&mut json)
        .collect_seq(chunks)
        .map_err(|error| ProcessModuleError::new(error.to_string()))?;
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
    fn provider_does_not_keep_geometric_slack_for_large_plain_recall() {
        struct LargeStore;
        impl super::super::MemoryStore for LargeStore {
            fn remember(&self, _: &MemoryItem) -> ProcessModuleResult<()> {
                unreachable!()
            }

            fn recall(&self, _: &MemoryQuery) -> ProcessModuleResult<Vec<MemoryItem>> {
                Ok((0..4)
                    .map(|i| {
                        MemoryItem::new(
                            "note",
                            ["a", "b", "c", "d"][i].repeat(512 * 1024),
                            json!(null),
                        )
                    })
                    .collect())
            }
        }

        let provider = MemoryProvider {
            store: Arc::new(LargeStore),
        };
        let request = ProcessContextProviderRequest {
            input: ProcessContextProviderInput {
                provider_id: "jsonl_memory".into(),
                task: AgentTask::new("large memory recall", ".".into()),
                metadata: serde_json::to_value(MemoryQuery::new("review", 4)).unwrap(),
            },
            attribution: ExecutionAttribution::detached(new_execution_id()),
            skills: Default::default(),
        };
        let reply = provider
            .provide_json(serde_json::to_string(&request).unwrap())
            .unwrap();
        let expected: Vec<_> = ["a", "b", "c", "d"]
            .into_iter()
            .map(|letter| ContextChunk::new("memory:note", letter.repeat(512 * 1024)))
            .collect();
        assert!(reply == serde_json::to_string(&expected).unwrap());
        assert!(
            reply.capacity() - reply.len() <= 1024,
            "reply length {}, capacity {}",
            reply.len(),
            reply.capacity()
        );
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
    #[test]
    fn typed_automatic_recall_keeps_large_payloads() {
        check_typed_automatic_recall(false);
    }

    #[test]
    fn typed_automatic_recall_observes_live_stop() {
        check_typed_automatic_recall(true);
    }

    fn check_typed_automatic_recall(interrupt_scan: bool) {
        use proteus_contracts::process_module::ModuleInvocation;
        use std::sync::atomic::AtomicBool;

        struct Invocation(Arc<AtomicBool>);
        impl ModuleInvocation for Invocation {
            fn id(&self) -> &str {
                "memory-test"
            }
            fn deadline(&self) -> Option<std::time::Instant> {
                None
            }
            fn is_cancelled(&self) -> bool {
                self.0.load(Ordering::Relaxed)
            }
        }

        struct Store {
            body: std::sync::Mutex<Option<String>>,
            stop: Arc<AtomicBool>,
            interrupt_scan: bool,
        }
        impl super::super::MemoryStore for Store {
            fn remember(&self, _: &MemoryItem) -> ProcessModuleResult<()> {
                unreachable!()
            }

            fn recall(&self, _: &MemoryQuery) -> ProcessModuleResult<Vec<MemoryItem>> {
                Ok(vec![MemoryItem::new(
                    "fact",
                    self.body.lock().unwrap().take().unwrap(),
                    json!({"nested":[1, null]}),
                )])
            }

            fn recall_cancellable(
                &self,
                query: &MemoryQuery,
                canceled: &dyn Fn() -> ProcessModuleResult<bool>,
            ) -> ProcessModuleResult<Vec<MemoryItem>> {
                assert!(!canceled()?);
                if self.interrupt_scan {
                    self.stop.store(true, Ordering::Relaxed);
                    if canceled()? {
                        return Err(ProcessModuleError::new("memory backend observed Stop"));
                    }
                }
                self.recall(query)
            }
        }

        let request = || ProcessContextProviderRequest {
            input: ProcessContextProviderInput {
                provider_id: "jsonl_memory".into(),
                task: AgentTask::new("recall text as typed context", ".".into()),
                metadata: serde_json::to_value(MemoryQuery::new("release review", 5)).unwrap(),
            },
            attribution: ExecutionAttribution::detached(new_execution_id()),
            skills: Default::default(),
        };

        let body = "record 🦀\n".repeat(100_000);
        let original = body.as_ptr();
        let stop = Arc::new(AtomicBool::new(false));
        let provider = MemoryProvider {
            store: Arc::new(Store {
                body: std::sync::Mutex::new(Some(body)),
                stop: Arc::clone(&stop),
                interrupt_scan,
            }),
        };
        let observed = provider.provide_for_invocation(request(), &Invocation(stop));
        if interrupt_scan {
            let error = observed
                .err()
                .expect("a typed recall must carry Stop into its backend");
            assert_eq!(error.message, "memory backend observed Stop");
            assert!(provider.store.body.lock().unwrap().is_some());
        } else {
            let chunks = observed.unwrap();
            assert_eq!(chunks.len(), 1);
            assert_eq!(chunks[0].source, "memory:fact");
            assert_eq!(chunks[0].metadata, json!({"nested":[1, null]}));
            assert_eq!(chunks[0].content.as_ptr(), original);
        }
    }
}
