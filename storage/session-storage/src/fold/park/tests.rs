use super::*;
use crate::tests::text;
use proteus_contracts::{
    domain::{ToolCall, ToolResult},
    model_standard::{HistoryPages, MessageRole},
};

#[test]
fn binary_ids_and_opaque_envelopes_round_trip_without_warming_the_cold_file() {
    let dir = tempfile::tempdir().unwrap();
    let mut rows = vec![
        CanonicalMessage::new(
            MessageRole::Tool,
            vec![ContentPart::ToolResult {
                result: ToolResult::ok("job".into(), "x".repeat(3 << 20)),
            }],
        )
        .with_tool_call_id("job".into()),
        CanonicalMessage::new(
            MessageRole::Assistant,
            vec![ContentPart::ToolCall {
                call: ToolCall::new(
                    "probe",
                    "test",
                    serde_json::json!({"path": "a/b", "n": [-1, 2]}),
                ),
            }],
        ),
        CanonicalMessage::new(
            MessageRole::Assistant,
            vec![ContentPart::Reasoning {
                text: "тест".into(),
                signature: Some("opaque".into()),
            }],
        ),
        text("envelope")
            .with_name("not-a-default")
            .with_metadata(serde_json::json!({"a": "b"})),
    ];
    HistoryPages::default().evict(&mut rows).unwrap();
    assert!(rows[0].parts.is_cold());
    let mut image = Image::capture(dir.path(), &rows).unwrap();
    assert!(image.file.metadata().unwrap().len() < 2048);
    let mut decoded = image.read(0).unwrap();
    assert!(decoded[0].parts.is_cold() && rows[0].parts.is_cold());
    assert_eq!(
        serde_json::to_vec(&decoded).unwrap(),
        serde_json::to_vec(&rows).unwrap()
    );
    decoded[1].parts.clear();
    assert_eq!(image.read(0).unwrap(), rows);
    assert!(Image::capture(dir.path(), &[text(&"x".repeat(BLOCK))]).is_err());
}

#[test]
fn reject_changed_blocks_and_extent_before_restoring_a_prefix() {
    use std::os::unix::fs::FileExt;
    let dir = tempfile::tempdir().unwrap();
    let rows = vec![text(&"x".repeat(BLOCK / 2)); 3];
    let mut image = Image::capture(dir.path(), &rows).unwrap();
    assert_eq!(image.blocks.len(), 3);
    let size = image.file.metadata().unwrap().len();
    image.file.set_len(size + 1).unwrap();
    assert!(image.read(0).is_err());
    image.file.set_len(size).unwrap();
    assert_eq!(image.read(0).unwrap(), rows);
    image.file.write_all_at(&[0xff], size - 1).unwrap();
    assert!(image.read(0).is_err());
    image.file.set_len(0).unwrap();
    assert!(image.read(0).is_err());
}

impl Parked {
    pub(crate) fn truncate_for_test(&self) {
        self.detached
            .residency
            .image
            .as_ref()
            .unwrap()
            .file
            .set_len(0)
            .unwrap();
    }
    pub(crate) fn tail_rows_for_test(&self) -> usize {
        self.detached.validation.history().len()
    }
}
