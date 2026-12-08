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
impl HookModule for OutputBudget {
    fn invoke_json(
        &self,
        input_json: String,
        _host: &mut dyn HookModuleHost,
    ) -> ProcessModuleResult<String> {
        let input = decode_hook_input(input_json)?;
        let result = match input.event {
            HookEvent::AfterTool { result, .. } if result.output.len() > self.0.max_bytes => {
                let mut text = result.output;
                let mut head = self.0.head_bytes;
                while !text.is_char_boundary(head) {
                    head -= 1;
                }
                let mut tail = text.len() - (self.0.max_bytes - self.0.head_bytes);
                while !text.is_char_boundary(tail) {
                    tail += 1;
                }
                text.replace_range(head..tail, "");
                text.shrink_to_fit();
                HookResponse::ToolOutput { output: text }
            }
            _ => HookResponse::Continue,
        };
        serde_json::to_string(&result).map_err(error)
    }
}
pub fn register_hook(
    registry: &mut dyn ModuleRegistry,
    module_id: &str,
) -> ProcessModuleResult<()> {
    let hook: Box<dyn HookModule> = match module_id {
        "hook.instructions" => {
            let config =
                InstructionsConfig::deserialize(registry.module_config()).map_err(error)?;
            if config.text.trim().is_empty() {
                return Err(error("hook.instructions text must not be blank"));
            }
            Box::new(Instructions(config))
        }
        "hook.output_budget" => {
            let config = BudgetConfig::deserialize(registry.module_config()).map_err(error)?;
            if config.max_bytes == 0 || config.head_bytes > config.max_bytes {
                return Err(error(
                    "hook.output_budget requires max_bytes > 0 and head_bytes <= max_bytes",
                ));
            }
            Box::new(OutputBudget(config))
        }
        _ => return Err(error(format!("unknown hook module {module_id}"))),
    };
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
            let response = OutputBudget(BudgetConfig {
                max_bytes,
                head_bytes,
            })
            .invoke_json(serde_json::to_string(&input).unwrap(), &mut NoHost)
            .unwrap();
            match serde_json::from_str(&response).unwrap() {
                HookResponse::ToolOutput { output } => {
                    assert_eq!(Some(output.as_str()), expected);
                    assert!(output.len() <= max_bytes);
                }
                HookResponse::Continue => assert_eq!(expected, None),
                _ => panic!("unexpected budget hook response"),
            }
        }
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
