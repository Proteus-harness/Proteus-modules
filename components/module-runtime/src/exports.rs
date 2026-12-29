use std::sync::Mutex;

use anyhow::{Result, anyhow, bail, ensure};
use proteus_contracts::{
    contracts::{
        HOOK_CONTEXT_PREPARATION_DIAGNOSTICS_FEATURE, HookEvent, HookInput,
        PROCESS_POLICY_EVALUATE_METHOD, PROCESS_POLICY_VISIBILITY_METHOD,
        PROCESS_TOOL_INVOKE_METHOD, PROCESS_TOOL_LIST_METHOD, PROCESS_TOOL_TERMINAL_METHOD,
        ProcessComponentExportInitialize, ProcessComponentExportManifest, ProcessContextInput,
        ProcessModelOutput, ProcessModelTerminal, ProcessModuleResponse,
        ProcessPolicyEvaluateInput, ProcessPolicyResponse, ProcessPolicyVisibilityInput,
        ProcessToolInvokeInput, ProcessToolTerminalInput, ProcessWorkflowInput,
        ProcessWorkflowResponse, TOOL_TERMINAL_FEATURE, WorkflowOutput,
    },
    domain::{ContextBundle, ModuleConfigSchema, ToolResult},
    process_module::{
        ContextBuilderModule, ContextBuilderModuleInput, ContextBuilderModuleObject,
        ContextProviderModule, ContextProviderModuleObject, HookModule, HookModuleObject,
        ModelModule, ModelModuleObject, ModuleRegistry, PolicyModule,
        PolicyModuleInvocationContext, PolicyModuleObject, PolicyModuleVisibilityContext,
        ToolModuleInvocationContext, ToolModuleObject, WorkflowModule, WorkflowModuleInput,
        WorkflowModuleObject,
    },
    standard_process_authority::process_contract_authority,
};
use proteus_module_sdk::hosts::{
    ContextHostBridge, HookHostBridge, HostBridge, ModelHostBridge, ToolHostBridge,
    WorkflowHostBridge,
};
use serde_json::Value;

use crate::{NativeContextBuild, NativeToolInvoke, registry::CollectedModules, slots};

mod context_chunks_wire;
mod history_runs;
mod ref_pages;
mod tools;
mod workflow_tail;
mod workflow_wire;
use tools::ToolCatalog;

#[cfg(all(test, unix))]
mod input_estimate_tests;

#[cfg(all(test, unix))]
mod hook_diagnostics_tests;

#[cfg(all(test, unix))]
mod tool_input_tests;

// The optional wire feature also works with the existing hook SDK pin.
use proteus_contracts::contracts::{
    HOOK_MODEL_INSTRUCTIONS_FEATURE, HOOK_NO_CONVERSATION_FEATURE, HookResponse,
};

const HOOK_SHARED_CONTEXT_MESSAGES_FEATURE: &str = "hook_shared_context_messages_v1";

/// Registration validates the package, then a bound export owns only its
/// selected implementation. Missing registrations still fail on invocation.
enum BoundExport {
    Hook(Option<HookModuleObject>),
    Model(Option<ModelModuleObject>),
    Tool {
        tools: Vec<ToolModuleObject>,
        catalog: ToolCatalog,
        native: Option<NativeToolInvoke>,
    },
    Policy(Option<PolicyModuleObject>),
    Context {
        legacy: Option<ContextBuilderModuleObject>,
        native: Option<NativeContextBuild>,
    },
    ContextProvider(Option<ContextProviderModuleObject>),
    Workflow(Option<WorkflowModuleObject>),
    Unsupported,
}

pub struct ModuleExport {
    module: BoundModule,
    config_schema: Option<ModuleConfigSchema>,
}

struct BoundModule {
    binding: ProcessComponentExportInitialize,
    selected: BoundExport,
    history: history_runs::HookHistory,
}

/// Only the stock SDK runner owns this adapter and asks for its manifest
/// once, before serving invocations. The schema is not invocation state.
pub(super) struct StockExport<const SLOTS: u8> {
    module: BoundModule,
    startup_schema: Mutex<Option<ModuleConfigSchema>>,
}

impl ModuleExport {
    /// Registration and schema generation borrow configuration from the binding.
    /// Only slots that receive the raw config on invocation retain it here.
    pub fn register(
        binding: ProcessComponentExportInitialize,
        register: impl FnOnce(&mut dyn ModuleRegistry, &ProcessComponentExportInitialize) -> Result<()>,
        schema: impl FnOnce(
            &ProcessComponentExportInitialize,
        ) -> Option<proteus_contracts::domain::ModuleConfigSchema>,
    ) -> Result<Self> {
        Self::register_with_schema(binding, |modules, binding| {
            register(modules, binding)?;
            Ok(schema(binding))
        })
    }

