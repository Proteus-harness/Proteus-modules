use std::collections::{HashMap, hash_map::Entry};

use proteus_contracts::process_module::{
    ContextBuilderModuleObject, ContextProviderModuleObject, ModuleRegistry, PolicyModuleObject,
    ProcessModuleError, ProcessModuleResult, ToolModuleObject, WorkflowModuleObject,
};
use serde_json::Value;

pub struct CollectedModules<'a> {
    pub models: HashMap<String, proteus_contracts::process_module::ModelModuleObject>,
    module_config: &'a Value,
    pub tools: Vec<ToolModuleObject>,
    pub policies: HashMap<String, PolicyModuleObject>,
    pub context_providers: HashMap<String, ContextProviderModuleObject>,
    pub contexts: HashMap<String, ContextBuilderModuleObject>,
    pub hooks: HashMap<String, proteus_contracts::process_module::HookModuleObject>,
    pub workflows: HashMap<String, WorkflowModuleObject>,
}

impl<'a> CollectedModules<'a> {
    pub(crate) fn with_config(module_config: &'a Value) -> Self {
        Self {
            models: HashMap::new(),
            module_config,
            tools: Vec::new(),
            policies: HashMap::new(),
            context_providers: HashMap::new(),
            contexts: HashMap::new(),
            workflows: HashMap::new(),
            hooks: HashMap::new(),
        }
    }
}

fn insert<T>(map: &mut HashMap<String, T>, id: String, value: T) -> ProcessModuleResult<()> {
    if id.trim().is_empty() {
        return Err(ProcessModuleError::new("module id must not be empty"));
    }
    match map.entry(id) {
        Entry::Vacant(entry) => {
            entry.insert(value);
            Ok(())
        }
        Entry::Occupied(entry) => Err(ProcessModuleError::new(format!(
            "duplicate module id: {}",
            entry.key(),
        ))),
    }
}

impl ModuleRegistry for CollectedModules<'_> {
    fn register_model(
        &mut self,
        module_id: String,
        model: proteus_contracts::process_module::ModelModuleObject,
    ) -> ProcessModuleResult<()> {
        insert(&mut self.models, module_id, model)
    }
    fn module_config(&self) -> &Value {
        self.module_config
    }

    fn register_tool(&mut self, tool: ToolModuleObject) -> ProcessModuleResult<()> {
        self.tools.push(tool);
        Ok(())
    }

    fn register_policy(
        &mut self,
        module_id: String,
        policy: PolicyModuleObject,
    ) -> ProcessModuleResult<()> {
        insert(&mut self.policies, module_id, policy)
    }

    fn register_context_provider(
        &mut self,
        provider_id: String,
        provider: ContextProviderModuleObject,
    ) -> ProcessModuleResult<()> {
        insert(&mut self.context_providers, provider_id, provider)
    }

    fn register_context(
        &mut self,
        module_id: String,
        builder: ContextBuilderModuleObject,
    ) -> ProcessModuleResult<()> {
        insert(&mut self.contexts, module_id, builder)
    }

    fn register_hook(
        &mut self,
        module_id: String,
        hook: proteus_contracts::process_module::HookModuleObject,
    ) -> ProcessModuleResult<()> {
        insert(&mut self.hooks, module_id, hook)
    }

    fn register_workflow(
        &mut self,
        module_id: String,
        workflow: WorkflowModuleObject,
    ) -> ProcessModuleResult<()> {
        insert(&mut self.workflows, module_id, workflow)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejected_duplicate_keeps_the_registered_module() {
        let mut modules = HashMap::new();
        insert(&mut modules, "example".into(), 1).unwrap();
        let error = insert(&mut modules, "example".into(), 2).unwrap_err();
        assert_eq!(error.to_string(), "duplicate module id: example");
        assert_eq!(modules["example"], 1);
    }
}
