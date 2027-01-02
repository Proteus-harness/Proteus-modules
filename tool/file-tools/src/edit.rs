//! `edit_file` tool: точечная замена текста в существующем файле
//! (opencode edit shape: old_string → new_string, опционально replace_all).

use std::{
    fs::File,
    io::{self, BufWriter, Read, Write},
    path::Path,
};

use memchr::memmem::Finder;
use proteus_contracts::{
    process_module::{ProcessModuleError, ToolModule, ToolModuleHostMut},
    tool_support::WorkspaceAtomicFile,
};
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
        host: &mut ToolModuleHostMut<'_>,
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

        if host.is_cancelled()? {
            return err_result(&call.id, &call.name, "edit_file canceled".to_owned());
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

        let mut content = match read_edit_content(&target_path) {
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
        // Non-growing replace-all has no size overflow or ambiguity to
        // discover in a separate pass. Count while updating the same owned
        // bytes, then stage exactly one descriptor-bound write. Keep the
        // existing vectorized one-byte path.
        if replace_all && old_string.len() > 1 && old_string.len() >= new_string.len() {
            let (bytes, replacements) = if old_string.len() == new_string.len() {
                replace_all_equal(content, old_string, new_string)
            } else {
                replace_all_shrink(content, old_string, new_string)
            };
            if replacements == 0 {
                return missing();
            }
            if host.is_cancelled()? {
                return err_result(&call.id, &call.name, "edit_file canceled".to_owned());
            }
            let mut target = match workspace_file_for_atomic_write(cwd_path, &target_path) {
                Ok(file) => CheckedEditWriter::new(file, || host.is_cancelled()),
                Err(error) => return err_result(&call.id, &call.name, error),
            };
            let bytes_written = bytes.len();
            let written = target.write_all(&bytes);
            drop(bytes);
            return finish_edit(
                &call.id,
                &call.name,
                &target_path,
                target,
                written,
                replacements,
                bytes_written,
            );
        }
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

        if host.is_cancelled()? {
            return err_result(&call.id, &call.name, "edit_file canceled".to_owned());
        }
        let mut target = match workspace_file_for_atomic_write(cwd_path, &target_path) {
            Ok(file) => CheckedEditWriter::new(file, || host.is_cancelled()),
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
            } else if content.len() >= LARGE_EDIT_BYTES
                && let ([old], []) = (old_string.as_bytes(), new_string.as_bytes())
            {
                let bytes = if content.len() / replacements >= 128 {
                    delete_spaced_ascii(std::mem::take(&mut content), *old)
                } else {
                    let mut bytes = std::mem::take(&mut content).into_bytes();
                    bytes.retain(|byte| byte != old);
                    bytes
                };
                debug_assert_eq!(bytes.len(), bytes_written);
                target.write_all(&bytes)
            } else {
                let replaced = content.replace(old_string, new_string);
                #[cfg(test)]
                MATERIALIZED_EDIT_BYTES.with(|bytes| bytes.set(replaced.len()));
                target.write_all(replaced.as_bytes())
            }
        } else if content.len() >= LARGE_EDIT_BYTES
            && old_string.len() == 1
            && (2..=64).contains(&new_string.len())
            && replacements >= 32 * 1024
            && offsets[..saved]
                .windows(2)
                .filter(|pair| pair[1] == pair[0] + 1)
                .count()
                >= saved * 2 / 3
        {
            // Densely repeated ASCII bytes (such as indentation tabs) need
            // not send one write to the buffered writer for every scalar.
            // The validated offsets still determine the exact replacement.
            let base = offsets[saved - 1] + 1;
            let suffix = memchr::memchr_iter(old_string.as_bytes()[0], &content.as_bytes()[base..])
                .map(|pos| base + pos);
            let matches = offsets[..saved].iter().copied().chain(suffix);
            write_growing_runs(&mut target, &content, matches, new_string)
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
                offsets[..saved]
                    .iter()
                    .map(|&offset| (offset, old_string))
                    .chain(suffix),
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
        // The source is no longer needed once the write has completed.
        drop(content);
        finish_edit(
            &call.id,
            &call.name,
            &target_path,
            target,
            written,
            replacements,
            bytes_written,
        )
    }
}