    /// Let an aggregate select registration and schema from the same route.
    /// The route owns registration order and must finish before the manifest is sent.
    pub fn register_with_schema(
        mut binding: ProcessComponentExportInitialize,
        configure: impl FnOnce(
            &mut dyn ModuleRegistry,
            &ProcessComponentExportInitialize,
        ) -> Result<Option<proteus_contracts::domain::ModuleConfigSchema>>,
    ) -> Result<Self> {
        let mut modules = CollectedModules::with_config(&binding.module_config);
        let config_schema = configure(&mut modules, &binding)?;

        let id = &binding.module_id;
        let selected = match slots::bit(binding.slot.as_bytes()) {
            slots::HOOK => BoundExport::Hook(modules.hooks.remove(id)),
            slots::MODEL => BoundExport::Model(modules.models.remove(id)),
            slots::TOOL => {
                let tools = std::mem::take(&mut modules.tools);
                let catalog = ToolCatalog::new(&tools);
                BoundExport::Tool {
                    tools,
                    catalog,
                    native: None,
                }
            }
            slots::POLICY => BoundExport::Policy(modules.policies.remove(id)),
            slots::CONTEXT => BoundExport::Context {
                legacy: modules.contexts.remove(id),
                native: None,
            },
            slots::CONTEXT_PROVIDER => {
                BoundExport::ContextProvider(modules.context_providers.remove(id))
            }
            slots::WORKFLOW => BoundExport::Workflow(modules.workflows.remove(id)),
            _ => BoundExport::Unsupported,
        };
        drop(modules);
        if matches!(
            &selected,
            BoundExport::Hook(_) | BoundExport::Model(_) | BoundExport::ContextProvider(_)
        ) {
            binding.module_config = Value::Null;
        }
        Ok(Self {
            module: BoundModule {
                binding,
                selected,
                history: Default::default(),
            },
            config_schema,
        })
    }

    pub(super) fn with_native_context(mut self, build: NativeContextBuild) -> Self {
        if let BoundExport::Context { native, .. } = &mut self.module.selected {
            *native = Some(build);
        }
        self
    }

    #[doc(hidden)]
    pub fn with_native_tool(mut self, invoke: NativeToolInvoke) -> Self {
        if let BoundExport::Tool { native, .. } = &mut self.module.selected {
            *native = Some(invoke);
        }
        self
    }

    pub(super) fn into_stock<const SLOTS: u8>(self) -> StockExport<SLOTS> {
        StockExport {
            module: self.module,
            startup_schema: Mutex::new(self.config_schema),
        }
    }
}

impl BoundModule {
    fn manifest(
        &self,
        config_schema: impl FnOnce() -> Option<ModuleConfigSchema>,
    ) -> ProcessComponentExportManifest {
        let authority =
            process_contract_authority(&self.binding.slot, &self.binding.contract_version)
                .expect("validated process authority");
        ProcessComponentExportManifest {
            slot: self.binding.slot.clone(),
            module_id: self.binding.module_id.clone(),
            contract_version: self.binding.contract_version.clone(),
            composition: authority.composition,
            module_features: self
                .binding
                .host_features
                .iter()
                .filter(|feature| {
                    (self.binding.slot == "workflow"
                        && (feature.as_str() == workflow_tail::FEATURE
                            || (feature.as_str() == workflow_tail::APPEND
                                && workflow_tail::append(&self.binding.host_features))))
                        || matches!(&self.selected, BoundExport::Workflow(Some(workflow))
                            if (feature.as_str() == proteus_contracts::standard_process_authority::WORKFLOW_HISTORY_REFS
                                || (matches!(feature.as_str(), history_runs::FEATURE | ref_pages::WORKFLOW) && self.workflow_runs())) && workflow.supports_history_refs())
                        || matches!(&self.selected, BoundExport::Hook(Some(hook))
                            if (feature.as_str() == proteus_contracts::contracts::HOOK_INDEXED_HISTORY_FEATURE
                                || (matches!(feature.as_str(), history_runs::FEATURE | history_runs::COMPACT_REFS | ref_pages::HOOK) && self.hook_runs())) && hook.indexes_history())
                        || (self.binding.slot == "hook"
                        && matches!(
                            feature.as_str(),
                            HOOK_CONTEXT_PREPARATION_DIAGNOSTICS_FEATURE
                                | HOOK_SHARED_CONTEXT_MESSAGES_FEATURE
                                | HOOK_MODEL_INSTRUCTIONS_FEATURE
                        ))
                        || matches!(&self.selected, BoundExport::Hook(Some(hook))
                            if feature.as_str() == HOOK_NO_CONVERSATION_FEATURE && !hook.needs_conversation())
                        || matches!(&self.selected, BoundExport::Hook(Some(hook))
                            if feature.as_str() == proteus_contracts::contracts::HOOK_REQUEST_PROJECTION_FEATURE && hook.projects_model_context())
                        || matches!(&self.selected, BoundExport::Policy(Some(_))
                            if feature.as_str() == proteus_contracts::contracts::POLICY_VISIBILITY_BATCH_FEATURE)
                        || matches!(&self.selected, BoundExport::Tool { tools, .. }
                            if feature.as_str() == TOOL_TERMINAL_FEATURE
                                && tools.iter().any(|tool| tool.supports_terminal_control()))
                        || matches!(&self.selected, BoundExport::Model(model)
                            if matches!(
                                feature.as_str(),
                                proteus_contracts::contracts::MODEL_CATALOG_FEATURE
                                    | proteus_contracts::contracts::MODEL_QUOTA_FEATURE
                                    | proteus_contracts::contracts::MODEL_SESSION_OPTIONS_FEATURE
                            ) || (feature.as_str()
                                == proteus_contracts::contracts::MODEL_INPUT_ESTIMATE_FEATURE
                                && model.as_ref().is_some_and(|model| model.supports_input_estimate())))
                })
                .cloned()
                .collect(),
            config_schema: config_schema(),
        }
    }

