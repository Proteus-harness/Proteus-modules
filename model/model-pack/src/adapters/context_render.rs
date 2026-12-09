use std::path::Path;

use serde_json::{Map, Value};

use crate::{
    domain::{ContextChunk, ContextRenderMode},
    model_standard::InstructionBlock,
};

pub(super) fn context_text_block(kind: &str, chunk: &ContextChunk) -> Value {
    text_block(kind, context_text(chunk))
}

pub(super) fn file_reference_block(kind: &str, path: &Path, content: Option<&str>) -> Value {
    text_block(
        kind,
        format!(
            "File reference: {}\n{}",
            path.display(),
            content.unwrap_or_default()
        ),
    )
}

/// Move rendered text into its final block rather than copying it through json!.
pub(super) fn text_block(kind: &str, text: String) -> Value {
    let mut block = Map::with_capacity(2);
    block.insert("type".to_owned(), Value::String(kind.to_owned()));
    block.insert("text".to_owned(), Value::String(text));
    Value::Object(block)
}

/// Shared model-facing formatting; provider-specific JSON shaping stays in adapters.
pub(super) fn context_text(chunk: &ContextChunk) -> String {
    match chunk.render_mode {
        ContextRenderMode::Verbatim => chunk.content.clone(),
        ContextRenderMode::SourceAnnotated => {
            let path = chunk.path.as_deref().map(Path::to_string_lossy);
            let (before_path, path, after_path) = path
                .as_deref()
                .map_or(("", "", ""), |path| (" (", path, ")"));
            let fields = [
                "Context from ",
                chunk.source.as_str(),
                before_path,
                path,
                after_path,
                ":\n",
                chunk.content.as_str(),
            ];
            let bytes = fields
                .iter()
                .try_fold(0usize, |sum, field| sum.checked_add(field.len()))
                .expect("context text capacity overflow");
            let mut text = String::with_capacity(bytes);
            for field in fields {
                text.push_str(field);
            }
            text
        }
    }
}

/// Canonical instruction prefix only; legacy system messages and wire shaping
/// remain provider-specific. Preserve equal-priority order and nonblank bytes.
pub(super) fn instruction_text(instructions: &[InstructionBlock]) -> String {
    const SEPARATOR: &str = "\n\n";
    let mut nonblank = instructions
        .iter()
        .filter(|instruction| !instruction.text.trim().is_empty());
    let Some(first) = nonblank.next() else {
        return String::new();
    };
    let Some(second) = nonblank.next() else {
        return first.text.clone();
    };
    let mut instructions = Vec::with_capacity(instructions.len());
    instructions.extend([first, second].into_iter().chain(nonblank));
    instructions.sort_by_key(|instruction| std::cmp::Reverse(instruction.priority));

    let bytes = instructions
        .len()
        .saturating_sub(1)
        .checked_mul(SEPARATOR.len())
        .and_then(|separators| {
            instructions
                .iter()
                .try_fold(separators, |len, instruction| {
                    len.checked_add(instruction.text.len())
                })
        })
        .expect("instruction text capacity overflow");
    let mut text = String::with_capacity(bytes);
    for (index, instruction) in instructions.into_iter().enumerate() {
        if index != 0 {
            text.push_str(SEPARATOR);
        }
        text.push_str(&instruction.text);
    }
    text
}

#[test]
fn instruction_text_only_orders_nonblank_multiple_blocks() {
    use crate::model_standard::InstructionKind;

    let block = |text, priority| InstructionBlock::new(InstructionKind::Project, text, priority);
    assert_eq!(instruction_text(&[]), "");
    assert_eq!(instruction_text(&[block("\u{2003}\n\t", 100)]), "");
    assert_eq!(
        instruction_text(&[block(" ", 255), block("  only 🦀\r\n", 50), block("\t", 1)]),
        "  only 🦀\r\n"
    );
    assert_eq!(
        instruction_text(&[
            block(" first ", 50),
            block(" ", 255),
            block("higher", 100),
            block("second", 50),
            block("low", 0),
        ]),
        "higher\n\n first \n\nsecond\n\nlow"
    );
}
