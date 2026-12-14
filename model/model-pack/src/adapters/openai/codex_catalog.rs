//! Codex /models metadata stays inside the provider; no remote instructions
//! or capabilities are imported into the configured Proteus assembly.
use std::{borrow::Cow, collections::BTreeMap, sync::Arc, time::Duration};

use anyhow::{Context, Result, bail};
use proteus_contracts::contracts::{ModelCatalog, ModelCatalogEntry};
use serde::Deserialize;
use serde_json::Value;

use super::{OpenAiResponsesClient, catalog_display_name};
use crate::adapters::codex_auth::CODEX_CLIENT_VERSION;

const CACHE_TTL: Duration = Duration::from_secs(300);

/// Accepts a plain `MAJOR.MINOR.PATCH` version, as upstream sends it.
pub(super) fn take_client_version(config: &mut Value) -> Result<Cow<'static, str>> {
    let version = match config.get_mut("client_version") {
        None => return Ok(Cow::Borrowed(CODEX_CLIENT_VERSION)),
        Some(Value::String(version)) => version,
        Some(_) => bail!("openai_codex client_version must be a string"),
    };
    // An extra dot stays in the third field, which then fails the digit check.
    let valid_parts = version
        .splitn(3, '.')
        .filter(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
        .count();
    if valid_parts != 3 {
        bail!("openai_codex client_version must look like 0.163.0");
    }
    Ok(Cow::Owned(std::mem::take(version)))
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
            && !matches!(preferred.as_str(), "ultra" | "persistent")
            && levels.contains(preferred)
        {
            return preferred;
        }
        if levels.iter().any(|level| level == "max") {
            return "max";
        }
        levels
            .iter()
            .rfind(|level| !matches!(level.as_str(), "ultra" | "persistent"))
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
        for row in self.models {
            if let Some(effort) = row.multi_agent_reasoning_effort {
                multi_agent_efforts.insert(row.slug.clone(), effort);
            }
            models.push(ModelCatalogEntry {
                display_name: catalog_display_name(Some(row.display_name), &row.slug),
                id: row.slug,
                description: row.description,
                hidden: !matches!(row.visibility, Visibility::Listed),
                reasoning_efforts: row
                    .supported_reasoning_levels
                    .into_iter()
                    .map(|level| level.effort)
                    .collect(),
                default_reasoning_effort: row.default_reasoning_level,
            });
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
    visibility: Visibility,
    priority: i64,
    default_reasoning_level: Option<String>,
    supported_reasoning_levels: Vec<RemoteEffort>,
    multi_agent_reasoning_effort: Option<String>,
}

// JSON string only. Unknown visibility tags stay hidden without retaining their text.
#[derive(Deserialize)]
#[serde(field_identifier, expecting = "a string")]
enum Visibility {
    #[serde(rename = "list")]
    Listed,
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct RemoteEffort {
    effort: String,
}

impl OpenAiResponsesClient {
    pub(super) async fn codex_catalog(&self) -> Result<Option<ModelCatalog>> {
        let Some(codex) = &self.codex else {
            return Ok(None);
        };
        Ok(Some(self.subscription_catalog(codex).await?.public.clone()))
    }

    pub(super) async fn subscription_catalog(
        &self,
        codex: &super::Subscription,
    ) -> Result<Arc<Catalog>> {
        super::codex_metadata::get_or_refresh(
            &codex.catalog,
            CACHE_TTL,
            "ChatGPT model catalog timed out",
            async {
                let response =
                    super::transport::send_metadata_request(&codex.auth, "model catalog", || {
                        self.http
                            .get(format!("{}/models", self.base_url))
                            .query(&[("client_version", codex.client_version.as_ref())])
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
                "default_reasoning_level": "high",
                "multi_agent_reasoning_effort": "low"
            }))
            .unwrap();
            assert_eq!(model.priority, 2);
            let models = vec![model];
            let catalog = ModelsResponse { models }.into_catalog().unwrap();
            assert_eq!(catalog.ultra_effort("fixture-model"), "low");
            let entry = &catalog.public.models[0];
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
