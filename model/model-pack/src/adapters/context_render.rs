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

const FILE_REF_PREFIX: &str = "File reference: ";

pub(super) fn file_reference_block(kind: &str, path: &Path, content: Option<&str>) -> Value {
    const PREFIX: &str = FILE_REF_PREFIX;
    let content = content.unwrap_or_default();
    let text = match path.to_str() {
        Some(path) => [PREFIX, path, "\n", content].concat(),
        None => format!("{PREFIX}{}\n{content}", path.display()),
    };
    text_block(kind, text)
}

// The Anthropic encoder consumes the entire native message. Keep the
// borrowed copy path for OpenAI retries or rows still owned by their caller.
pub(super) fn into_file_reference_block(kind: &str, path: &Path, content: Option<String>) -> Value {
    let Some(body) = content else {
        return file_reference_block(kind, path, None);
    };
    let Some(path_text) = path.to_str() else {
        return file_reference_block(kind, path, Some(&body));
    };
    // A resize above 1 MiB can turn the prepend into two large copies.
    // Large bodies with sufficient existing space can still reuse it.
    match prepend_owned(body, &[FILE_REF_PREFIX, path_text, "\n"], 1024 * 1024) {
        Ok(text) => text_block(kind, text),
        Err(body) => file_reference_block(kind, path, Some(&body)),
    }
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
        ContextRenderMode::SourceAnnotated => match chunk {
            Cow::Borrowed(chunk) => annotate_context(
                &chunk.source,
                chunk.path.as_deref(),
                Cow::Borrowed(&chunk.content),
            ),
            Cow::Owned(chunk) => annotate_context(
                &chunk.source,
                chunk.path.as_deref(),
                Cow::Owned(chunk.content),
            ),
        },
    };
    text_block(kind, text)
}

fn annotate_context(source: &str, path: Option<&Path>, text: Cow<'_, str>) -> String {
    let path = path.map(Path::to_string_lossy);
    let (open, path, close) = path
        .as_deref()
        .map_or(("", "", ""), |path| (" (", path, ")"));
    let header = ["Context from ", source, open, path, close, ":\n"];
    let text = match text {
        Cow::Owned(body) => match prepend_owned(body, &header, usize::MAX) {
            Ok(text) => return text,
            Err(text) => Cow::Owned(text),
        },
        other => other,
    };
    let [lead, source, open, path, close, eol] = header;
    [lead, source, open, path, close, eol, text.as_ref()].concat()
}

#[inline]
fn prepend_owned(
    mut body: String,
    header: &[&str],
    grow_limit: usize,
) -> std::result::Result<String, String> {
    // Small or unusually overallocated bodies keep the exact-size copy
    // path. Grow a tight buffer only when its contents are substantial.
    if body.len() >= 8 * 1024 {
        let prefix_bytes: usize = header.iter().map(|piece| piece.len()).sum();
        let final_len = body.len() + prefix_bytes;
        let existing = body.capacity();
        if prefix_bytes <= 512
            && existing <= final_len + 256
            && (existing >= final_len || (256 * 1024..=grow_limit).contains(&body.len()))
        {
            let prefix = header.concat();
            body.reserve_exact(prefix_bytes);
            body.insert_str(0, &prefix);
            return Ok(body);
        }
    }
    Err(body)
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
    if let Some(text) = join_into_dominant_instruction(first, rest) {
        return text;
    }
    let text = std::mem::take(&mut first.text);
    join_paragraphs(text, rest.iter().map(|block| block.text.as_str()))
        .into_boxed_str()
        .into_string()
}

