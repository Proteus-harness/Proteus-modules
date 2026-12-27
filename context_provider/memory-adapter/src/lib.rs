//! Shared process exports for JSONL and SQLite memory; no storage dependency.
mod provider;
mod tools;

use std::{borrow::Cow, io, sync::Arc};

use proteus_contracts::{
    domain::{MemoryItem, MemoryQuery},
    process_module::{ModuleRegistry, ProcessModuleResult},
};
use serde::Serialize;
use serde_json::Value;

pub trait MemoryStore: Send + Sync + 'static {
    fn remember(&self, item: &MemoryItem) -> ProcessModuleResult<()>;
    fn recall(&self, query: &MemoryQuery) -> ProcessModuleResult<Vec<MemoryItem>>;

    /// Backends with a cooperative read loop can check the active tool call.
    /// Automatic context recall and other backends keep the original contract.
    fn recall_cancellable(
        &self,
        query: &MemoryQuery,
        _cancelled: &dyn Fn() -> ProcessModuleResult<bool>,
    ) -> ProcessModuleResult<Vec<MemoryItem>> {
        self.recall(query)
    }
}

/// Register the same two tools and recall provider against one owned store.
pub fn register(
    registry: &mut dyn ModuleRegistry,
    provider_id: &str,
    store: impl MemoryStore,
) -> ProcessModuleResult<()> {
    let store = Arc::new(store);
    registry.register_tool(Box::new(tools::MemoryTool {
        store: Arc::clone(&store),
        remember: true,
    }))?;
    registry.register_tool(Box::new(tools::MemoryTool {
        store: Arc::clone(&store),
        remember: false,
    }))?;
    registry.register_context_provider(
        provider_id.into(),
        Box::new(provider::MemoryProvider { store }),
    )
}

/// Shapes trusted by each backend to skip its historical JSON normalization.
#[derive(Clone, Copy)]
pub enum DirectMetadata {
    JsonlFlat,
    SqliteNested(u8),
}

pub fn can_skip_metadata_roundtrip(value: &Value, mode: DirectMetadata) -> bool {
    use DirectMetadata::{JsonlFlat, SqliteNested};
    let scalar = |value: &Value| matches!(value, Value::Null | Value::Bool(_) | Value::String(_));
    match (value, mode) {
        (Value::Object(fields), JsonlFlat) => fields.iter().all(|(key, value)| {
            // Keep serde_json's feature-dependent reserved keys on the old path.
            !key.starts_with('$') && scalar(value)
        }),
        (Value::Array(items), SqliteNested(depth)) if depth > 0 => items
            .iter()
            .all(|item| can_skip_metadata_roundtrip(item, SqliteNested(depth - 1))),
        (Value::Object(fields), SqliteNested(depth)) if depth > 0 => fields
            .values()
            .all(|item| can_skip_metadata_roundtrip(item, SqliteNested(depth - 1))),
        (value, _) => scalar(value),
    }
}

// The stock MemoryItem wire shape, with no need to copy caller-owned text.
#[derive(Serialize)]
pub struct RememberItem<'a> {
    pub kind: &'a str,
    pub content: &'a str,
    pub metadata: Cow<'a, Value>,
}

/// Preserve the legacy row envelope and normalize its metadata only.
/// An error leaves the backend on its original path, including diagnostics
/// with columns measured from the full note instead of an empty probe.
pub fn remember_item_view(item: &MemoryItem, direct: DirectMetadata) -> Option<RememberItem<'_>> {
    let metadata = Cow::Borrowed(&item.metadata);
    let metadata = if can_skip_metadata_roundtrip(&metadata, direct) {
        metadata
    } else {
        // Tiny notes can use the old path without building a second
        // buffer. A probe must stay much smaller than the text it avoids.
        const MAX_PROBE_BYTES: usize = 4 * 1024;
        let limit = (item.content.len().saturating_add(item.kind.len()) / 8).min(MAX_PROBE_BYTES);
        let mut budget = limit;
        if limit < 128 || !small_remember_metadata(&item.metadata, &mut budget, 16) {
            return None;
        }
        let probe = RememberItem {
            kind: "",
            content: "",
            metadata,
        };
        let mut bytes = [0u8; MAX_PROBE_BYTES];
        let mut wire = io::Cursor::new(&mut bytes[..limit]);
        serde_json::to_writer(&mut wire, &probe).ok()?;
        let written = wire.position() as usize;
        let normalized: MemoryItem = serde_json::from_slice(&bytes[..written]).ok()?;
        Cow::Owned(normalized.metadata)
    };
    Some(RememberItem {
        kind: &item.kind,
        content: &item.content,
        metadata,
    })
}

