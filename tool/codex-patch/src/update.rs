// Adapted from OpenAI Codex 67cc3c318dc8b5532db6ade4182b1dc6f3870889.
// Apache-2.0; see ../UPSTREAM.md, ../LICENSE and ../NOTICE.
//! The pinned default NormalizeToLf branch of file_update.rs.

use crate::{parser::UpdateFileChunk, seek_sequence::seek_sequence};

type Replacement<'a> = (usize, usize, &'a [String]);

pub(super) fn contents(
    original: &str,
    path: &str,
    chunks: &[UpdateFileChunk],
) -> Result<String, String> {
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

pub(super) fn verify_contents(
    original: &str,
    path: &str,
    chunks: &[UpdateFileChunk],
) -> Result<(), String> {
    // Preflight checks the same anchors and errors, without constructing
    // an edited copy. Application still reopens the latest source and reruns
    // matching after preceding hunks have changed the workspace.
    locate_replacements(&source_lines(original), path, chunks, |_| {})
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
        let index = found.ok_or_else(|| {
            format!(
                "Failed to find expected lines in {path}:\n{}",
                chunk.old_lines.join("\n")
            )
        })?;
        visit((index, pattern.len(), new_lines));
        line_index = index + pattern.len();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{
        alloc::{GlobalAlloc, Layout, System},
        cell::Cell,
        fmt::Write,
    };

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
