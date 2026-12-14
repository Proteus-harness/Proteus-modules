//! Local mode selections are distinct from fixed Responses effort values.
//! See model-pack/UPSTREAM.md for the two providers' different wire contracts.
use anyhow::{Result, ensure};
use serde_json::{Value, json};

pub(super) const TIMING_FORMAT: &str = "openai.responses.timing.v1";

pub(super) fn supports_persistent(model: &str) -> bool {
    model == "gpt-6.3-astra"
}

pub(super) fn is_timing_item(item: &Value) -> bool {
    matches!(
        item["type"].as_str(),
        Some("reasoning_deadline" | "current_time_reminder" | "clock_call" | "clock_call_output")
    )
}

// Local, request-only hints. Never import instructions from a provider catalog,
// grant permissions, or persist mode prompts in conversation history.
const ULTRA: &str = "<multi_agent_mode>\nUse spawn_agent proactively for independent work when parallelism would improve speed or quality. Respect the user's delegation preferences and the configured limits.\n</multi_agent_mode>";
const PERSISTENT: &str = "<persistent_mode>\nCarry the requested work through its remaining stages and verify the result. Continue useful work within the authorized scope while waiting. Stop when the task is complete, cancelled, or requires new input or permission.\n</persistent_mode>";

fn developer_hint(body: &mut Value, text: &str) {
    let item = json!({"type":"message","role":"developer",
        "content":[{"type":"input_text","text":text}]});
    body["input"]
        .as_array_mut()
        .expect("Responses input array")
        .insert(0, item);
}

pub(super) fn apply_mode(body: &mut Value, subscription: bool) -> Result<()> {
    match body["reasoning"]["effort"].as_str() {
        Some("persistent") if subscription => {
            body["reasoning"]["effort"] = json!("disabled");
            developer_hint(body, PERSISTENT);
        }
        Some("persistent") => {
            ensure!(
                body["model"].as_str().is_some_and(supports_persistent),
                "OpenAI API persistent reasoning requires gpt-6.3-astra"
            );
            body["reasoning"].as_object_mut().unwrap().remove("effort");
            body["reasoning"]["experimental"] = json!({"persistent":{"deadline":"24h"}});
            body.as_object_mut()
                .unwrap()
                .entry("tools")
                .or_insert_with(|| json!([]))
                .as_array_mut()
                .expect("Responses tools array")
                .push(json!({"type":"clock"}));
        }
        Some("ultra") => {
            if !subscription {
                // The public API has no per-account Codex catalog. Use the documented
                // maximum on Astra and the provider's default on other models.
                if body["model"] == "gpt-6.3-astra" {
                    body["reasoning"]["effort"] = json!("max");
                } else {
                    let reasoning = body["reasoning"].as_object_mut().unwrap();
                    reasoning.remove("effort");
                    if reasoning.is_empty() {
                        body.as_object_mut().unwrap().remove("reasoning");
                    }
                }
            }
            if body["tool_choice"] != "none"
                && body["tools"].as_array().is_some_and(|tools| {
                    tools
                        .iter()
                        .any(|tool| tool["type"] == "function" && tool["name"] == "spawn_agent")
                })
            {
                developer_hint(body, ULTRA);
            }
        }
        _ => {}
    }
    Ok(())
}