    fn dispatch<const SLOTS: u8>(
        &self,
        method: &str,
        params: Value,
        bridge: &HostBridge,
    ) -> Result<Value> {
        let authority =
            process_contract_authority(&self.binding.slot, &self.binding.contract_version)
                .expect("validated process authority");
        if !authority.allows_module_method(method) {
            bail!(
                "method {method:?} is not allowed for slot {}",
                self.binding.slot
            );
        }
        match &self.selected {
            BoundExport::Hook(hook) if SLOTS & slots::HOOK != 0 => {
                self.hook(hook.as_deref(), params, bridge)
            }
            BoundExport::Model(model) if SLOTS & slots::MODEL != 0 => {
                self.model(model.as_deref(), method, params, bridge)
            }
            BoundExport::Tool {
                tools,
                catalog,
                native,
            } if SLOTS & slots::TOOL != 0 => {
                self.tool(tools, catalog, *native, method, params, bridge)
            }
            BoundExport::Policy(policy) if SLOTS & slots::POLICY != 0 => {
                self.policy(policy.as_deref(), method, params, bridge)
            }
            BoundExport::Context { legacy, native } if SLOTS & slots::CONTEXT != 0 => {
                self.context(legacy.as_deref(), *native, params, bridge)
            }
            BoundExport::ContextProvider(provider) if SLOTS & slots::CONTEXT_PROVIDER != 0 => {
                self.context_provider(provider.as_deref(), method, params, bridge)
            }
            BoundExport::Workflow(workflow) if SLOTS & slots::WORKFLOW != 0 => {
                self.workflow(workflow.as_deref(), params, bridge)
            }
            _ => bail!(
                "reference-module does not dispatch slot {:?}",
                self.binding.slot
            ),
        }
    }

    fn hook(
        &self,
        hook: Option<&dyn HookModule>,
        params: Value,
        bridge: &HostBridge,
    ) -> Result<Value> {
        let hook = hook.ok_or_else(|| anyhow!("hook module missing"))?;
        if params.get("select_history").is_some() || params.get("prime_history").is_some() {
            ensure!(
                hook.indexes_history()
                    && self
                        .binding
                        .host_features
                        .iter()
                        .any(|f| f == proteus_contracts::contracts::HOOK_INDEXED_HISTORY_FEATURE),
                "indexed history was not negotiated"
            );
            if params.get("prime_history").is_some() {
                let request: proteus_contracts::contracts::HistoryIndexRequest = decode(params)?;
                return encode(hook.prime_history(&request.prime_history)?);
            }
            let request: proteus_contracts::contracts::HistorySelectionRequest = decode(params)?;
            return encode(hook.select_history(&request.select_history)?);
        }
        for (field, feature) in [
            ("compact_refs", history_runs::COMPACT_REFS),
            ("ref_pages", ref_pages::HOOK),
        ] {
            if params.get(field).is_some() {
                ensure!(
                    hook.indexes_history()
                        && self.hook_runs()
                        && self.binding.host_features.iter().any(|f| f == feature),
                    "{feature} was not negotiated"
                );
            }
        }
        let mut input = decode_hook_input(
            params,
            self.binding
                .host_features
                .iter()
                .any(|feature| feature == HOOK_SHARED_CONTEXT_MESSAGES_FEATURE),
        )?;
        if hook.indexes_history() && self.hook_runs() && !self.history.restore(&mut input)? {
            // The process restarted or a concurrent execution replaced the slot.
            // No handler has run, so the normal read-only retry is still safe.
            return encode(proteus_contracts::contracts::ProcessHookResponse {
                result: HookResponse::RequireHistory,
            });
        }
        let response = hook.invoke(&input, &mut HookHostBridge(bridge.clone()))?;
        if matches!(response, HookResponse::RequireHistory) {
            ensure!(
                hook.indexes_history()
                    && self
                        .binding
                        .host_features
                        .iter()
                        .any(|f| f == proteus_contracts::contracts::HOOK_INDEXED_HISTORY_FEATURE),
                "unnegotiated history retry"
            );
            return encode(proteus_contracts::contracts::ProcessHookResponse { result: response });
        }
        encode(finish_hook_response(
            input,
            response,
            &self.binding.host_features,
        )?)
    }

