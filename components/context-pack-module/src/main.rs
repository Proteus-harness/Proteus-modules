fn main() {
    proteus_module_runtime::run_native_context_registry(
        env!("CARGO_PKG_NAME"),
        env!("CARGO_PKG_VERSION"),
        include_str!("../exports.json"),
        |registry, _| Ok(context_pack::register_modules(registry)?),
        |binding| Some(context_pack::config_schema(&binding.module_id)),
        context_pack::build_native,
    );
}
