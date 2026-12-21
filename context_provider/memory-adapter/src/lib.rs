//! Shared process exports for JSONL and SQLite memory; no storage dependency.
mod provider;
mod tools;

use std::sync::Arc;

use proteus_contracts::{
    domain::{MemoryItem, MemoryQuery},
    process_module::{ModuleRegistry, ProcessModuleResult},
};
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
