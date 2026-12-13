//! Shared canonical inputs only. Each adapter asserts its own wire format.
use crate::{
    domain::{ImageRef, ModelRef, ToolContent, ToolResult},
    model_standard::{CanonicalMessage, CanonicalModelRequest, ContentPart, MessageRole},
};
use base64::{Engine, engine::general_purpose::STANDARD};

pub(super) const TOOL_PNG: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC";
pub(super) const TOOL_GIF: &str = "R0lGODlhAQABAIAAAAAAAP///ywAAAAAAQABAAACAUwAOw==";

pub(super) fn local_image(provider: &str) -> (tempfile::TempDir, CanonicalModelRequest) {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("image");
    std::fs::write(&path, STANDARD.decode(TOOL_PNG).unwrap()).unwrap();
    let request = CanonicalModelRequest::new(
        ModelRef::new(provider, "vision"),
        vec![CanonicalMessage::new(
            MessageRole::User,
            vec![
                ContentPart::Image {
                    image: ImageRef {
                        id: "fixture".into(),
                        name: "board.png".into(),
                        mime_type: "image/png".into(),
                        path,
                    },
                },
                ContentPart::Text {
                    text: "Describe".into(),
                },
            ],
        )],
    );
    (folder, request)
}

pub(super) fn png() -> ToolContent {
    ToolContent::Image {
        mime_type: "image/png".into(),
        data: TOOL_PNG.into(),
    }
}

pub(super) fn mixed_images() -> ToolResult {
    ToolResult::ok("image-call".into(), "Tool caption").with_content(vec![
        png(),
        ToolContent::Binary {
            mime_type: "application/pdf".into(),
            data: "not an image".into(),
        },
        ToolContent::Image {
            mime_type: "image/gif".into(),
            data: TOOL_GIF.into(),
        },
    ])
}

pub(super) fn image_status_cases() -> [(ToolResult, &'static str); 3] {
    let mut error = ToolResult::error("image-call".into(), "Tool error");
    error.output = "Lower-priority output".into();
    let mut empty_error = ToolResult::error("image-call".into(), "");
    empty_error.output = "Fallback output".into();
    [
        (error, "Tool error"),
        (empty_error, "Fallback output"),
        (
            ToolResult::ok("image-call".into(), ""),
            "[image tool content: image/png]",
        ),
    ]
    .map(|(result, expected)| (result.with_content(vec![png()]), expected))
}

pub(super) fn non_image_results() -> [ToolResult; 5] {
    let mut error = ToolResult::error("image-call".into(), "Tool error");
    error.output = "Lower-priority output".into();
    let structured = ToolResult::ok("image-call".into(), "").with_content(vec![
        ToolContent::Text {
            text: "Text block".into(),
        },
        ToolContent::Json {
            value: serde_json::json!({"count": 2}),
        },
        ToolContent::Binary {
            mime_type: "image/png".into(),
            data: TOOL_PNG.into(),
        },
    ]);
    [
        ToolResult::ok("image-call".into(), "Output"),
        ToolResult::ok("image-call".into(), ""),
        ToolResult::error("image-call".into(), ""),
        error,
        structured,
    ]
}