// The earlier path metadata check keeps its existing fast diagnostic, but
// it is not evidence of the actual byte count after opening or a concurrent
// extension. Never stage an edit based on more than the declared input limit.
fn read_edit_content(path: &Path) -> io::Result<String> {
    let file = File::open(path)?;
    // Like fs::read_to_string, use fresh descriptor metadata only as a
    // reservation hint. Include the overflow probe for exact-cap files.
    let hint = file.metadata().map_or(0, |metadata| metadata.len());
    read_bounded_edit(file, hint)
}

fn read_bounded_edit(reader: impl Read, size_hint: u64) -> io::Result<String> {
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(size_hint.min(MAX_EDIT_FILE_BYTES) as usize + 1)?;
    reader
        .take(MAX_EDIT_FILE_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_EDIT_FILE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "file grew beyond the 2 MiB edit budget",
        ));
    }
    // Match fs::read_to_string's invalid UTF-8 diagnostic for ordinary input.
    String::from_utf8(bytes).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "stream did not contain valid UTF-8",
        )
    })
}

#[cfg(test)]
#[test]
fn edit_reads_the_actual_limit_after_metadata_grows_stale() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("growing.txt");
    let file = File::create(&path).unwrap();
    file.set_len(MAX_EDIT_FILE_BYTES - 1).unwrap();
    let admitted = std::fs::metadata(&path).unwrap().len();
    assert!(admitted <= MAX_EDIT_FILE_BYTES);
    // Deterministic substitute for a writer racing the earlier stat.
    file.set_len(64 * 1024 * 1024).unwrap();
    let error = read_edit_content(&path).unwrap_err();
    assert_eq!(error.to_string(), "file grew beyond the 2 MiB edit budget");
    assert_eq!(std::fs::metadata(&path).unwrap().len(), 64 * 1024 * 1024);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);

    struct CountingReader {
        remaining: u64,
        read: u64,
    }
    impl Read for CountingReader {
        fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
            let count = self.remaining.min(bytes.len() as u64) as usize;
            bytes[..count].fill(b'x');
            self.remaining -= count as u64;
            self.read += count as u64;
            Ok(count)
        }
    }
    let mut reader = CountingReader {
        remaining: 64 * 1024 * 1024,
        read: 0,
    };
    let error = read_bounded_edit(&mut reader, admitted).unwrap_err();
    assert_eq!(error.to_string(), "file grew beyond the 2 MiB edit budget");
    assert_eq!(reader.read, MAX_EDIT_FILE_BYTES + 1);
}

#[cfg(test)]
#[test]
fn bounded_edit_keeps_existing_utf8_io_and_exact_size_results() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("input.txt");
    for bytes in [
        Vec::new(),
        b"small\r\ntext\n".to_vec(),
        "я🦀終".repeat(100).into_bytes(),
        vec![b'a'; MAX_EDIT_FILE_BYTES as usize - 1],
        vec![b'x'; MAX_EDIT_FILE_BYTES as usize],
        b"valid\xff".to_vec(),
        b"valid\xf0\x9f".to_vec(),
    ] {
        std::fs::write(&path, &bytes).unwrap();
        let expected = std::fs::read_to_string(&path).map_err(|e| (e.kind(), e.to_string()));
        let observed = read_edit_content(&path).map_err(|e| (e.kind(), e.to_string()));
        assert_eq!(observed, expected);
    }
    std::fs::remove_file(&path).unwrap();
    let expected = std::fs::read_to_string(&path).unwrap_err();
    let observed = read_edit_content(&path).unwrap_err();
    assert_eq!(
        (observed.kind(), observed.to_string()),
        (expected.kind(), expected.to_string())
    );
    let expected = std::fs::read_to_string(dir.path()).unwrap_err();
    let observed = read_edit_content(dir.path()).unwrap_err();
    assert_eq!(
        (observed.kind(), observed.to_string()),
        (expected.kind(), expected.to_string())
    );

    // Read errors still precede decoding errors for ordinary partial input.
    struct BrokenAfterInvalid(bool);
    impl Read for BrokenAfterInvalid {
        fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
            if self.0 {
                return Err(io::Error::other("fixture read failed"));
            }
            self.0 = true;
            output[0] = 0xff;
            Ok(1)
        }
    }
    let error = read_bounded_edit(BrokenAfterInvalid(false), 0).unwrap_err();
    assert_eq!(error.to_string(), "fixture read failed");

    // The real cap takes precedence over UTF-8 only on an oversized read.
    let mut oversized = vec![b'a'; MAX_EDIT_FILE_BYTES as usize + 1];
    oversized[0] = 0xff;
    std::fs::write(&path, &oversized).unwrap();
    assert_eq!(
        read_edit_content(&path).unwrap_err().to_string(),
        "file grew beyond the 2 MiB edit budget",
    );
}

