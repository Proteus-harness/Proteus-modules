//! Owner-configured instructions and tool output budgeting contributions.
mod config_schema;
pub use config_schema::config_schema;
use proteus_contracts::{
    contracts::{HookEvent, HookInput, HookResponse},
    model_standard::{InstructionBlock, InstructionKind},
    process_module::{
        HookModule, HookModuleHost, ModuleRegistry, ProcessModuleError, ProcessModuleResult,
    },
};
use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct InstructionsConfig {
    text: String,
    placement: Placement,
}
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Placement {
    Prepend,
    Append,
}
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct BudgetConfig {
    max_bytes: usize,
    head_bytes: usize,
}
struct Instructions(InstructionsConfig);
struct OutputBudget(BudgetConfig);
fn error(error: impl std::fmt::Display) -> ProcessModuleError {
    ProcessModuleError::new(error.to_string())
}
// Once the strict decoder owns the fields, release the wire buffer before
// applying the contribution or serializing a second copy of its messages.
fn decode_hook_input(input_json: String) -> ProcessModuleResult<HookInput> {
    serde_json::from_str(&input_json).map_err(error)
}

impl HookModule for Instructions {
    fn needs_conversation(&self) -> bool {
        false
    }

    fn invoke_json(
        &self,
        input_json: String,
        host: &mut dyn HookModuleHost,
    ) -> ProcessModuleResult<String> {
        let input = decode_hook_input(input_json)?;
        serde_json::to_string(&self.invoke(&input, host)?).map_err(error)
    }

    fn invoke(
        &self,
        input: &HookInput,
        _host: &mut dyn HookModuleHost,
    ) -> ProcessModuleResult<HookResponse> {
        Ok(match &input.event {
            HookEvent::BeforeModel { request, .. } => {
                let mut instructions = request.instructions.clone();
                let block = InstructionBlock::new(InstructionKind::Developer, &self.0.text, 128);
                match self.0.placement {
                    Placement::Prepend => instructions.insert(0, block),
                    Placement::Append => instructions.push(block),
                }
                HookResponse::ModelInstructions { instructions }
            }
            _ => HookResponse::Continue,
        })
    }
}
impl OutputBudget {
    fn apply(&self, event: &HookEvent) -> HookResponse {
        match event {
            HookEvent::AfterTool { result, .. } if result.output.len() > self.0.max_bytes => {
                let text = &result.output;
                let head = text.floor_char_boundary(self.0.head_bytes);
                let tail =
                    text.ceil_char_boundary(text.len() - (self.0.max_bytes - self.0.head_bytes));
                HookResponse::ToolOutput {
                    output: [&text[..head], &text[tail..]].concat(),
                }
            }
            _ => HookResponse::Continue,
        }
    }
}

// A direct Rust caller may supply paths or nested values that the wire decoder
// rejects. Skip the old round trip only for unambiguously encodable input.
fn plain_tool_input(input: &HookInput) -> bool {
    use serde_json::Value;

    fn flat(value: &Value) -> bool {
        let scalar =
            |v: &Value| v.is_null() || v.is_boolean() || v.is_string() || v.is_u64() || v.is_i64();
        match value {
            // Reserved serde keys can reinterpret even flat JSON.
            Value::Object(fields) => fields
                .iter()
                .all(|(key, v)| !key.starts_with('$') && scalar(v)),
            _ => scalar(value),
        }
    }

    let HookEvent::AfterTool { call, result } = &input.event else {
        return false;
    };
    input.conversation.is_none()
        && input.cwd.to_str().is_some()
        && result.content.is_empty()
        && flat(&call.args)
        && flat(&result.metadata)
}

impl HookModule for OutputBudget {
    fn needs_conversation(&self) -> bool {
        false
    }

    fn invoke_json(
        &self,
        input_json: String,
        _host: &mut dyn HookModuleHost,
    ) -> ProcessModuleResult<String> {
        let result = self.apply(&decode_hook_input(input_json)?.event);
        serde_json::to_string(&result).map_err(error)
    }

    fn invoke(
        &self,
        input: &HookInput,
        _host: &mut dyn HookModuleHost,
    ) -> ProcessModuleResult<HookResponse> {
        if plain_tool_input(input) {
            return Ok(self.apply(&input.event));
        }
        let checked = decode_hook_input(serde_json::to_string(input).map_err(error)?)?;
        Ok(self.apply(&checked.event))
    }
}

// A catalog install declares both exports before the user enables or
// configures either. Allow schema discovery without inventing instructions
// or a budget. A call still requires a configured hook.
struct Unconfigured(String);

impl HookModule for Unconfigured {
    fn needs_conversation(&self) -> bool {
        false
    }

    fn invoke_json(
        &self,
        _input_json: String,
        _host: &mut dyn HookModuleHost,
    ) -> ProcessModuleResult<String> {
        Err(error(format!(
            "{}: заполните обязательные поля хука перед запуском",
            self.0
        )))
    }
}