    fn tool(
        &self,
        tools: &[ToolModuleObject],
        catalog: &ToolCatalog,
        native: Option<NativeToolInvoke>,
        method: &str,
        params: Value,
        bridge: &HostBridge,
    ) -> Result<Value> {
        match method {
            PROCESS_TOOL_LIST_METHOD => {
                if !params.is_null() {
                    bail!("tool list params must be null");
                }
                encode(ProcessModuleResponse::new(catalog.definitions()?))
            }
            PROCESS_TOOL_TERMINAL_METHOD => {
                let input: ProcessToolTerminalInput = decode(params)?;
                let mut providers = tools.iter().filter(|tool| tool.supports_terminal_control());
                let tool = providers
                    .next()
                    .ok_or_else(|| anyhow!("tool export has no terminal provider"))?;
                if providers.next().is_some() {
                    bail!("tool export has multiple terminal providers");
                }
                let mut context = input.context;
                context.config = self.binding.module_config.clone();
                encode(tool.terminal_control(input.request, context)?)
            }
            PROCESS_TOOL_INVOKE_METHOD => {
                let input: ProcessToolInvokeInput = decode(params)?;
                let index = catalog
                    .index(&input.call.name)
                    .ok_or_else(|| anyhow!("tool module does not provide {}", input.call.name))?;
                let tool = &tools[index];
                if let Some(output) = native.and_then(|invoke| invoke(&input)) {
                    return finish_legacy_json::<ToolResult>(output?);
                }
                let call_json = serde_json::to_string(&input.call)?;
                // Legacy tools own their JSON arguments and may decode them
                // into a large write/edit payload. Do not keep our typed
                // copy (including provider arguments) through that work.
                drop(input.call);
                let context_json = serde_json::to_string(&ToolModuleInvocationContext {
                    cwd: input.cwd,
                    attribution: input.attribution,
                    skills: input.skills,
                    config: self.binding.module_config.clone(),
                })?;
                let terminal_publish = tool.supports_terminal_control()
                    && self
                        .binding
                        .host_features
                        .iter()
                        .any(|feature| feature == TOOL_TERMINAL_FEATURE);
                let mut host = ToolHostBridge(bridge.clone(), terminal_publish);
                let output = tool.invoke_json(call_json, context_json, &mut host)?;
                finish_legacy_json::<ToolResult>(output)
            }
            _ => unreachable!(),
        }
    }

    fn model(
        &self,
        model: Option<&dyn ModelModule>,
        method: &str,
        params: Value,
        bridge: &HostBridge,
    ) -> Result<Value> {
        use proteus_contracts::contracts::{
            PROCESS_MODEL_CATALOG_METHOD, PROCESS_MODEL_DESCRIBE_METHOD,
            PROCESS_MODEL_ESTIMATE_METHOD, PROCESS_MODEL_QUOTA_METHOD, PROCESS_MODEL_STREAM_METHOD,
        };
        let model = model.ok_or_else(|| anyhow!("model module was not registered"))?;
        match method {
            PROCESS_MODEL_ESTIMATE_METHOD => {
                if !model.supports_input_estimate()
                    || !self.binding.host_features.iter().any(|feature| {
                        feature == proteus_contracts::contracts::MODEL_INPUT_ESTIMATE_FEATURE
                    })
                {
                    bail!("model input estimate feature was not negotiated");
                }
                let input: proteus_contracts::contracts::ModelInputEstimateRequest =
                    decode(params)?;
                let validation = input.validation_context().map_err(anyhow::Error::msg)?;
                let response = model.estimate_input(input)?;
                if let Some(response) = &response {
                    validation
                        .validate_response(response)
                        .map_err(anyhow::Error::msg)?;
                }
                encode(response)
            }
            PROCESS_MODEL_DESCRIBE_METHOD => {
                let input: proteus_contracts::contracts::ProcessModelDescribeRequest =
                    decode(params)?;
                let mut descriptor = model.describe(input.model)?;
                if !self.binding.host_features.iter().any(|feature| {
                    feature == proteus_contracts::contracts::MODEL_SESSION_OPTIONS_FEATURE
                }) {
                    descriptor.session_options.clear();
                }
                encode(descriptor)
            }
            PROCESS_MODEL_CATALOG_METHOD => {
                if !params.is_null() {
                    bail!("model catalog params must be null");
                }
                encode(model.catalog(&ModelHostBridge(bridge.clone()))?)
            }
            PROCESS_MODEL_QUOTA_METHOD => {
                if !params.is_null() {
                    bail!("model quota params must be null");
                }
                encode(model.quota(&ModelHostBridge(bridge.clone()))?)
            }
            PROCESS_MODEL_STREAM_METHOD => {
                let input = decode(params)?;
                encode_model_output(model.stream(input, &ModelHostBridge(bridge.clone()))?)
            }
            _ => unreachable!(),
        }
    }

