//! API-key endpoints publish selection metadata independently of Codex OAuth.
use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    fmt,
    time::Duration,
};

use anyhow::{Result, anyhow};
use proteus_contracts::contracts::{ModelCatalog, ModelCatalogEntry};
use reqwest::StatusCode;
use serde::{
    Deserialize, Deserializer,
    de::{SeqAccess, Visitor},
};
use serde_json::Value;

use super::{OpenAiResponsesClient, catalog_display_name, transport::metadata_bytes};

#[derive(Deserialize)]
struct Models<Rows> {
    data: Rows,
}

#[derive(Deserialize)]
struct Row<'a> {
    #[serde(borrow)]
    id: Cow<'a, str>,
    display_name: Option<String>,
    name: Option<String>,
    description: Option<String>,
    supported_reasoning_levels: Option<Value>,
    reasoning_efforts: Option<Value>,
    supported_reasoning_efforts: Option<Value>,
    default_reasoning_level: Option<Value>,
    default_reasoning_effort: Option<Value>,
}

// Release the original JSON before optional I/O. Keep labels separate until
// the result is final: an absent label must not duplicate a long ID in flight.
struct ModelRow {
    id: String,
    labels: [Option<String>; 2],
    description: Option<String>,
    efforts: Efforts,
}

enum Efforts {
    Ready(Vec<String>, Option<String>),
    // Only an absent declaration can be filled from the gateway. Its default
    // replaces default_reasoning_level, not the default_reasoning_effort alias.
    Missing(Option<Value>),
}

impl Efforts {
    fn read(sources: &[Option<Value>], defaults: [Option<Value>; 2]) -> Self {
        let Some(values) = sources.iter().flatten().find_map(Value::as_array) else {
            return Self::Ready(Vec::new(), None);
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
        let default = defaults
            .iter()
            .flatten()
            .filter_map(Value::as_str)
            .find_map(|v| levels.iter().find(|level| *level == v.trim()))
            .cloned();
        Self::Ready(levels, default)
    }
}

// Decode every row with the same Serde rules, then project or discard it
// before reading the next one's metadata. The outer catalog is published
// only after parsing succeeds, including after a malformed late entry.
struct ProjectedRows<const REASONING: bool, const GATEWAY: bool>(Vec<ModelRow>);

impl<'de, const REASONING: bool, const GATEWAY: bool> Deserialize<'de>
    for ProjectedRows<REASONING, GATEWAY>
{
    fn deserialize<D: Deserializer<'de>>(decoder: D) -> Result<Self, D::Error> {
        struct RowsVisitor<const REASONING: bool, const GATEWAY: bool>;
        impl<'de, const REASONING: bool, const GATEWAY: bool> Visitor<'de>
            for RowsVisitor<REASONING, GATEWAY>
        {
            type Value = ProjectedRows<REASONING, GATEWAY>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a sequence of model rows")
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut seen = HashSet::new();
                let mut rows = Vec::new();
                while let Some(row) = seq.next_element::<Row<'de>>()? {
                    // Keep the first complete row, including its label and
                    // effort declaration, but validate discarded rows too.
                    if !row.id.trim().is_empty() && seen.insert(row.id.clone()) {
                        rows.push(row.project(REASONING, GATEWAY));
                    }
                }
                drop(seen);
                rows.shrink_to_fit();
                Ok(ProjectedRows(rows))
            }
        }
        decoder.deserialize_seq(RowsVisitor::<REASONING, GATEWAY>)
    }
}

impl Row<'_> {
    fn project(self, reasoning: bool, codex_gateway: bool) -> ModelRow {
        let sources = [
            self.supported_reasoning_levels,
            self.reasoning_efforts,
            self.supported_reasoning_efforts,
        ];
        let efforts = if !reasoning {
            Efforts::Ready(Vec::new(), None)
        } else if codex_gateway && sources.iter().all(Option::is_none) {
            Efforts::Missing(self.default_reasoning_effort.filter(Value::is_string))
        } else {
            Efforts::read(
                &sources,
                [self.default_reasoning_level, self.default_reasoning_effort],
            )
        };
        ModelRow {
            id: self.id.into_owned(),
            labels: [self.display_name, self.name],
            description: self.description,
            efforts,
        }
    }
}

