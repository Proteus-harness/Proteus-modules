//! Shared process exports for JSONL and SQLite memory; no storage dependency.
mod provider;
mod tools;

use std::sync::Arc;

use proteus_contracts::{
    domain::{MemoryItem, MemoryQuery},
    process_module::{ModuleRegistry, ProcessModuleResult},
};

pub trait MemoryStore: Send + Sync + 'static {
    fn remember(&self, item: &MemoryItem) -> ProcessModuleResult<()>;
    fn recall(&self, query: &MemoryQuery) -> ProcessModuleResult<Vec<MemoryItem>>;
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
