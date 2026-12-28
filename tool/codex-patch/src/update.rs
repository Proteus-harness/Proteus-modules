// Adapted from OpenAI Codex 67cc3c318dc8b5532db6ade4182b1dc6f3870889.
// Apache-2.0; see ../UPSTREAM.md, ../LICENSE and ../NOTICE.
//! The pinned default NormalizeToLf branch of file_update.rs.

use crate::{
    parser::UpdateFileChunk,
    seek_sequence::{normalise, seek_sequence},
};

type Replacement<'a> = (usize, usize, &'a [String]);

pub(super) fn contents(
    original: &str,
    path: &str,
    chunks: &[UpdateFileChunk],
) -> Result<String, String> {
    if original.len() >= 64 * 1024
        && let [chunk] = chunks
        && let Some(updated) = render_single_line_without_index(original, chunk)
    {
        return Ok(updated);
    }
    let mut lines = source_lines(original);
    let mut replacements = Vec::new();
    locate_replacements(&lines, path, chunks, |replacement| {
        replacements.push(replacement);
    })?;
    replacements.sort_by_key(|(index, _, _)| *index);
    if lines.len() >= 4096
        && let Some(spans) = sparse_render_spans(original, &lines, &replacements)
    {
        // The final String no longer overlaps the full source-line index.
        drop(lines);
        return Ok(spans.join("\n"));
    }
    if let Some(capacity) = forward_capacity(lines.len(), &replacements) {
        // Repeated length changes in the middle would each shift the
        // untouched suffix. Walk disjoint ranges in stable ascending order.
        let mut updated = Vec::with_capacity(capacity);
        let mut next = 0;
        for (start, old_len, new_lines) in replacements {
            updated.extend_from_slice(&lines[next..start]);
            updated.extend(new_lines.iter().map(String::as_str));
            next = start + old_len;
        }
        updated.extend_from_slice(&lines[next..]);
        drop(lines);
        return Ok(join_lines(updated));
    }
    // Descending order keeps the original indices valid, including equal-index
    // insertion chunks. Do not apply chunks eagerly to the changing file.
    for (start, old_len, new_lines) in replacements.into_iter().rev() {
        // An overlapping EOF chunk applied above may have shortened this range.
        let end = (start + old_len).min(lines.len());
        lines.splice(start..end, new_lines.iter().map(String::as_str));
    }
    Ok(join_lines(lines))
}

// Only a single replacement may use the raw source. Preserve the old
// priority (first exact, then first ignoring trailing whitespace); other
// tolerances, contextual edits and EOF hunks keep the indexed matcher.
#[inline(never)]
fn render_single_line_without_index(original: &str, chunk: &UpdateFileChunk) -> Option<String> {
    let [old_line] = chunk.old_lines.as_slice() else {
        return None;
    };
    let [new_line] = chunk.new_lines.as_slice() else {
        return None;
    };
    if chunk.change_context.is_some()
        || chunk.is_end_of_file
        || !(8..=MAX_VERIFICATION_LINE_BYTES).contains(&old_line.len())
        || old_line.contains('\n')
        || new_line.is_empty()
        || original.ends_with("\n\n")
    {
        return None;
    }

    // No need to probe large single lines or the uniform CRLF case, where
    // ordinary patch lines need the old trailing-whitespace pass.
    let first = original[..original.floor_char_boundary(256)].find('\n')?;
    if first != 0 && original.as_bytes()[first - 1] == b'\r' {
        return None;
    }

    let (start, end) = if original
        .strip_prefix(old_line)
        .is_some_and(|rest| rest.starts_with('\n'))
    {
        (0, old_line.len())
    } else {
        find_exact_or_trailing_line(original, old_line)?
    };

    // With nonempty final line content, join_lines emits exactly one final
    // LF. A replacement in any other position leaves the remaining slices
    // byte-identical, including any internal empty lines and CR characters.
    let terminal = if original.ends_with('\n') { "" } else { "\n" };
    Some(
        [
            &original[..start],
            new_line.as_str(),
            &original[end..],
            terminal,
        ]
        .concat(),
    )
}