// Serde may scan an entire string for escapes before writing its first
// bytes. Refuse large strings/collections by size before starting the probe.
fn small_remember_metadata(value: &Value, left: &mut usize, depth: u8) -> bool {
    fn charge(left: &mut usize, bytes: usize) -> bool {
        let Some(remaining) = left.checked_sub(bytes) else {
            return false;
        };
        *left = remaining;
        true
    }
    if depth == 0 {
        return false;
    }
    match value {
        Value::String(s) => charge(left, s.len().saturating_add(2)),
        Value::Array(values) => {
            charge(left, values.len().saturating_add(2))
                && values
                    .iter()
                    .all(|item| small_remember_metadata(item, left, depth - 1))
        }
        Value::Object(values) => {
            charge(left, values.len().saturating_mul(5).saturating_add(2))
                && values.iter().all(|(key, item)| {
                    charge(left, key.len()) && small_remember_metadata(item, left, depth - 1)
                })
        }
        Value::Number(_) => charge(left, 1),
        Value::Bool(_) | Value::Null => charge(left, 4),
    }
}

#[test]
fn remember_normalizes_numeric_metadata_and_borrows_large_note_text() {
    let item = MemoryItem::new(
        "préférence\n",
        "Ж\n\t\"🦀".repeat(65_536),
        serde_json::json!({
            "nested": ["line\u{0000}end", 1.2345678901234567, -0.0],
            "entries": {"$serde_json::private::Number": "7"},
        }),
    );
    let wire = serde_json::to_vec(&item).unwrap();
    let normalized: MemoryItem = serde_json::from_slice(&wire).unwrap();
    let target = serde_json::to_vec(&normalized).unwrap();
    for mode in [DirectMetadata::JsonlFlat, DirectMetadata::SqliteNested(4)] {
        let view = remember_item_view(&item, mode).unwrap();
        assert!(matches!(view.metadata, Cow::Owned(_)));
        assert_eq!(view.content.as_ptr(), item.content.as_ptr());
        assert_eq!(view.kind.as_ptr(), item.kind.as_ptr());
        assert_eq!(serde_json::to_vec(&view).unwrap(), target);
    }
}

#[test]
fn remember_only_probes_when_metadata_is_smaller_than_the_note() {
    let make = |body: &str, metadata| MemoryItem::new("note", body, metadata);
    let item = make("short note", serde_json::json!({"confidence": 1.5}));
    assert!(remember_item_view(&item, DirectMetadata::JsonlFlat).is_none());
    let direct = make("short note", serde_json::json!({"source":"manual"}));
    assert!(matches!(
        remember_item_view(&direct, DirectMetadata::JsonlFlat)
            .unwrap()
            .metadata,
        Cow::Borrowed(_)
    ));
    let oversized = make(
        &"long ".repeat(6000),
        serde_json::json!({"number": 2, "large": "тест".repeat(4096)}),
    );
    assert!(!small_remember_metadata(&oversized.metadata, &mut 4096, 16));
    assert!(remember_item_view(&oversized, DirectMetadata::JsonlFlat).is_none());
    let deep = (0..140).fold(Value::Null, |value, _| Value::Array(vec![value]));
    let invalid = make(&"Ж\n".repeat(4096), deep);
    assert!(remember_item_view(&invalid, DirectMetadata::JsonlFlat).is_none());
}