const EDIT_CANCEL_INTERVAL: usize = 64 * 1024;

enum EditStop {
    Canceled,
    Host(ProcessModuleError),
}

struct CheckedEditWriter<W, F> {
    inner: W,
    is_cancelled: F,
    remaining: usize,
    stop: Option<EditStop>,
}

impl<W, F: FnMut() -> Result<bool, ProcessModuleError>> CheckedEditWriter<W, F> {
    fn new(inner: W, is_cancelled: F) -> Self {
        Self {
            inner,
            is_cancelled,
            remaining: EDIT_CANCEL_INTERVAL,
            stop: None,
        }
    }

    fn check_stop(&mut self) -> io::Result<()> {
        if self.stop.is_none() {
            self.stop = match (self.is_cancelled)() {
                Ok(false) => None,
                Ok(true) => Some(EditStop::Canceled),
                Err(error) => Some(EditStop::Host(error)),
            };
        }
        if self.stop.is_some() {
            // Latch at the next write boundary, including BufWriter drop.
            self.remaining = 0;
            // Do not use Interrupted: write_all would retry cancellation.
            Err(io::Error::other("edit_file stopped"))
        } else {
            Ok(())
        }
    }
}

impl<W: Write, F: FnMut() -> Result<bool, ProcessModuleError>> Write for CheckedEditWriter<W, F> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.remaining == 0 {
            self.check_stop()?;
            self.remaining = EDIT_CANCEL_INTERVAL;
        }
        let limit = bytes.len().min(self.remaining);
        let written = self.inner.write(&bytes[..limit])?;
        self.remaining -= written;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.stop.is_some() {
            self.check_stop()?;
        }
        self.inner.flush()
    }
}

#[cfg(test)]
#[test]
fn growing_edit_observes_stop_after_a_bounded_physical_prefix() {
    #[derive(Default)]
    struct CountingWriter {
        bytes: usize,
        maximum: usize,
    }
    impl Write for CountingWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.maximum = self.maximum.max(bytes.len());
            let count = bytes.len().min(4096);
            self.bytes += count;
            Ok(count)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let source = "a".repeat(MAX_EDIT_FILE_BYTES as usize);
    let replacement = "z".repeat(4096);
    let planned = source.len() as u64 * replacement.len() as u64;
    assert_eq!(planned, 8 * 1024 * 1024 * 1024);
    let mut writer = CheckedEditWriter::new(CountingWriter::default(), || Ok(true));
    let error = write_replacements(
        &mut writer,
        &source,
        source.match_indices("a"),
        &replacement,
    )
    .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::Other);
    assert!(matches!(writer.stop, Some(EditStop::Canceled)));
    assert_eq!(writer.inner.bytes, EDIT_CANCEL_INTERVAL);
    assert!(writer.inner.maximum <= EDIT_CANCEL_INTERVAL);
    assert!(writer.write_all(b"later").is_err());
    assert_eq!(writer.inner.bytes, EDIT_CANCEL_INTERVAL);
}