    fn policy(
        &self,
        policy: Option<&dyn PolicyModule>,
        method: &str,
        params: Value,
        bridge: &HostBridge,
    ) -> Result<Value> {
        use proteus_contracts::contracts::{
            PROCESS_POLICY_VISIBILITY_BATCH_METHOD, ProcessPolicyVisibilityBatchInput,
        };
        let policy = policy.ok_or_else(|| anyhow!("policy module was not registered"))?;
        // Config and cwd belong to this request; only the tool changes per decision.
        let visibility_in = |cwd: std::path::PathBuf| {
            let mut context: Option<PolicyModuleVisibilityContext> = None;
            move |tool_spec| -> Result<_> {
                if bridge.is_cancelled() {
                    bail!("policy evaluation canceled");
                }
                let context = match &mut context {
                    Some(context) => {
                        context.tool_spec = tool_spec;
                        context
                    }
                    None => context.insert(PolicyModuleVisibilityContext {
                        cwd: cwd.to_string_lossy().into_owned(),
                        tool_spec,
                        config: self.binding.module_config.clone(),
                    }),
                };
                Ok(policy.evaluate_tool_visibility(context)?)
            }
        };
        match method {
            PROCESS_POLICY_VISIBILITY_BATCH_METHOD => {
                let input: ProcessPolicyVisibilityBatchInput = decode(params)?;
                let decisions = input
                    .tools
                    .into_iter()
                    .map(visibility_in(input.cwd))
                    .collect::<Result<Vec<_>>>()?;
                encode(ProcessModuleResponse::new(decisions))
            }
            PROCESS_POLICY_EVALUATE_METHOD => {
                let input: ProcessPolicyEvaluateInput = decode(params)?;
                let decision = policy.evaluate_call(
                    &input.call,
                    &PolicyModuleInvocationContext {
                        cwd: input.cwd.to_string_lossy().into_owned(),
                        tool_spec: input.tool_spec,
                        config: self.binding.module_config.clone(),
                        granted_permissions: input.granted_permissions,
                    },
                )?;
                encode(ProcessPolicyResponse::new(decision))
            }
            PROCESS_POLICY_VISIBILITY_METHOD => {
                let input: ProcessPolicyVisibilityInput = decode(params)?;
                let mut evaluate = visibility_in(input.cwd);
                encode(ProcessPolicyResponse::new(evaluate(input.tool_spec)?))
            }
            _ => unreachable!(),
        }
    }

    fn context(
        &self,
        builder: Option<&dyn ContextBuilderModule>,
        native: Option<NativeContextBuild>,
        params: Value,
        bridge: &HostBridge,
    ) -> Result<Value> {
        let input: ProcessContextInput = decode(params)?;
        let builder = builder.ok_or_else(|| anyhow!("context module was not registered"))?;
        let input = ContextBuilderModuleInput {
            task: input.task,
            attribution: input.attribution,
            config: self.binding.module_config.clone(),
        };
        if let Some(build) = native {
            let result = build(
                &self.binding.module_id,
                input,
                &mut ContextHostBridge(bridge.clone()),
            )?;
            return encode(ProcessModuleResponse::new(result));
        }
        let input_json = serde_json::to_string(&input)?;
        drop(input);
        let mut host = ContextHostBridge(bridge.clone());
        let output = builder.build_json(input_json, &mut host)?;
        finish_legacy_json::<ContextBundle>(output)
    }

