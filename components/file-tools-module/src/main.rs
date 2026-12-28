fn main() {
    const EXPORTS: &str = include_str!("../exports.json");
    proteus_module_runtime::run_registry_with::<{ proteus_module_runtime::package_slots(EXPORTS) }>(
        env!("CARGO_PKG_NAME"),
        env!("CARGO_PKG_VERSION"),
        EXPORTS,
        |registry, _| Ok(file_tools::register_modules(registry)?),
        |_| Some(Default::default()),
        |module| module.with_native_tool(file_tools::native_invoke),
    );
}