fn load_hook(
    module_id: &str,
    config: &serde_json::Value,
) -> ProcessModuleResult<Box<dyn HookModule>> {
    let hook: Box<dyn HookModule> = match module_id {
        "hook.instructions" | "hook.output_budget"
            if config.as_object().is_some_and(|map| map.is_empty()) =>
        {
            Box::new(Unconfigured(module_id.to_owned()))
        }
        "hook.instructions" => {
            let config = InstructionsConfig::deserialize(config).map_err(error)?;
            if config.text.trim().is_empty() {
                return Err(error("hook.instructions text must not be blank"));
            }
            Box::new(Instructions(config))
        }
        "hook.output_budget" => {
            let config = BudgetConfig::deserialize(config).map_err(error)?;
            if config.max_bytes == 0 || config.head_bytes > config.max_bytes {
                return Err(error(
                    "hook.output_budget requires max_bytes > 0 and head_bytes <= max_bytes",
                ));
            }
            Box::new(OutputBudget(config))
        }
        _ => return Err(error(format!("unknown hook module {module_id}"))),
    };
    Ok(hook)
}

pub fn register_hook(
    registry: &mut dyn ModuleRegistry,
    module_id: &str,
) -> ProcessModuleResult<()> {
    let hook = load_hook(module_id, registry.module_config())?;
    registry.register_hook(module_id.to_owned(), hook)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proteus_contracts::{
        contracts::ExecutionAttribution,
        domain::{ToolCall, ToolResult, new_call_id, new_execution_id},
    };
    struct NoHost;
    impl HookModuleHost for NoHost {
        fn is_cancelled(&self) -> ProcessModuleResult<bool> {
            Ok(false)
        }
    }
    #[test]
    fn new_catalog_install_exposes_schemas_without_enabling_empty_hooks() {
        for id in ["hook.instructions", "hook.output_budget"] {
            let hook = load_hook(id, &serde_json::json!({})).unwrap();
            assert!(!hook.needs_conversation());
            let error = hook.invoke_json("{}".to_owned(), &mut NoHost).unwrap_err();
            assert!(error.to_string().contains(id));
            assert!(config_schema(id).fields.iter().all(|field| field.required));
        }
        assert!(load_hook("unknown", &serde_json::json!({})).is_err());
        assert!(
            load_hook(
                "hook.instructions",
                &serde_json::json!({"text":" ", "placement":"append"})
            )
            .is_err()
        );
        assert!(
            load_hook(
                "hook.output_budget",
                &serde_json::json!({"max_bytes":2,"head_bytes":3})
            )
            .is_err()
        );
        assert!(load_hook("hook.output_budget", &serde_json::json!({"head_bytes":1})).is_err());
    }
    #[test]
    fn budget_preserves_utf8_and_strict_byte_limit() {
        let id = new_call_id();
        let input = HookInput {
            conversation: None,
            event: HookEvent::AfterTool {
                call: ToolCall::new(id.clone(), "read", serde_json::json!({})),
                result: ToolResult::ok(id, "абвгдеёж"),
            },
            attribution: ExecutionAttribution::detached(new_execution_id()),
            cwd: "/tmp".into(),
        };
        for (max_bytes, head_bytes, expected) in [
            (7, 3, Some("аёж")),
            (7, 0, Some("еёж")),
            (7, 7, Some("абв")),
            (1, 0, Some("")),
            (16, 8, None),
        ] {
            let budget = OutputBudget(BudgetConfig {
                max_bytes,
                head_bytes,
            });
            assert!(!budget.needs_conversation());
            let wire = budget
                .invoke_json(serde_json::to_string(&input).unwrap(), &mut NoHost)
                .unwrap();
            let response = budget.invoke(&input, &mut NoHost).unwrap();
            assert_eq!(wire, serde_json::to_string(&response).unwrap());
            match response {
                HookResponse::ToolOutput { output } => {
                    assert_eq!(Some(output.as_str()), expected);
                    assert!(output.len() <= max_bytes);
                }
                HookResponse::Continue => assert_eq!(expected, None),
                _ => panic!("unexpected budget hook response"),
            }
        }
    }
    #[cfg(unix)]
    #[test]
    fn budget_preserves_unencodable_input_error() {
        use std::{ffi::OsString, os::unix::ffi::OsStringExt};
        let id = new_call_id();
        let input = HookInput {
            event: HookEvent::AfterTool {
                call: ToolCall::new(id.clone(), "read", serde_json::json!({})),
                result: ToolResult::ok(id, "stuff"),
            },
            attribution: ExecutionAttribution::detached(new_execution_id()),
            cwd: OsString::from_vec(vec![0xff]).into(),
            conversation: None,
        };
        let budget = OutputBudget(BudgetConfig {
            max_bytes: 1,
            head_bytes: 1,
        });
        assert_eq!(
            budget.invoke(&input, &mut NoHost).unwrap_err().to_string(),
            error(serde_json::to_string(&input).unwrap_err()).to_string(),
        );
    }

    #[test]
    fn config_rejects_unknown_fields_and_missing_required_values() {
        assert!(
            serde_json::from_value::<InstructionsConfig>(
                serde_json::json!({"text":"x","placement":"append","extra":true})
            )
            .is_err()
        );
        assert!(
            serde_json::from_value::<BudgetConfig>(serde_json::json!({"max_bytes":5})).is_err()
        );
    }
}
