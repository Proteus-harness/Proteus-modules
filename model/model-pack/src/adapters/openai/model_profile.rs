use std::collections::BTreeMap;

use anyhow::{Result, bail};
use serde_json::Value;

use crate::model_standard::ModelCapabilities;

use super::hosted_tools::OpenAiHostedToolsProfile;

#[derive(Debug, Clone)]
pub(super) struct OpenAiModelProfile {
    pub supports_image_input: bool,
    pub supports_parallel_tool_calls: bool,
    pub supports_freeform_tools: bool,
    pub supports_json_schema: bool,
    pub supports_reasoning_config: bool,
    pub supports_compaction: bool,
    max_input_tokens: Option<u32>,
    verbosity: Option<&'static str>,
    pub service_tier: Option<String>,
    pub client_metadata: BTreeMap<String, String>,
    pub hosted_tools: OpenAiHostedToolsProfile,
}

impl OpenAiModelProfile {
    #[cfg(test)]
    pub(super) fn from_provider_config(config: &Value) -> Result<Self> {
        Self::take_from_config(&mut config.clone())
    }

    pub(super) fn take_from_config(config: &mut Value) -> Result<Self> {
        let capabilities = config.get("capabilities").unwrap_or(&Value::Null);
        if !capabilities.is_null() && !capabilities.is_object() {
            bail!("openai capabilities must be an object");
        }

        let support_verbosity =
            configured_bool(config, capabilities, "support_verbosity")?.unwrap_or(false);
        let verbosity = verbosity_setting(config, "verbosity")?;
        let default_verbosity = verbosity_setting(config, "default_verbosity")?;
        if (verbosity.is_some() || default_verbosity.is_some()) && !support_verbosity {
            bail!("openai verbosity/default_verbosity requires support_verbosity = true");
        }

        let store = optional_bool(config, "store")?.unwrap_or(false);
        let item_ids_enabled = optional_bool(config, "item_ids_enabled")?.unwrap_or(false);
        if store || item_ids_enabled {
            bail!(
                "openai store/item_ids_enabled require provider item ids in canonical history, which Proteus does not support yet"
            );
        }

        let hosted_tools = OpenAiHostedToolsProfile::from_provider_config(config, capabilities)?;

        Ok(Self {
            supports_image_input: configured_bool(config, capabilities, "supports_image_input")?
                .unwrap_or(false),
            supports_parallel_tool_calls: configured_bool(
                config,
                capabilities,
                "supports_parallel_tool_calls",
            )?
            .unwrap_or(false),
            supports_freeform_tools: configured_bool(
                config,
                capabilities,
                "supports_freeform_tools",
            )?
            .unwrap_or(false),
            supports_json_schema: configured_bool(config, capabilities, "supports_json_schema")?
                .unwrap_or(false),
            supports_reasoning_config: configured_bool(
                config,
                capabilities,
                "supports_reasoning_config",
            )?
            .unwrap_or(false),
            supports_compaction: configured_bool(config, capabilities, "supports_compaction")?
                .unwrap_or_else(|| super::default_compaction_support(config)),
            max_input_tokens: config.get("max_input_tokens").and_then(input_token_limit),
            verbosity: verbosity.or(default_verbosity),
            service_tier: optional_non_empty_string(config, "service_tier")?.map(str::to_owned),
            client_metadata: take_string_map(config, "client_metadata")?,
            hosted_tools,
        })
    }

    pub fn capabilities(&self) -> ModelCapabilities {
        ModelCapabilities::empty()
            .with_tools(true)
            .with_image_input(self.supports_image_input)
            .with_parallel_tool_calls(self.supports_parallel_tool_calls)
            .with_freeform_tools(self.supports_freeform_tools)
            .with_json_schema(self.supports_json_schema)
            .with_system_role(true)
            .with_developer_role(true)
            .with_cache_hints(true)
            .with_reasoning_config(self.supports_reasoning_config)
            .with_compaction(self.supports_compaction)
            .with_streaming(true)
            .with_provider_hosted_tools(self.hosted_tools.supported_kinds().to_vec())
            .with_max_input_tokens(self.max_input_tokens)
    }

    pub fn effective_verbosity(&self) -> Option<&str> {
        self.verbosity
    }
}

/// A missing or invalid optional API limit is unknown. Codex rejects an explicit invalid limit.
pub(super) fn input_token_limit(value: &Value) -> Option<u32> {
    u32::try_from(value.as_u64()?).ok().filter(|n| *n > 0)
}

pub(in crate::adapters) fn configured_bool(
    config: &Value,
    capabilities: &Value,
    key: &str,
) -> Result<Option<bool>> {
    if let Some(value) = capabilities.get(key) {
        return value
            .as_bool()
            .map(Some)
            .ok_or_else(|| anyhow::anyhow!("openai capabilities.{key} must be a boolean"));
    }
    optional_bool(config, key)
}

fn optional_bool(config: &Value, key: &str) -> Result<Option<bool>> {
    config
        .get(key)
        .map(|value| {
            value
                .as_bool()
                .ok_or_else(|| anyhow::anyhow!("openai {key} must be a boolean"))
        })
        .transpose()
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
                .ok_or_else(|| anyhow::anyhow!("openai {key} must be one of: {}", ALLOWED.join(", ")))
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

        assert!(!profile.supports_parallel_tool_calls);
        assert!(!profile.supports_freeform_tools);
        assert!(!profile.supports_json_schema);
        assert!(!profile.supports_reasoning_config);
        assert_eq!(profile.effective_verbosity(), None);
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

        assert!(profile.supports_parallel_tool_calls);
        assert!(profile.supports_freeform_tools);
        assert!(profile.supports_json_schema);
        assert!(profile.supports_reasoning_config);
        assert_eq!(profile.effective_verbosity(), Some("low"));
        assert_eq!(profile.service_tier.as_deref(), Some("priority"));
        assert_eq!(profile.client_metadata["session_id"], "session-1");

        config["verbosity"] = json!("high");
        let profile = OpenAiModelProfile::from_provider_config(&config).unwrap();
        assert_eq!(profile.effective_verbosity(), Some("high"));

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