fn find_exact_or_trailing_line(source: &str, raw: &str) -> Option<(usize, usize)> {
    const SUFFIX: usize = 8;
    let trimmed = raw.trim_end().as_bytes();
    let offset = trimmed.len().checked_sub(SUFFIX)?;
    let source_bytes = source.as_bytes();
    let finder = memchr::memmem::Finder::new(&trimmed[offset..]);
    let mut search = 0;
    let mut first_trailing = None;
    for _ in 0..32 {
        let Some(relative) = finder.find(&source_bytes[search..]) else {
            return first_trailing;
        };
        let hit = search + relative;
        // Retain overlapping candidates. A byte suffix is allowed to begin
        // within a UTF-8 scalar; check whole-line bytes before slicing text.
        search = hit + 1;
        let Some(start) = hit.checked_sub(offset) else {
            continue;
        };
        if (start != 0 && source_bytes[start - 1] != b'\n')
            || source_bytes[start..hit] != trimmed[..offset]
        {
            continue;
        }
        let tail_at = hit + SUFFIX;
        let tail = &source[tail_at..];
        let end = tail
            .find('\n')
            .map_or(source.len(), |position| tail_at + position);
        let line = &source[start..end];
        if line == raw {
            return Some((start, end));
        }
        if first_trailing.is_none() && source[tail_at..end].trim_end().is_empty() {
            first_trailing = Some((start, end));
        }
    }
    // More candidates might contain a higher-priority exact match.
    None
}

pub(super) fn verify_contents(
    original: &str,
    path: &str,
    chunks: &[UpdateFileChunk],
) -> Result<(), String> {
    // Preflight checks the same anchors and errors, without constructing
    // an edited copy. Application still reopens the latest source and reruns
    // matching after preceding hunks have changed the workspace.
    if original.len() >= 64 * 1024
        && let [chunk] = chunks
        && chunk.change_context.is_none()
        && !chunk.is_end_of_file
        && let [old_line] = chunk.old_lines.as_slice()
        && (8..=MAX_VERIFICATION_LINE_BYTES).contains(&old_line.len())
        && !old_line.contains('\n')
    {
        // With no preceding context or EOF anchor, verification only needs
        // existence. Every stricter match also satisfies the final tolerance.
        // Application still rereads, indexes and resolves the source.
        return verify_single_line(original, old_line)
            .then_some(())
            .ok_or_else(|| expected_lines_error(path, &chunk.old_lines));
    }
    locate_replacements(&source_lines(original), path, chunks, |_| {})
}

const MAX_VERIFICATION_LINE_BYTES: usize = 192;

#[inline(never)]
fn verify_single_line(source: &str, needle: &str) -> bool {
    let trailing_match = |tail: &str| {
        tail.chars()
            .take_while(|&ch| ch != '\n')
            .all(char::is_whitespace)
    };
    let exact = needle.trim_end();
    if !exact.is_empty() {
        if source.strip_prefix(exact).is_some_and(trailing_match) {
            return true;
        }
        // A whole line equal after trimming its suffix is sufficient for
        // this verifier (we do not have to choose the actual edit position).
        let mut framed = [b'\n'; MAX_VERIFICATION_LINE_BYTES + 1];
        framed[1..1 + exact.len()].copy_from_slice(exact.as_bytes());
        let framed = std::str::from_utf8(&framed[..exact.len() + 1]).expect("framed UTF-8");
        // Cap work at misleading prefixes; the single scan below remains
        // authoritative after a miss or more than these probes.
        if source
            .match_indices(framed)
            .take(16)
            .any(|(offset, _)| trailing_match(&source[offset + framed.len()..]))
        {
            return true;
        }
    }

    let trimmed = needle.trim();
    let normalized = normalise(trimmed);
    let ascii = trimmed.is_ascii();
    let max_original_bytes = trimmed.len().saturating_mul(4);
    for line in source.split_terminator('\n') {
        let line = line.trim();
        if line == trimmed {
            return true;
        }
        // Normalization preserves the number of characters. A Unicode
        // scalar occupies at most four bytes, even before normalization.
        if line.len() > max_original_bytes || (ascii && line.is_ascii()) {
            continue;
        }
        if normalise(line).eq(normalized.clone()) {
            return true;
        }
    }
    false
}