    fn context_provider(
        &self,
        provider: Option<&dyn ContextProviderModule>,
        method: &str,
        params: Value,
        bridge: &HostBridge,
    ) -> Result<Value> {
        let provider =
            provider.ok_or_else(|| anyhow!("context provider module was not registered"))?;
        if method == proteus_contracts::contracts::PROCESS_CONTEXT_PROVIDER_CATALOG_METHOD {
            let input = decode(params)?;
            return encode(
                proteus_contracts::contracts::ProcessSkillCatalogResponse::new(
                    provider.skill_catalog_for_invocation(input, bridge)?,
                ),
            );
        }
        let input: proteus_contracts::contracts::ProcessContextProviderRequest = decode(params)?;
        context_chunks_wire::finish(provider.provide_for_invocation(input, bridge)?)
    }

    fn workflow(
        &self,
        workflow: Option<&dyn WorkflowModule>,
        params: Value,
        bridge: &HostBridge,
    ) -> Result<Value> {
        let workflow = workflow.ok_or_else(|| anyhow!("workflow module was not registered"))?;
        let input: ProcessWorkflowInput = ref_pages::workflow(
            params,
            self.workflow_runs()
                && workflow.supports_history_refs()
                && self
                    .binding
                    .host_features
                    .iter()
                    .any(|f| f == ref_pages::WORKFLOW),
        )?;
        let module_input = WorkflowModuleInput {
            task: input.task,
            history: input.history,
            config: self.binding.module_config.clone(),
            runtime: input.runtime,
        };
        let host = WorkflowHostBridge(bridge.clone());
        let append = workflow_tail::append(&self.binding.host_features);
        let result = if (module_input.history.len() >= 32
            || (append && !module_input.history.is_empty()))
            && module_input.runtime.continuation.is_none()
            && self
                .binding
                .host_features
                .iter()
                .any(|f| f == workflow_tail::FEATURE)
        {
            let mut host = workflow_tail::TailHost {
                bridge: host,
                initial: module_input.history.clone(),
                stream: append.then(Default::default),
                packed_initial: if self.workflow_runs() && workflow.supports_history_refs() {
                    history_runs::packed(&module_input.history)
                } else {
                    None
                },
            };
            workflow.run(module_input, &mut host)
        } else {
            let mut host = host;
            workflow.run(module_input, &mut host)
        };
        let output = match result {
            Ok(output) => output,
            Err(failure) => return encode(ProcessWorkflowResponse::failed(failure)),
        };
        let mut result = WorkflowOutput::new(output.output, output.new_messages)
            .with_compactions(output.compactions);
        if let Some(messages) = output.history_replacement {
            result = result.with_history_replacement(messages);
        }
        workflow_wire::finish(result)
    }
}

// The hook has finished reading its snapshot. Consume the validated event
// before encoding the reply so the outgoing body need not overlap that input.
fn finish_hook_response(
    input: HookInput,
    response: HookResponse,
    features: &[String],
) -> Result<proteus_contracts::contracts::ProcessHookResponse> {
    use proteus_contracts::contracts::{
        ProcessHookResponse, apply_hook_response_owned, validate_hook_response_owned,
    };

    let HookInput {
        event,
        conversation,
        ..
    } = input;
    drop(conversation);
    let result = match response {
        HookResponse::ModelInstructions { instructions } => {
            let HookEvent::BeforeModel { request, .. } = event else {
                bail!("model instructions are only allowed before a model call");
            };
            if features
                .iter()
                .any(|feature| feature == HOOK_MODEL_INSTRUCTIONS_FEATURE)
            {
                HookResponse::ModelInstructions { instructions }
            } else {
                HookResponse::ModelContext {
                    instructions,
                    messages: request.messages,
                }
            }
        }
        response @ HookResponse::ContextPreparationDiagnostics { .. }
            if !features
                .iter()
                .any(|feature| feature == HOOK_CONTEXT_PREPARATION_DIAGNOSTICS_FEATURE) =>
        {
            // Legacy expansion still applies the same validated change. The
            // disposable event already owns the expansion's message rows.
            let HookEvent::BeforeContext { output, .. } =
                apply_hook_response_owned(event, &response)?
            else {
                unreachable!("validated diagnostic response belongs to context preparation")
            };
            HookResponse::ContextPreparation { output }
        }
        response => {
            validate_hook_response_owned(event, &response)?;
            response
        }
    };
    Ok(ProcessHookResponse { result })
}

fn decode<T: serde::de::DeserializeOwned>(value: Value) -> Result<T> {
    serde_json::from_value(value).map_err(Into::into)
}

