pub fn run() -> anyhow::Result<()> {
    proteus_module_sdk::run(|binding| {
        if binding.slot == "agent_coordination" {
            return small_batches::load(binding);
        }
        if binding.slot == "session_storage" {
            return crate::test_storage::load(binding);
        }
        Ok(Box::new(
            proteus_module_runtime::ModuleExport::register_with_schema(
                binding,
                crate::registry::configure,
            )?,
        ))
    })
}