fn source_lines(original: &str) -> Vec<&str> {
    // Hunks need line indices, not copies of unchanged source or patch text.
    let mut lines = original.split('\n').collect::<Vec<_>>();
    if lines.last().is_some_and(|line| line.is_empty()) {
        lines.pop();
    }
    lines
}

fn join_lines(mut lines: Vec<&str>) -> String {
    if !lines.last().is_some_and(|line| line.is_empty()) {
        lines.push("");
    }
    lines.join("\n")
}

// Collapse each untouched run into one borrowed UTF-8 span. Bound the
// staging work by hunk size, not source size; overlapping EOF updates still
// take the pinned descending splice path.
fn sparse_render_spans<'a>(
    source: &'a str,
    lines: &[&'a str],
    replacements: &[Replacement<'a>],
) -> Option<Vec<&'a str>> {
    let (parts, _) =
        replacements
            .iter()
            .try_fold((2_usize, 0), |(count, next), &(start, old_len, new)| {
                let end = start.checked_add(old_len)?;
                let count = count.checked_add(new.len())?.checked_add(1)?;
                (start >= next && end <= lines.len() && count <= 512).then_some((count, end))
            })?;
    let mut spans = Vec::with_capacity(parts);
    let mut cursor = 0;
    let mut last_empty = true;
    for &(start, old_len, new_lines) in replacements {
        push_source_span(source, &lines[cursor..start], &mut spans, &mut last_empty);
        if let Some(last) = new_lines.last() {
            spans.extend(new_lines.iter().map(String::as_str));
            last_empty = last.is_empty();
        }
        cursor = start + old_len;
    }
    push_source_span(source, &lines[cursor..], &mut spans, &mut last_empty);
    if !last_empty {
        spans.push("");
    }
    Some(spans)
}

fn push_source_span<'a>(
    source: &'a str,
    lines: &[&str],
    spans: &mut Vec<&'a str>,
    last_empty: &mut bool,
) {
    if let Some((first, last)) = lines.first().zip(lines.last()) {
        // Both boundaries came from the original str::split; LF separators
        // and any CR characters between them remain exactly where they were.
        let offset = |line: &str| line.as_ptr().addr() - source.as_ptr().addr();
        spans.push(&source[offset(first)..offset(last) + last.len()]);
        *last_empty = last.is_empty();
    }
}

