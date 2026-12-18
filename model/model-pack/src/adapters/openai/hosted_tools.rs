use std::collections::BTreeSet;

use anyhow::{Result, bail};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::domain::{
    FileSearchHostedToolConfig, HostedToolConfig, HostedToolKind, ToolSafety, ToolSpec,
    ToolSurface, WebSearchContextSize, WebSearchHostedToolConfig,
};

#[derive(Debug, Clone, Default)]
pub(super) struct OpenAiHostedToolsProfile {
    enabled: Vec<HostedToolConfig>,
    pub(super) max_tool_calls: Option<u32>,
}

impl OpenAiHostedToolsProfile {
    pub(super) fn from_provider_config(
        config: &Value,
        supported_kinds: &[HostedToolKind],
    ) -> Result<Self> {
        let Some(raw) = config.get("hosted_tools") else {
            return Ok(Self::default());
        };
        let raw = RawHostedTools::deserialize(raw)
            .map_err(|error| anyhow::anyhow!("invalid openai hosted_tools config: {error}"))?;

        if raw.max_tool_calls == Some(0) {
            bail!("openai hosted_tools.max_tool_calls must be greater than zero");
        }

        let mut enabled = Vec::new();
        if let Some(web_search) = raw.web_search {
            require_capability(supported_kinds, HostedToolKind::WebSearch)?;
            validate_domains("allowed_domains", &web_search.allowed_domains)?;
            validate_domains("blocked_domains", &web_search.blocked_domains)?;
            enabled.push(HostedToolConfig::WebSearch {
                config: WebSearchHostedToolConfig::new(
                    web_search.search_context_size,
                    web_search.allowed_domains,
                    web_search.blocked_domains,
                    web_search.external_web_access,
                    web_search.include_sources,
                ),
            });
        }
        if let Some(file_search) = raw.file_search {
            require_capability(supported_kinds, HostedToolKind::FileSearch)?;
            validate_vector_store_ids(&file_search.vector_store_ids)?;
            if file_search.max_num_results == Some(0) {
                bail!("openai hosted_tools.file_search.max_num_results must be greater than zero");
            }
            enabled.push(HostedToolConfig::FileSearch {
                config: FileSearchHostedToolConfig::new(
                    file_search.vector_store_ids,
                    file_search.max_num_results,
                    file_search.include_results,
                ),
            });
        }
        if raw.max_tool_calls.is_some() && enabled.is_empty() {
            bail!("openai hosted_tools.max_tool_calls requires at least one enabled hosted tool");
        }

        Ok(Self {
            enabled,
            max_tool_calls: raw.max_tool_calls,
        })
    }

    pub(super) fn specs(&self) -> Vec<ToolSpec> {
        // The worker keeps the configuration, not copies of the static schema and metadata.
        self.enabled.iter().cloned().map(hosted_spec).collect()
    }
}

#[derive(Debug, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct RawHostedTools {
    max_tool_calls: Option<u32>,
    web_search: Option<RawWebSearch>,
    file_search: Option<RawFileSearch>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct RawWebSearch {
    search_context_size: Option<WebSearchContextSize>,
    include_sources: bool,
    allowed_domains: Vec<String>,
    blocked_domains: Vec<String>,
    external_web_access: Option<bool>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct RawFileSearch {
    vector_store_ids: Vec<String>,
    max_num_results: Option<u32>,
    include_results: bool,
}

pub(super) fn parse_supported_kinds(capabilities: &Value) -> Result<Vec<HostedToolKind>> {
    let Some(value) = capabilities.get("hosted_tools") else {
        return Ok(Vec::new());
    };
    let values = value
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("openai capabilities.hosted_tools must be an array"))?;
    let kinds = checked_supported_kinds(values, |message| {
        anyhow::anyhow!("openai capabilities.hosted_tools {message}")
    })?;
    let mut supported = Vec::with_capacity(values.len());
    supported.extend(kinds);
    Ok(supported)
}

