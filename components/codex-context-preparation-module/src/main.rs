fn main() {
    proteus_module_runtime::main(
        env!("CARGO_PKG_NAME"),
        env!("CARGO_PKG_VERSION"),
        include_str!("../exports.json"),
        |registry, binding| {
            match binding.module_id.as_str() {
                "codex_base_instructions" => {
                    codex_context_preparation::register_base_instructions(registry)
                }
                "working_context" => codex_context_preparation::register_working_context(registry),
                _ => codex_context_preparation::register_modules(registry),
            }?;
            Ok(())
        },
        |binding| {
            Some(if binding.module_id == "codex_compact" {
                codex_context_preparation::config_schema()
            } else {
                Default::default()
            })
        },
    );
}
