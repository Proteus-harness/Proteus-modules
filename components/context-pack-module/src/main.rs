fn main() {
    proteus_module_runtime::registry_main!(
        |registry, _binding| Ok(context_pack::register_modules(registry)?),
        |binding| Some(context_pack::config_schema(&binding.module_id)),
    );
}