// Validate eagerly, but format diagnostics only for the consumer that reports them.
// The form ignores the canonical-order iterator to keep the user's display order.
pub(in crate::adapters) fn checked_supported_kinds<E>(
    values: &[Value],
    error: impl Fn(std::fmt::Arguments<'_>) -> E,
) -> Result<impl Iterator<Item = HostedToolKind>, E> {
    // Capability order follows the canonical HostedToolKind order.
    const KNOWN: &[HostedToolKind] = &[HostedToolKind::WebSearch, HostedToolKind::FileSearch];
    let mut seen = [false; KNOWN.len()];
    for value in values {
        let value = value
            .as_str()
            .ok_or_else(|| error(format_args!("entries must be strings")))?;
        let Some(index) = KNOWN.iter().position(|kind| kind.as_str() == value) else {
            return Err(error(format_args!("contains unsupported kind '{value}'")));
        };
        if std::mem::replace(&mut seen[index], true) {
            return Err(error(format_args!("contains duplicate '{value}'")));
        }
    }
    Ok(KNOWN
        .iter()
        .copied()
        .zip(seen)
        .filter_map(|(kind, seen)| seen.then_some(kind)))
}

fn require_capability(supported: &[HostedToolKind], kind: HostedToolKind) -> Result<()> {
    if supported.contains(&kind) {
        Ok(())
    } else {
        bail!(
            "openai hosted_tools.{} requires capabilities.hosted_tools to include '{}'",
            kind.as_str(),
            kind.as_str()
        )
    }
}

fn validate_domains(field: &str, domains: &[String]) -> Result<()> {
    if domains.len() > 100 {
        bail!("openai hosted_tools.web_search.{field} supports at most 100 domains");
    }
    validate_distinct(domains, format_args!("web_search.{field}"), |domain| {
        let trimmed = domain.trim();
        if trimmed.is_empty() || trimmed.contains("://") || trimmed.contains('/') {
            bail!("openai hosted_tools.web_search.{field} entries must be bare non-empty domains");
        }
        if trimmed != domain {
            bail!(
                "openai hosted_tools.web_search.{field} entries must not contain surrounding whitespace"
            );
        }
        Ok(())
    })
}

fn validate_vector_store_ids(ids: &[String]) -> Result<()> {
    if ids.is_empty() {
        bail!("openai hosted_tools.file_search.vector_store_ids must not be empty");
    }
    validate_distinct(ids, format_args!("file_search.vector_store_ids"), |id| {
        if id.trim().is_empty() || id.trim() != id {
            bail!(
                "openai hosted_tools.file_search.vector_store_ids entries must be non-empty and trimmed"
            );
        }
        Ok(())
    })
}

fn validate_distinct(
    entries: &[String],
    field: std::fmt::Arguments<'_>,
    validate_entry: impl Fn(&str) -> Result<()>,
) -> Result<()> {
    let mut unique = BTreeSet::new();
    for entry in entries {
        validate_entry(entry)?;
        if !unique.insert(entry) {
            bail!("openai hosted_tools.{field} contains duplicate '{entry}'");
        }
    }
    Ok(())
}

fn hosted_spec(config: HostedToolConfig) -> ToolSpec {
    let kind = config.kind();
    let description = match kind {
        HostedToolKind::WebSearch => {
            "Search the web through the model provider and return source-backed current information."
        }
        HostedToolKind::FileSearch => {
            "Search configured provider-managed vector stores and cite matching files."
        }
        _ => "Use a configured tool executed by the model provider.",
    };
    ToolSpec::new(
        kind.as_str(),
        description,
        json!({
            "type": "object",
            "properties": {},
            "additionalProperties": false
        }),
        ToolSafety::Network,
    )
    .with_surface(ToolSurface::provider_hosted(config))
    .with_metadata(json!({
        "category": "provider_hosted",
        "provider": "openai.responses",
        "hot": true,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosted_tools_require_capability_and_validate_config_strictly() {
        let missing = OpenAiHostedToolsProfile::from_provider_config(
            &json!({ "hosted_tools": { "web_search": {} } }),
            &[],
        )
        .expect_err("enabled tool without capability must fail");
        assert!(missing.to_string().contains("capabilities.hosted_tools"));

        let unknown = OpenAiHostedToolsProfile::from_provider_config(
            &json!({ "hosted_tools": { "web_search": { "legacy_domains": [] } } }),
            &[HostedToolKind::WebSearch],
        )
        .expect_err("unknown nested config must fail");
        assert!(unknown.to_string().contains("unknown field"));
    }

    #[test]
    fn borrowed_hosted_config_matches_owned_deserialization() {
        for value in [
            Value::Null,
            json!(false),
            json!("hosted"),
            json!([]),
            json!({}),
            json!({"max_tool_calls": 7}),
            json!({"max_tool_calls": -1}),
            json!({"max_tool_calls": 1.5}),
            json!({"max_tool_calls": "bad"}),
            json!({"web_search":{"allowed_domains":["example.test"],"include_sources":true}}),
            json!({"web_search":{"allowed_domains":[false]}}),
            json!({"web_search":{"external_web_access":null}}),
            json!({"web_search":{"search_context_size":"wrong"}}),
            json!({"file_search":{"vector_store_ids":["vs_fixture"],"max_num_results":3}}),
            json!({"file_search":{"vector_store_ids":"vs_fixture"}}),
            json!({"unrecognized":{"payload":"雪".repeat(32_768)}}),
        ] {
            let expected = serde_json::from_value::<RawHostedTools>(value.clone());
            let actual = RawHostedTools::deserialize(&value);
            match (expected, actual) {
                (Ok(expected), Ok(actual)) => {
                    assert_eq!(format!("{actual:?}"), format!("{expected:?}"))
                }
                (Err(expected), Err(actual)) => {
                    assert_eq!(actual.to_string(), expected.to_string())
                }
                pair => panic!("unexpected difference for {value}: {pair:?}"),
            }
        }
    }

    #[test]
    fn configured_specs_are_network_provider_hosted_tools() {
        let model = super::super::model_profile::OpenAiModelProfile::from_provider_config(&json!({
            "capabilities": { "hosted_tools": ["file_search", "web_search"] },
            "hosted_tools": {
                "max_tool_calls": 2,
                "web_search": { "search_context_size": "low", "include_sources": true },
                "file_search": { "vector_store_ids": ["vs_1"], "max_num_results": 3 }
            }
        }))
        .unwrap();

        assert_eq!(
            model.capabilities.provider_hosted_tools,
            [HostedToolKind::WebSearch, HostedToolKind::FileSearch],
        );
        let profile = model.hosted_tools;
        assert_eq!(profile.max_tool_calls, Some(2));
        assert_eq!(profile.specs().len(), 2);
        assert!(profile.specs().iter().all(|spec| {
            matches!(spec.safety, ToolSafety::Network)
                && matches!(spec.surface, ToolSurface::ProviderHosted { .. })
        }));
    }
}
