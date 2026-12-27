fn main() {
    proteus_module_runtime::registry_main!(
        |registry, binding| Ok(hook_pack::register_hook(registry, &binding.module_id)?),
        |binding| Some(hook_pack::config_schema(&binding.module_id)),
    );
}
