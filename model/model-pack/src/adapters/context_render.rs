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
    const PREFIX: &str = "File reference: ";
    let content = content.unwrap_or_default();
    let text = match path.to_str() {
        Some(path) => [PREFIX, path, "\n", content].concat(),
        None => format!("{PREFIX}{}\n{content}", path.display()),
    };
    text_block(kind, text)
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
    let mut nonblank = instructions
        .iter()
        .filter(|instruction| !instruction.text.trim().is_empty());
    let Some(first) = nonblank.next() else {
        return String::new();
    };
    let Some(second) = nonblank.next() else {
        return first.text.clone();
    };
    let mut small = [first, second, first, first];
    for index in 2..small.len() {
        let Some(next) = nonblank.next() else {
            return ordered_instruction_text(&mut small[..index]);
        };
        small[index] = next;
    }
    let Some(extra) = nonblank.next() else {
        return ordered_instruction_text(&mut small);
    };

    let mut many = Vec::with_capacity(instructions.len());
    many.extend(small.into_iter().chain([extra]).chain(nonblank));
    ordered_instruction_text(&mut many)
}

fn ordered_instruction_text(instructions: &mut [&InstructionBlock]) -> String {
    const SEPARATOR: &str = "\n\n";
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
    for (index, instruction) in instructions.iter().enumerate() {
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

#[test]
fn file_reference_keeps_native_path_display_and_body_bytes() {
    use serde_json::json;
    use std::path::PathBuf;

    let valid = PathBuf::from("src/файл 🦀.rs");
    #[cfg(unix)]
    let native = {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
        PathBuf::from(OsStr::from_bytes(b"src/\xff.rs"))
    };
    #[cfg(windows)]
    let native = {
        use std::{ffi::OsString, os::windows::ffi::OsStringExt};
        PathBuf::from(OsString::from_wide(&[0xD800]))
    };
    #[cfg(not(any(unix, windows)))]
    let native = PathBuf::from("other.rs");
    for path in [valid, native] {
        for body in [None, Some(""), Some(" line one\r\nстрока два\n")] {
            let expected = format!("File reference: {}\n{}", path.display(), body.unwrap_or(""));
            assert_eq!(
                file_reference_block("input_text", &path, body).to_string(),
                json!({"type":"input_text","text":expected}).to_string()
            );
        }
    }
}