#[cfg(test)]
#[test]
fn checked_edit_writer_keeps_output_and_bounds_large_physical_writes() {
    #[derive(Default)]
    struct RecordingWriter {
        bytes: Vec<u8>,
        maximum: usize,
    }
    impl Write for RecordingWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.maximum = self.maximum.max(bytes.len());
            let count = bytes.len().min(17_003);
            self.bytes.extend_from_slice(&bytes[..count]);
            Ok(count)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let input = "я🦀
"
    .repeat(40_000);
    let mut probes = 0;
    let mut writer = CheckedEditWriter::new(RecordingWriter::default(), || {
        probes += 1;
        Ok(false)
    });
    writer.write_all(input.as_bytes()).unwrap();
    writer.flush().unwrap();
    writer.check_stop().unwrap();
    assert_eq!(writer.inner.bytes, input.as_bytes());
    assert!(writer.inner.maximum <= EDIT_CANCEL_INTERVAL);
    assert!(writer.stop.is_none());
    drop(writer);
    assert_eq!(probes, (input.len() - 1) / EDIT_CANCEL_INTERVAL + 1);
}

fn stopped_edit(id: &str, name: &str, stop: EditStop) -> Result<String, ProcessModuleError> {
    match stop {
        EditStop::Canceled => err_result(id, name, "edit_file canceled".to_owned()),
        EditStop::Host(error) => Err(error),
    }
}

fn finish_edit(
    id: &str,
    name: &str,
    target_path: &Path,
    mut target: CheckedEditWriter<
        WorkspaceAtomicFile,
        impl FnMut() -> Result<bool, ProcessModuleError>,
    >,
    written: io::Result<()>,
    replacements: usize,
    bytes_written: usize,
) -> Result<String, ProcessModuleError> {
    if let Some(stop) = target.stop.take() {
        return stopped_edit(id, name, stop);
    }
    if let Err(e) = written {
        return err_result(
            id,
            name,
            format!("failed to write {}: {e}", target_path.display()),
        );
    }
    // An abandoned stage is removed by WorkspaceAtomicFile::drop. This
    // check is before publication, not a promise to undo a started commit.
    if target.check_stop().is_err() {
        return stopped_edit(id, name, target.stop.take().expect("stopped edit"));
    }
    if let Err(error) = target.inner.commit() {
        return err_result(id, name, error);
    }

    let metadata = json!({
        "path": target_path.display().to_string(),
        "replacements": replacements,
        "bytes_written": bytes_written,
    });
    ok_result(
        id,
        name,
        format!(
            "Replaced {replacements} occurrence(s) in {}",
            target_path.display()
        ),
        metadata,
    )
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
    for block in [
        "x".to_owned(),
        "aé中🦀".repeat(16),
        "longer text".repeat(64),
    ] {
        let repetitions = 512 * 1024 / (block.len() + 1);
        let text = format!("{block}\t").repeat(repetitions);
        let expected = text.replace('\t', "");
        let ptr = text.as_ptr();
        let bytes = delete_spaced_ascii(text, b'\t');
        assert_eq!(bytes, expected.as_bytes());
        assert_eq!(bytes.as_ptr(), ptr);
    }
}

/// Count matches against the original suffix and update only their fixed
/// width locations. Batch offsets before mutating to keep the finder
/// advancing within the same original slice, even if a replacement
/// contains the needle itself.
#[inline(never)]
fn replace_all_equal(content: String, needle: &str, replacement: &str) -> (Vec<u8>, usize) {
    debug_assert!(needle.len() > 1 && needle.len() == replacement.len());
    let mut bytes = content.into_bytes();
    let needle = needle.as_bytes();
    let replacement = replacement.as_bytes();
    let finder = Finder::new(needle);
    let mut read = 0;
    let mut total = 0;
    let mut offsets = [0usize; 256];
    loop {
        let mut found = finder.find_iter(&bytes[read..]);
        let count = offsets
            .iter_mut()
            .zip(&mut found)
            .map(|(slot, at)| *slot = at)
            .count();
        if count == 0 {
            break;
        }
        for &at in &offsets[..count] {
            let at = read + at;
            bytes[at..at + needle.len()].copy_from_slice(replacement);
        }
        total += count;
        if count < offsets.len() {
            break;
        }
        read += offsets[count - 1] + needle.len();
    }
    (bytes, total)
}

