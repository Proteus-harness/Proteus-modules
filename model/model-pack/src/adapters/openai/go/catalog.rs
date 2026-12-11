use anyhow::{Context, Result, ensure};
use proteus_contracts::contracts::{ModelCatalog, ModelCatalogEntry};
use proteus_contracts::model_standard::ModelCapabilities;
use serde::Deserialize;

use super::super::catalog_display_name;
use std::sync::Arc;

#[derive(Debug)]
pub(super) struct Models {
    catalog: Arc<ModelCatalog>,
    // Build both collections together, and never edit either in place.
    entries: Vec<Entry>,
}

// Tags are inspected during parsing and are not retained in the snapshot.
#[derive(Debug, Deserialize)]
#[serde(transparent)]
struct WireText<'a>(#[serde(borrow)] std::borrow::Cow<'a, str>);

// Keep wire type names, including serde diagnostics, separate from cached state.
mod wire {
    use super::{Capabilities, Deserialize, Limits, Modalities, ModelCatalogEntry, WireText};

    #[derive(Debug, Deserialize)]
    pub(super) struct Models {
        #[serde(deserialize_with = "read_chat_entries")]
        pub(super) data: (Vec<ModelCatalogEntry>, Vec<super::Entry>),
    }

    fn read_chat_entries<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<(Vec<ModelCatalogEntry>, Vec<super::Entry>), D::Error> {
        struct Rows;

        impl<'de> serde::de::Visitor<'de> for Rows {
            type Value = (Vec<ModelCatalogEntry>, Vec<super::Entry>);

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a sequence")
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut rows: A,
            ) -> Result<Self::Value, A::Error> {
                let (mut models, mut entries) = (Vec::new(), Vec::new());
                // Decode every row, even when its kind is filtered out.
                while let Some(row) = rows.next_element::<Entry<'de>>()? {
                    if row.kind == "chat" {
                        let (model, entry) = row.project();
                        models.push(model);
                        entries.push(entry);
                    }
                }
                models.shrink_to_fit();
                entries.shrink_to_fit();
                Ok((models, entries))
            }
        }

        deserializer.deserialize_seq(Rows)
    }

    #[derive(Debug, Deserialize)]
    pub(super) struct Entry<'a> {
        pub(super) id: String,
        pub(super) name: Option<String>,
        pub(super) description: Option<String>,
        #[serde(rename = "type", borrow)]
        pub(super) kind: std::borrow::Cow<'a, str>,
        #[serde(borrow)]
        pub(super) status: Option<WireText<'a>>,
        #[serde(default)]
        pub(super) capabilities: Capabilities,
        #[serde(default)]
        pub(super) modalities: Modalities,
        #[serde(default)]
        pub(super) limit: Limits,
    }
}

#[derive(Debug)]
pub(super) struct Entry {
    supports_tools: bool,
    supports_reasoning: bool,
    temperature: bool,
    top_p: bool,
    supports_image_input: bool,
    max_input_tokens: Option<u32>,
    max_output_tokens: Option<u32>,
}
#[derive(Default, Debug, Deserialize)]
struct Modalities {
    #[serde(default, rename = "input", deserialize_with = "image_input_supported")]
    supports_image_input: bool,
}

fn image_input_supported<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<bool, D::Error> {
    struct ImageInput;
    impl<'de> serde::de::Visitor<'de> for ImageInput {
        type Value = bool;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a sequence")
        }

        fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut input: A) -> Result<bool, A::Error> {
            let mut supports_image = false;
            // Decode the whole array even after a match, to reject invalid entries.
            while let Some(WireText(item)) = input.next_element()? {
                supports_image = supports_image || item == "image" || item.starts_with("image/");
            }
            Ok(supports_image)
        }
    }

    deserializer.deserialize_seq(ImageInput)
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
        let wire::Models {
            data: (models, entries),
        } = serde_json::from_slice(bytes).context("invalid OpenCode Go model list")?;
        ensure!(
            !models.is_empty(),
            "OpenCode Go model list has no chat models"
        );
        let catalog = ModelCatalog { models };
        catalog.validate().map_err(anyhow::Error::msg)?;
        Ok(Self {
            catalog: Arc::new(catalog),
            entries,
        })
    }

    pub(super) fn parse_with_catalog(bytes: &[u8]) -> Result<(Self, Arc<ModelCatalog>)> {
        let models = Self::parse(bytes)?;
        let catalog = Arc::clone(&models.catalog);
        Ok((models, catalog))
    }

    pub(super) fn get(&self, id: &str) -> Option<&Entry> {
        self.catalog
            .models
            .iter()
            .zip(&self.entries)
            .find_map(|(row, entry)| (row.id == id).then_some(entry))
    }

    pub(super) fn catalog(&self) -> ModelCatalog {
        self.catalog.as_ref().clone()
    }
}

impl wire::Entry<'_> {
    fn project(self) -> (ModelCatalogEntry, Entry) {
        let display_name = catalog_display_name(self.name, &self.id);
        let model = ModelCatalogEntry {
            id: self.id,
            display_name,
            description: self.description,
            hidden: self.status.is_some_and(|status| status.0 == "deprecated"),
            reasoning_efforts: self.capabilities.reasoning.effort,
            default_reasoning_effort: None,
        };
        let entry = Entry {
            supports_tools: self.capabilities.tools.supported,
            supports_reasoning: self.capabilities.reasoning.supported,
            temperature: self.capabilities.temperature,
            top_p: self.capabilities.top_p,
            supports_image_input: self.modalities.supports_image_input,
            max_input_tokens: self.limit.input.or(self.limit.context),
            max_output_tokens: self.limit.output,
        };
        (model, entry)
    }
}

impl Entry {
    pub(super) fn descriptor(&self) -> ModelCapabilities {
        let tools = self.supports_tools;
        let mut caps = ModelCapabilities::empty()
            .with_tools(tools)
            .with_parallel_tool_calls(tools)
            .with_image_input(self.supports_image_input)
            .with_streaming(true)
            .with_system_role(true)
            .with_developer_role(true)
            .with_cache_hints(true)
            .with_reasoning_config(self.supports_reasoning)
            .with_max_input_tokens(self.max_input_tokens);
        caps.max_output_tokens = self.max_output_tokens;
        caps
    }
    pub(super) fn sampling(&self) -> (bool, bool) {
        (self.temperature, self.top_p)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unusable_display_names_fall_back_to_the_model_id() {
        let raw = br#"{"data":[
            {"id":"missing","type":"ch\u0061t","status":"deprecat\u0065d"},
            {"id":"empty","name":"","type":"chat"},
            {"id":"blank","name":"  \t","type":"chat"},
            {"id":"named","name":"  Model Name  ","type":"chat"}
        ]}"#;
        let (_, catalog) = Models::parse_with_catalog(raw).unwrap();
        assert!(catalog.models[0].hidden);
        assert!(!catalog.models[1].hidden);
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
