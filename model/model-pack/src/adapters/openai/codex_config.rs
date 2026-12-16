//! Subscription settings are explicit; typos must not silently select API behavior.
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use crate::adapters::codex_auth::CODEX_BASE_URL;

/// Apply subscription defaults only after validating the supplied fields.
/// Transport still validates the endpoint before constructing the client.
pub(super) fn prepare(config: &mut Value) -> Result<&str> {
    let object = config
        .as_object_mut()
        .context("openai_codex config must be an object")?;
    let capability_keys = [
        "supports_image_input",
        "supports_parallel_tool_calls",
        "supports_freeform_tools",
        "supports_json_schema",
        "supports_reasoning_config",
        "supports_compaction",
        "support_verbosity",
        "hosted_tools",
    ];
    for key in object.keys() {
        if !capability_keys.contains(&key.as_str())
            && ![
                "implementation",
                "auth_file",
                "oauth_issuer",
                "base_url",
                "quota_url",
                "client_version",
                "stream",
                "stream_error_fallback",
                "http1_only",
                "responses_websocket",
                "max_input_tokens",
                "capabilities",
                "verbosity",
                "default_verbosity",
                "service_tier",
                "store",
                "item_ids_enabled",
                "client_metadata",
                "prompt_cache",
                "prompt_cache_key",
                "request_max_retries",
                "stream_idle_timeout_ms",
            ]
            .contains(&key.as_str())
        {
            bail!("unknown openai_codex setting {key}");
        }
    }
    if let Some(capabilities) = object.get("capabilities") {
        for key in capabilities
            .as_object()
            .context("openai_codex capabilities must be an object")?
            .keys()
        {
            if !capability_keys.contains(&key.as_str()) {
                bail!("unknown openai_codex capability {key}");
            }
        }
    }
    for key in ["stream", "prompt_cache"] {
        if object.get(key).is_some_and(|value| !value.is_boolean()) {
            bail!("openai_codex {key} must be a boolean");
        }
    }
    if object
        .get("max_input_tokens")
        .is_some_and(|value| super::model_profile::input_token_limit(value).is_none())
    {
        bail!("openai_codex max_input_tokens must be a positive u32");
    }
    if object
        .get("prompt_cache_key")
        .is_some_and(|value| value.as_str().is_none_or(|s| s.trim().is_empty()))
    {
        bail!("openai_codex prompt_cache_key must be a non-empty string");
    }
    if object
        .get("stream_error_fallback")
        .is_some_and(|value| value != &json!(false))
    {
        bail!("openai_codex does not support stream_error_fallback");
    }
    object
        .entry("base_url")
        .or_insert_with(|| json!(CODEX_BASE_URL));
    object
        .entry("supports_compaction")
        .or_insert_with(|| json!(true));
    object["base_url"]
        .as_str()
        .context("openai_codex base_url must be a string")
}
