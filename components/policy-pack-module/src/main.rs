fn main() {
    proteus_module_runtime::registry_main!(
        |registry, _binding| Ok(policy_pack::register_modules(registry)?),
        |binding| {
            Some(if binding.slot == "policy" {
                policy_pack::config_schema(&binding.module_id)
            } else {
                Default::default()
            })
        },
    );
}