fn decode_rows<const REASONING: bool, const GATEWAY: bool>(
    raw: &[u8],
) -> serde_json::Result<Vec<ModelRow>> {
    let Models {
        data: ProjectedRows(rows),
    } = serde_json::from_slice::<Models<ProjectedRows<REASONING, GATEWAY>>>(raw)?;
    Ok(rows)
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
    async fn gateway_efforts(&self, rows: &mut [ModelRow]) -> Result<()> {
        let mut missing: HashMap<_, _> = rows
            .iter_mut()
            .filter(|row| matches!(row.efforts, Efforts::Missing(_)))
            .map(|row| (row.id.as_str(), (&mut row.efforts, None)))
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        let response = self
            .models_request()?
            .query(&[("format", "codex")])
            .timeout(Duration::from_secs(4))
            .send()
            .await?;
        let bytes = metadata_bytes("Codex gateway catalog", response, 8 * 1024 * 1024).await?;
        gateway_rows::decode(&bytes, &mut |id, row| {
            if let Some((_, staged)) = missing.get_mut(id) {
                gateway_rows::stage_efforts(staged, row);
            }
        })?;
        // The complete manifest (including trailing data) is accepted before
        // modifying any base entry.
        for (slot, staged) in missing.into_values() {
            if let Some(row) = staged
                && let Efforts::Missing(fallback) = slot
            {
                *slot = Efforts::read(
                    &[row.supported_reasoning_levels],
                    [row.default_reasoning_level, fallback.take()],
                );
            }
        }
        Ok(())
    }

    fn base_catalog(&self, raw: &[u8]) -> Result<Vec<ModelRow>> {
        let rows = match (
            self.model_profile.capabilities.supports_reasoning_config,
            self.model_profile.codex_gateway,
        ) {
            (false, _) => decode_rows::<false, false>(raw),
            (true, false) => decode_rows::<true, false>(raw),
            (true, true) => decode_rows::<true, true>(raw),
        };
        rows.map_err(|_| {
            anyhow!("invalid OpenAI model catalog response: expected data with model IDs")
        })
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
        let mut rows = self.base_catalog(
            &metadata_bytes("OpenAI model catalog", response, 8 * 1024 * 1024).await?,
        )?;
        if self.model_profile.codex_gateway {
            // The regular catalog remains usable if this optional endpoint fails.
            let _ = self.gateway_efforts(&mut rows).await;
        }
        let models = rows
            .into_iter()
            .map(|row| {
                let (reasoning_efforts, default_reasoning_effort) = match row.efforts {
                    Efforts::Ready(levels, default) => (levels, default),
                    Efforts::Missing(_) => Default::default(),
                };
                ModelCatalogEntry {
                    display_name: catalog_display_name(row.labels.into_iter().flatten(), &row.id),
                    id: row.id,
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

    #[test]
    fn streamed_catalog_keeps_serde_sequence_and_shape_rules() {
        let rows = decode_rows::<true, false>(
            br#"[[["seq",null,"friendly","desc",null,[" high ","high"],null,null,"high"]]]"#,
        )
        .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, "seq");
        assert_eq!(rows[0].labels[1].as_deref(), Some("friendly"));
        assert!(
            matches!(&rows[0].efforts, Efforts::Ready(levels, Some(default))
            if levels == &["high"] && default == "high")
        );

        for wire in [
            br#"{"data":[{"id":"valid"}],"data":[]}"#.as_slice(),
            br#"{"data":[{"id":"duplicate"},{"id":"duplicate","description":false}]}"#,
            br#"{"data":[{"id":"valid","reasoning_efforts":[1e999]}]}"#,
            br#"{"data":[{"id":"valid"}]} trailing"#,
        ] {
            assert!(decode_rows::<true, false>(wire).is_err());
            assert!(decode_rows::<false, false>(wire).is_err());
        }
    }

    #[tokio::test]
    async fn catalog_does_not_publish_a_partial_refresh_with_a_bad_late_row() {
        let valid = r#"{"data":[
            {"id":"v\u00e9","name":"first","reasoning_efforts":[" high ","high"]},
            {"id":"vé","name":"duplicate","supported_reasoning_efforts":["low"]},
            {"id":"second","description":"valid later entry","reasoning_efforts":[]}
        ]}"#;
        let bad = valid.replace(
            r#""description":"valid later entry""#,
            r#""description":false"#,
        );
        let (url, server) = test_http::server(vec![
            (200, "application/json", bad),
            (200, "application/json", valid.into()),
        ])
        .await;
        let client = OpenAiResponsesClient::from_provider_config(json!({
            "implementation": "openai_compatible",
            "base_url": url,
            "capabilities": {"supports_reasoning_config":true}
        }))
        .unwrap();
        assert_eq!(
            client.catalog().await.unwrap_err().to_string(),
            "invalid OpenAI model catalog response: expected data with model IDs"
        );
        let result = client.catalog().await.unwrap().unwrap();
        assert_eq!(result.models.len(), 2);
        assert_eq!(result.models[0].id, "vé");
        assert_eq!(result.models[0].display_name, "first");
        assert_eq!(result.models[0].reasoning_efforts, ["high"]);
        assert_eq!(result.models[1].id, "second");
        let requests = server.await.unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests.iter().all(|r| r.target == "GET /models HTTP/1.1"));
    }

    #[tokio::test]
    async fn gateway_skips_complete_catalog_and_only_enriches_missing_rows_on_refresh() {
        let complete = json!({"data":[
            {"id":"a","reasoning_efforts":["high"]}, {"id":"a"}, {"id":"   "},
            {"id":"b","supported_reasoning_efforts":[]},
            {"id":"c","supported_reasoning_levels":false}
        ]});
        let base = json!({"data":[
            {"id":"a","supported_reasoning_levels":null,"default_reasoning_effort":"max"},
            {"id":"image"},{"id":"b","reasoning_efforts":["high"]},
            {"id":"c","supported_reasoning_efforts":[]}
        ]});
        let manifest = json!({"models":[
            {"slug":"a","supported_reasoning_levels":["low"]},
            {"slug":"a","supported_reasoning_levels":[{"effort":"max"},{"effort":"persistent"}],"base_instructions":"ignore"},
            {"slug":"c","supported_reasoning_levels":["low"]},
            {"slug":"b","supported_reasoning_levels":["low"]},
            {"slug":"other","supported_reasoning_levels":["low"]}
        ]});
        let (url, server) = test_http::server(vec![
            (200, "application/json", complete.to_string()),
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
        let first = client.catalog().await.unwrap().unwrap().models;
        assert_eq!(first.len(), 3);
        assert_eq!(first[0].reasoning_efforts, ["high"]);
        let rows = client.catalog().await.unwrap().unwrap().models;
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0].reasoning_efforts, ["max", "persistent"]);
        assert_eq!(rows[0].default_reasoning_effort.as_deref(), Some("max"));
        assert_eq!(rows[1].id, "image");
        assert!(rows[1].reasoning_efforts.is_empty());
        assert_eq!(rows[2].reasoning_efforts, ["high"]);
        assert!(rows[3].reasoning_efforts.is_empty());
        let fallback = client.catalog().await.unwrap().unwrap().models;
        assert_eq!(fallback.len(), 4);
        assert!(fallback[0].reasoning_efforts.is_empty());
        let requests = server.await.unwrap();
        assert_eq!(requests[0].target, "GET /v1/models HTTP/1.1");
        assert_eq!(requests[1].target, "GET /v1/models HTTP/1.1");
        assert_eq!(requests[2].target, "GET /v1/models?format=codex HTTP/1.1");
        assert_eq!(requests[2].headers["authorization"], "Bearer fixture");
    }

    #[tokio::test]
    async fn malformed_unmatched_gateway_row_never_partially_enriches_the_base_catalog() {
        let base = r#"{"data":[{"id":"fixture","default_reasoning_effort":"low"}]}"#;
        let valid = r#"{"models":[{"slug":"fixture","supported_reasoning_levels":["high"]},
            {"slug":"fixture","supported_reasoning_levels":["low"]},{"slug":"unrelated"}]}"#;
        let invalid = valid.replace(r#""slug":"unrelated""#, r#""slug":false"#);
        let (url, server) = test_http::server(vec![
            (200, "application/json", base.to_owned()),
            (200, "application/json", invalid),
            (200, "application/json", base.to_owned()),
            (200, "application/json", valid.to_owned()),
        ])
        .await;
        let client = OpenAiResponsesClient::from_provider_config(json!({
            "implementation": "openai_compatible", "base_url": url,
            "codex_gateway": true, "capabilities": {"supports_reasoning_config":true}
        }))
        .unwrap();
        let fallback = client.catalog().await.unwrap().unwrap().models;
        assert!(fallback[0].reasoning_efforts.is_empty());
        let refreshed = client.catalog().await.unwrap().unwrap().models;
        assert_eq!(refreshed[0].reasoning_efforts, ["low"]);
        assert_eq!(
            refreshed[0].default_reasoning_effort.as_deref(),
            Some("low")
        );
        assert_eq!(server.await.unwrap().len(), 4);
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

mod gateway_rows;
