use proteus_contracts::{
    domain::{CallId, MemoryItem, MemoryQuery, ToolCall, ToolResult, ToolSafety, ToolSpec},
    process_module::{
        ProcessModuleError, ProcessModuleResult, ToolModule, ToolModuleHost,
        ToolModuleInvocationContext,
    },
};
use serde_json::{Value, json};
use std::sync::Arc;

const DEFAULT_RECALL_LIMIT: u64 = 20;

pub(super) struct MemoryTool<S> {
    pub store: Arc<S>,
    pub remember: bool,
}

fn memory_tool_spec(remember: bool) -> ToolSpec {
    if remember {
        ToolSpec::new(
            "remember_fact",
            "Store a durable fact in long-term memory. Use for stable user/team preferences and codebase invariants that should survive across turns and sessions. Do not use for transient progress notes.",
            json!({
                "type": "object", "properties": {
                    "kind": {"type": "string", "enum": ["preference", "fact"], "description": "preference = user/team conventions; fact = codebase invariants, API contracts, architectural decisions"},
                    "content": {"type": "string", "description": "The fact itself, short and self-contained. Avoid chat-style context."},
                    "metadata": {"type": "object", "description": "Optional structured context (source, scope, tags)."}
                }, "required": ["kind", "content"]
            }),
            ToolSafety::WritesFiles,
        )
    } else {
        ToolSpec::new("recall_memory", "Recall durable preferences and facts from long-term memory.", json!({
            "type": "object",
            "properties": {
                "query": {"type": "string"},
                "limit": {
                    "type": "integer",
                    "description": "Maximum number of memory entries to request; 0 requests none.",
                    "default": DEFAULT_RECALL_LIMIT
                }
            },
            "required": ["query"]
        }), ToolSafety::ReadOnly).with_parallel_tool_calls(true)
    }
}

impl<S: super::MemoryStore> ToolModule for MemoryTool<S> {
    fn spec_json(&self) -> String {
        serde_json::to_string(&memory_tool_spec(self.remember)).expect("memory tool spec")
    }

    fn invoke_json(
        &self,
        call_json: String,
        context_json: String,
        host: &mut dyn ToolModuleHost,
    ) -> ProcessModuleResult<String> {
        let (id, args) = invocation_args(call_json, context_json)?;
        if host.is_cancelled()? {
            return Err(ProcessModuleError::new("memory tool was canceled"));
        }
        let result = if self.remember {
            let item = memory_item(args)?;
            self.store.remember(&item)?;
            ToolResult::ok(id, format!("Remembered ({}): {}", item.kind, item.content))
        } else {
            let items = self
                .store
                .recall_cancellable(&memory_query(args)?, &|| host.is_cancelled())?;
            let (output, metadata) = project_recalled_items(items);
            ToolResult::ok(id, output).with_metadata(metadata)
        };
        serde_json::to_string(&result).map_err(error)
    }
}

// Validate both wire envelopes before consulting the host. Storage only needs the
// typed item/query; do not retain raw JSON, provider arguments, or unrelated fields.
fn invocation_args(
    call_json: String,
    context_json: String,
) -> ProcessModuleResult<(CallId, Value)> {
    let ToolCall { id, args, .. } = serde_json::from_str(&call_json).map_err(error)?;
    drop(call_json);
    let _: ToolModuleInvocationContext = serde_json::from_str(&context_json).map_err(error)?;
    Ok((id, args))
}

fn memory_item(mut args: Value) -> ProcessModuleResult<MemoryItem> {
    let mut take = |key: &str| args.get_mut(key).map(Value::take);
    let Some(Value::String(kind)) = take("kind") else {
        return Err(ProcessModuleError::new("remember_fact: missing 'kind'"));
    };
    if !matches!(kind.as_str(), "preference" | "fact") {
        return Err(ProcessModuleError::new(format!(
            "remember_fact: 'kind' must be 'preference' or 'fact', got '{kind}'"
        )));
    }
    let Some(Value::String(content)) = take("content") else {
        return Err(ProcessModuleError::new("remember_fact: missing 'content'"));
    };
    if content.trim().is_empty() {
        return Err(ProcessModuleError::new(
            "remember_fact: 'content' must be non-empty",
        ));
    }
    Ok(MemoryItem::new(
        kind,
        content,
        take("metadata").unwrap_or(Value::Null),
    ))
}

fn memory_query(mut args: Value) -> ProcessModuleResult<MemoryQuery> {
    let Some(Value::String(query)) = args.get_mut("query").map(Value::take) else {
        return Err(ProcessModuleError::new(
            "recall_memory requires string arg 'query'",
        ));
    };
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_RECALL_LIMIT) as usize;
    Ok(MemoryQuery::new(query, limit))
}

