use proteus_contracts::{
    domain::{CallId, MemoryItem, MemoryQuery, ToolCall, ToolResult, ToolSafety, ToolSpec},
    process_module::{
        ProcessModuleError, ProcessModuleResult, ToolModule, ToolModuleHost,
        ToolModuleInvocationContext,
    },
};
use serde::{Serialize, Serializer};
use serde_json::{Value, json};
use std::{
    fmt,
    sync::{Arc, LazyLock},
};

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
        check_cancelled(&|| host.is_cancelled())?;
        let result = if self.remember {
            let mut item = memory_item(args)?;
            self.store.remember(&item)?;
            if (WIDE_NOTE_MIN..=WIDE_NOTE_MAX).contains(&item.content.len())
                && let Some(reply) = remembered_literal_reply(&id, &mut item)
            {
                return Ok(reply);
            }
            ToolResult::ok(id, format!("Remembered ({}): {}", item.kind, item.content))
        } else {
            let cancelled = || host.is_cancelled();
            let items = self
                .store
                .recall_cancellable(&memory_query(args)?, &cancelled)?;
            return encode_recalled_items(&id, items, &cancelled);
        };
        serde_json::to_string(&result).map_err(error)
    }
}

const WIDE_NOTE_MIN: usize = 192 * 1024;
const WIDE_NOTE_MAX: usize = 512 * 1024;

/// For a wide note with no escape bytes, write the existing acknowledgement
/// straight into the exact ToolResult JSON instead of owning a display copy.
#[cold]
#[inline(never)]
fn remembered_literal_reply(id: &CallId, item: &mut MemoryItem) -> Option<String> {
    const WINDOW: usize = 32;
    let kind = item.kind.as_str();
    let text = item.content.as_str();
    debug_assert!((WIDE_NOTE_MIN..=WIDE_NOTE_MAX).contains(&text.len()));
    if !matches!(kind, "fact" | "preference") {
        return None;
    }
    // Every UTF-8 byte above ASCII is literal. Reduce whole blocks so this
    // proof can vectorize, but check the two ends before the body.
    let escaped = |span: &[u8]| {
        span.iter().copied().fold(false, |any, byte| {
            any | (byte < 32) | (byte == b'"') | (byte == b'\\')
        })
    };
    let bytes = text.as_bytes();
    let (middle, last) = bytes.split_at(bytes.len() - WINDOW);
    let (first, middle) = middle.split_at(WINDOW);
    let (blocks, tail) = middle.as_chunks::<WINDOW>();
    let mid = middle.len() / 2;
    if escaped(first)
        || escaped(last)
        || escaped(&middle[mid - WINDOW / 2..mid + WINDOW / 2])
        || blocks.iter().any(|span| escaped(span))
        || escaped(tail)
    {
        return None;
    }
    drop(std::mem::take(&mut item.metadata));
    let id = serde_json::to_string(id).expect("a string call id encodes as JSON");
    Some(
        [
            r#"{"call_id":"#,
            &id,
            r#","ok":true,"output":"Remembered ("#,
            kind,
            "): ",
            text,
            r#"","content":[],"error":null,"metadata":null}"#,
        ]
        .concat(),
    )
}

