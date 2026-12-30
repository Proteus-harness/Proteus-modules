//! `edit_file` tool: точечная замена текста в существующем файле
//! (opencode edit shape: old_string → new_string, опционально replace_all).

use std::{
    io::{self, BufWriter, Write},
    path::Path,
};

use memchr::memmem::Finder;
use proteus_contracts::process_module::{ProcessModuleError, ToolModule, ToolModuleHostMut};
use serde_json::json;

use crate::util::{
    err_result, ok_result, parse_invocation, required_string, workspace_file_for_atomic_write,
    workspace_path,
};

const MAX_EDIT_FILE_BYTES: u64 = 2 * 1024 * 1024;
const LARGE_EDIT_BYTES: usize = 256 * 1024;

#[cfg(test)]
thread_local! {
    pub(crate) static MATERIALIZED_EDIT_BYTES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

const SAVED_MATCH_OFFSETS: usize = 32;
const BULK_MATCH_BYTES: usize = 32 * 1024;

pub struct EditFileTool;

impl ToolModule for EditFileTool {
    fn spec_json(&self) -> String {
        let spec = json!({
            "name": "edit_file",
            "description": "Replace an exact text snippet in an existing file inside the workspace. `old_string` must match the file content exactly (including whitespace and indentation) and must be unique unless `replace_all` is true. Use `write_file` to create new files or fully rewrite existing ones.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "old_string": { "type": "string", "description": "Exact text to replace." },
                    "new_string": { "type": "string", "description": "Replacement text (must differ from old_string)." },
                    "replace_all": { "type": "boolean", "description": "Replace all occurrences of old_string (default false)." }
                },
                "required": ["path", "old_string", "new_string"]
            },
            "surface": { "kind": "function", "strict": false, "output_schema": null },
            "safety": "WritesFiles",
            "supports_parallel_tool_calls": false,
            "timeout_ms": 60000,
            "metadata": {
                "category": "filesystem",
                "tags": ["filesystem", "edit", "file", "write"],
                "aliases": ["edit file", "replace text", "modify file"],
                "approval": {
                    "cache_scopes": ["workspace_write"]
                }
            }
        });
        String::from(spec.to_string())
    }

    fn invoke_json(
        &self,
        call_json: String,
        context_json: String,
        _host: &mut ToolModuleHostMut<'_>,
    ) -> Result<String, ProcessModuleError> {
        let (call, context) = parse_invocation(call_json, context_json)?;

        let path_str = match required_string(&call.args, "path", &call.name) {
            Ok(p) => p,
            Err(e) => return err_result(&call.id, &call.name, e),
        };
        let old_string = match required_string(&call.args, "old_string", &call.name) {
            Ok(s) => s,
            Err(e) => return err_result(&call.id, &call.name, e),
        };
        let new_string = match required_string(&call.args, "new_string", &call.name) {
            Ok(s) => s,
            Err(e) => return err_result(&call.id, &call.name, e),
        };
        let replace_all = call
            .args
            .get("replace_all")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);

        if old_string.is_empty() {
            return err_result(
                &call.id,
                &call.name,
                "old_string must not be empty; use write_file to create a new file".to_owned(),
            );
        }
        if old_string == new_string {
            return err_result(
                &call.id,
                &call.name,
                "no changes to apply: old_string and new_string are identical".to_owned(),
            );
        }

        let cwd_path = context.cwd.as_path();
        let target_path = match workspace_path(cwd_path, Path::new(path_str)) {
            Ok(p) => p,
            Err(e) => return err_result(&call.id, &call.name, e),
        };
        match std::fs::metadata(&target_path) {
            Ok(metadata) if metadata.is_dir() => {
                return err_result(
                    &call.id,
                    &call.name,
                    format!("path is a directory, not a file: {}", target_path.display()),
                );
            }
            Ok(metadata) if metadata.len() > MAX_EDIT_FILE_BYTES => {
                return err_result(
                    &call.id,
                    &call.name,
                    format!(
                        "file is too large to edit ({} bytes > {MAX_EDIT_FILE_BYTES})",
                        metadata.len()
                    ),
                );
            }
            Ok(_) => {}
            Err(e) => {
                return err_result(
                    &call.id,
                    &call.name,
                    format!("failed to stat {}: {e}", target_path.display()),
                );
            }
        }

        let mut content = match std::fs::read_to_string(&target_path) {
            Ok(content) => content,
            Err(e) => {
                return err_result(
                    &call.id,
                    &call.name,
                    format!("failed to read {}: {e}", target_path.display()),
                );
            }
        };

        let missing = || {
            err_result(
                &call.id,
                &call.name,
                "old_string not found in file content; make sure it matches exactly, including whitespace".to_owned(),
            )
        };
        // Wide multi-byte needles can skip clean prefixes in bulk. Keep the
        // same 32 offsets: on a dense tail the ordinary iterator resumes at
        // the first unsaved match, not the beginning of the file.
        let mut offsets = [0; SAVED_MATCH_OFFSETS];
        let (matches, match_base, saved) = if content.len() >= 512 * 1024
            && (8..=128).contains(&old_string.len())
            && let Some((saved, base)) = wide_edit_prefix(&content, old_string, &mut offsets)
        {
            (content[base..].match_indices(old_string), base, saved)
        } else {
            let mut matches = content.match_indices(old_string);
            let Some((first, _)) = matches.next() else {
                return missing();
            };
            offsets[0] = first;
            let mut saved = 1;
            if replace_all {
                for (slot, (offset, _)) in offsets[1..].iter_mut().zip(&mut matches) {
                    *slot = offset;
                    saved += 1;
                }
            }
            (matches, 0, saved)
        };
        if saved == 0 {
            return missing();
        }
        let remaining = match old_string.as_bytes() {
            &[byte] if content.len() - offsets[saved - 1] > BULK_MATCH_BYTES => {
                // A one-byte UTF-8 string is ASCII, and that byte cannot be
                // part of a multibyte character. Count the unsaved suffix
                // in bulk, leaving the original iterator for the writer.
                let suffix = &content.as_bytes()[offsets[saved - 1] + 1..];
                memchr::memchr_iter(byte, suffix).count()
            }
            _ => matches.clone().count(),
        };
        let replacements = saved + remaining;
        if !replace_all && replacements > 1 {
            return err_result(
                &call.id,
                &call.name,
                format!(
                    "old_string matches {replacements} locations; provide more surrounding context to make it unique or set replace_all"
                ),
            );
        }

        let untouched_bytes = content.len() - replacements * old_string.len();
        let Some(bytes_written) = replacements
            .checked_mul(new_string.len())
            .and_then(|bytes| bytes.checked_add(untouched_bytes))
            .filter(|&bytes| bytes <= isize::MAX as usize)
        else {
            return err_result(
                &call.id,
                &call.name,
                "replacement output is too large".to_owned(),
            );
        };

        let mut target = match workspace_file_for_atomic_write(cwd_path, &target_path) {
            Ok(file) => file,
            Err(error) => return err_result(&call.id, &call.name, error),
        };
        // Sparse edits in large documents can write borrowed spans directly.
        // Dense, non-growing edits deliberately coalesce writes.
        let sparse_large = bytes_written >= LARGE_EDIT_BYTES && replacements <= 32;
        let written = if old_string == new_string {
            // Keep the validated match count and atomic commit, but do not
            // reconstruct bytes that the replacement leaves unchanged.
            target.write_all(content.as_bytes())
        } else if replacements > 1 && new_string.len() <= old_string.len() && !sparse_large {
            if content.len() >= LARGE_EDIT_BYTES
                && let ([old], [new]) = (old_string.as_bytes(), new_string.as_bytes())
            {
                let bytes = replace_ascii_byte(std::mem::take(&mut content), *old, *new);
                debug_assert_eq!(bytes.len(), bytes_written);
                target.write_all(&bytes)
            } else if content.len() >= 512 * 1024
                && old_string.len() >= 8
                && old_string.len() == new_string.len()
                && content.len() / replacements < 32
            {
                let bytes = replace_dense_equal(
                    std::mem::take(&mut content),
                    old_string,
                    new_string,
                    &offsets[..saved],
                    match_base,
                );
                debug_assert_eq!(bytes.len(), bytes_written);
                target.write_all(&bytes)
            } else if should_reuse_dense_input(content.len(), old_string, new_string, replacements)
            {
                let bytes = if content.len() / replacements >= 128
                    && let ([old], []) = (old_string.as_bytes(), new_string.as_bytes())
                {
                    delete_spaced_ascii(std::mem::take(&mut content), *old)
                } else {
                    replace_nongrowing(
                        std::mem::take(&mut content),
                        old_string,
                        new_string,
                        &offsets[..saved],
                        match_base,
                    )
                };
                debug_assert_eq!(bytes.len(), bytes_written);
                target.write_all(&bytes)
            } else {
                let replaced = content.replace(old_string, new_string);
                #[cfg(test)]
                MATERIALIZED_EDIT_BYTES.with(|bytes| bytes.set(replaced.len()));
                target.write_all(replaced.as_bytes())
            }
        } else if match_base != 0 && replacements > saved {
            write_replacements_from_suffix(
                &mut target,
                &content,
                offsets[..saved].iter().map(|&offset| (offset, old_string)),
                matches.take(replacements - saved),
                match_base,
                new_string,
            )
        } else if let [byte] = old_string.as_bytes()
            && replacements > saved
            && content.len() - offsets[saved - 1] > BULK_MATCH_BYTES
        {
            // As in the count above, a one-byte UTF-8 needle is ASCII; its byte hits are character boundaries.
            let base = offsets[saved - 1] + 1;
            let suffix = memchr::memchr_iter(*byte, &content.as_bytes()[base..])
                .take(replacements - saved)
                .map(|pos| (base + pos, old_string));
            write_replacements(
                &mut target,
                &content,
                offsets[..saved].iter().map(|&offset| (offset, old_string)).chain(suffix),
                new_string,
            )
        } else {
            write_replacements(
                &mut target,
                &content,
                offsets[..saved]
                    .iter()
                    .map(|&offset| (offset, old_string))
                    .chain(matches.take(replacements - saved)),
                new_string,
            )
        };
        if let Err(e) = written {
            return err_result(
                &call.id,
                &call.name,
                format!("failed to write {}: {e}", target_path.display()),
            );
        }
        // The source is no longer needed once all writes have succeeded.
        drop(content);
        if let Err(error) = target.commit() {
            return err_result(&call.id, &call.name, error);
        }

        let metadata = json!({
            "path": target_path.display().to_string(),
            "replacements": replacements,
            "bytes_written": bytes_written,
        });
        ok_result(
            &call.id,
            &call.name,
            format!(
                "Replaced {replacements} occurrence(s) in {}",
                target_path.display()
            ),
            metadata,
        )
    }
}