// Emit both views from the same ordered store result. Each row moves its
// owned strings and metadata into the public wire shape after writing its text.
fn project_recalled_items(items: Vec<MemoryItem>) -> (String, Value) {
    let bytes = items
        .iter()
        .try_fold(items.len().saturating_sub(1), |total, item| {
            total
                .checked_add(item.kind.len())?
                .checked_add(2)?
                .checked_add(item.content.len())
        })
        .expect("memory recall output capacity overflow");
    let mut output = if items.is_empty() {
        "(no memory entries returned)".to_owned()
    } else {
        String::with_capacity(bytes)
    };
    let mut rows = Vec::with_capacity(items.len());
    for (index, item) in items.into_iter().enumerate() {
        if index != 0 {
            output.push('\n');
        }
        output.push_str(&item.kind);
        output.push_str(": ");
        output.push_str(&item.content);

        let mut row = serde_json::Map::with_capacity(3);
        row.insert("kind".into(), Value::String(item.kind));
        row.insert("content".into(), Value::String(item.content));
        row.insert("metadata".into(), item.metadata);
        rows.push(Value::Object(row));
    }
    let mut metadata = serde_json::Map::with_capacity(1);
    metadata.insert("items".into(), Value::Array(rows));
    (output, Value::Object(metadata))
}

fn error(error: serde_json::Error) -> ProcessModuleError {
    ProcessModuleError::new(error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_definitions_do_not_need_a_memory_store() {
        use proteus_contracts::contracts::ProcessToolDefinition;

        struct UnusedStore;
        impl crate::MemoryStore for UnusedStore {
            fn remember(&self, _: &MemoryItem) -> ProcessModuleResult<()> {
                panic!("describing a tool must not write memory")
            }

            fn recall(&self, _: &MemoryQuery) -> ProcessModuleResult<Vec<MemoryItem>> {
                panic!("describing a tool must not read memory")
            }
        }

        let pure = [true, false].map(|remember| ProcessToolDefinition {
            spec: memory_tool_spec(remember),
            model_visible: true,
            user_command: None,
        });
        assert_eq!(pure[0].spec.name, "remember_fact");
        assert_eq!(pure[1].spec.name, "recall_memory");

        let store = Arc::new(UnusedStore);
        let process = [true, false].map(|remember| {
            let tool = MemoryTool {
                store: Arc::clone(&store),
                remember,
            };
            ProcessToolDefinition {
                spec: serde_json::from_str(&tool.spec_json()).unwrap(),
                model_visible: tool.model_visible(),
                user_command: tool.user_command(),
            }
        });
        assert_eq!(
            serde_json::to_vec(&pure).unwrap(),
            serde_json::to_vec(&process).unwrap()
        );
    }

    #[test]
    fn metadata_preserves_the_serialized_memory_item_shape() {
        let items = vec![
            MemoryItem::new("факт", "line\n🙂", json!({"z": [2, null], "a": {}})),
            MemoryItem::new("", "", Value::Null),
        ];
        let expected = serde_json::to_string(&json!({"items": items})).unwrap();
        let (_, metadata) = project_recalled_items(items);
        let actual = serde_json::to_string(&metadata).unwrap();
        assert_eq!(actual, expected);
    }

    #[test]
    fn recall_preserves_item_order_and_verbatim_text() {
        let items = vec![
            MemoryItem::new("факт", "  first\nline  ", Value::Null),
            MemoryItem::new("", "", json!({"tag": "ignored in text"})),
            MemoryItem::new("second", "中文🙂", Value::Null),
        ];
        assert_eq!(
            project_recalled_items(items).0,
            "факт:   first\nline  \n: \nsecond: 中文🙂"
        );
        assert_eq!(
            project_recalled_items(Vec::new()),
            ("(no memory entries returned)".into(), json!({"items": []}))
        );
    }
    #[test]
    fn recall_tool_supplies_the_live_host_check_to_its_storage_backend() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct ProbeStore;
        impl crate::MemoryStore for ProbeStore {
            fn remember(&self, _: &MemoryItem) -> ProcessModuleResult<()> {
                unreachable!()
            }
            fn recall(&self, _: &MemoryQuery) -> ProcessModuleResult<Vec<MemoryItem>> {
                panic!("tool recall must pass the invocation cancellation check")
            }
            fn recall_cancellable(
                &self,
                _: &MemoryQuery,
                cancelled: &dyn Fn() -> ProcessModuleResult<bool>,
            ) -> ProcessModuleResult<Vec<MemoryItem>> {
                assert!(cancelled()?);
                Err(ProcessModuleError::new("backend saw cancellation"))
            }
        }
        #[derive(Default)]
        struct Host(AtomicUsize);
        impl ToolModuleHost for Host {
            fn is_cancelled(&self) -> ProcessModuleResult<bool> {
                Ok(self.0.fetch_add(1, Ordering::Relaxed) != 0)
            }
        }

        let tool = MemoryTool {
            store: Arc::new(ProbeStore),
            remember: false,
        };
        let call = json!({"id":"call","name":"recall_memory","surface":"function","raw_arguments":null,"args":{"query":"note"}});
        let context = ToolModuleInvocationContext {
            cwd: ".".into(),
            config: json!({}),
            skills: Default::default(),
            attribution: proteus_contracts::contracts::ExecutionAttribution::detached(
                proteus_contracts::domain::new_execution_id(),
            ),
        };
        let error = tool
            .invoke_json(
                call.to_string(),
                serde_json::to_string(&context).unwrap(),
                &mut Host::default(),
            )
            .unwrap_err();
        assert_eq!(error.message, "backend saw cancellation");
    }
}