#[test]
fn equal_width_replace_all_counts_and_edits_original_suffix_in_one_pass() {
    for (needle, replacement) in [
        ("aa", "ba"),
        ("aaaa", "aaba"),
        ("🦀", "éé"),
        ("old anchor", "new anchor"),
        ("стар", "éééé"),
    ] {
        for count in [0, 1, 2, 31, 32, 33, 255, 256, 257, 512, 1024] {
            for gap in ["", "x", "α🦀\r\n"] {
                let text = format!("{gap}{}{}", format!("{needle}{gap}").repeat(count), "tail");
                let expected = text.replace(needle, replacement);
                let expected_count = text.matches(needle).count();
                let allocation = text.as_ptr();
                let (actual, actual_count) = replace_all_equal(text, needle, replacement);
                assert_eq!(actual, expected.as_bytes());
                assert_eq!(actual_count, expected_count);
                assert_eq!(actual.as_ptr(), allocation);
            }
        }
    }
}

/// Count and compact non-overlapping multi-byte matches in the original
/// allocation. Each destination ends before the unread suffix. No match
/// can be introduced by replacement text that has already been written.
#[inline(never)]
fn replace_all_shrink(content: String, needle: &str, replacement: &str) -> (Vec<u8>, usize) {
    debug_assert!(needle.len() > 1 && replacement.len() < needle.len());
    let mut bytes = content.into_bytes();
    let needle = needle.as_bytes();
    let replacement = replacement.as_bytes();
    let finder = Finder::new(needle);
    let mut read = 0;
    let mut written = 0;
    let mut total = 0;
    let mut offsets = [0usize; 256];
    loop {
        let base = read;
        let mut found = finder.find_iter(&bytes[base..]);
        let count = offsets
            .iter_mut()
            .zip(&mut found)
            .map(|(slot, at)| *slot = at)
            .count();
        if count == 0 {
            break;
        }
        let mut i = 0;
        while i < count {
            let at = base + offsets[i];
            let mut end = i + 1;
            while end < count && offsets[end] == offsets[end - 1] + needle.len() {
                end += 1;
            }
            let mut repetitions = end - i;
            if i == 0 && end == offsets.len() {
                // The whole batch is one exact repeated original block.
                // Follow it by comparing original blocks before mutating,
                // then count only the short tail of that run.
                let block_len = needle.len() * repetitions;
                let mut scan = at + block_len;
                while bytes[scan..].starts_with(&bytes[at..at + block_len]) {
                    scan += block_len;
                    repetitions += offsets.len();
                }
                repetitions += bytes[scan..]
                    .chunks_exact(needle.len())
                    .take_while(|part| *part == needle)
                    .count();
            }

            let unchanged = at - read;
            if read != written && unchanged != 0 {
                bytes.copy_within(read..at, written);
            }
            written += unchanged;
            let length = replacement.len() * repetitions;
            if replacement.len() == 1 {
                bytes[written..written + length].fill(replacement[0]);
            } else if length != 0 {
                bytes[written..written + replacement.len()].copy_from_slice(replacement);
                // Copy the already written replacement prefix to expand
                // adjacent matches in bulk; all these destinations are
                // still within the source span we just proved.
                let mut filled = replacement.len();
                while filled < length {
                    let next = filled.min(length - filled);
                    bytes.copy_within(written..written + next, written + filled);
                    filled += next;
                }
            }
            written += length;
            read = at + needle.len() * repetitions;
            total += repetitions;
            i = end;
        }
        if count < offsets.len() {
            break;
        }
    }
    if read != written {
        bytes.copy_within(read.., written);
        bytes.truncate(written + bytes.len() - read);
    }
    (bytes, total)
}