#[cfg(test)]
std::thread_local! {
    static ENCODED_RECALL_BYTES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn encode_recall(
    result: &impl Serialize,
    cancelled: &dyn Fn() -> ProcessModuleResult<bool>,
) -> ProcessModuleResult<String> {
    const ENCODE_INTERVAL: usize = 512 * 1024;

    struct RecallResponseWriter<'a> {
        bytes: Vec<u8>,
        remaining: usize,
        cancelled: &'a dyn Fn() -> ProcessModuleResult<bool>,
        failure: Option<ProcessModuleError>,
    }
    impl std::io::Write for RecallResponseWriter<'_> {
        fn write(&mut self, input: &[u8]) -> std::io::Result<usize> {
            if self.remaining == 0 {
                if let Err(failure) = check_cancelled(self.cancelled) {
                    self.failure = Some(failure);
                    return Err(std::io::Error::other("memory recall response stopped"));
                }
                self.remaining = ENCODE_INTERVAL;
            }
            // Serde can write a whole long string at once. A partial write
            // lets write_all poll between slices without modifying its JSON.
            let written = self.remaining.min(input.len());
            self.bytes.extend_from_slice(&input[..written]);
            self.remaining -= written;
            #[cfg(test)]
            ENCODED_RECALL_BYTES.with(|count| count.set(count.get() + written));
            Ok(written)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut writer = RecallResponseWriter {
        bytes: Vec::new(),
        remaining: ENCODE_INTERVAL,
        cancelled,
        failure: None,
    };
    let encoded = serde_json::to_writer(&mut writer, result);
    if let Some(failure) = writer.failure {
        return Err(failure);
    }
    encoded.map_err(error)?;
    check_cancelled(cancelled)?;
    String::from_utf8(writer.bytes).map_err(|error| ProcessModuleError::new(error.to_string()))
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

fn check_cancelled(cancelled: &dyn Fn() -> ProcessModuleResult<bool>) -> ProcessModuleResult<()> {
    if cancelled()? {
        return Err(ProcessModuleError::new("memory tool was canceled"));
    }
    Ok(())
}

#[cfg(test)]
std::thread_local! {
    static PROJECTED_RECALL_ROWS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

const RECALL_PROJECTION_BUDGET: usize = 512 * 1024;

// Keep the raw projection cancellation boundaries, including long single
// notes. This step moves the row's bytes instead of copying display text.
fn check_recall_field(
    mut field: &str,
    cancelled: &dyn Fn() -> ProcessModuleResult<bool>,
) -> ProcessModuleResult<()> {
    while field.len() > RECALL_PROJECTION_BUDGET {
        field = &field[field.floor_char_boundary(RECALL_PROJECTION_BUDGET)..];
        check_cancelled(cancelled)?;
    }
    Ok(())
}

fn check_recalled_items(
    items: &[MemoryItem],
    cancelled: &dyn Fn() -> ProcessModuleResult<bool>,
) -> ProcessModuleResult<()> {
    const MIN_ITEM_COST: usize = 4 * 1024;
    check_cancelled(cancelled)?;
    let mut projected = 0usize;
    for item in items {
        if projected >= RECALL_PROJECTION_BUDGET {
            check_cancelled(cancelled)?;
            projected = 0;
        }
        projected = projected.saturating_add(
            item.content
                .len()
                .saturating_add(item.kind.len())
                .max(MIN_ITEM_COST),
        );
        check_recall_field(&item.kind, cancelled)?;
        check_recall_field(&item.content, cancelled)?;

        #[cfg(test)]
        PROJECTED_RECALL_ROWS.with(|count| count.set(count.get() + 1));
    }
    // Stop before serializing the entire response, including a small batch
    // whose last row did not cross the polling budget.
    check_cancelled(cancelled)
}

// Successful recall's ToolResult wire layout. The rendered output borrows
// the same notes as metadata and is emitted by the bounded JSON writer.
#[derive(Serialize)]
struct RecallReply<'a> {
    call_id: &'a CallId,
    ok: bool,
    output: RecalledOutput<'a>,
    content: [(); 0],
    error: Option<()>,
    metadata: RecallMetadata<'a>,
}

#[derive(Serialize)]
struct RecallMetadata<'a> {
    items: RecalledRows<'a>,
}

struct RecalledRows<'a>(&'a [MemoryItem]);