#[cold]
#[inline(never)]
pub(super) fn wide_edit_prefix(
    content: &str,
    needle: &str,
    offsets: &mut [usize; SAVED_MATCH_OFFSETS],
) -> Option<(usize, usize)> {
    // A nonempty valid UTF-8 needle cannot start with a continuation byte.
    // The byte finder's non-overlap therefore matches str::match_indices.
    let finder = Finder::new(needle.as_bytes());
    let mut found = finder.find_iter(content.as_bytes());
    for (index, saved) in offsets.iter_mut().enumerate() {
        let Some(offset) = found.next() else {
            return Some((index, content.len()));
        };
        *saved = offset;
    }
    match found.next() {
        // A dense cluster at the beginning has no useful prefix to skip.
        // After a small probe, keep its original iterator and writer path.
        Some(offset) if offset < 16 * 1024 => None,
        next => Some((offsets.len(), next.unwrap_or(content.len()))),
    }
}

#[test]
fn wide_edit_prefix_preserves_exact_nonoverlapping_offsets_and_resume() {
    for needle in ["fn anchor()", "запись語🦀", "aaaaaaaaa", "nul\0token"] {
        for count in [0, 1, 9, 31, 32, 33, 64] {
            let filler = "other fixture rows and text\n".repeat(13_000);
            let content = format!(
                "first\n{filler}{}last\n{filler}",
                format!("{needle}{needle} abc\n").repeat(count)
            );
            let expected: Vec<_> = content
                .match_indices(needle)
                .map(|(offset, _)| offset)
                .collect();
            let mut offsets = [0; SAVED_MATCH_OFFSETS];
            let (saved, restart) = wide_edit_prefix(&content, needle, &mut offsets).unwrap();
            let actual: Vec<_> = offsets[..saved]
                .iter()
                .copied()
                .chain(
                    content[restart..]
                        .match_indices(needle)
                        .map(|(offset, _)| restart + offset),
                )
                .collect();
            assert_eq!(actual, expected);
            assert_eq!(
                restart,
                expected
                    .get(SAVED_MATCH_OFFSETS)
                    .copied()
                    .unwrap_or(content.len())
            );
        }
    }
}

