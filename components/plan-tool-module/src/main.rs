use anyhow::{Result, bail};
use proteus_module_runtime::contracts::contracts::{
    PROCESS_TOOL_INVOKE_METHOD, PROCESS_TOOL_LIST_METHOD, PROCESS_TOOL_TERMINAL_METHOD,
    ProcessComponentExportInitialize, ProcessComponentExportManifest, ProcessModuleResponse,
    ProcessToolDefinition, ProcessToolInvokeInput, ProcessToolInvokeResponse,
    ProcessToolTerminalInput,
};
use proteus_module_sdk::{Export, hosts::HostBridge};
use serde_json::Value;

struct PlanExport {
    binding: ProcessComponentExportInitialize,
    definition: ProcessToolDefinition,
}

impl Export for PlanExport {
    fn manifest(&self) -> ProcessComponentExportManifest {
        ProcessComponentExportManifest {
            slot: self.binding.slot.clone(),
            module_id: self.binding.module_id.clone(),
            contract_version: self.binding.contract_version.clone(),
            composition: self.binding.composition,
            module_features: Vec::new(),
            config_schema: Some(Default::default()),
        }
    }

    fn invoke(&self, method: &str, params: Value, _host: &HostBridge) -> Result<Value> {
        match method {
            PROCESS_TOOL_LIST_METHOD => {
                if !params.is_null() {
                    bail!("tool list params must be null");
                }
                Ok(serde_json::to_value(ProcessModuleResponse::new(
                    std::slice::from_ref(&self.definition),
                ))?)
            }
            PROCESS_TOOL_TERMINAL_METHOD => {
                let _: ProcessToolTerminalInput = serde_json::from_value(params)?;
                bail!("tool export has no terminal provider");
            }
            PROCESS_TOOL_INVOKE_METHOD => {
                let input: ProcessToolInvokeInput = serde_json::from_value(params)?;
                if input.call.name != self.definition.spec.name {
                    bail!("tool module does not provide {}", input.call.name);
                }
                // Core normalizes raw_arguments before dispatch. The direct v7
                // export still consumes args and echoes the typed CallId.
                let result = plan_tool::evaluate_plan(input.call.id, input.call.args);
                Ok(serde_json::to_value(ProcessToolInvokeResponse::new(
                    result,
                ))?)
            }
            _ => bail!("method {method:?} is not allowed for slot tool"),
        }
    }
}

fn main() {
    proteus_module_runtime::main_with_export(
        env!("CARGO_PKG_NAME"),
        env!("CARGO_PKG_VERSION"),
        include_str!("../exports.json"),
        |binding| {
            Ok(Box::new(PlanExport {
                binding,
                definition: plan_tool::definition(),
            }))
        },
    );
}
