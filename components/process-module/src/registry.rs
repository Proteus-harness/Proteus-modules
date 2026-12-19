use anyhow::{Result, bail};
use proteus_contracts::{
    contracts::ProcessComponentExportInitialize,
    domain::ModuleConfigSchema,
    process_module::{ModuleRegistry, ProcessModuleResult},
};

type RegisterFn = fn(&mut dyn ModuleRegistry) -> ProcessModuleResult<()>;

pub(crate) fn configure(
    modules: &mut dyn ModuleRegistry,
    binding: &ProcessComponentExportInitialize,
) -> Result<Option<ModuleConfigSchema>> {
    let slot = binding.slot.as_str();
    let id = binding.module_id.as_str();
    let schema = match (slot, id) {
        ("hook", "codex_compact") => {
            codex_context_preparation::register_modules(modules)?;
            codex_context_preparation::config_schema()
        }
        ("hook", "codex_base_instructions") => {
            codex_context_preparation::register_base_instructions(modules)?;
            ModuleConfigSchema::default()
        }
        ("hook", "working_context") => {
            codex_context_preparation::register_working_context(modules)?;
            codex_context_preparation::working_config_schema()
        }
        ("hook", "tool_selection.dynamic") => {
            tool_selection_hook::register_modules(modules)?;
            tool_selection_hook::config_schema()
        }
        ("hook", _) => {
            hook_pack::register_hook(modules, id)?;
            hook_pack::config_schema(id)
        }
        ("model", _) => {
            model_pack::register_model(modules, id)?;
            model_pack::adapters::config_schema::config_schema(&binding.module_config)
        }
        ("tool", "reference.tools") => {
            for register in [
                file_tools::register_modules as RegisterFn,
                git_tools::register_modules,
                shell_tool::register_modules,
                plan_tool::register_modules,
                rust_lsp::register_modules,
                skill_pack::register_modules,
                policy_pack::register_modules,
            ] {
                register(modules).map_err(anyhow::Error::new)?;
            }
            shell_tool::config_schema()
        }
        ("tool", "shell_tools") => {
            shell_tool::register_modules(modules)?;
            shell_tool::config_schema()
        }
        ("tool", "code_mode") => {
            code_mode::register_modules(modules)?;
            code_mode::config_schema()
        }
        ("tool", "codex_patch") => {
            codex_patch::register_modules(modules)?;
            codex_patch::config_schema()
        }
        ("tool" | "context_provider", "rg_search") => {
            rg_search::register_modules(modules)?;
            if slot == "tool" {
                rg_search::config_schema()
            } else {
                ModuleConfigSchema::default()
            }
        }
        ("tool" | "context_provider", "jsonl_memory") => {
            memory_pack::register_modules(modules)?;
            memory_pack::config_schema()
        }
        ("tool" | "context_provider", "sqlite_memory") => {
            sqlite_memory::register_modules(modules)?;
            sqlite_memory::config_schema()
        }
        ("context", "simple" | "repo_aware" | "codex_context") => {
            context_pack::register_modules(modules)?;
            context_pack::config_schema(id)
        }
        ("policy", "allow_all" | "ask_write" | "codex_policy" | "opencode_policy") => {
            policy_pack::register_modules(modules)?;
            policy_pack::config_schema(id)
        }
        (
            "workflow",
            "coding.single_loop"
            | "coding.codex_loop"
            | "coding.plan_execute_review"
            | "coding.project_check",
        ) => {
            coding_workflow::register_modules(modules)?;
            coding_workflow::config_schema(id)
        }
        _ => {
            // These exports intentionally advertise an empty schema.
            let register: RegisterFn = match (slot, id) {
                ("tool", "web_fetch") => web_fetch::register_modules,
                ("tool", "file_tools") => file_tools::register_modules,
                ("tool", "git_tools") => git_tools::register_modules,
                ("tool", "plan_tool") => plan_tool::register_modules,
                ("tool", "rust_lsp") => rust_lsp::register_modules,
                ("tool", "skill_tool") | ("context_provider", "skills") => {
                    skill_pack::register_modules
                }
                ("tool", "policy_tools") => policy_pack::register_modules,
                ("tool", "direct_patch") => direct_patch::register_modules,
                _ => bail!("reference module has no {slot} module {id:?}"),
            };
            register(modules).map_err(anyhow::Error::new)?;
            ModuleConfigSchema::default()
        }
    };
    Ok(Some(schema))
}
