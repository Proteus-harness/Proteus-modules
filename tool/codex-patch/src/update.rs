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
    // Hunks need line indices, not copies of unchanged source or patch text.
    let mut lines = original.split('\n').collect::<Vec<_>>();
    if lines.last().is_some_and(|line| line.is_empty()) {
        lines.pop();
    }
    let replacements = replacements(&lines, path, chunks)?;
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

fn join_lines(mut lines: Vec<&str>) -> String {
    if !lines.last().is_some_and(|line| line.is_empty()) {
        lines.push("");
    }
    lines.join("\n")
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

fn replacements<'a>(
    lines: &[&str],
    path: &str,
    chunks: &'a [UpdateFileChunk],
) -> Result<Vec<Replacement<'a>>, String> {
    let mut result = Vec::new();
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
            result.push((index, 0, chunk.new_lines.as_slice()));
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
        result.push((index, pattern.len(), new_lines));
        line_index = index + pattern.len();
    }
    result.sort_by_key(|(index, _, _)| *index);
    Ok(result)
}

#[cfg(test)]
mod tests {
    use std::{
        alloc::{GlobalAlloc, Layout, System},
        cell::Cell,
        fmt::Write,
    };

    const ROW_BYTES: usize = 347;
    thread_local! { static COPIES: Cell<Option<usize>> = const { Cell::new(None) }; }

    struct RowCopyCounter;
    #[global_allocator]
    static ALLOCATOR: RowCopyCounter = RowCopyCounter;

    unsafe impl GlobalAlloc for RowCopyCounter {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            if layout.size() == ROW_BYTES {
                let _ = COPIES.try_with(|copies| {
                    if let Some(count) = copies.get() {
                        copies.set(Some(count + 1));
                    }
                });
            }
            unsafe { System.alloc(layout) }
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            unsafe { System.dealloc(ptr, layout) };
        }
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
        COPIES.with(|copies| copies.set(Some(0)));
        let applied = crate::apply_patch(&patch, workspace.path(), &Default::default());
        let count = COPIES.with(|copies| copies.replace(None).unwrap());
        applied.unwrap();
        assert_eq!(std::fs::read_to_string(path).unwrap(), expected);
        println!("allocations for untouched source rows: {count} × {ROW_BYTES} bytes");
        assert_eq!(count, 0);
    }
}
