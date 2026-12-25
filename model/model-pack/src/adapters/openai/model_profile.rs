use std::collections::BTreeMap;

use anyhow::{Result, bail};
use serde_json::Value;

use crate::model_standard::ModelCapabilities;

use super::hosted_tools::{OpenAiHostedToolsProfile, parse_supported_kinds};

#[derive(Debug, Clone)]
pub(super) struct OpenAiModelProfile {
    pub capabilities: ModelCapabilities,
    pub public_api: bool,
    pub subscription: bool,
    pub codex_gateway: bool,
    pub verbosity: Option<&'static str>,
    pub service_tier: Option<String>,
    pub client_metadata: BTreeMap<String, String>,
    pub hosted_tools: OpenAiHostedToolsProfile,
}

impl OpenAiModelProfile {
    #[cfg(test)]
    pub(super) fn from_provider_config(config: &Value) -> Result<Self> {
        let base = config["base_url"]
            .as_str()
            .unwrap_or(super::OPENAI_BASE_URL);
        Self::take_from_config(&mut config.clone(), base)
    }

    pub(super) fn take_from_config(config: &mut Value, base_url: &str) -> Result<Self> {
        let capabilities = config.get("capabilities").unwrap_or(&Value::Null);
        if !capabilities.is_null() && !capabilities.is_object() {
            bail!("openai capabilities must be an object");
        }

        let supports = |key| effective_capability(config, capabilities, key);
        let support_verbosity = supports("support_verbosity")?;
        let verbosity = verbosity_setting(config, "verbosity")?;
        let default_verbosity = verbosity_setting(config, "default_verbosity")?;
        // Custom connections expose the preference and the capability as separate
        // settings. Keep the form available when support is switched off, without
        // sending an unsupported field or losing the saved preference.
        let verbosity = match verbosity.or(default_verbosity) {
            value if support_verbosity => value,
            None => None,
            Some(_)
                if matches!(
                    config["implementation"].as_str(),
                    Some("openai_compatible" | "openai" | "openai_codex")
                ) =>
            {
                None
            }
            Some(_) => {
                bail!("openai verbosity/default_verbosity requires support_verbosity = true")
            }
        };

        let store = optional_bool(config, "store")?.unwrap_or(false);
        let item_ids_enabled = optional_bool(config, "item_ids_enabled")?.unwrap_or(false);
        if store || item_ids_enabled {
            bail!(
                "openai store/item_ids_enabled require provider item ids in canonical history, which Proteus does not support yet"
            );
        }

        let supported_kinds = parse_supported_kinds(capabilities)?;
        let hosted_tools =
            OpenAiHostedToolsProfile::from_provider_config(config, &supported_kinds)?;
        // Encode requests and describe this endpoint from the same capability set.
        // Compatible profiles can keep explicit limits alongside the other
        // capabilities. An explicit top-level value (even null/invalid) wins.
        // Never infer an input window from the model name or output budget.
        let max_input_tokens = config
            .get("max_input_tokens")
            .or_else(|| match config["implementation"].as_str() {
                Some("openai_compatible") => capabilities.get("max_input_tokens"),
                _ => None,
            })
            .and_then(input_token_limit);
        let capabilities = super::responses_capabilities()
            .with_tools(true)
            .with_image_input(supports("supports_image_input")?)
            .with_parallel_tool_calls(supports("supports_parallel_tool_calls")?)
            .with_freeform_tools(supports("supports_freeform_tools")?)
            .with_json_schema(supports("supports_json_schema")?)
            .with_reasoning_config(supports("supports_reasoning_config")?)
            .with_compaction(supports("supports_compaction")?)
            .with_provider_hosted_tools(supported_kinds)
            .with_max_input_tokens(max_input_tokens);

        Ok(Self {
            capabilities,
            public_api: super::is_public_api(base_url),
            subscription: base_url == super::super::codex_auth::CODEX_BASE_URL,
            codex_gateway: config["implementation"] == "openai_compatible"
                && !super::is_public_api(base_url)
                && optional_bool(config, "codex_gateway")?.unwrap_or(false),
            verbosity,
            service_tier: optional_non_empty_string(config, "service_tier")?.map(str::to_owned),
            client_metadata: take_string_map(config, "client_metadata")?,
            hosted_tools,
        })
    }
}

/// A missing or invalid optional API limit is unknown. Codex rejects an explicit invalid limit.
pub(super) fn input_token_limit(value: &Value) -> Option<u32> {
    u32::try_from(value.as_u64()?).ok().filter(|n| *n > 0)
}

pub(in crate::adapters) fn effective_capability(
    config: &Value,
    capabilities: &Value,
    key: &str,
) -> Result<bool> {
    if let Some(value) = capabilities.get(key) {
        return value
            .as_bool()
            .ok_or_else(|| anyhow::anyhow!("openai capabilities.{key} must be a boolean"));
    }
    Ok(optional_bool(config, key)?.unwrap_or_else(|| {
        key == "supports_compaction"
            && super::is_public_api(
                config["base_url"]
                    .as_str()
                    .unwrap_or(super::OPENAI_BASE_URL),
            )
    }))
}

