use std::{borrow::Cow, path::Path};

use serde_json::{Map, Value};

use crate::{
    domain::{ContextChunk, ContextRenderMode, ToolResult},
    model_standard::InstructionBlock,
};

/// Take the model-facing text only when the request owns this history.
/// Match ToolResult::text_or_status, including errors that also carry output.
pub(super) fn take_tool_result_text(result: &mut ToolResult) -> String {
    let text = match &mut result.error {
        Some(error) if !error.is_empty() => std::mem::take(error),
        _ if !result.output.is_empty() => std::mem::take(&mut result.output),
        _ => result.text_or_status(),
    };
    text.into_boxed_str().into_string()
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

/// A text-only tool result is a string. With images, keep the text first even when empty.
pub(super) fn tool_result_content(
    kind: &str,
    text: String,
    mut images: impl Iterator<Item = Value>,
) -> Value {
    let Some(first) = images.next() else {
        return Value::String(text);
    };
    let mut blocks = vec![text_block(kind, text), first];
    blocks.extend(images);
    Value::Array(blocks)
}

/// Shared model-facing formatting; provider-specific JSON shaping stays in adapters.
pub(super) fn context_text_block(kind: &str, chunk: Cow<'_, ContextChunk>) -> Value {
    let text = match chunk.render_mode {
        ContextRenderMode::Verbatim => match chunk {
            Cow::Borrowed(chunk) => chunk.content.clone(),
            Cow::Owned(chunk) => chunk.content,
        },
        ContextRenderMode::SourceAnnotated => {
            let path = chunk.path.as_deref().map(Path::to_string_lossy);
            let (before_path, path, after_path) = path
                .as_deref()
                .map_or(("", "", ""), |path| (" (", path, ")"));
            [
                "Context from ",
                chunk.source.as_str(),
                before_path,
                path,
                after_path,
                ":\n",
                chunk.content.as_str(),
            ]
            .concat()
        }
    };
    text_block(kind, text)
}

/// Canonical instruction prefix only; legacy system messages and wire shaping
/// remain provider-specific. Preserve equal-priority order and nonblank bytes.
pub(super) fn instruction_text(instructions: &[InstructionBlock]) -> String {
    let mut nonblank = instructions
        .iter()
        .filter(|block| nonblank_instruction(block));
    // Already-ordered requests need neither reference scratch nor a stable sort.
    // Check priorities only; paragraph assembly still owns blank filtering.
    if instructions.len() > 4 && instructions.is_sorted_by_key(priority) {
        return join_paragraphs(String::new(), nonblank.map(|block| block.text.as_str()));
    }
    let Some(first) = nonblank.next() else {
        return String::new();
    };
    // Keep up to four visible references inline. Only a fifth warrants a vector.
    let mut small = [first; 4];
    let mut len = 1;
    for block in nonblank.by_ref().take(small.len() - 1) {
        small[len] = block;
        len += 1;
    }
    let mut many;
    let blocks = if let Some(extra) = nonblank.next() {
        many = Vec::with_capacity(instructions.len());
        many.extend(small.into_iter().chain([extra]).chain(nonblank));
        many.as_mut_slice()
    } else {
        &mut small[..len]
    };
    blocks.sort_by_key(|block| priority(block));
    join_paragraphs(
        String::new(),
        blocks.iter().map(|block| block.text.as_str()),
    )
}

fn nonblank_instruction(block: &InstructionBlock) -> bool {
    !block.text.trim().is_empty()
}

fn priority(block: &InstructionBlock) -> std::cmp::Reverse<u8> {
    std::cmp::Reverse(block.priority)
}

/// Consuming encoders can reuse the first visible block as the prefix buffer.
pub(super) fn into_instruction_text(mut instructions: Vec<InstructionBlock>) -> String {
    // A stable sort of large owned blocks needs more scratch space than
    // sorting references. Let the borrowed encoder handle unordered input.
    if !instructions.is_sorted_by_key(priority) {
        return instruction_text(&instructions);
    }
    instructions.retain(nonblank_instruction);
    let Some((first, rest)) = instructions.split_first_mut() else {
        return String::new();
    };
    let text = std::mem::take(&mut first.text);
    join_paragraphs(text, rest.iter().map(|block| block.text.as_str()))
        .into_boxed_str()
        .into_string()
}

/// An empty prefix means no previous paragraph. Every supplied part, even
/// an empty string, occupies a position. Filtering belongs to the adapter.
pub(super) fn join_paragraphs<'a>(
    mut text: String,
    mut parts: impl Iterator<Item = &'a str> + Clone,
) -> String {
    const SEPARATOR: &str = "\n\n";
    let Some(first) = parts.next() else {
        return text;
    };
    let mut rest = parts.peekable();
    if text.is_empty() && rest.peek().is_none() {
        return first.to_owned();
    }
    let lead = if text.is_empty() { "" } else { SEPARATOR };
    let bytes = rest
        .clone()
        .try_fold(lead.len() + first.len(), |n, part| {
            n.checked_add(SEPARATOR.len())?.checked_add(part.len())
        })
        .expect("paragraph capacity overflow");
    text.reserve_exact(bytes);
    text.push_str(lead);
    text.push_str(first);
    for part in rest {
        text.push_str(SEPARATOR);
        text.push_str(part);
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

#[test]
fn ordered_instruction_text_keeps_equal_priority_and_skips_blank_blocks() {
    use crate::model_standard::InstructionKind;
    let instructions = [
        (" a ", 100),
        ("\u{2003}", 100),
        ("b 🦀", 100),
        ("\t", 50),
        (" c\r\n", 50),
        ("", 10),
        ("d", 0),
    ]
    .map(|(text, priority)| InstructionBlock::new(InstructionKind::Project, text, priority));
    assert_eq!(
        instruction_text(&instructions),
        " a \n\nb 🦀\n\n c\r\n\n\nd"
    );
}
