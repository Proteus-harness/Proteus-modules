//! Plan tool как reference process module.
//!
//! Регистрирует tool `update_plan` в духе Codex `update_plan` и Claude Code
//! TodoWrite: модель ведёт пошаговый план со статусами, сервер только
//! валидирует и нормализует. Состояние плана живёт в transcript как
//! последовательность tool calls — клиенты рендерят карточку плана из
//! аргументов, отдельного runtime-состояния и протокольных событий нет.

use proteus_contracts::{
    contracts::ProcessToolDefinition,
    domain::{CallId, ToolResult, ToolSafety, ToolSpec},
    process_module::{
        ModuleRegistry, ProcessModuleError, ToolModule, ToolModuleHostMut, ToolModuleObject,
    },
    tool_support::parse_invocation_context,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

pub fn definition() -> ProcessToolDefinition {
    ProcessToolDefinition {
        spec: ToolSpec::new(
            "update_plan",
            "Updates the task plan.\nProvide an optional explanation and a list of plan items, each with a step and status.\nAt most one step can be in_progress at a time.",
            json!({
                "type": "object",
                "properties": {
                    "explanation": {
                        "type": "string",
                        "description": "Optional short note about why the plan changed."
                    },
                    "plan": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "step": { "type": "string" },
                                "status": {
                                    "type": "string",
                                    "enum": PlanStepStatus::SPEC_OPTIONS
                                }
                            },
                            "required": ["step", "status"],
                            "additionalProperties": false
                        }
                    }
                },
                "required": ["plan"],
                "additionalProperties": false
            }),
            ToolSafety::ReadOnly,
        )
        .with_metadata(json!({
            "category": "planning",
            "hot": true,
            "tags": ["plan", "todo", "steps", "progress"],
            "aliases": ["todo list", "task plan", "update plan"]
        })),
        model_visible: true,
        user_command: None,
    }
}

pub struct PlanTool;

impl ToolModule for PlanTool {
    fn spec_json(&self) -> String {
        serde_json::to_value(definition().spec)
            .expect("static plan spec serializes")
            .to_string()
    }

