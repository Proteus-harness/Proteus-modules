fn main() {
    proteus_module_runtime::registry_main!(
        |registry, _binding| Ok(coding_workflow::register_modules(registry)?),
        |binding| Some(coding_workflow::config_schema(&binding.module_id)),
    );
}