fn decode_hook_input(mut params: Value, shared_messages_negotiated: bool) -> Result<HookInput> {
    let Some(reuse) = params
        .as_object_mut()
        .and_then(|fields| fields.remove("reuse_input_messages"))
    else {
        ensure!(
            params.get("compact_refs").is_none() && params.get("ref_pages").is_none(),
            "encoded hook references require reuse_input_messages"
        );
        return decode(params);
    };
    ensure!(
        reuse == Value::Bool(true),
        "reuse_input_messages must be true"
    );
    ensure!(
        shared_messages_negotiated,
        "reuse_input_messages was not negotiated"
    );
    let compact = match params
        .as_object_mut()
        .and_then(|object| object.remove("compact_refs"))
    {
        None if params.get("ref_pages").is_some() => {
            Some(ref_pages::take_rows(&mut params, "/event/input/messages")?)
        }
        None => None,
        Some(Value::Bool(true)) => {
            ensure!(
                params.get("ref_pages").is_none(),
                "mixed hook opening formats"
            );
            Some(history_runs::take_opening(&mut params)?)
        }
        _ => bail!("compact_refs must be true"),
    };
    let mut decoded: HookInput = decode(params)?;
    let HookEvent::BeforeContext { input, output, .. } = &mut decoded.event else {
        bail!("reuse_input_messages requires BeforeContext");
    };
    if let Some(rows) = compact {
        input.messages = rows;
    }
    ensure!(
        !output.changed && !input.messages.is_empty() && output.messages.is_empty(),
        "reuse_input_messages requires unchanged output with empty messages and nonempty input messages"
    );
    output.messages.clone_from(&input.messages);
    Ok(decoded)
}

fn encode<T: serde::Serialize>(value: T) -> Result<Value> {
    serde_json::to_value(value).map_err(Into::into)
}

fn encode_model_output(mut output: ProcessModelOutput) -> Result<Value> {
    use proteus_canonical_wire::{restore_parts, slot_at};
    use proteus_contracts::model_standard::{ContentPart, MessageRole};

    // OpenAI-compatible providers commonly return one compact final text
    // part, even when earlier messages include reasoning or tool calls.
    // Use the existing owned wire path only for that final plain leaf, not
    // for cold pages, opaque parts or text with growth slack.
    let mut parts = None;
    if let ProcessModelTerminal::Response { response } = &mut output.terminal
        && let Some(message) = response.messages.last_mut()
        && message.role == MessageRole::Assistant
        && message.parts.len() == 1
        && !message.parts.is_cold()
        && let ContentPart::Text { text } = &message.parts[0].payload
        && text.len() >= 32 * 1024
        && text.capacity() == text.len()
    {
        parts = Some(std::mem::take(&mut message.parts));
    }
    let mut encoded = encode_model_metadata(output)?;
    if let Some(parts) = parts {
        let last = slot_at(&mut encoded, &["terminal", "response", "messages"])
            .and_then(Value::as_array_mut)
            .and_then(|messages| messages.last_mut())
            .ok_or_else(|| anyhow!("serialized model terminal omitted its final message"))?;
        restore_parts(last, parts.into())?;
    }
    Ok(encoded)
}

fn encode_model_metadata(mut output: ProcessModelOutput) -> anyhow::Result<Value> {
    let ProcessModelTerminal::Response { response } = &mut output.terminal else {
        return encode(output);
    };
    if response.provider_metadata.is_null() {
        return encode(output);
    }
    // The response has already been consumed by provider-local bookkeeping.
    // Keep the normal serializer and move its opaque metadata into the
    // serialized field instead of copying the whole provider tree.
    let metadata = std::mem::take(&mut response.provider_metadata);
    let mut encoded = encode(&output)?;
    if let Some(slot) = encoded
        .get_mut("terminal")
        .and_then(|value| value.get_mut("response"))
        .and_then(|value| value.get_mut("provider_metadata"))
        .filter(|slot| slot.is_null())
    {
        *slot = metadata;
        return Ok(encoded);
    }
    // A future wire shape change falls back to the generic serializer.
    let ProcessModelTerminal::Response { response } = &mut output.terminal else {
        unreachable!()
    };
    response.provider_metadata = metadata;
    encode(output)
}

fn finish_legacy_json<T: serde::de::DeserializeOwned + serde::Serialize>(
    raw: String,
) -> Result<Value> {
    let result = serde_json::from_str::<T>(&raw)?;
    // The typed decoder owns the accepted result. Do not retain its input
    // buffer through a separate serialization of the reply.
    drop(raw);
    encode(ProcessModuleResponse::new(result))
}

impl proteus_module_sdk::Export for ModuleExport {
    fn manifest(&self) -> ProcessComponentExportManifest {
        self.module.manifest(|| self.config_schema.clone())
    }

    fn invoke(&self, method: &str, params: Value, host: &HostBridge) -> Result<Value> {
        self.module.dispatch::<{ slots::ALL }>(method, params, host)
    }
}

impl<const SLOTS: u8> proteus_module_sdk::Export for StockExport<SLOTS> {
    fn manifest(&self) -> ProcessComponentExportManifest {
        self.module
            .manifest(|| self.startup_schema.lock().unwrap().take())
    }

