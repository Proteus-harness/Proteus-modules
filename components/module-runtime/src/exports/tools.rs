use std::collections::HashMap;

use anyhow::{Result, anyhow};
use proteus_contracts::{
    contracts::ProcessToolDefinition, domain::ToolSpec, process_module::ToolModuleObject,
};

/// One immutable catalog per loaded tool export; never shared across bindings.
/// The ordered definitions remain authoritative for list, including duplicates.
/// Core still owns duplicate-name and schema validation before registration.
pub(super) struct ToolCatalog {
    definitions: std::result::Result<Vec<ProcessToolDefinition>, String>,
    first_by_name: HashMap<String, usize>,
}

impl Default for ToolCatalog {
    fn default() -> Self {
        Self::new(&[])
    }
}

impl ToolCatalog {
    pub(super) fn new(tools: &[ToolModuleObject]) -> Self {
        let mut definitions = Ok(Vec::with_capacity(tools.len()));
        let mut first_by_name = HashMap::with_capacity(tools.len());
        for (index, tool) in tools.iter().enumerate() {
            let definition = serde_json::from_str::<ToolSpec>(&tool.spec_json())
                .map(|spec| ProcessToolDefinition {
                    spec,
                    model_visible: tool.model_visible(),
                    user_command: tool.user_command(),
                })
                .map_err(|error| error.to_string());
            match definition {
                Ok(definition) => {
                    // Dispatch still indexes every valid spec, even when
                    // a different spec has made the entire list unavailable.
                    first_by_name
                        .entry(definition.spec.name.clone())
                        .or_insert(index);
                    if let Ok(entries) = &mut definitions {
                        entries.push(definition);
                    }
                }
                Err(error) if definitions.is_ok() => definitions = Err(error),
                Err(_) => {}
            }
        }
        Self {
            definitions,
            first_by_name,
        }
    }

    pub(super) fn definitions(&self) -> Result<&[ProcessToolDefinition]> {
        self.definitions
            .as_deref()
            .map_err(|error| anyhow!(error.clone()))
    }

    pub(super) fn index(&self, name: &str) -> Option<usize> {
        self.first_by_name.get(name).copied()
    }
}

#[cfg(test)]
mod tests;