impl Serialize for RecalledRows<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if self.0.is_empty() {
            return serializer.collect_seq(std::iter::empty::<()>());
        }
        // The old intermediate JSON map wrote sorted keys by default and
        // insertion-order keys when the workspace enabled preserve_order.
        // Detect that order once, without constructing a map for each note.
        static KIND_FIRST: LazyLock<bool> = LazyLock::new(|| {
            let mut map = serde_json::Map::new();
            map.insert("kind".into(), Value::Null);
            map.insert("content".into(), Value::Null);
            map.keys().next().is_some_and(|name| name == "kind")
        });
        if *KIND_FIRST {
            serializer.collect_seq(self.0.iter().map(|item| InsertionRecallRow {
                kind: &item.kind,
                content: &item.content,
                metadata: &item.metadata,
            }))
        } else {
            serializer.collect_seq(self.0.iter().map(|item| SortedRecallRow {
                content: &item.content,
                kind: &item.kind,
                metadata: &item.metadata,
            }))
        }
    }
}

#[derive(Serialize)]
struct InsertionRecallRow<'a> {
    kind: &'a str,
    content: &'a str,
    metadata: &'a Value,
}

#[derive(Serialize)]
struct SortedRecallRow<'a> {
    content: &'a str,
    kind: &'a str,
    metadata: &'a Value,
}

struct RecalledOutput<'a>(&'a [MemoryItem]);

impl Serialize for RecalledOutput<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl fmt::Display for RecalledOutput<'_> {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0.is_empty() {
            return out.write_str("(no memory entries returned)");
        }
        for (index, row) in self.0.iter().enumerate() {
            if index != 0 {
                out.write_str("\n")?;
            }
            out.write_str(&row.kind)?;
            out.write_str(": ")?;
            out.write_str(&row.content)?;
        }
        Ok(())
    }
}