fn forward_capacity(len: usize, replacements: &[Replacement<'_>]) -> Option<usize> {
    // Leave short patches and cheap same-length rewrites on the in-place path.
    if replacements.len() < 8 {
        return None;
    }
    let (mut next, mut removed, mut inserted, mut shifts) = (0, 0_usize, 0_usize, 0_usize);
    for &(start, old_len, new_lines) in replacements {
        let end = start.checked_add(old_len)?;
        if start < next || end > len {
            // Keep the pinned reverse-splice semantics for overlapping EOF hunks.
            return None;
        }
        next = end;
        removed += old_len;
        inserted = inserted.checked_add(new_lines.len())?;
        if old_len != new_lines.len() {
            shifts = shifts.saturating_add(len - end);
        }
    }
    if shifts < len.saturating_mul(4).max(1) {
        return None;
    }
    (len - removed).checked_add(inserted)?.checked_add(1)
}

fn locate_replacements<'a>(
    lines: &[&str],
    path: &str,
    chunks: &'a [UpdateFileChunk],
    mut visit: impl FnMut(Replacement<'a>),
) -> Result<(), String> {
    let mut line_index = 0;
    for chunk in chunks {
        if let Some(context) = &chunk.change_context {
            let index = seek_sequence(lines, std::slice::from_ref(context), line_index, false)
                .ok_or_else(|| format!("Failed to find context '{context}' in {path}"))?;
            line_index = index + 1;
        }
        if chunk.old_lines.is_empty() {
            let index = if lines.last().is_some_and(|line| line.is_empty()) {
                lines.len() - 1
            } else {
                lines.len()
            };
            visit((index, 0, chunk.new_lines.as_slice()));
            continue;
        }
        let mut pattern = chunk.old_lines.as_slice();
        let mut new_lines = chunk.new_lines.as_slice();
        let mut found = seek_sequence(lines, pattern, line_index, chunk.is_end_of_file);
        if found.is_none() && pattern.last().is_some_and(String::is_empty) {
            pattern = &pattern[..pattern.len() - 1];
            if new_lines.last().is_some_and(|line| line.is_empty()) {
                new_lines = &new_lines[..new_lines.len() - 1];
            }
            found = seek_sequence(lines, pattern, line_index, chunk.is_end_of_file);
        }
        let index = found.ok_or_else(|| expected_lines_error(path, &chunk.old_lines))?;
        visit((index, pattern.len(), new_lines));
        line_index = index + pattern.len();
    }
    Ok(())
}

fn expected_lines_error(path: &str, lines: &[String]) -> String {
    let [line] = lines else {
        return format!(
            "Failed to find expected lines in {path}:\n{}",
            lines.join("\n")
        );
    };
    format!("Failed to find expected lines in {path}:\n{line}")
}

#[cfg(test)]
mod tests {
    use std::{
        alloc::{GlobalAlloc, Layout, System},
        cell::Cell,
        fmt::Write,
    };

    #[test]
    fn single_line_renderer_keeps_global_match_priority_and_terminal_bytes() {
        use super::{
            contents, join_lines, locate_replacements, render_single_line_without_index,
            source_lines,
        };
        use crate::parser::UpdateFileChunk;

        let needle = "    let число = left - right; 🧪";
        let replacement = "    let число = left + right; 🦀";
        let old = needle.to_owned();
        let new = replacement.to_owned();
        let hunk = UpdateFileChunk {
            change_context: None,
            old_lines: vec![old],
            context_line_indices: Vec::new(),
            new_lines: vec![new],
            is_end_of_file: false,
        };
        let padding = "// ordinary line of source\n".repeat(4096);
        for (source, optimized) in [
            (format!("{needle}\n{padding}{needle}\n"), true),
            (format!("{padding}{needle}"), true),
            (format!("{padding}{needle}\n"), true),
            (format!("{padding}{needle} \t\u{2009}"), true),
            (format!("{padding}{needle} \t\n{needle} \t\n"), true),
            (
                format!("{padding}{needle} suffix\n{needle}\n{needle}\n"),
                true,
            ),
            (
                format!(
                    "{padding}{needle}   \n{}\n{needle}\n",
                    needle.replace('-', "—")
                ),
                true,
            ),
            (format!("{padding}{needle}\n\n"), false),
            (
                format!("{padding}{needle}\r\n").replace('\n', "\r\n"),
                false,
            ),
        ] {
            let mut lines = source_lines(&source);
            let mut replacement = None;
            locate_replacements(&lines, "fixture", std::slice::from_ref(&hunk), |found| {
                replacement = Some(found);
            })
            .unwrap();
            let (start, count, insert) = replacement.unwrap();
            lines.splice(start..start + count, insert.iter().map(String::as_str));
            let expected = join_lines(lines);
            let direct = render_single_line_without_index(&source, &hunk);
            assert_eq!(direct.is_some(), optimized);
            if let Some(direct) = direct {
                assert_eq!(direct, expected);
            }
            assert_eq!(
                contents(&source, "fixture", std::slice::from_ref(&hunk)).unwrap(),
                expected
            );
        }
    }

    #[test]
    fn repeated_suffixes_fall_back_before_accepting_a_lower_priority_match() {
        use super::{contents, render_single_line_without_index};
        use crate::parser::UpdateFileChunk;

        let needle = "wanted shared-ending";
        let replacement = "changed row";
        let repeated = "different shared-ending\n".repeat(4000);
        let source = format!("{needle} \t\n{repeated}{needle}\n");
        let hunk = UpdateFileChunk {
            change_context: None,
            old_lines: vec![needle.into()],
            context_line_indices: Vec::new(),
            new_lines: vec![replacement.into()],
            is_end_of_file: false,
        };
        assert!(render_single_line_without_index(&source, &hunk).is_none());
        let output = contents(&source, "fixture", &[hunk]).unwrap();
        assert_eq!(output, format!("{needle} \t\n{repeated}{replacement}\n"));
    }

    #[test]
    fn direct_preflight_agrees_with_position_based_validation() {
        use super::{locate_replacements, source_lines, verify_contents, verify_single_line};
        use crate::parser::UpdateFileChunk;

        let rows = [
            "missing line",
            "    let value = 10 - 1;",
            "\u{2003}let value = 10 — 1;\u{2002}",
            "    let value = 10 - 1;\t ",
            "    let value = 10 - 10; // not a match",
            "left\u{00a0}right",
            "left right",
            "\"Привет 🦀\"",
            "“Привет 🦀”",
            "  八十个 chars   ",
            "\t\t        ",
            "embedded\rbreak",
        ];
        let padding = "irrelevant source row & 🦀\n".repeat(2950);
        let mut n = 0;
        for &needle in &rows {
            let chunk = UpdateFileChunk {
                change_context: None,
                old_lines: vec![needle.to_owned()],
                new_lines: vec!["replacement".into()],
                context_line_indices: vec![],
                is_end_of_file: false,
            };
            let chunks = std::slice::from_ref(&chunk);
            for &row in &rows {
                for text in [
                    row.to_string(),
                    format!("{row}\n"),
                    format!("{row}\r\n"),
                    format!("prefix {row} suffix\n"),
                ] {
                    let template = [
                        format!("{text}\n{padding}"),
                        format!("{padding}{text}"),
                        format!("{padding}{text}\n{padding}"),
                    ];
                    assert!(template.iter().all(|s| s.len() >= 64 * 1024));
                    for source in template {
                        let expected =
                            locate_replacements(&source_lines(&source), "x.rs", chunks, |_| {});
                        assert_eq!(verify_single_line(&source, needle), expected.is_ok());
                        assert_eq!(verify_contents(&source, "x.rs", chunks), expected);
                        n += 1;
                    }
                }
            }
        }
        assert_eq!(n, 1_728);

        // Reaching the prefix probe cap may miss a later candidate, but
        // must never accept a line with a non-whitespace suffix.
        let needle = "whole source row";
        let ambiguous = format!("{needle} suffix\n").repeat(3700);
        assert!(!verify_single_line(&ambiguous, needle));
        let later = format!("{ambiguous}{needle}\t ");
        assert!(verify_single_line(&later, needle));
    }

    const ROW_BYTES: usize = 347;
    thread_local! {
        static COPIES: Cell<Option<(usize, usize)>> = const { Cell::new(None) };
    }

    struct RowCopyCounter;
    #[global_allocator]
    static ALLOCATOR: RowCopyCounter = RowCopyCounter;

    unsafe impl GlobalAlloc for RowCopyCounter {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            let _ = COPIES.try_with(|copies| {
                if let Some((bytes, count)) = copies.get()
                    && layout.size() == bytes
                {
                    copies.set(Some((bytes, count + 1)));
                }
            });
            unsafe { System.alloc(layout) }
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            unsafe { System.dealloc(ptr, layout) };
        }
    }

    fn count_allocations<T>(bytes: usize, operation: impl FnOnce() -> T) -> (T, usize) {
        COPIES.with(|copies| copies.set(Some((bytes, 0))));
        let value = operation();
        let (_, count) = COPIES.with(|copies| copies.replace(None).unwrap());
        (value, count)
    }

    #[test]
    fn sparse_runs_keep_exact_rows_and_only_refuse_overlap_or_dense_output() {
        use super::*;

        let a = ["first".to_owned(), "".to_owned()];
        let b = ["second".to_owned()];
        for source in [
            "",
            "\n",
            "single",
            "single\n",
            "single\n\n",
            "α 🦀\r\n\nβ\r\n",
            "\n\n\n\n",
        ] {
            let lines = source_lines(source);
            for start in 0..=lines.len() {
                for count in 0..=lines.len() - start {
                    for added in [&a[..], &b[..], &[]] {
                        let replacements = [(start, count, added), (start + count, 0, &b[..])];
                        let spans = sparse_render_spans(source, &lines, &replacements).unwrap();
                        let mut stock = lines.clone();
                        for (start, removed, new) in replacements.into_iter().rev() {
                            stock.splice(start..start + removed, new.iter().map(String::as_str));
                        }
                        assert_eq!(spans.join("\n"), join_lines(stock));
                    }
                }
            }
        }
        let source = "old\nnext\nlast\n";
        let lines = source_lines(source);
        assert!(sparse_render_spans(source, &lines, &[(0, 2, &b), (1, 2, &b)]).is_none());
        assert!(sparse_render_spans(source, &lines, &[(0, 4, &b)]).is_none());
        let dense = vec![String::new(); 510];
        assert!(sparse_render_spans(source, &lines, &[(0, 1, &dense)]).is_none());
    }

    #[test]
    fn applying_large_sparse_edits_keeps_text_and_final_blank_byte_exact() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fragment.txt");
        let prefix = "сохранить 🦀\r\n".repeat(5000);
        let middle = "separate\n".repeat(5000);
        let original = format!("{prefix}old\n{middle}remove\n\n");
        std::fs::write(&path, original).unwrap();
        let patch = concat!(
            "*** Begin Patch\n*** Update File: fragment.txt\n",
            "@@\n-old\n+new 🧪\n+next\n",
            "@@\n-remove\n",
            "@@\n+tail\n",
            "*** End Patch"
        );
        let reply = crate::apply_patch(patch, dir.path(), &Default::default()).unwrap();
        let actual = std::fs::read_to_string(path).unwrap();
        assert_eq!(
            reply,
            "Success. Updated the following files:\nM fragment.txt\n"
        );
        assert!(actual == format!("{prefix}new 🧪\nnext\n{middle}tail\n"));
    }

    #[test]
    fn verifying_hunks_does_not_render_the_edited_file() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().canonicalize().unwrap();
        let path = workspace.join("long.rs");
        let before = format!(
            "{}old\n{}",
            "// α Rust 🦀\r\n".repeat(50_000),
            "// unaffected λ\n".repeat(50_000)
        );
        let patch =
            "*** Begin Patch\n*** Update File: long.rs\n@@\n-old\n+new-marker\n*** End Patch";
        let after = before.replacen("old\n", "new-marker\n", 1);
        std::fs::write(&path, &before).unwrap();
        let args = crate::parser::parse_patch(patch).unwrap();

        let (result, count) = count_allocations(after.len(), || {
            crate::files::verify(&args.hunks, &workspace, false)
        });
        result.unwrap();
        assert_eq!(count, 0, "preflight materialized the edited source");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
        crate::files::apply(&args.hunks, &workspace).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), after);
    }

    #[test]
    fn applying_small_hunks_does_not_copy_untouched_source_rows() {
        let workspace = tempfile::tempdir().unwrap();
        let path = workspace.path().join("generated.rs");
        let before = "fn report_ready() -> bool { false }";
        let after = "fn report_ready() -> bool { true }";
        let mut source = String::new();
        for i in 0..4096 {
            if i == 2048 {
                writeln!(source, "{before}").unwrap();
            }
            let declaration = format!("const LABEL_{i:04}: &str = \"");
            let body = "x".repeat(ROW_BYTES - declaration.len() - 2);
            writeln!(source, "{declaration}{body}\";").unwrap();
        }
        let expected = source.replacen(before, after, 1);
        std::fs::write(&path, &source).unwrap();
        let patch = format!(
            "*** Begin Patch\n*** Update File: generated.rs\n@@\n-{before}\n+{after}\n*** End Patch\n"
        );
        let (applied, count) = count_allocations(ROW_BYTES, || {
            crate::apply_patch(&patch, workspace.path(), &Default::default())
        });
        applied.unwrap();
        assert_eq!(std::fs::read_to_string(path).unwrap(), expected);
        println!("allocations for untouched source rows: {count} × {ROW_BYTES} bytes");
        assert_eq!(count, 0);
    }
}
