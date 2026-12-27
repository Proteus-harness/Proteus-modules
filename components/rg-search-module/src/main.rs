fn main() {
    proteus_module_runtime::registry_main!(
        |registry, _binding| Ok(rg_search::register_modules(registry)?),
        |binding| {
            Some(if binding.slot == "tool" {
                rg_search::config_schema()
            } else {
                Default::default()
            })
        },
    );
}
