//! Codex /models metadata stays inside the provider; no remote instructions
//! or capabilities are imported into the configured Proteus assembly.
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use proteus_contracts::contracts::{ModelCatalog, ModelCatalogEntry};
use serde::{Deserialize, Deserializer, de::Visitor};
use serde_json::Value;

use super::OpenAiResponsesClient;
use crate::adapters::{codex_auth::CODEX_CLIENT_VERSION, usable_catalog_label};

pub(super) type CatalogCache = tokio::sync::Mutex<Option<(Instant, ModelCatalog)>>;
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
        let display_name = if usable_catalog_label(&self.display_name) {
            self.display_name
        } else {
            self.slug.clone()
        };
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
        tokio::time::timeout(Duration::from_secs(30), async {
            // The caller's total budget includes coalescing behind another
            // reader, not only the HTTP request after acquiring the cache.
            let mut cache = self.catalog_cache.lock().await;
            if let Some((fetched, catalog)) = &*cache {
                if fetched.elapsed() < CACHE_TTL {
                    return Ok(Some(catalog.clone()));
                }
            }
            let response = super::transport::send_metadata_request(auth, "model catalog", || {
                self.http
                    .get(format!("{}/models", self.base_url))
                    .query(&[("client_version", self.catalog_client_version())])
            })
            .await?;
            let mut response: ModelsResponse = response
                .json()
                .await
                .context("invalid ChatGPT model catalog response")?;
            response.models.sort_by_key(|model| model.priority);
            let catalog = ModelCatalog {
                models: response
                    .models
                    .into_iter()
                    .map(RemoteModel::into_catalog_entry)
                    .collect(),
            };
            catalog.validate().map_err(anyhow::Error::msg)?;
            *cache = Some((Instant::now(), catalog.clone()));
            Ok(Some(catalog))
        })
        .await
        .context("ChatGPT model catalog timed out")?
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
