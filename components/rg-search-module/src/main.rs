fn main() {
    proteus_module_runtime::main(
        env!("CARGO_PKG_NAME"),
        env!("CARGO_PKG_VERSION"),
        include_str!("../exports.json"),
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