#[test]
fn shrinking_replace_all_preserves_original_matches_and_owned_buffer() {
    for (needle, replacement) in [
        ("anchorXX", "short"),
        ("запись語🦀", "é"),
        ("aaaa", "aa"),
        ("aa", ""),
        ("aa", "b"),
        ("🦀", "é"),
    ] {
        for count in [0, 1, 31, 32, 33, 255, 256, 257, 511, 512, 513, 1024, 2049] {
            for gap in ["", "x", "α🦀\r\n"] {
                let text = format!(
                    "{gap}{}{gap}{}tail",
                    needle.repeat(count),
                    format!("{needle}{gap}").repeat(count),
                );
                let expected = text.replace(needle, replacement);
                let expected_count = text.matches(needle).count();
                let allocation = text.as_ptr();
                let (actual, actual_count) = replace_all_shrink(text, needle, replacement);
                assert_eq!(actual, expected.as_bytes());
                assert_eq!(actual_count, expected_count);
                assert_eq!(actual.as_ptr(), allocation);
            }
        }
        let text = format!(
            "{}{}{}",
            "x".repeat(768 * 1024),
            format!("{needle} tail\n").repeat(257),
            "x".repeat(768 * 1024),
        );
        let expected = text.replace(needle, replacement);
        let expected_count = text.matches(needle).count();
        let allocation = text.as_ptr();
        let (actual, actual_count) = replace_all_shrink(text, needle, replacement);
        assert_eq!(actual, expected.as_bytes());
        assert_eq!(actual_count, expected_count);
        assert_eq!(actual.as_ptr(), allocation);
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

/// Emit adjacent matches using one bounded repeated-replacement page.
/// All offsets are nonoverlapping one-byte ASCII matches in source order.
fn write_growing_runs(
    target: impl Write,
    content: &str,
    offsets: impl Iterator<Item = usize>,
    replacement: &str,
) -> io::Result<()> {
    let copies = 8192 / replacement.len();
    let page = replacement.repeat(copies);
    let mut out = BufWriter::new(target);
    let mut cursor = 0;
    let mut matches = offsets.peekable();
    let (mut observed, mut groups) = (0, 0);
    while let Some(offset) = matches.next() {
        out.write_all(&content.as_bytes()[cursor..offset])?;
        cursor = offset + 1;
        let mut count = 1;
        while matches.peek() == Some(&cursor) {
            let _ = matches.next();
            cursor += 1;
            count += 1;
        }
        observed += count;
        groups += 1;
        while count >= copies {
            out.write_all(page.as_bytes())?;
            count -= copies;
        }
        out.write_all(&page.as_bytes()[..count * replacement.len()])?;
        if observed >= 4096 {
            // A dense prefix does not guarantee a dense tail. Resume the
            // ordinary span writer if adjacency stops amortizing the runs.
            if groups * 3 > observed {
                for offset in matches {
                    out.write_all(&content.as_bytes()[cursor..offset])?;
                    out.write_all(replacement.as_bytes())?;
                    cursor = offset + 1;
                }
                break;
            }
            observed = 0;
            groups = 0;
        }
    }
    out.write_all(&content.as_bytes()[cursor..])?;
    out.flush()
}

#[test]
fn growing_runs_match_nonoverlapping_replacements_and_adaptive_tail() {
    for text in [
        "\t\t\t\tlet x = y;\n".repeat(20_000),
        "\t".repeat(40_000) + &"\tx".repeat(40_000),
        "\t".repeat(8193),
        "я🦀\t\tβ\n\tlast".to_owned(),
    ] {
        for replacement in ["  ", "    ", "🦀", "abc🦀def"] {
            let mut output = Vec::new();
            write_growing_runs(
                &mut output,
                &text,
                memchr::memchr_iter(b'\t', text.as_bytes()),
                replacement,
            )
            .unwrap();
            assert_eq!(output, text.replace('\t', replacement).as_bytes());
        }
    }
}

#[test]
fn growing_runs_propagate_buffered_write_failure() {
    struct FailingWriter(usize);
    impl Write for FailingWriter {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            if self.0 == 0 {
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, "fixture"));
            }
            let len = self.0.min(data.len());
            self.0 -= len;
            Ok(len)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let content = "\t".repeat(40_000);
    let error = write_growing_runs(
        FailingWriter(9000),
        &content,
        memchr::memchr_iter(b'\t', content.as_bytes()),
        "    ",
    )
    .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
}