#[test]
fn clustered_early_edits_keep_the_regular_iterator() {
    let content = "fn repeated_source_anchor()\n".repeat(20_000);
    let mut offsets = [0; SAVED_MATCH_OFFSETS];
    assert!(wide_edit_prefix(&content, "fn repeated_source_anchor()", &mut offsets).is_none());
}

#[inline(never)]
fn replace_ascii_byte(content: String, old: u8, new: u8) -> Vec<u8> {
    // Both bytes come from one-byte UTF-8 strings. Change only their ASCII
    // lanes, in place; the mask keeps the hot loop branch-free.
    let mut bytes = content.into_bytes();
    let delta = old ^ new;
    for byte in &mut bytes {
        *byte ^= 0_u8.wrapping_sub(u8::from(*byte == old)) & delta;
    }
    bytes
}

fn should_reuse_dense_input(bytes: usize, needle: &str, replacement: &str, count: usize) -> bool {
    // Keep the library's fast single-byte substitution and very short,
    // tightly repeated multibyte cases. The general finder restarts at each hit.
    bytes >= LARGE_EDIT_BYTES
        && ((needle.len() == 1 && replacement.is_empty())
            || (needle.len() >= 4 && bytes / count >= 32))
}

#[inline(never)]
fn delete_spaced_ascii(content: String, old: u8) -> Vec<u8> {
    // The caller supplies a one-byte UTF-8 match. Jump over unchanged
    // spans and compact them in the original allocation.
    let mut bytes = content.into_bytes();
    let mut read = 0;
    let mut written = 0;
    while let Some(offset) = memchr::memchr(old, &bytes[read..]) {
        let end = read + offset;
        if read != written && offset != 0 {
            bytes.copy_within(read..end, written);
        }
        written += offset;
        read = end + 1;
    }
    if read != written {
        bytes.copy_within(read.., written);
        bytes.truncate(written + bytes.len() - read);
    }
    bytes
}