    fn invoke_json(
        &self,
        call_json: String,
        context_json: String,
        host: &mut ToolModuleHostMut<'_>,
    ) -> Result<String, ProcessModuleError> {
        if let Err(error) = parse_invocation_context(context_json.as_str()) {
            return Err(ProcessModuleError::new(error));
        }
        invoke_impl(call_json, || {
            if host.is_cancelled()? {
                Err(ProcessModuleError::new("update_plan canceled"))
            } else {
                Ok(())
            }
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PlanStep {
    step: String,
    status: PlanStepStatus,
}

impl PlanStep {
    fn into_result_value(self) -> Value {
        result_object([
            ("step", Value::String(self.step)),
            (
                "status",
                serde_json::to_value(self.status).expect("plan status serializes as a string"),
            ),
        ])
    }
}

// Insert in the same order as the original json! and PlanStep serialization.
// Unlike json!, this takes ownership of each of the already constructed values.
fn result_object<const N: usize>(entries: [(&str, Value); N]) -> Value {
    let mut object = Map::with_capacity(N);
    for (key, value) in entries {
        object.insert(key.to_owned(), value);
    }
    Value::Object(object)
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct PlanArgs {
    #[serde(default)]
    explanation: Option<String>,
    plan: Vec<PlanStep>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum PlanStepStatus {
    Pending,
    InProgress,
    Completed,
}

impl PlanStepStatus {
    const SPEC_OPTIONS: [Self; 3] = [Self::Pending, Self::InProgress, Self::Completed];

    fn from_wire(value: &Value) -> Option<Self> {
        match value.as_str()? {
            "pending" => Some(Self::Pending),
            "in_progress" => Some(Self::InProgress),
            "completed" => Some(Self::Completed),
            _ => None,
        }
    }
}

fn invoke_impl(
    call_json: String,
    mut check: impl FnMut() -> Result<(), ProcessModuleError>,
) -> Result<String, ProcessModuleError> {
    check()?;
    let mut call: Value = serde_json::from_str(&call_json)
        .map_err(|error| ProcessModuleError::new(format!("invalid ToolCall JSON: {error}")))?;
    drop(call_json);
    let args = call.get_mut("args").map(Value::take).unwrap_or(Value::Null);
    let call_id = match call.get_mut("id").map(Value::take) {
        Some(Value::String(id)) => id,
        _ => String::new(),
    };
    // The reply only needs args and id. Drop the unused envelope (which
    // can include the provider's original argument text) before building it.
    drop(call);
    check()?;
    let reply = evaluate_plan_checked(call_id, args, &mut check)?;
    check()?;
    serde_json::to_string(&reply).map_err(|error| ProcessModuleError::new(error.to_string()))
}

/// Evaluate normalized arguments; the caller supplies the invocation's
/// original CallId and retains authority over protocol admission.
pub fn evaluate_plan(call_id: CallId, args: Value) -> ToolResult {
    evaluate_plan_checked(call_id, args, || Ok::<(), std::convert::Infallible>(()))
        .unwrap_or_else(|never| match never {})
}

const PLAN_CHECK_INTERVAL: usize = 512;

#[cfg(test)]
std::thread_local! {
    static PROJECTED_STEPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

// Only reuse ordinary objects whose values are already in the exact reply
// representation. Leave everything else to the existing Serde validator,
// including legacy sequence input and its established error messages.
fn reusable_plan(args: &Value) -> bool {
    let Some(object) = args.as_object() else {
        return false;
    };
    object
        .keys()
        .all(|key| matches!(key.as_str(), "plan" | "explanation"))
        && object
            .get("explanation")
            .is_none_or(|value| value.is_null() || value.is_string())
        && object
            .get("plan")
            .and_then(Value::as_array)
            .is_some_and(|rows| {
                rows.iter().all(|row| {
                    row.as_object().is_some_and(|fields| {
                        fields.len() == 2
                            && fields.get("step").is_some_and(Value::is_string)
                            && fields
                                .get("status")
                                .and_then(PlanStepStatus::from_wire)
                                .is_some()
                    })
                })
            })
}

fn evaluate_plan_checked<E>(
    call_id: CallId,
    args: Value,
    mut check: impl FnMut() -> Result<(), E>,
) -> Result<ToolResult, E> {
    let (plan, explanation, counts) = if reusable_plan(&args) {
        check()?;
        let Value::Object(mut args) = args else {
            unreachable!("prevalidated plan")
        };
        let Some(Value::Array(mut plan)) = args.remove("plan") else {
            unreachable!("prevalidated plan")
        };
        let explanation = args.remove("explanation").unwrap_or(Value::Null);
        let step_first = plan.first_mut().is_some_and(normalize_first_step);
        let counts = project_steps(&mut plan, &mut check, |row| {
            reusable_step_status(
                row.as_object_mut().expect("prevalidated plan row"),
                step_first,
            )
        })?;
        // The input parser grows the array geometrically. Keep the same
        // retained capacity as the old exactly-sized reply during encoding.
        plan.shrink_to_fit();
        (plan, explanation, counts)
    } else {
        let validated = validate_plan(args);
        check()?;
        let plan_args = match validated {
            Ok(plan) => plan,
            // Domain refusal is a normal tool result, not an RPC error.
            Err(problem) => return Ok(ToolResult::error(call_id, problem).with_metadata(json!({}))),
        };
        let mut plan = Vec::with_capacity(plan_args.plan.len());
        let counts = project_steps(plan_args.plan, &mut check, |step| {
            let status = step.status;
            plan.push(step.into_result_value());
            status
        })?;
        (plan, plan_args.explanation.into(), counts)
    };
    Ok(
        ToolResult::ok(call_id, "Plan updated").with_metadata(result_object([
            ("plan", Value::Array(plan)),
            ("explanation", explanation),
            ("completed", counts.completed.into()),
            ("in_progress", counts.in_progress.into()),
            ("pending", counts.pending.into()),
        ])),
    )
}

fn normalize_first_step(row: &mut Value) -> bool {
    let fields = row.as_object_mut().expect("prevalidated plan row");
    if fields.keys().next().is_some_and(|name| name == "step") {
        return true;
    }
    // Use the actual map backend's normal projection on the first row.
    // Cargo can unify serde_json preserve_order even through another package.
    move_status_after_step(fields);
    fields.keys().next().is_some_and(|name| name == "step")
}

fn move_status_after_step(fields: &mut Map<String, Value>) {
    let (key, value) = fields.remove_entry("status").expect("prevalidated status");
    fields.insert(key, value);
}

fn reusable_step_status(fields: &mut Map<String, Value>, step_first: bool) -> PlanStepStatus {
    let mut entries = fields.iter();
    let (first, value) = entries.next().expect("prevalidated plan fields");
    let status_first = first == "status";
    let value = if status_first {
        value
    } else {
        entries.next().expect("prevalidated status").1
    };
    let status = PlanStepStatus::from_wire(value).expect("prevalidated status");
    // Sorted maps and already canonical insertion order need no mutation.
    if step_first && status_first {
        move_status_after_step(fields);
    }
    status
}

fn project_steps<T, E>(
    rows: impl IntoIterator<Item = T>,
    mut check: impl FnMut() -> Result<(), E>,
    mut project: impl FnMut(T) -> PlanStepStatus,
) -> Result<StatusCounts, E> {
    let mut counts = StatusCounts::default();
    for (index, row) in rows.into_iter().enumerate() {
        if index != 0 && index % PLAN_CHECK_INTERVAL == 0 {
            check()?;
        }
        #[cfg(test)]
        PROJECTED_STEPS.update(|count| count + 1);
        match project(row) {
            PlanStepStatus::Pending => counts.pending += 1,
            PlanStepStatus::InProgress => counts.in_progress += 1,
            PlanStepStatus::Completed => counts.completed += 1,
        }
    }
    Ok(counts)
}

#[derive(Default)]
struct StatusCounts {
    pending: usize,
    in_progress: usize,
    completed: usize,
}

fn validate_plan(args: Value) -> Result<PlanArgs, String> {
    serde_json::from_value(args).map_err(|error| {
        format!("plan entries must be {{step, status: pending|in_progress|completed}}: {error}")
    })
}

pub fn register_modules(registry: &mut dyn ModuleRegistry) -> Result<(), ProcessModuleError> {
    let tool: ToolModuleObject = Box::new(PlanTool);
    registry.register_tool(tool)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn invoke(args: Value) -> Value {
        let call = json!({ "id": "call_plan", "name": "update_plan", "args": args });
        let result = invoke_impl(call.to_string(), || Ok(())).expect("invoke");
        serde_json::from_str(&result).expect("tool result")
    }

    #[test]
    fn stop_during_a_wide_plan_disposes_of_the_unpublished_reply() {
        use proteus_contracts::{
            contracts::ExecutionAttribution,
            domain::new_execution_id,
            process_module::{ToolModuleHost, ToolModuleInvocationContext},
        };
        use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

        struct Probe(AtomicUsize, usize);
        impl ToolModuleHost for Probe {
            fn is_cancelled(&self) -> Result<bool, ProcessModuleError> {
                Ok(self.0.fetch_add(1, Relaxed) + 1 >= self.1)
            }
        }

        let count = 50_000;
        let call = json!({"id":"wide-plan", "args":{"plan":
            vec![json!({"step":"Verify the next change", "status":"pending"}); count]
        }})
        .to_string();
        let context = serde_json::to_string(&ToolModuleInvocationContext {
            cwd: std::env::current_dir().unwrap(),
            attribution: ExecutionAttribution::detached(new_execution_id()),
            config: json!({}),
            skills: Default::default(),
        })
        .unwrap();
        let mut stopped = Probe(AtomicUsize::new(0), 4);
        PROJECTED_STEPS.set(0);
        let result = PlanTool.invoke_json(call.clone(), context.clone(), &mut stopped);
        eprintln!(
            "wide plan stopped={}, probes={}",
            result.is_err(),
            stopped.0.load(Relaxed)
        );
        assert_eq!(result.err().unwrap().to_string(), "update_plan canceled");
        assert_eq!(stopped.0.load(Relaxed), 4);
        eprintln!("projected before Stop: {}", PROJECTED_STEPS.get());
        assert_eq!(PROJECTED_STEPS.get(), PLAN_CHECK_INTERVAL);
        let mut running = Probe(AtomicUsize::new(0), usize::MAX);
        let reply = PlanTool.invoke_json(call, context, &mut running).unwrap();
        let reply: Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(reply["metadata"]["pending"], count);
        assert_eq!(reply["metadata"]["plan"].as_array().unwrap().len(), count);
    }

    #[test]
    fn accepts_valid_plan_and_reports_counts() {
        let result = invoke(json!({
            "explanation": "  начало\n",
            "plan": [
                { "step": "Read \"test\" at C:\\repo\n", "status": "completed" },
                { "step": "Fix the parser", "status": "in_progress" },
                { "step": "Run the suite", "status": "pending" }
            ]
        }));

        assert_eq!(result["ok"], true);
        assert_eq!(result["metadata"]["completed"], 1);
        assert_eq!(result["metadata"]["in_progress"], 1);
        assert_eq!(result["metadata"]["pending"], 1);
        assert_eq!(result["metadata"]["plan"][1]["status"], "in_progress");
        assert_eq!(result["metadata"]["explanation"], "  начало\n");
        assert_eq!(
            result["metadata"]["plan"][0]["step"],
            "Read \"test\" at C:\\repo\n"
        );
        assert_eq!(result["output"], "Plan updated");
    }

    fn assert_two_step_counts(status: &str, [pending, in_progress, completed]: [u64; 3]) {
        let result = invoke(json!({
            "plan": [
                { "step": "a", "status": status },
                { "step": "b", "status": status }
            ]
        }));

        assert_eq!(result["ok"], true);
        let metadata = &result["metadata"];
        assert_eq!(metadata["pending"], pending);
        assert_eq!(metadata["in_progress"], in_progress);
        assert_eq!(metadata["completed"], completed);
    }

    #[test]
    fn allows_fully_completed_plan_without_in_progress() {
        assert_two_step_counts("completed", [0, 0, 2]);
    }

    #[test]
    fn allows_pending_plan_without_in_progress_step() {
        assert_two_step_counts("pending", [2, 0, 0]);
    }

    #[test]
    fn accepts_multiple_in_progress_steps_like_upstream_handler() {
        assert_two_step_counts("in_progress", [0, 2, 0]);
    }

    #[test]
    fn accepts_empty_blank_and_long_plans() {
        assert_eq!(invoke(json!({ "plan": [] }))["ok"], true);
        assert_eq!(
            invoke(json!({ "plan": [{ "step": "", "status": "pending" }] }))["ok"],
            true
        );
        let long = (0..21)
            .map(|index| json!({ "step": format!("step {index}"), "status": "pending" }))
            .collect::<Vec<_>>();
        assert_eq!(invoke(json!({ "plan": long }))["ok"], true);
    }

    #[test]
    fn rejects_bad_status_and_unknown_fields() {
        assert_eq!(
            invoke(json!({ "plan": [{ "step": "a", "status": "done" }] }))["ok"],
            false
        );
        assert_eq!(
            invoke(json!({
                "plan": [{ "step": "a", "status": "pending", "extra": true }]
            }))["ok"],
            false
        );
        assert_eq!(
            invoke(json!({ "plan": [], "unexpected": true }))["ok"],
            false
        );
    }

    #[test]
    fn canonical_plan_reuses_the_array_and_restores_step_key_order() {
        // Supply keys in the opposite order from the reply.
        let mut args: Value = serde_json::from_str(
            r#"{"plan":[{"status":"pending","step":"Строка \\u2603"}],"explanation":null}"#,
        )
        .unwrap();
        assert!(reusable_plan(&args));
        args["plan"].as_array_mut().unwrap().shrink_to_fit();
        let input = args["plan"].as_array().unwrap().as_ptr();
        let step = args["plan"][0]["step"].as_str().unwrap().as_ptr();
        let output = evaluate_plan("fixture".into(), args);
        assert_eq!(output.metadata["plan"].as_array().unwrap().as_ptr(), input);
        assert_eq!(
            output.metadata["plan"][0]["step"]
                .as_str()
                .unwrap()
                .as_ptr(),
            step
        );
        let expected = ToolResult::ok("fixture".into(), "Plan updated").with_metadata(json!({
            "plan": [PlanStep { step: "Строка \\u2603".into(), status: PlanStepStatus::Pending }],
            "explanation": null,
            "completed": 0, "in_progress": 0, "pending": 1,
        }));
        assert_eq!(
            serde_json::to_string(&output).unwrap(),
            serde_json::to_string(&expected).unwrap()
        );
    }

    #[test]
    fn normalized_and_reversed_plan_rows_match_the_typed_wire() {
        let plan: Vec<PlanStep> = (0..18)
            .map(|i| PlanStep {
                step: format!("Проверить {i} 🦀"),
                status: PlanStepStatus::SPEC_OPTIONS[i % 3],
            })
            .collect();
        let expected = ToolResult::ok("fixture".into(), "Plan updated").with_metadata(json!({
            "plan": plan,
            "explanation": "  пояснение\n",
            "completed": 6,
            "in_progress": 6,
            "pending": 6,
        }));
        let expected = serde_json::to_string(&expected).unwrap();
        let ordered_metadata: Value = serde_json::from_str(&expected).unwrap();
        let rows = ordered_metadata["metadata"]["plan"].as_array().unwrap();
        for reverse_head in [false, true] {
            let rows: Vec<_> = rows
                .iter()
                .enumerate()
                .map(|(i, row)| {
                    let step = ("step", row["step"].clone());
                    let status = ("status", row["status"].clone());
                    result_object(if (i % 2 == 0) != reverse_head {
                        [step, status]
                    } else {
                        [status, step]
                    })
                })
                .collect();
            let args = json!({"plan": rows, "explanation": "  пояснение\n"});
            let actual = evaluate_plan("fixture".into(), args);
            assert_eq!(serde_json::to_string(&actual).unwrap(), expected);
        }
    }

    #[test]
    fn owned_plan_result_keeps_wire_order_and_failure_shape() {
        let step = PlanStep {
            step: "Line 1\nСтрока 2 🙂".into(),
            status: PlanStepStatus::InProgress,
        };
        let call =
            json!({"id":"call-ю", "args":{"plan":[step], "explanation": "\talso"}}).to_string();
        // The wire envelope is a struct, not a Map. Match its field order
        // both with and without serde_json's workspace-wide preserve_order.
        let legacy = ToolResult::ok("call-ю".into(), "Plan updated").with_metadata(json!({
            "plan": [step],
            "explanation": "\talso",
            "completed": 0,
            "in_progress": 1,
            "pending": 0,
        }));
        let legacy = serde_json::to_string(&legacy).unwrap();
        assert_eq!(invoke_impl(call, || Ok(())).unwrap(), legacy);

        let failure = invoke(json!({"plan":[{}]}));
        assert_eq!(failure["ok"], false);
        assert_eq!(
            failure["error"],
            "plan entries must be {step, status: pending|in_progress|completed}: missing field `step`"
        );
    }
}
