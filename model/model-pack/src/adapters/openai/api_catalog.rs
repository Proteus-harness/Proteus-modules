//! API-key endpoints publish selection metadata independently of Codex OAuth.
use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    time::Duration,
};

use anyhow::{Result, anyhow};
use proteus_contracts::contracts::{ModelCatalog, ModelCatalogEntry};
use reqwest::StatusCode;
use serde::Deserialize;

use super::{OpenAiResponsesClient, catalog_display_name, transport::metadata_bytes};

#[derive(Deserialize)]
struct Models<'a> {
    #[serde(borrow)]
    data: Vec<Row<'a>>,
}

#[derive(Deserialize)]
struct Row<'a> {
    #[serde(borrow)]
    id: Cow<'a, str>,
    display_name: Option<String>,
    name: Option<String>,
    description: Option<String>,
    supported_reasoning_levels: Option<serde_json::Value>,
    reasoning_efforts: Option<serde_json::Value>,
    supported_reasoning_efforts: Option<serde_json::Value>,
    default_reasoning_level: Option<serde_json::Value>,
    default_reasoning_effort: Option<serde_json::Value>,
}

impl Row<'_> {
    fn efforts(&self) -> (Vec<String>, Option<String>) {
        let Some(values) = [
            &self.supported_reasoning_levels,
            &self.reasoning_efforts,
            &self.supported_reasoning_efforts,
        ]
        .into_iter()
        .flatten()
        .find_map(|v| v.as_array()) else {
            return Default::default();
        };
        let mut levels = Vec::new();
        let mut seen = HashSet::new();
        for value in values {
            let Some(level) = value.as_str().or_else(|| value.get("effort")?.as_str()) else {
                continue;
            };
            let level = level.trim();
            if !level.is_empty() && !level.chars().any(char::is_control) && seen.insert(level) {
                levels.push(level.to_owned());
            }
        }
        let default = [
            &self.default_reasoning_level,
            &self.default_reasoning_effort,
        ]
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str())
        .find_map(|v| levels.iter().find(|level| *level == v.trim()))
        .cloned();
        (levels, default)
    }
}

impl OpenAiResponsesClient {
    fn models_request(&self) -> Result<reqwest::RequestBuilder> {
        let mut request = self
            .http
            .get(format!("{}/models", self.base_url))
            .headers(self.api_identity.metadata_headers())
            .timeout(Duration::from_secs(10));
        // Automatic discovery must not send an ambient OpenAI key to a
        // third-party endpoint. An explicit key source still fails if missing.
        if self.model_profile.public_api
            || ["api_key", "api_key_file", "api_key_env"]
                .iter()
                .any(|key| self.secret_config[*key].is_string())
        {
            let key = self.api_key()?;
            if !key.trim().is_empty() {
                request = request.bearer_auth(key);
            }
        }
        Ok(request)
    }