#[test]
fn spaced_ascii_deletion_reuses_the_owned_buffer() {
    for block in ["x".to_owned(), "aé中🦀".repeat(16), "longer text".repeat(64)] {
        let repetitions = 512 * 1024 / (block.len() + 1);
        let text = format!("{block}\t").repeat(repetitions);
        let expected = text.replace('\t', "");
        let ptr = text.as_ptr();
        let bytes = delete_spaced_ascii(text, b'\t');
        assert_eq!(bytes, expected.as_bytes());
        assert_eq!(bytes.as_ptr(), ptr);
    }
}

/// Dense, equal-width edits never move the unmodified bytes. Find a bounded
/// batch against the original suffix before writing any of its matches, so
/// the finder can advance through hits without restarting for each one.
#[inline(never)]
fn replace_dense_equal(
    content: String,
    needle: &str,
    replacement: &str,
    known: &[usize],
    resume: usize,
) -> Vec<u8> {
    debug_assert!(!needle.is_empty() && needle.len() == replacement.len());
    let mut bytes = content.into_bytes();
    let needle = needle.as_bytes();
    let replacement = replacement.as_bytes();
    let finder = Finder::new(needle);
    let mut read = 0;
    for &at in known {
        bytes[at..at + needle.len()].copy_from_slice(replacement);
        read = at + needle.len();
    }
    read = read.max(resume);
    let mut offsets = [0usize; 256];
    loop {
        let mut found = finder.find_iter(&bytes[read..]);
        let mut count = 0;
        for (slot, at) in offsets.iter_mut().zip(&mut found) {
            *slot = at;
            count += 1;
        }
        if count == 0 {
            break;
        }
        for &at in &offsets[..count] {
            let at = read + at;
            bytes[at..at + needle.len()].copy_from_slice(replacement);
        }
        if count < offsets.len() {
            break;
        }
        read += offsets[count - 1] + needle.len();
    }
    bytes
}