fn encode_recalled_items(
    id: &CallId,
    items: Vec<MemoryItem>,
    cancelled: &dyn Fn() -> ProcessModuleResult<bool>,
) -> ProcessModuleResult<String> {
    check_recalled_items(&items, cancelled)?;
    let reply = RecallReply {
        call_id: id,
        ok: true,
        output: RecalledOutput(&items),
        content: [],
        error: None,
        metadata: RecallMetadata {
            items: RecalledRows(&items),
        },
    };
    encode_recall(&reply, cancelled)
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
    fn wide_literal_remember_reply_matches_exact_tool_result_and_rejects_escapes() {
        let id = "id\"🦀\n".to_owned();
        let encode = |kind: &str, body: &str| {
            let mut item = MemoryItem::new(kind, body, json!({"ignored": "must not appear"}));
            (WIDE_NOTE_MIN..=WIDE_NOTE_MAX)
                .contains(&body.len())
                .then(|| remembered_literal_reply(&id, &mut item))
                .flatten()
        };
        for (kind, body) in [
            ("fact", "plain preserved memory note. ".repeat(8_000)),
            (
                "preference",
                "Память 🦀 漢字 \u{2028}\u{2029}".repeat(8_000),
            ),
            ("fact", "x".repeat(WIDE_NOTE_MIN)),
            ("fact", "x".repeat(WIDE_NOTE_MAX)),
        ] {
            let expected = serde_json::to_string(&ToolResult::ok(
                id.clone(),
                format!("Remembered ({kind}): {body}"),
            ))
            .unwrap();
            assert_eq!(encode(kind, &body).as_deref(), Some(expected.as_str()));
        }
        let plain = "x".repeat(WIDE_NOTE_MIN);
        for byte in (0..32).chain([b'"', b'\\']) {
            for at in [
                0,
                1,
                31,
                32,
                33,
                64,
                47121,
                plain.len() - 33,
                plain.len() - 1,
            ] {
                let mut note = plain.clone();
                note.replace_range(at..at + 1, &char::from(byte).to_string());
                assert!(encode("fact", &note).is_none());
            }
        }
        assert!(encode("another-kind", &plain).is_none());
        assert!(encode("fact", &plain[..WIDE_NOTE_MIN - 1]).is_none());
        assert!(encode("fact", &"x".repeat(WIDE_NOTE_MAX + 1)).is_none());
    }

    #[test]
    fn stops_before_finishing_one_large_recalled_item() {
        let item = || MemoryItem::new("note", format!("x{}", "🙂".repeat(800_000)), Value::Null);
        PROJECTED_RECALL_ROWS.set(0);
        let polls = std::cell::Cell::new(0);
        let result = check_recalled_items(&[item()], &|| {
            polls.set(polls.get() + 1);
            Ok(polls.get() >= 2)
        });
        let rows = PROJECTED_RECALL_ROWS.get();
        eprintln!(
            "large recall stop: polls={}, completed rows={rows}",
            polls.get()
        );
        assert_eq!(result.unwrap_err().message, "memory tool was canceled");
        assert_eq!(rows, 0);

        let expected = item();
        let reply = encode_recalled_items(&"c".into(), vec![item()], &|| Ok(false)).unwrap();
        let reply: ToolResult = serde_json::from_str(&reply).unwrap();
        assert_eq!(&reply.output[6..], expected.content);
        assert_eq!(reply.metadata, json!({"items":[expected]}));
    }

    #[test]
    fn metadata_preserves_the_serialized_memory_item_shape() {
        let items = vec![
            MemoryItem::new("факт", "line\n🙂", json!({"z": [2, null], "a": {}})),
            MemoryItem::new("", "", Value::Null),
        ];
        let expected = serde_json::to_string(&json!({"items": items})).unwrap();
        let metadata = RecallMetadata {
            items: RecalledRows(&items),
        };
        let actual = serde_json::to_string(&metadata).unwrap();
        assert_eq!(actual, expected);
    }

    #[test]
    fn typed_recall_rows_match_the_inserted_map_layout_and_keep_nested_values() {
        let items = [
            MemoryItem::new(
                "fact\0",
                "line\n\"🦀",
                json!({"z": {"a": -0.0}, "a": [false, "中"]}),
            ),
            MemoryItem::new("", "", Value::Null),
            MemoryItem::new("third", "tail", json!([{}, [], true, 13])),
        ];
        let expected = items
            .iter()
            .map(|item| {
                let mut map = serde_json::Map::with_capacity(3);
                map.insert("kind".into(), Value::String(item.kind.clone()));
                map.insert("content".into(), Value::String(item.content.clone()));
                map.insert("metadata".into(), item.metadata.clone());
                Value::Object(map)
            })
            .collect::<Vec<_>>();
        let expected = serde_json::to_vec(&expected).unwrap();
        assert_eq!(serde_json::to_vec(&RecalledRows(&items)).unwrap(), expected);
        assert_eq!(serde_json::to_vec(&RecalledRows(&[])).unwrap(), b"[]");
    }

    #[test]
    fn recall_preserves_item_order_and_verbatim_text() {
        let items = vec![
            MemoryItem::new("факт", "  first\nline  ", Value::Null),
            MemoryItem::new("", "", json!({"tag": "ignored in text"})),
            MemoryItem::new("second", "中文🙂", Value::Null),
        ];
        let call = "fixture".into();
        for (items, output) in [
            (items, "факт:   first\nline  \n: \nsecond: 中文🙂"),
            (vec![], "(no memory entries returned)"),
            (
                vec![MemoryItem::new(
                    "quote\0",
                    "begin\"\t \\e\r🦀",
                    json!({"z":[1]}),
                )],
                "quote\0: begin\"\t \\e\r🦀",
            ),
        ] {
            let expected =
                ToolResult::ok("fixture".into(), output).with_metadata(json!({"items": items}));
            let actual = encode_recalled_items(&call, items, &|| Ok(false)).unwrap();
            assert_eq!(actual, serde_json::to_string(&expected).unwrap());
        }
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

    #[test]
    fn stopped_recall_tool_drops_a_partially_projected_batch() {
        struct BatchStore;
        impl crate::MemoryStore for BatchStore {
            fn remember(&self, _: &MemoryItem) -> ProcessModuleResult<()> {
                unreachable!()
            }
            fn recall(&self, query: &MemoryQuery) -> ProcessModuleResult<Vec<MemoryItem>> {
                assert_eq!(query.limit, 24);
                Ok((0..query.limit)
                    .map(|i| {
                        MemoryItem::new(
                            "note",
                            format!("{i}: {}", "x".repeat(256 * 1024)),
                            Value::Null,
                        )
                    })
                    .collect())
            }
        }
        struct StopAfterProjection;
        impl ToolModuleHost for StopAfterProjection {
            fn is_cancelled(&self) -> ProcessModuleResult<bool> {
                PROJECTED_RECALL_ROWS.with(|count| Ok(count.get() != 0))
            }
        }
        let tool = MemoryTool {
            store: Arc::new(BatchStore),
            remember: false,
        };
        let call = json!({"id":"call","name":"recall_memory","surface":"function","raw_arguments":null,"args":{"query":"note","limit":24}});
        let context = ToolModuleInvocationContext {
            cwd: ".".into(),
            config: json!({}),
            skills: Default::default(),
            attribution: proteus_contracts::contracts::ExecutionAttribution::detached(
                proteus_contracts::domain::new_execution_id(),
            ),
        };
        PROJECTED_RECALL_ROWS.with(|count| count.set(0));
        let result = tool.invoke_json(
            call.to_string(),
            serde_json::to_string(&context).unwrap(),
            &mut StopAfterProjection,
        );
        let rows = PROJECTED_RECALL_ROWS.with(|count| count.get());
        assert_eq!(rows, 2);
        assert_eq!(
            result.err().expect("no partial reply").message,
            "memory tool was canceled"
        );
    }
    #[test]
    fn memory_recall_stop_during_encoding_does_not_finish_the_reply() {
        struct Store;
        impl crate::MemoryStore for Store {
            fn remember(&self, _: &MemoryItem) -> ProcessModuleResult<()> {
                unreachable!()
            }
            fn recall(&self, query: &MemoryQuery) -> ProcessModuleResult<Vec<MemoryItem>> {
                assert_eq!(query.limit, 4);
                Ok((0..query.limit)
                    .map(|_| MemoryItem::new("note", "r".repeat(256 * 1024), Value::Null))
                    .collect())
            }
        }
        struct StopDuringEncode;
        impl ToolModuleHost for StopDuringEncode {
            fn is_cancelled(&self) -> ProcessModuleResult<bool> {
                ENCODED_RECALL_BYTES.with(|count| Ok(count.get() > 0))
            }
        }
        let tool = MemoryTool {
            store: Arc::new(Store),
            remember: false,
        };
        let call = json!({"id":"call","name":"recall_memory","surface":"function","raw_arguments":null,"args":{"query":"note","limit":4}});
        let context = ToolModuleInvocationContext {
            cwd: ".".into(),
            config: json!({}),
            skills: Default::default(),
            attribution: proteus_contracts::contracts::ExecutionAttribution::detached(
                proteus_contracts::domain::new_execution_id(),
            ),
        };
        ENCODED_RECALL_BYTES.with(|count| count.set(0));
        let reply = tool.invoke_json(
            call.to_string(),
            serde_json::to_string(&context).unwrap(),
            &mut StopDuringEncode,
        );
        ENCODED_RECALL_BYTES.with(|count| assert_eq!(count.get(), 512 * 1024));
        assert_eq!(
            reply.err().expect("stopped reply").message,
            "memory tool was canceled"
        );
    }

    #[test]
    fn complete_recall_encoding_keeps_exact_tool_result_json() {
        let output = "visible 🦀\n\"quoted\"\t".repeat(40_000);
        let result = ToolResult::ok("fixture".into(), output).with_metadata(json!({
            "items":[{"kind":"note", "content":"ä雪", "metadata":{"path":"a/b"}, "score":0}]
        }));
        let actual = encode_recall(&result, &|| Ok(false)).unwrap();
        assert!(actual == serde_json::to_string(&result).unwrap());
    }
}