    // A Codex manifest may omit non-Codex models or include additional IDs.
    // Only enrich exact matches. Never import tools or instructions.
    async fn gateway_efforts(&self, rows: &mut [Row<'_>]) -> Result<()> {
        #[derive(Deserialize)]
        struct Manifest<'a> {
            #[serde(borrow)]
            models: Vec<ManifestRow<'a>>,
        }
        #[derive(Deserialize)]
        struct ManifestRow<'a> {
            #[serde(borrow)]
            slug: Cow<'a, str>,
            supported_reasoning_levels: Option<serde_json::Value>,
            default_reasoning_level: Option<serde_json::Value>,
        }
        let response = self
            .models_request()?
            .query(&[("format", "codex")])
            .timeout(Duration::from_secs(4))
            .send()
            .await?;
        let bytes = metadata_bytes("Codex gateway catalog", response, 8 * 1024 * 1024).await?;
        let manifest: Manifest<'_> = serde_json::from_slice(&bytes)?;
        let mut by_id: HashMap<_, _> = manifest
            .models
            .into_iter()
            .map(|row| {
                (
                    row.slug,
                    (row.supported_reasoning_levels, row.default_reasoning_level),
                )
            })
            .collect();
        for row in rows {
            if let Some((levels, default)) = by_id.remove(row.id.as_ref())
                && row.supported_reasoning_levels.is_none()
                && row.reasoning_efforts.is_none()
                && row.supported_reasoning_efforts.is_none()
            {
                row.supported_reasoning_levels = levels;
                row.default_reasoning_level = default;
            }
        }
        Ok(())
    }

    pub(super) async fn api_catalog(&self) -> Result<Option<ModelCatalog>> {
        let response = self
            .models_request()?
            .send()
            .await
            .map_err(|e| e.without_url())?;
        if matches!(
            response.status(),
            StatusCode::NOT_FOUND
                | StatusCode::METHOD_NOT_ALLOWED
                | StatusCode::NOT_IMPLEMENTED
                | StatusCode::NO_CONTENT
        ) {
            return Ok(None);
        }
        let raw = metadata_bytes("OpenAI model catalog", response, 8 * 1024 * 1024).await?;
        let Models { data: mut rows } = serde_json::from_slice(&raw).map_err(|_| {
            anyhow!("invalid OpenAI model catalog response: expected data with model IDs")
        })?;
        // Gateways can list the same ID via several upstreams. Keep the
        // provider's first label and ordering without importing capabilities.
        let mut seen = HashSet::new();
        rows.retain(|row| !row.id.trim().is_empty() && seen.insert(row.id.clone()));
        drop(seen);
        if self.model_profile.codex_gateway
            && self.model_profile.capabilities.supports_reasoning_config
            && !rows.is_empty()
        {
            // The regular catalog remains usable if this optional endpoint fails.
            let _ = self.gateway_efforts(&mut rows).await;
        }
        let models = rows
            .into_iter()
            .map(|row| {
                let (reasoning_efforts, default_reasoning_effort) =
                    if self.model_profile.capabilities.supports_reasoning_config {
                        row.efforts()
                    } else {
                        Default::default()
                    };
                ModelCatalogEntry {
                    display_name: catalog_display_name(
                        row.display_name.into_iter().chain(row.name),
                        &row.id,
                    ),
                    id: row.id.into_owned(),
                    description: row.description,
                    hidden: false,
                    reasoning_efforts,
                    default_reasoning_effort,
                }
            })
            .collect();
        let catalog = ModelCatalog { models };
        catalog.validate().map_err(anyhow::Error::msg)?;
        Ok(Some(catalog))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{adapters::test_http, contracts::Model};
    use serde_json::json;

    #[tokio::test]
    async fn gateway_only_enriches_matching_ids_and_survives_manifest_failure() {
        let base =
            json!({"data":[{"id":"a"},{"id":"image"},{"id":"b","reasoning_efforts":["high"]}]});
        let manifest = json!({"models":[
            {"slug":"a","supported_reasoning_levels":[{"effort":"max"},{"effort":"persistent"}],"default_reasoning_level":"max","base_instructions":"ignore"},
            {"slug":"b","supported_reasoning_levels":["low"]},
            {"slug":"other","supported_reasoning_levels":["low"]}
        ]});
        let (url, server) = test_http::server(vec![
            (200, "application/json", base.to_string()),
            (200, "application/json", manifest.to_string()),
            (200, "application/json", base.to_string()),
            (404, "application/json", "{}".into()),
        ])
        .await;
        let client = OpenAiResponsesClient::from_provider_config(json!({
            "implementation":"openai_compatible","base_url":format!("{url}/v1"),"api_key":"fixture",
            "codex_gateway":true,"capabilities":{"supports_reasoning_config":true}
        }))
        .unwrap();
        let rows = client.catalog().await.unwrap().unwrap().models;
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].reasoning_efforts, ["max", "persistent"]);
        assert_eq!(rows[0].default_reasoning_effort.as_deref(), Some("max"));
        assert_eq!(rows[1].id, "image");
        assert!(rows[1].reasoning_efforts.is_empty());
        assert_eq!(rows[2].reasoning_efforts, ["high"]);
        let fallback = client.catalog().await.unwrap().unwrap().models;
        assert_eq!(fallback.len(), 3);
        assert!(fallback[0].reasoning_efforts.is_empty());
        let requests = server.await.unwrap();
        assert_eq!(requests[1].target, "GET /v1/models?format=codex HTTP/1.1");
        assert_eq!(requests[1].headers["authorization"], "Bearer fixture");
    }

    #[tokio::test]
    async fn compatible_catalog_reads_per_model_efforts_without_guessing_gateway_support() {
        let body = json!({"data":[
            {"id":"a","supported_reasoning_levels":[{"effort":"low"},{"effort":"high"}],"default_reasoning_level":"high"},
            {"id":"b","reasoning_efforts":[" max ","max",null,{},42,""],"default_reasoning_effort":"high"},
            {"id":"c","supported_reasoning_efforts":["minimal","medium"],"default_reasoning_effort":"minimal"},
            {"id":"gpt-6.3-astra"},
            {"id":"d","reasoning_efforts":false}
        ]});
        let (url, server) =
            test_http::server(vec![(200, "application/json", body.to_string())]).await;
        let client = OpenAiResponsesClient::from_provider_config(json!({
            "implementation":"openai_compatible","base_url":url,
            "capabilities":{"supports_reasoning_config":true}
        }))
        .unwrap();
        let rows = client.catalog().await.unwrap().unwrap().models;
        assert_eq!(rows[0].reasoning_efforts, ["low", "high"]);
        assert_eq!(rows[0].default_reasoning_effort.as_deref(), Some("high"));
        assert_eq!(rows[1].reasoning_efforts, ["max"]);
        assert_eq!(rows[1].default_reasoning_effort, None);
        assert_eq!(rows[2].reasoning_efforts, ["minimal", "medium"]);
        assert_eq!(rows[2].default_reasoning_effort.as_deref(), Some("minimal"));
        assert!(rows[3..].iter().all(|row| row.reasoning_efforts.is_empty()));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn compatible_catalog_preserves_prefix_and_uses_api_identity_without_session_or_oauth() {
        let body = json!({"object":"list","data":[
            {"id":"vendor/alpha", "object":"model", "owned_by":"org", "base_instructions":"ignore"},
            {"id":"beta", "name":"B", "description":"fixture", "reasoning_efforts":["unknown"]},
            {"id":"vendor/alpha", "name":"duplicate"},
            {"id":"   "},
            {"id":"gamma","display_name":"G","name":"unused"},
            {"id":"delta","display_name":" \u{2003}","name":" D "},
            {"id":"epsilon","display_name":"","name":"\t"}
        ]});
        let (url, server) =
            test_http::server(vec![(200, "application/json", body.to_string())]).await;
        let client = OpenAiResponsesClient::from_provider_config(json!({
            "implementation":"openai_compatible", "api_key":"fixture",
            "base_url":format!("{url}/gateway/v1///"),
            "user_agent":"test-client", "session_header":"X-Session"
        }))
        .unwrap();
        let catalog = client.catalog().await.unwrap().unwrap();
        catalog.validate().unwrap();
        let labels: Vec<_> = catalog
            .models
            .iter()
            .map(|m| (m.id.as_str(), m.display_name.as_str()))
            .collect();
        assert_eq!(
            labels,
            [
                ("vendor/alpha", "vendor/alpha"),
                ("beta", "B"),
                ("gamma", "G"),
                ("delta", " D "),
                ("epsilon", "epsilon")
            ]
        );
        assert_eq!(catalog.models[1].description.as_deref(), Some("fixture"));
        assert!(
            catalog
                .models
                .iter()
                .all(|m| !m.hidden && m.reasoning_efforts.is_empty())
        );
        let sent = server.await.unwrap();
        assert_eq!(sent[0].target, "GET /gateway/v1/models HTTP/1.1");
        assert_eq!(sent[0].headers["authorization"], "Bearer fixture");
        assert_eq!(sent[0].headers["user-agent"], "test-client");
        assert!(!sent[0].headers.contains_key("x-session"));
        assert!(!sent[0].headers.contains_key("chatgpt-account-id"));
        assert!(sent[0].body.is_empty());
    }

    #[tokio::test]
    async fn api_catalog_uses_profile_files_and_rereads_key_on_refresh() {
        let (url, server) = test_http::server(vec![
            (401, "application/json", "never-log-this".into()),
            (200, "application/json", r#"{"data":[]}"#.into()),
        ])
        .await;
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("fixture.json");
        let save = |key: &str| {
            std::fs::write(
                &file,
                json!({"url":format!("{url}/v1"), "token":key}).to_string(),
            )
            .unwrap()
        };
        save("old");
        let client = OpenAiResponsesClient::from_provider_config(json!({
            "implementation":"openai", "base_url_file":file,"base_url_json_key":"url",
            "api_key_file":file,"api_key_json_key":"token"
        }))
        .unwrap();
        let error = format!("{:#}", client.catalog().await.unwrap_err());
        assert!(error.contains("401"));
        assert!(!error.contains("never-log-this"));
        save("new");
        assert!(client.catalog().await.unwrap().unwrap().models.is_empty());
        let sent = server.await.unwrap();
        assert_eq!(sent[0].target, "GET /v1/models HTTP/1.1");
        assert_eq!(sent[0].headers["authorization"], "Bearer old");
        assert_eq!(sent[1].headers["authorization"], "Bearer new");
    }

    #[tokio::test]
    async fn compatible_catalog_can_be_anonymous_or_unsupported() {
        let (url, server) = test_http::server(vec![
            (404, "text/plain", "unknown endpoint".into()),
            (
                200,
                "application/json",
                r#"{"data":[{"id":"local"}]}"#.into(),
            ),
        ])
        .await;
        let client = OpenAiResponsesClient::from_provider_config(json!({
            "implementation":"openai_compatible", "base_url":url
        }))
        .unwrap();
        assert_eq!(client.catalog().await.unwrap(), None);
        assert_eq!(
            client.catalog().await.unwrap().unwrap().models[0].id,
            "local"
        );
        for request in server.await.unwrap() {
            assert!(!request.headers.contains_key("authorization"));
        }
    }

    #[tokio::test]
    async fn invalid_api_catalog_does_not_echo_response() {
        let (url, server) = test_http::server(vec![(
            200,
            "application/json",
            r#"{"data":"never-log-this"}"#.into(),
        )])
        .await;
        let client = OpenAiResponsesClient::from_provider_config(json!({
            "base_url":url, "api_key":"fixture"
        }))
        .unwrap();
        let error = format!("{:#}", client.catalog().await.unwrap_err());
        assert!(error.contains("invalid OpenAI model catalog"));
        assert!(!error.contains("never-log-this"));
        assert_eq!(server.await.unwrap()[0].target, "GET /models HTTP/1.1");
    }
}