// A long project/custom instruction often follows a short generated block.
// Keep the large string as the destination instead of growing the tiny first
// string to a full second copy. Extremely wide or balanced prefixes stay
// on the usual path, as do short and borrowed requests.
fn join_into_dominant_instruction(
    first: &InstructionBlock,
    rest: &mut [InstructionBlock],
) -> Option<String> {
    const SMALL_SURROUNDING: usize = 8 * 1024;
    if first.text.len() + 2 > SMALL_SURROUNDING {
        return None;
    }
    let index = rest
        .iter()
        .position(|block| block.text.len() >= 32 * 1024)?;
    let (before, tail) = rest.split_at_mut(index);
    let (large, after) = tail.split_first_mut()?;
    let mut prefix_len = first.text.len() + 2;
    let mut suffix_len = 0;
    for (bytes, blocks) in [(&mut prefix_len, &*before), (&mut suffix_len, &*after)] {
        for block in blocks {
            *bytes += block.text.len() + 2;
            if *bytes > SMALL_SURROUNDING {
                return None;
            }
        }
    }
    if prefix_len + suffix_len > SMALL_SURROUNDING
        || large.text.capacity() - large.text.len() > SMALL_SURROUNDING
    {
        return None;
    }
    let mut output = std::mem::take(&mut large.text);
    output.reserve_exact(prefix_len + suffix_len);
    let mut prefix = String::with_capacity(prefix_len);
    for block in std::iter::once(first).chain(before.iter()) {
        prefix.push_str(&block.text);
        prefix.push_str("\n\n");
    }
    output.insert_str(0, &prefix);
    for block in after {
        output.push_str("\n\n");
        output.push_str(&block.text);
    }
    Some(output.into_boxed_str().into_string())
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
fn owned_instructions_keep_order_and_reuse_a_large_later_block() {
    use crate::model_standard::InstructionKind;
    let block = |text, priority| InstructionBlock::new(InstructionKind::Project, text, priority);
    for (before, same_priority, after, blank) in [
        (" short ", "", "tail", ""),
        ("начало", "equal 🦀", "tail", "\u{2003}\t"),
        ("short", "  line\r\n", "\n tail ", "\t"),
    ] {
        let body = " имя🙂\\\n".repeat(8192);
        let mut large = String::with_capacity(
            body.len()
                + [before, same_priority, after]
                    .into_iter()
                    .filter(|text| !text.is_empty())
                    .map(|text| text.len() + 2)
                    .sum::<usize>(),
        );
        large.push_str(&body);
        let pointer = large.as_ptr();
        let blocks = vec![
            block(before.to_owned(), 100),
            block(blank.to_owned(), 100),
            block(same_priority.to_owned(), 85),
            block(large, 85),
            block(after.to_owned(), 40),
        ];
        let expected = instruction_text(&blocks);
        let actual = into_instruction_text(blocks);
        assert!(actual == expected);
        assert_eq!(actual.as_ptr(), pointer);
    }
}

#[tokio::test]
async fn long_later_instruction_uses_identical_text_on_both_model_requests() {
    use crate::{
        adapters::{anthropic::AnthropicMessagesClient, openai::OpenAiResponsesClient, test_http},
        contracts::Model,
        domain::ModelRef,
        model_standard::{CanonicalModelRequest, InstructionKind},
    };
    use serde_json::json;

    let blocks = || {
        vec![
            InstructionBlock::new(InstructionKind::System, "system", 100),
            InstructionBlock::new(
                InstructionKind::Project,
                " инструкции🙂\r\n".repeat(2048),
                80,
            ),
            InstructionBlock::new(InstructionKind::Developer, " later ", 80),
        ]
    };
    let expected = instruction_text(&blocks());
    for anthropic in [false, true] {
        let reply = if anthropic {
            json!({"content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn"})
        } else {
            json!({"status":"completed","output":[]})
        };
        let (url, server) =
            test_http::server(vec![(200, "application/json", reply.to_string())]).await;
        let config = json!({"base_url": url, "api_key":"local-fixture", "stream":false});
        let request = CanonicalModelRequest::new(ModelRef::new("fixture", "m"), vec![])
            .with_instructions(blocks());
        let field = if anthropic {
            AnthropicMessagesClient::from_provider_config(config)
                .unwrap()
                .complete(request)
                .await
                .unwrap();
            "system"
        } else {
            OpenAiResponsesClient::from_provider_config(config)
                .unwrap()
                .complete(request)
                .await
                .unwrap();
            "instructions"
        };
        let captured = server.await.unwrap();
        assert_eq!(captured.len(), 1);
        let body: Value = serde_json::from_str(&captured[0].body).unwrap();
        assert!(body[field].as_str() == Some(expected.as_str()));
    }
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

#[test]
fn owned_source_context_reuses_prepared_body_and_preserves_borrowed_format() {
    let source = "repo_aware:результат";
    let path = Path::new("src/файл🦀.rs");
    let header = format!("Context from {source} ({}):\n", path.display());
    let body = "line α\r\n\t🦀\"".repeat(4096);
    let mut storage = String::with_capacity(header.len() + body.len());
    storage.push_str(&body);
    let original = storage.as_ptr();
    let chunk = ContextChunk::new(source, storage).with_path(path.to_owned());
    let borrowed = context_text_block("input_text", Cow::Borrowed(&chunk));
    let expected = header + &body;
    assert_eq!(borrowed["text"].as_str(), Some(expected.as_str()));
    assert_eq!(chunk.content, body);
    let owned = context_text_block("input_text", Cow::Owned(chunk));
    assert_eq!(owned, borrowed);
    assert_eq!(owned["text"].as_str().unwrap().as_ptr(), original);
}

#[test]
fn source_context_does_not_retain_oversized_body_capacity() {
    let mut storage = String::with_capacity(2 * 1024 * 1024);
    let body = "🦀 ".repeat(2300);
    storage.push_str(&body);
    let result = context_text_block("text", Cow::Owned(ContextChunk::new("source", storage)));
    let mut result = result;
    let Value::String(annotated) = result["text"].take() else {
        panic!("expected owned text")
    };
    assert_eq!(annotated, format!("Context from source:\n{body}"));
    assert_eq!(annotated.len(), annotated.capacity());
}

#[test]
fn owned_file_reference_reuses_safe_capacity_and_matches_borrowed_wire() {
    let path = Path::new("src/Папка 🦀/project.rs");
    let content = "body line with a quote \" and Unicode λ\r\n".repeat(1600);
    let mut body = String::with_capacity(content.len() + 72);
    body.push_str(&content);
    let body_pointer = body.as_ptr();
    let expected = file_reference_block("input_text", path, Some(&content));
    let wire = into_file_reference_block("input_text", path, Some(body));
    assert_eq!(wire["text"].as_str().unwrap().as_ptr(), body_pointer);
    assert_eq!(
        serde_json::to_vec(&wire).unwrap(),
        serde_json::to_vec(&expected).unwrap()
    );

    let mut oversized = String::with_capacity(content.len() + 40 * 1024);
    oversized.push_str(&content);
    let Value::Object(wire) = into_file_reference_block("input_text", path, Some(oversized)) else {
        panic!("expected file-reference JSON");
    };
    let Value::String(text) = &wire["text"] else {
        panic!("expected reference text");
    };
    assert_eq!(text.capacity(), text.len());
    assert_eq!(text, expected["text"].as_str().unwrap());
}

#[test]
fn oversized_tight_file_reference_keeps_the_single_copy_path() {
    let path = Path::new("src/fixture.rs");
    let body = "x".repeat(1024 * 1024 + 1).into_boxed_str().into_string();
    let ptr = body.as_ptr();
    let expected = file_reference_block("text", path, Some(&body));
    let out = into_file_reference_block("text", path, Some(body));
    assert_eq!(out, expected);
    assert_ne!(out["text"].as_str().unwrap().as_ptr(), ptr);
}