pub(super) fn optional_bool(config: &Value, key: &str) -> Result<Option<bool>> {
    match config.get(key) {
        None => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(_) => bail!("openai {key} must be a boolean"),
    }
}

fn optional_non_empty_string<'a>(config: &'a Value, key: &str) -> Result<Option<&'a str>> {
    config
        .get(key)
        .map(|value| {
            let value = value
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("openai {key} must be a string"))?
                .trim();
            if value.is_empty() {
                bail!("openai {key} must not be empty");
            }
            Ok(value)
        })
        .transpose()
}

fn verbosity_setting(config: &Value, key: &str) -> Result<Option<&'static str>> {
    const ALLOWED: [&str; 3] = ["low", "medium", "high"];
    optional_non_empty_string(config, key)?
        .map(|value| {
            ALLOWED
                .into_iter()
                .find(|allowed| *allowed == value)
                .ok_or_else(|| {
                    anyhow::anyhow!("openai {key} must be one of: {}", ALLOWED.join(", "))
                })
        })
        .transpose()
}

// Metadata is consumed only by the typed profile. Reuse the worker's owned
// strings without keeping extra capacity from caller-provided buffers.
fn take_string_map(config: &mut Value, key: &str) -> Result<BTreeMap<String, String>> {
    let Some(value) = config.get_mut(key) else {
        return Ok(BTreeMap::new());
    };
    let Value::Object(object) = value.take() else {
        bail!("openai {key} must be an object");
    };
    object
        .into_iter()
        .map(|(name, value)| {
            let Value::String(value) = value else {
                bail!("openai {key}.{name} must be a string");
            };
            Ok((
                name.into_boxed_str().into_string(),
                value.into_boxed_str().into_string(),
            ))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn unknown_model_profile_is_conservative() {
        let profile = OpenAiModelProfile::from_provider_config(&json!({})).unwrap();

        assert!(!profile.capabilities.supports_parallel_tool_calls);
        assert!(!profile.capabilities.supports_freeform_tools);
        assert!(!profile.capabilities.supports_json_schema);
        assert!(!profile.capabilities.supports_reasoning_config);
        assert_eq!(profile.verbosity, None);
    }

    #[test]
    fn compatible_input_window_uses_only_explicit_valid_limits() {
        let limit = |config: &Value| {
            OpenAiModelProfile::from_provider_config(config)
                .unwrap()
                .capabilities
                .max_input_tokens
        };
        let mut config = json!({"implementation":"openai_compatible",
            "capabilities":{"max_input_tokens":123456}});
        assert_eq!(limit(&config), Some(123456));
        for bad in [
            json!(0),
            json!(-1),
            json!(4294967296u64),
            json!("123456"),
            Value::Null,
        ] {
            config["max_input_tokens"] = bad;
            assert_eq!(limit(&config), None);
        }
        config["max_input_tokens"] = json!(32000);
        assert_eq!(limit(&config), Some(32000));
        config.as_object_mut().unwrap().remove("max_input_tokens");
        config["implementation"] = json!("openai");
        assert_eq!(limit(&config), None);
    }

    #[test]
    fn explicit_model_capabilities_and_controls_are_parsed() {
        let mut config = json!({
            "capabilities": {
                "supports_parallel_tool_calls": true,
                "supports_freeform_tools": true,
                "supports_json_schema": true,
                "supports_reasoning_config": true
            },
            "support_verbosity": true,
            "default_verbosity": "low",
            "service_tier": "priority",
            "client_metadata": { "session_id": "session-1" }
        });
        let profile = OpenAiModelProfile::from_provider_config(&config).unwrap();

        assert!(profile.capabilities.supports_parallel_tool_calls);
        assert!(profile.capabilities.supports_freeform_tools);
        assert!(profile.capabilities.supports_json_schema);
        assert!(profile.capabilities.supports_reasoning_config);
        assert_eq!(profile.verbosity, Some("low"));
        assert_eq!(profile.service_tier.as_deref(), Some("priority"));
        assert_eq!(profile.client_metadata["session_id"], "session-1");

        config["verbosity"] = json!("high");
        let profile = OpenAiModelProfile::from_provider_config(&config).unwrap();
        assert_eq!(profile.verbosity, Some("high"));

        config["default_verbosity"] = json!("invalid");
        let error = OpenAiModelProfile::from_provider_config(&config).unwrap_err();
        assert!(error.to_string().contains("default_verbosity"));
    }

    #[test]
    fn verbosity_without_capability_is_rejected() {
        let error = OpenAiModelProfile::from_provider_config(&json!({
            "verbosity": "high"
        }))
        .unwrap_err();

        assert!(error.to_string().contains("support_verbosity"));
    }

    #[test]
    fn store_and_item_ids_fail_closed_until_history_can_preserve_ids() {
        for config in [
            json!({ "store": true }),
            json!({ "item_ids_enabled": true }),
        ] {
            let error = OpenAiModelProfile::from_provider_config(&config).unwrap_err();
            assert!(error.to_string().contains("provider item ids"));
        }
    }
}
