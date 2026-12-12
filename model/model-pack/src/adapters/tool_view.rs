use serde_json::Value;

use crate::domain::{ToolSpec, ToolSurface};

/// Responses may move the request-local description and input schema.
/// The selector name and surface stay borrowed; policy is not exposed.
pub(super) struct ModelTool<'a> {
    pub(super) name: &'a str,
    pub(super) description: &'a mut String,
    pub(super) input_schema: &'a mut Value,
    pub(super) surface: &'a ToolSurface,
}

impl<'a> From<&'a mut ToolSpec> for ModelTool<'a> {
    fn from(spec: &'a mut ToolSpec) -> Self {
        Self {
            name: &spec.name,
            description: &mut spec.description,
            input_schema: &mut spec.input_schema,
            surface: &spec.surface,
        }
    }
}
