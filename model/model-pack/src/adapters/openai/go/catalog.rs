use anyhow::{Context, Result, ensure};
use proteus_contracts::contracts::{ModelCatalog, ModelCatalogEntry};
use proteus_contracts::model_standard::ModelCapabilities;
use serde::Deserialize;

#[derive(Debug, Deserialize)]
pub(super) struct Models {
    data: Vec<Entry>,
}

#[derive(Debug, Deserialize)]
pub(super) struct Entry {
    id: String,
    name: Option<String>,
    description: Option<String>,
    #[serde(rename = "type")]
    kind: String,
    status: Option<String>,
    #[serde(default)]
    capabilities: Capabilities,
    #[serde(default)]
    modalities: Modalities,
    #[serde(default)]
    limit: Limits,
}

#[derive(Default, Debug, Deserialize)]
struct Modalities {
    #[serde(default, rename = "input", deserialize_with = "image_input_supported")]
    supports_image_input: bool,
}

fn image_input_supported<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<bool, D::Error> {
    #[derive(Deserialize)]
    #[serde(transparent)]
    struct InputKind<'a>(#[serde(borrow)] std::borrow::Cow<'a, str>);

    let input = Vec::<InputKind<'_>>::deserialize(deserializer)?;
    Ok(input
        .iter()
        .any(|InputKind(item)| item == "image" || item.starts_with("image/")))
}
#[derive(Default, Debug, Deserialize)]
struct Limits {
    input: Option<u32>,
    context: Option<u32>,
    output: Option<u32>,
}
#[derive(Default, Debug, Deserialize)]
struct Capabilities {
    #[serde(default)]
    tools: Feature,
    #[serde(default)]
    reasoning: Feature,
    #[serde(default)]
    pub temperature: bool,
    #[serde(default)]
    pub top_p: bool,
}
#[derive(Default, Debug, Deserialize)]
struct Feature {
    #[serde(default)]
    supported: bool,
    #[serde(default)]
    effort: Vec<String>,
}

impl Models {
    pub(super) fn parse(bytes: &[u8]) -> Result<Self> {
        Ok(Self::parse_with_catalog(bytes)?.0)
    }

    pub(super) fn parse_with_catalog(bytes: &[u8]) -> Result<(Self, ModelCatalog)> {
        let mut models: Self =
            serde_json::from_slice(bytes).context("invalid OpenCode Go model list")?;
        models.data.retain(|entry| entry.kind == "chat");
        ensure!(
            !models.data.is_empty(),
            "OpenCode Go model list has no chat models"
        );
        let catalog = models.catalog();
        catalog.validate().map_err(anyhow::Error::msg)?;
        Ok((models, catalog))
    }
    pub(super) fn get(&self, id: &str) -> Option<&Entry> {
        self.data.iter().find(|entry| entry.id == id)
    }
    pub(super) fn catalog(&self) -> ModelCatalog {
        ModelCatalog {
            models: self
                .data
                .iter()
                .map(|entry| ModelCatalogEntry {
                    id: entry.id.clone(),
                    display_name: entry
                        .name
                        .as_deref()
                        .filter(|name| !name.trim().is_empty())
                        .unwrap_or(&entry.id)
                        .to_owned(),
                    description: entry.description.clone(),
                    hidden: entry.status.as_deref() == Some("deprecated"),
                    reasoning_efforts: entry.capabilities.reasoning.effort.clone(),
                    default_reasoning_effort: None,
                })
                .collect(),
        }
    }
}

impl Entry {
    pub(super) fn descriptor(&self) -> ModelCapabilities {
        let tools = self.capabilities.tools.supported;
        let mut caps = ModelCapabilities::empty()
            .with_tools(tools)
            .with_parallel_tool_calls(tools)
            .with_image_input(self.modalities.supports_image_input)
            .with_streaming(true)
            .with_system_role(true)
            .with_developer_role(true)
            .with_cache_hints(true)
            .with_reasoning_config(self.capabilities.reasoning.supported)
            .with_max_input_tokens(self.limit.input.or(self.limit.context));
        caps.max_output_tokens = self.limit.output;
        caps
    }
    pub(super) fn sampling(&self) -> (bool, bool) {
        (self.capabilities.temperature, self.capabilities.top_p)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unusable_display_names_fall_back_to_the_model_id() {
        let raw = br#"{"data":[
            {"id":"missing","type":"chat"},
            {"id":"empty","name":"","type":"chat"},
            {"id":"blank","name":"  \t","type":"chat"},
            {"id":"named","name":"  Model Name  ","type":"chat"}
        ]}"#;
        let (_, catalog) = Models::parse_with_catalog(raw).unwrap();
        let labels: Vec<_> = catalog
            .models
            .iter()
            .map(|entry| (entry.id.as_str(), entry.display_name.as_str()))
            .collect();
        assert_eq!(
            labels,
            [
                ("missing", "missing"),
                ("empty", "empty"),
                ("blank", "blank"),
                ("named", "  Model Name  "),
            ]
        );
    }

    #[test]
    fn image_input_is_projected_without_relaxing_catalog_decoding() {
        let raw = br#"{"data":[
            {"id":"default","type":"chat"},
            {"id":"empty","type":"chat","modalities":{"input":[]}},
            {"id":"image","type":"chat","modalities":{"input":["text","image"]}},
            {"id":"mime","type":"chat","modalities":{"input":["image/png","text"]}},
            {"id":"other","type":"chat","modalities":{"input":["images","Image","audio/image"]}}
        ]}"#;
        let models = Models::parse(raw).unwrap();
        for (id, supported) in [
            ("default", false),
            ("empty", false),
            ("image", true),
            ("mime", true),
            ("other", false),
        ] {
            assert_eq!(
                models.get(id).unwrap().descriptor().supports_image_input,
                supported,
                "{id}"
            );
        }

        // Finding an image capability must not bypass validation of the rest
        // of the list, even on a row later filtered out of the chat catalog.
        let invalid = br#"{"data":[
            {"id":"embed","type":"embedding","modalities":{"input":["image",17]}},
            {"id":"chat","type":"chat"}
        ]}"#;
        let error = Models::parse(invalid).unwrap_err();
        assert_eq!(error.to_string(), "invalid OpenCode Go model list");
        assert!(error.root_cause().to_string().contains("invalid type"));
    }
}