fn replace_nongrowing(
    content: String,
    needle: &str,
    replacement: &str,
    known: &[usize],
    resume: usize,
) -> Vec<u8> {
    debug_assert!(!needle.is_empty() && replacement.len() <= needle.len());
    let needle = needle.as_bytes();
    let replacement = replacement.as_bytes();
    let mut bytes = content.into_bytes();
    if let ([old], []) = (needle, replacement) {
        bytes.retain(|byte| byte != old);
        return bytes;
    }

    // UTF-8 substring boundaries agree with the byte finder: a valid,
    // nonempty UTF-8 string never starts with a continuation byte.
    let finder = Finder::new(needle);
    let mut read = 0;
    let mut written = 0;
    let compact = |bytes: &mut [u8], read: usize, written: usize, start: usize| {
        let unchanged = start - read;
        if read != written && unchanged != 0 {
            bytes.copy_within(read..start, written);
        }
        let written = written + unchanged;
        bytes[written..written + replacement.len()].copy_from_slice(replacement);
        (start + needle.len(), written + replacement.len())
    };
    // The validation/count pass already proved these absolute non-overlapping
    // positions. Do not search their prefix again. A wide prefix proof also
    // supplies the first unsaved match (or the end of the source).
    for &start in known {
        (read, written) = compact(&mut bytes, read, written, start);
    }
    let mut search = read.max(resume);
    while let Some(offset) = finder.find(&bytes[search..]) {
        (read, written) = compact(&mut bytes, read, written, search + offset);
        search = read;
    }
    // The replacement never grows. Every destination ends at or before
    // the unread suffix, including when replacement contains the needle.
    if read != written {
        bytes.copy_within(read.., written);
        bytes.truncate(written + bytes.len() - read);
    }
    bytes
}

#[test]
fn dense_nongrowing_edit_resumes_after_saved_matches() {
    for (needle, replacement) in [("anchorXX", "short"), ("запись語🦀", "é"), ("aaaa", "aa")] {
        for count in [1, 31, 32, 33, 64, 1024] {
            for leading in [0, 768 * 1024] {
                let text = format!(
                    "{}{}{}",
                    "x".repeat(leading),
                    format!("{needle} tail\n").repeat(count),
                    "x".repeat(768 * 1024),
                );
                let mut offsets = [0; SAVED_MATCH_OFFSETS];
                let (saved, base) = wide_edit_prefix(&text, needle, &mut offsets).unwrap_or_else(|| {
                    let mut saved = 0;
                    for ((offset, _), slot) in text.match_indices(needle).zip(&mut offsets) {
                        *slot = offset;
                        saved += 1;
                    }
                    (saved, 0)
                });
                let expected = text.replace(needle, replacement);
                let ptr = text.as_ptr();
                let actual = replace_nongrowing(text, needle, replacement, &offsets[..saved], base);
                assert_eq!(actual, expected.as_bytes());
                assert_eq!(actual.as_ptr(), ptr);
            }
        }
    }
}

// Preserve the original writer's iterator type in every ordinary or early
// dense edit; only late resumed iterators need absolute offset translation.
#[cold]
#[inline(never)]
fn write_replacements_from_suffix<'a>(
    target: impl Write,
    content: &str,
    prefix: impl Iterator<Item = (usize, &'a str)>,
    suffix: impl Iterator<Item = (usize, &'a str)>,
    base: usize,
    replacement: &str,
) -> io::Result<()> {
    write_replacements(
        target,
        content,
        prefix.chain(suffix.map(|(offset, text)| (base + offset, text))),
        replacement,
    )
}

/// Расширенный результат не хранится целиком. Ошибка отложенной записи
/// должна вернуться до публикации временного файла.
fn write_replacements<'a>(
    target: impl Write,
    content: &str,
    matches: impl Iterator<Item = (usize, &'a str)>,
    replacement: &str,
) -> io::Result<()> {
    let mut out = BufWriter::new(target);
    let mut cursor = 0;
    for (offset, matched) in matches {
        let prefix = &content.as_bytes()[cursor..offset];
        out.write_all(prefix)?;
        out.write_all(replacement.as_bytes())?;
        cursor = offset + matched.len();
    }
    let tail = &content.as_bytes()[cursor..];
    out.write_all(tail)?;
    out.flush()
}