    fn invoke(&self, method: &str, params: Value, host: &HostBridge) -> Result<Value> {
        self.module.dispatch::<SLOTS>(method, params, host)
    }
}

#[cfg(test)]
mod model_output_tests;

#[cfg(test)]
mod bound_tests {
    use super::*;
    use proteus_contracts::{
        contracts::{
            PROCESS_CONTEXT_CONTRACT_VERSION, PROCESS_CONTEXT_PROVIDER_CONTRACT_VERSION,
            PROCESS_HOOK_CONTRACT_VERSION, PROCESS_MODEL_CONTRACT_VERSION,
            ProcessModuleComposition,
        },
        process_module::{ContextBuilderModuleHost, ProcessModuleResult},
    };
    use proteus_module_sdk::Export;
    use serde_json::json;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    struct Probe(Arc<AtomicBool>);

    impl ContextBuilderModule for Probe {
        fn build_json(
            &self,
            _: String,
            _: &mut dyn ContextBuilderModuleHost,
        ) -> ProcessModuleResult<String> {
            unreachable!("retention check does not invoke builders")
        }
    }

    impl Drop for Probe {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }

    #[test]
    fn binding_drops_unselected_builders_without_dropping_the_selected_one() {
        let selected = Arc::new(AtomicBool::new(false));
        let sibling = Arc::new(AtomicBool::new(false));
        let binding = ProcessComponentExportInitialize::new(
            "context",
            "selected",
            PROCESS_CONTEXT_CONTRACT_VERSION,
            ProcessModuleComposition::SelectOne,
            json!({"fixture": {"key": "value"}}),
            Vec::<String>::new(),
        );
        let config_before = binding.module_config.clone();
        let export = ModuleExport::register(
            binding,
            |modules, binding| {
                assert!(std::ptr::eq(
                    modules.module_config(),
                    &binding.module_config
                ));
                modules.register_context("selected".into(), Box::new(Probe(selected.clone())))?;
                modules.register_context("sibling".into(), Box::new(Probe(sibling.clone())))?;
                Ok(())
            },
            |_| None,
        )
        .unwrap();
        assert_eq!(export.module.binding.module_config, config_before);
        assert!(sibling.load(Ordering::Relaxed));
        assert!(!selected.load(Ordering::Relaxed));
        drop(export);
        assert!(selected.load(Ordering::Relaxed));
    }

    #[test]
    fn passive_exports_discard_raw_config_after_registration_and_schema() {
        let config = json!({"fixture": {"text": "configured"}});
        for (slot, version) in [
            ("hook", PROCESS_HOOK_CONTRACT_VERSION),
            ("model", PROCESS_MODEL_CONTRACT_VERSION),
            (
                "context_provider",
                PROCESS_CONTEXT_PROVIDER_CONTRACT_VERSION,
            ),
        ] {
            let authority = process_contract_authority(slot, version).unwrap();
            let export = ModuleExport::register(
                ProcessComponentExportInitialize::new(
                    slot,
                    "selected",
                    version,
                    authority.composition,
                    config.clone(),
                    Vec::<String>::new(),
                ),
                |modules, binding| {
                    assert_eq!(modules.module_config(), &config);
                    assert_eq!(&binding.module_config, &config);
                    Ok(())
                },
                |binding| {
                    assert_eq!(&binding.module_config, &config);
                    Some(Default::default())
                },
            )
            .unwrap();
            assert!(export.module.binding.module_config.is_null(), "{slot}");
            assert!(export.manifest().config_schema.is_some());
        }
    }

    #[test]
    fn stock_manifest_moves_schema_but_public_export_stays_repeatable() {
        use proteus_contracts::domain::{ConfigField, ConfigValueSchema};
        let export = ModuleExport::register(
            ProcessComponentExportInitialize::new(
                "context",
                "selected",
                PROCESS_CONTEXT_CONTRACT_VERSION,
                ProcessModuleComposition::SelectOne,
                Value::Null,
                Vec::<String>::new(),
            ),
            |_, _| Ok(()),
            |_| {
                Some(ModuleConfigSchema {
                    fields: vec![ConfigField::new(
                        "example",
                        "Example",
                        "Startup presentation",
                        ConfigValueSchema::text(),
                    )],
                })
            },
        )
        .unwrap();
        let fields = export.config_schema.as_ref().unwrap().fields.as_ptr();
        let reusable = export.manifest();
        assert_eq!(export.manifest(), reusable);
        let stock = export.into_stock::<{ slots::CONTEXT }>();
        let manifest = stock.manifest();
        assert_eq!(manifest, reusable);
        assert_eq!(
            manifest.config_schema.as_ref().unwrap().fields.as_ptr(),
            fields
        );
        assert!(stock.startup_schema.lock().unwrap().is_none());
    }
}
