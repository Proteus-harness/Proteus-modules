use serde_json::Value;

use crate::domain::{ToolSpec, ToolSurface};

/// Fields used by the OpenAI Responses and Anthropic Messages tool renderers.
/// The canonical spec stays intact for all other consumers.
#[derive(Clone, Copy)]
pub(super) struct ModelTool<'a> {
    pub(super) name: &'a str,
    pub(super) description: &'a str,
    pub(super) input_schema: &'a Value,
    pub(super) surface: &'a ToolSurface,
}

impl<'a> From<&'a ToolSpec> for ModelTool<'a> {
    fn from(spec: &'a ToolSpec) -> Self {
        Self {
            name: &spec.name,
            description: &spec.description,
            input_schema: &spec.input_schema,
            surface: &spec.surface,
        }
    }
}
