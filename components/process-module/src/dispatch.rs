pub fn run() -> anyhow::Result<()> {
    proteus_module_sdk::run(|binding| {
        Ok(Box::new(proteus_module_runtime::ModuleExport::register(
            binding,
            |modules, binding| {
                crate::registry::register(modules, &binding.slot, &binding.module_id)
            },
            |binding| {
                crate::config_schema::describe(
                    &binding.slot,
                    &binding.module_id,
                    &binding.module_config,
                )
            },
        )?))
    })
}
