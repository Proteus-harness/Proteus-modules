//! Codex /models metadata stays inside the provider; no remote instructions
//! or capabilities are imported into the configured Proteus assembly.
use std::{collections::BTreeMap, sync::Arc, time::Duration};

use anyhow::{Context, Result, bail};
use proteus_contracts::contracts::{ModelCatalog, ModelCatalogEntry};
use serde::{Deserialize, Deserializer, de::Visitor};
use serde_json::Value;

use super::{OpenAiResponsesClient, catalog_display_name};
use crate::adapters::codex_auth::{CODEX_CLIENT_VERSION, CodexAuth};

const CACHE_TTL: Duration = Duration::from_secs(300);

/// Accepts a plain `MAJOR.MINOR.PATCH` version, as upstream sends it.
pub(super) fn validate_client_version(version: &str) -> Result<()> {
    // An extra dot stays in the third field, which then fails the digit check.
    let valid_parts = version
        .splitn(3, '.')
        .filter(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
        .count();
    if valid_parts != 3 {
        bail!("openai_codex client_version must look like 0.163.0");
    }
    Ok(())
}

#[derive(Deserialize)]
struct ModelsResponse {
    models: Vec<RemoteModel>,
}

// The public catalog and the provider-only preferences expire atomically.
// An inference request can borrow the shared snapshot without cloning every
// model description or exposing subscription fields in the public contract.
#[derive(Debug)]
pub(super) struct Catalog {
    pub(super) public: ModelCatalog,
    pub(super) multi_agent_efforts: BTreeMap<String, String>,
}

impl Catalog {
    pub(super) fn ultra_effort(&self, model: &str) -> &str {
        let Some(entry) = self.public.models.iter().find(|entry| entry.id == model) else {
            return "medium";
        };
        let levels = &entry.reasoning_efforts;
        if let Some(preferred) = self.multi_agent_efforts.get(model)
            && preferred != "ultra"
            && levels.contains(preferred)
        {
            return preferred;
        }
        if levels.iter().any(|level| level == "max") {
            return "max";
        }
        levels
            .iter()
            .rfind(|level| *level != "ultra")
            .map_or("medium", String::as_str)
    }
}

impl ModelsResponse {
    fn into_catalog(mut self) -> Result<Catalog> {
        // Stable sort still reserves a scratch buffer for a long, already ordered list.
        if !self.models.is_sorted_by_key(|model| model.priority) {
            self.models.sort_by_key(|model| model.priority);
        }
        let mut models = Vec::with_capacity(self.models.len());
        let mut multi_agent_efforts = BTreeMap::new();
        for mut model in self.models {
            if let Some(effort) = model.multi_agent_reasoning_effort.take() {
                multi_agent_efforts.insert(model.slug.clone(), effort);
            }
            models.push(model.into_catalog_entry());
        }
        let public = ModelCatalog { models };
        public.validate().map_err(anyhow::Error::msg)?;
        Ok(Catalog {
            public,
            multi_agent_efforts,
        })
    }
}

#[derive(Deserialize)]
struct RemoteModel {
    slug: String,
    display_name: String,
    description: Option<String>,
    #[serde(rename = "visibility", deserialize_with = "deserialize_hidden")]
    hidden: bool,
    priority: i64,
    default_reasoning_level: Option<String>,
    supported_reasoning_levels: Vec<RemoteEffort>,
    multi_agent_reasoning_effort: Option<String>,
}

// The provider's visibility text is needed only for the canonical flag.
fn deserialize_hidden<'de, D: Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
    struct Hidden;
    impl Visitor<'_> for Hidden {
        type Value = bool;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a string")
        }

        fn visit_str<E: serde::de::Error>(self, visibility: &str) -> Result<bool, E> {
            Ok(visibility != "list")
        }
    }
    deserializer.deserialize_str(Hidden)
}

#[derive(Deserialize)]
struct RemoteEffort {
    effort: String,
}

impl RemoteModel {
    fn into_catalog_entry(self) -> ModelCatalogEntry {
        let display_name = catalog_display_name(Some(self.display_name), &self.slug);
        ModelCatalogEntry {
            id: self.slug,
            display_name,
            description: self.description,
            hidden: self.hidden,
            reasoning_efforts: self
                .supported_reasoning_levels
                .into_iter()
                .map(|level| level.effort)
                .collect(),
            default_reasoning_effort: self.default_reasoning_level,
        }
    }
}

impl OpenAiResponsesClient {
    fn catalog_client_version(&self) -> &str {
        self.secret_config
            .get("client_version")
            .and_then(Value::as_str)
            .unwrap_or(CODEX_CLIENT_VERSION)
    }

    pub(super) async fn codex_catalog(&self) -> Result<Option<ModelCatalog>> {
        let Some(auth) = &self.codex_auth else {
            return Ok(None);
        };
        Ok(Some(self.subscription_catalog(auth).await?.public.clone()))
    }

    pub(super) async fn subscription_catalog(&self, auth: &CodexAuth) -> Result<Arc<Catalog>> {
        super::codex_metadata::get_or_refresh(
            &self.catalog_cache,
            CACHE_TTL,
            "ChatGPT model catalog timed out",
            async {
                let response =
                    super::transport::send_metadata_request(auth, "model catalog", || {
                        self.http
                            .get(format!("{}/models", self.base_url))
                            .query(&[("client_version", self.catalog_client_version())])
                    })
                    .await?;
                let response: ModelsResponse = response
                    .json()
                    .await
                    .context("invalid ChatGPT model catalog response")?;
                response.into_catalog().map(Arc::new)
            },
        )
        .await
    }
}

#[cfg(test)]
mod catalog_labels {
    use super::*;

    #[test]
    fn blank_names_use_the_slug_without_changing_catalog_data() {
        for label in ["", " \t", "\u{0085}\u{2003}", "  GPT Пример 🦀\t "] {
            let model = serde_json::from_value::<RemoteModel>(serde_json::json!({
                "slug": "fixture-model",
                "display_name": label,
                "description": "description",
                "visibility": "hidden",
                "priority": 2,
                "supported_reasoning_levels": [{ "effort": "low" }, { "effort": "high" }],
                "default_reasoning_level": "high"
            }))
            .unwrap();
            assert_eq!(model.priority, 2);
            let entry = model.into_catalog_entry();
            assert_eq!(entry.id, "fixture-model");
            assert_eq!(entry.description.as_deref(), Some("description"));
            assert!(entry.hidden);
            assert_eq!(entry.reasoning_efforts, ["low", "high"]);
            assert_eq!(entry.default_reasoning_effort.as_deref(), Some("high"));
            assert_eq!(
                entry.display_name,
                if label.trim().is_empty() {
                    "fixture-model"
                } else {
                    label
                }
            );
        }
    }

    #[test]
    fn a_missing_name_is_still_rejected_as_an_invalid_wire_shape() {
        let result = serde_json::from_value::<RemoteModel>(serde_json::json!({
            "slug": "fixture-model",
            "visibility": "list",
            "priority": 2,
            "supported_reasoning_levels": []
        }));
        assert!(result.is_err());
    }
}
