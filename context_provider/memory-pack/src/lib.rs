//! JSONL memory reference process module.
//!
//! Provides `jsonl_memory` tools and an automatic recall context provider.

use std::{
    borrow::Cow,
    fs::{self, OpenOptions},
    io::{BufRead, BufReader, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::Mutex,
};

use anyhow::{Context, Result, anyhow};
use memory_adapter::{DirectMetadata, can_skip_metadata_roundtrip};
use proteus_contracts::{
    domain::{MemoryItem, MemoryQuery},
    process_module::{ModuleRegistry, ProcessModuleError, ProcessModuleResult},
};
use serde::Deserialize;
#[cfg(test)]
use serde_json::Value;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct JsonlMemoryConfig {
    #[serde(default = "JsonlMemoryStoreModule::default_path")]
    path: PathBuf,
}

pub fn config_schema() -> proteus_contracts::domain::ModuleConfigSchema {
    use proteus_contracts::domain::{ConfigField, ConfigValueSchema, ModuleConfigSchema};
    ModuleConfigSchema {
        fields: vec![
            ConfigField::new(
                "path",
                "Файл памяти",
                "Путь относительно рабочей папки модуля.",
                ConfigValueSchema::text(),
            )
            .with_default(
                JsonlMemoryStoreModule::default_path()
                    .to_string_lossy()
                    .into_owned(),
            ),
        ],
    }
}

impl Default for JsonlMemoryConfig {
    fn default() -> Self {
        Self {
            path: JsonlMemoryStoreModule::default_path(),
        }
    }
}

pub struct JsonlMemoryStoreModule {
    path: PathBuf,
    lock: Mutex<()>,
}

impl JsonlMemoryStoreModule {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            lock: Mutex::new(()),
        }
    }

    pub fn default_path() -> PathBuf {
        PathBuf::from(".proteus/memory.jsonl")
    }
}

impl Default for JsonlMemoryStoreModule {
    fn default() -> Self {
        Self::new(Self::default_path())
    }
}

impl memory_adapter::MemoryStore for JsonlMemoryStoreModule {
    fn remember(&self, item: &MemoryItem) -> Result<(), ProcessModuleError> {
        encode_memory_line(item)
            .and_then(|line| self.append_line(line))
            .map_err(|error| ProcessModuleError::new(format!("{error:#}")))
    }
    fn recall(&self, query: &MemoryQuery) -> Result<Vec<MemoryItem>, ProcessModuleError> {
        recall_impl(&self.path, query, None)
            .map_err(|error| ProcessModuleError::new(format!("{error:#}")))
    }

    fn recall_cancellable(
        &self,
        query: &MemoryQuery,
        cancelled: &RecallProbe<'_>,
    ) -> ProcessModuleResult<Vec<MemoryItem>> {
        recall_impl(&self.path, query, Some(cancelled))
            .and_then(|items| {
                check_recall(cancelled)?;
                Ok(items)
            })
            .map_err(|error| ProcessModuleError::new(format!("{error:#}")))
    }
}

fn encode_memory_line(item: &MemoryItem) -> Result<Vec<u8>> {
    let item_json = serde_json::to_string(item)?;
    // Preserve legacy numeric/depth normalization for nontrivial metadata.
    let mut line = if can_skip_metadata_roundtrip(&item.metadata, DirectMetadata::JsonlFlat) {
        item_json.into_bytes()
    } else {
        let normalized: MemoryItem =
            serde_json::from_str(&item_json).context("invalid MemoryItem JSON")?;
        let mut bytes = item_json.into_bytes();
        bytes.clear();
        serde_json::to_writer(&mut bytes, &normalized)?;
        bytes
    };
    line.push(b'\n');
    Ok(line)
}

impl JsonlMemoryStoreModule {
    fn append_line(&self, mut line: Vec<u8>) -> Result<()> {
        let _guard = self
            .lock
            .lock()
            .map_err(|_| anyhow!("jsonl memory mutex poisoned"))?;
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("failed to create {}", parent.display()))?;
        }
        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(&self.path)
            .with_context(|| format!("failed to open memory {}", self.path.display()))?;
        if needs_line_separator(&mut file)? {
            // Two updated workers can open the same imported file. Lock only
            // repair, then recheck the opened file before adding a separator.
            file.try_lock().with_context(|| {
                format!(
                    "cannot lock unterminated JSONL memory file {}",
                    self.path.display()
                )
            })?;
            if needs_line_separator(&mut file)? {
                line.insert(0, b'\n');
            }
        }
        file.write_all(&line)?;
        file.flush()?;
        Ok(())
    }
}

// A complete imported record can end at EOF without LF. Keep the original
// bytes and append the separator and new row together when one is missing.
fn needs_line_separator(file: &mut fs::File) -> std::io::Result<bool> {
    if file.metadata()?.len() == 0 {
        return Ok(false);
    }
    file.seek(SeekFrom::End(-1))?;
    let mut last = [0];
    file.read_exact(&mut last)?;
    Ok(last[0] != b'\n')
}

type RecallProbe<'a> = dyn Fn() -> ProcessModuleResult<bool> + 'a;

fn check_recall(cancelled: &RecallProbe<'_>) -> std::io::Result<()> {
    if cancelled().map_err(std::io::Error::other)? {
        // BufRead retries Interrupted. Cancellation must end the read instead.
        Err(std::io::Error::other("memory recall was canceled"))
    } else {
        Ok(())
    }
}

struct RecallReader<'a, R> {
    source: R,
    cancelled: &'a RecallProbe<'a>,
}

impl<R: Read> Read for RecallReader<'_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        check_recall(self.cancelled)?;
        self.source.read(buffer)
    }
}

fn recall_impl(
    path: &Path,
    query: &MemoryQuery,
    cancelled: Option<&RecallProbe<'_>>,
) -> Result<Vec<MemoryItem>> {
    if query.limit == 0 {
        return Ok(Vec::new());
    }
    let file = match OpenOptions::new().read(true).open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    match cancelled {
        Some(cancelled) => recall_lines(
            BufReader::with_capacity(
                8 * 1024,
                RecallReader {
                    source: file,
                    cancelled,
                },
            ),
            path,
            query,
        ),
        None => recall_lines(BufReader::new(file), path, query),
    }
}

fn recall_lines(
    mut reader: BufReader<impl Read>,
    path: &Path,
    query: &MemoryQuery,
) -> Result<Vec<MemoryItem>> {
    let mut items = Vec::new();
    let mut line = Vec::new();
    for line_number in 1usize.. {
        match next_recall_line(&mut reader, &mut line, path, &query.text, line_number)? {
            RecallLine::End => break,
            RecallLine::Skipped => {}
            RecallLine::Matched(item) => items.push(item),
        }
        if items.len() >= query.limit {
            break;
        }
        // Never retain a large outlier as scratch for all following records.
        if line.capacity() > reader.capacity() {
            line = Vec::new();
        } else {
            line.clear();
        }
    }
    Ok(items)
}

enum RecallLine {
    End,
    Skipped,
    Matched(MemoryItem),
}

fn next_recall_line(
    reader: &mut impl BufRead,
    scratch: &mut Vec<u8>,
    path: &Path,
    query: &str,
    line_number: usize,
) -> Result<RecallLine> {
    let read_context = || format!("failed to read JSONL memory line {line_number}");
    let decode_utf8 = |_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "stream did not contain valid UTF-8",
        )
    };
    let scanned = loop {
        let buffer = match reader.fill_buf() {
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            result => result.with_context(read_context)?,
        };
        if buffer.is_empty() {
            return Ok(RecallLine::End);
        }
        let Some(end) = memchr::memchr(b'\n', buffer) else {
            // The bytes before this boundary have already been scanned.
            // Keep them once, and resume looking for LF in the next buffer.
            scratch.extend_from_slice(buffer);
            break buffer.len();
        };
        // Complete rows are already contiguous. Decode directly from the
        // reader, moving only the matching item's fields into the reply.
        let text = std::str::from_utf8(&buffer[..end])
            .map_err(decode_utf8)
            .with_context(read_context)?;
        let row = parse_recall_row(
            text.strip_suffix('\r').unwrap_or(text),
            path,
            query,
            line_number,
        );
        reader.consume(end + 1);
        return row;
    };
    reader.consume(scanned);
    reader
        .read_until(b'\n', scratch)
        .with_context(read_context)?;
    // A UTF-8 character can straddle the read boundary. Check the complete
    // row once, just as BufRead::read_line did.
    let text = std::str::from_utf8(scratch)
        .map_err(decode_utf8)
        .with_context(read_context)?;
    let text = match text.strip_suffix('\n') {
        Some(text) => text.strip_suffix('\r').unwrap_or(text),
        None => text,
    };
    parse_recall_row(text, path, query, line_number)
}

fn parse_recall_row(
    text: &str,
    path: &Path,
    query: &str,
    line_number: usize,
) -> Result<RecallLine> {
    let item = recall_line(text, query).with_context(|| {
        format!(
            "invalid MemoryItem JSON in {} line {line_number}",
            path.display()
        )
    })?;
    Ok(item.map_or(RecallLine::Skipped, RecallLine::Matched))
}

#[derive(Deserialize)]
#[serde(rename = "MemoryItem")]
struct BorrowedMemoryItem<'a> {
    #[serde(borrow)]
    kind: Cow<'a, str>,
    #[serde(borrow)]
    content: Cow<'a, str>,
    metadata: serde_json::Value,
}

fn recall_line(text: &str, query: &str) -> serde_json::Result<Option<MemoryItem>> {
    let matches = |content: &str| query.is_empty() || content.contains(query);
    match serde_json::from_str::<BorrowedMemoryItem<'_>>(text) {
        Ok(item) => {
            Ok(matches(&item.content)
                .then(|| MemoryItem::new(item.kind, item.content, item.metadata)))
        }
        // Preserve the canonical parser's errors and accepted alternate forms.
        Err(_) => serde_json::from_str::<MemoryItem>(text)
            .map(|item| matches(&item.content).then_some(item)),
    }
}

pub fn register_modules(registry: &mut dyn ModuleRegistry) -> Result<(), ProcessModuleError> {
    let config: JsonlMemoryConfig = JsonlMemoryConfig::deserialize(registry.module_config())
        .map_err(|error| {
            ProcessModuleError::new(format!("invalid jsonl memory config: {error}"))
        })?;
    memory_adapter::register(
        registry,
        "jsonl_memory",
        JsonlMemoryStoreModule::new(config.path),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use memory_adapter::MemoryStore as _;

    #[test]
    fn canceled_recall_does_not_finish_a_large_buffered_row_or_return_partial_results() {
        use std::cell::Cell;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("memory.jsonl");
        let first = MemoryItem::new("fact", "target first", Value::Null);
        let unrelated = MemoryItem::new("fact", "ordinary long note ".repeat(128_000), Value::Null);
        let last = MemoryItem::new("fact", "target last 🙂", Value::Null);
        let store = JsonlMemoryStoreModule::new(path.clone());
        for item in [&first, &unrelated, &last] {
            store.remember(item).unwrap();
        }
        let expected = std::fs::read(&path).unwrap();
        assert!(expected.len() > 2 * 1024 * 1024);

        let polls = Cell::new(0);
        let query = MemoryQuery::new("target", 4);
        let interrupted = store.recall_cancellable(&query, &|| {
            let observed = polls.get() + 1;
            polls.set(observed);
            Ok(observed >= 4)
        });
        println!(
            "memory scan cancellation: poll_count={}, result_is_error={}",
            polls.get(),
            interrupted.is_err()
        );
        assert!(
            interrupted
                .unwrap_err()
                .message
                .contains("memory recall was canceled")
        );
        assert_eq!(polls.get(), 4);
        assert_eq!(std::fs::read(&path).unwrap(), expected);
        assert_eq!(
            store.recall_cancellable(&query, &|| Ok(false)).unwrap(),
            [first, last]
        );
    }

    #[test]
    fn remember_reuses_bytes_without_changing_legacy_normalization() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("memory.jsonl");
        let store = JsonlMemoryStoreModule::new(path.clone());
        let mut expected = Vec::new();
        for item in [
            MemoryItem::new(
                "note",
                "контент ☕\n \\ \t".repeat(16_384),
                serde_json::json!({
                    "nested": {"s": "quoted \" text", "number": 1.2345678901234567_f64},
                    "signed_zero": -0.0,
                    "list": [null, false, {}],
                }),
            ),
            MemoryItem::new("empty", "", Value::Null),
            MemoryItem::new(
                "fact",
                "quoted \" text\n".repeat(1024),
                serde_json::json!({"source":"user", "origin":"cli", "active":true}),
            ),
        ] {
            let payload = serde_json::to_string(&item).unwrap();
            let normalized: MemoryItem = serde_json::from_str(&payload).unwrap();
            expected.extend(serde_json::to_vec(&normalized).unwrap());
            expected.push(b'\n');
            store.remember(&item).unwrap();
        }
        assert_eq!(fs::read(&path).unwrap(), expected);

        let deep = (0..140).fold(Value::Null, |value, _| Value::Array(vec![value]));
        let deep = MemoryItem::new("deep", "depth fixture", deep);
        let payload = serde_json::to_string(&deep).unwrap();
        let legacy_error = serde_json::from_str::<MemoryItem>(&payload).unwrap_err();
        let actual = store.remember(&deep).unwrap_err();
        assert_eq!(
            actual.message,
            format!("invalid MemoryItem JSON: {legacy_error}")
        );
        assert_eq!(fs::read(path).unwrap(), expected);
    }

    #[test]
    fn split_memory_rows_do_not_scan_the_buffered_prefix_twice() {
        struct Observed<R> {
            reader: R,
            exposed: usize,
        }

        impl<R: Read> Read for Observed<R> {
            fn read(&mut self, output: &mut [u8]) -> std::io::Result<usize> {
                self.reader.read(output)
            }
        }

        impl<R: BufRead> BufRead for Observed<R> {
            fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
                let bytes = self.reader.fill_buf()?;
                self.exposed += bytes.len();
                Ok(bytes)
            }

            fn consume(&mut self, amount: usize) {
                self.reader.consume(amount);
            }
        }

        let row = MemoryItem::new("fact", "x".repeat(4096) + "🙂 target", Value::Null);
        let json = serde_json::to_string(&row).unwrap();
        let prefix = json.find('🙂').unwrap() + 2;
        let input = format!("{json}\r\n");
        let path = Path::new("fixture.jsonl");
        let mut reader = Observed {
            reader: BufReader::with_capacity(prefix, input.as_bytes()),
            exposed: 0,
        };
        let mut scratch = Vec::new();
        let found = next_recall_line(&mut reader, &mut scratch, path, "target", 1).unwrap();
        assert!(matches!(found, RecallLine::Matched(found) if found == row));
        eprintln!(
            "bytes offered to the split-line scanners: {} (line {})",
            reader.exposed,
            input.len()
        );
        assert_eq!(reader.exposed, input.len(), "prefix was exposed twice");

        let mut invalid = input.into_bytes();
        invalid[prefix] = 0xff;
        scratch.clear();
        let mut reader = BufReader::with_capacity(prefix, invalid.as_slice());
        let error = match next_recall_line(&mut reader, &mut scratch, path, "target", 3) {
            Err(error) => error,
            Ok(_) => panic!("invalid UTF-8 was accepted"),
        };
        assert_eq!(error.to_string(), "failed to read JSONL memory line 3");
        assert_eq!(
            error.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn complete_buffered_rows_need_no_line_scratch() {
        let note = MemoryItem::new("fact", "fixture text 🙂", Value::Null);
        let row = serde_json::to_string(&note).unwrap();
        let input = format!("{row}\r\n").repeat(64);
        assert!(input.len() < 8192);
        let mut reader = BufReader::new(input.as_bytes());
        let mut scratch = Vec::new();
        for index in 1..=64 {
            let item = next_recall_line(
                &mut reader,
                &mut scratch,
                Path::new("fixture.jsonl"),
                "fixture",
                index,
            )
            .unwrap();
            assert!(matches!(item, RecallLine::Matched(item) if item == note));
            assert_eq!(scratch.capacity(), 0, "row {index} copied to scratch");
            scratch.clear();
        }
        assert!(matches!(
            next_recall_line(
                &mut reader,
                &mut scratch,
                Path::new("fixture.jsonl"),
                "",
                65
            )
            .unwrap(),
            RecallLine::End
        ));
    }

    #[test]
    fn jsonl_read_diagnostic_names_the_line_and_respects_the_result_limit() {
        let row = MemoryItem::new("fact", "fixture", Value::Null);
        let line = serde_json::to_string(&row).unwrap();
        let input = [line.as_bytes(), b"\r\n\xff\n"].concat();
        let path = Path::new("fixture");
        let read = |limit| {
            recall_lines(
                BufReader::new(&input[..]),
                path,
                &MemoryQuery::new("fixture", limit),
            )
        };

        assert_eq!(read(1).unwrap(), [row]);
        let error = read(2).unwrap_err();
        assert_eq!(error.to_string(), "failed to read JSONL memory line 2");
        let source = error.downcast_ref::<std::io::Error>().unwrap();
        assert_eq!(source.kind(), std::io::ErrorKind::InvalidData);
    }

    #[test]
    fn jsonl_recall_preserves_line_boundaries_and_stops_at_the_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("memory.jsonl");
        let facts = [
            MemoryItem::new("fact", "не подходит".repeat(7000), Value::Null),
            MemoryItem::new("fact", "Match 🙂", Value::Null),
            MemoryItem::new("fact", "Match é", Value::Null),
        ];
        let rows = facts
            .each_ref()
            .map(|fact| serde_json::to_string(fact).unwrap());
        let store = JsonlMemoryStoreModule::new(path.clone());
        fs::write(&path, format!("{}\r\n{}\n{}\r", rows[0], rows[1], rows[2])).unwrap();
        assert_eq!(
            store.recall(&MemoryQuery::new("Match", 10)).unwrap(),
            facts[1..]
        );

        let mut data = format!("{}\r\n{}\n", rows[0], rows[1]).into_bytes();
        data.extend_from_slice(b"\xff\r\n");
        fs::write(&path, data).unwrap();
        assert_eq!(
            store.recall(&MemoryQuery::new("Match", 1)).unwrap(),
            facts[1..2]
        );
        let error = store.recall(&MemoryQuery::new("Match", 2)).unwrap_err();
        assert!(error.to_string().contains("valid UTF-8"), "{error}");
    }

    #[test]
    fn jsonl_recall_preserves_json_error_columns_for_crlf_and_bare_cr() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("memory.jsonl");
        let store = JsonlMemoryStoreModule::new(path.clone());
        for (row, raw) in [("{", "{\r\n"), ("{\r", "{\r")] {
            fs::write(&path, raw).unwrap();
            let expected = serde_json::from_str::<MemoryItem>(row).unwrap_err();
            let actual = store.recall(&MemoryQuery::new("", 10)).unwrap_err();
            assert!(actual.to_string().contains("line 1:"), "{actual}");
            assert!(
                actual.to_string().ends_with(&expected.to_string()),
                "{actual}"
            );
        }
    }

    #[test]
    fn configured_jsonl_backend_remembers_across_reopened_store() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("memory.jsonl");
        let fact = MemoryItem::new(
            "fact",
            "durable architecture fact",
            serde_json::json!({"scope":"owner"}),
        );
        JsonlMemoryStoreModule::new(path.clone())
            .remember(&fact)
            .unwrap();
        let result = JsonlMemoryStoreModule::new(path)
            .recall(&MemoryQuery::new("architecture", 10))
            .unwrap();
        let recalled = result;
        assert_eq!(recalled.len(), 1);
        assert_eq!(recalled[0].kind, fact.kind);
        assert_eq!(recalled[0].content, fact.content);
        assert_eq!(recalled[0].metadata["scope"], "owner");
    }

    #[test]
    fn remember_appends_after_unterminated_import_without_joining_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("memory.jsonl");
        let original = MemoryItem::new("preference", "сохранённый факт 🦀", Value::Null);
        let added = MemoryItem::new("fact", "new \"quoted\" fact", Value::Null);
        let original_line = serde_json::to_vec(&original).unwrap();
        let added_line = encode_memory_line(&added).unwrap();
        let store = JsonlMemoryStoreModule::new(path.clone());
        let query = MemoryQuery::new("", 10);

        for ending in [b"" as &[u8], b"\r", b"\n", b"\r\n"] {
            let imported = [original_line.as_slice(), ending].concat();
            fs::write(&path, &imported).unwrap();
            assert_eq!(store.recall(&query).unwrap(), [original.clone()]);
            store.remember(&added).unwrap();
            let actual = fs::read(&path).unwrap();
            let separator = if ending.ends_with(b"\n") {
                b"" as &[u8]
            } else {
                b"\n"
            };
            assert_eq!(
                actual,
                [imported.as_slice(), separator, &added_line].concat(),
                "ending {ending:?}"
            );
            assert_eq!(
                store.recall(&query).unwrap(),
                [original.clone(), added.clone()]
            );
        }
        fs::write(&path, []).unwrap();
        store.remember(&added).unwrap();
        assert_eq!(fs::read(&path).unwrap(), added_line);
        assert_eq!(store.recall(&query).unwrap(), [added]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn contested_unterminated_record_is_untouched_and_a_retry_works() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("memory.jsonl");
        let original = MemoryItem::new("fact", "imported", Value::Null);
        let next = MemoryItem::new("fact", "next", Value::Null);
        let original_bytes = serde_json::to_vec(&original).unwrap();
        fs::write(&path, &original_bytes).unwrap();
        let lock_owner = fs::File::open(&path).unwrap();
        lock_owner.try_lock().unwrap();
        let store = JsonlMemoryStoreModule::new(path.clone());
        let error = store.remember(&next).unwrap_err();
        assert!(
            error
                .message
                .contains("cannot lock unterminated JSONL memory file"),
            "{error}"
        );
        assert_eq!(fs::read(&path).unwrap(), original_bytes);
        drop(lock_owner);

        store.remember(&next).unwrap();
        assert_eq!(
            store.recall(&MemoryQuery::new("", 10)).unwrap(),
            [original, next]
        );
    }

    #[test]
    fn jsonl_recall_rejects_malformed_lines() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("memory.jsonl");
        let first = MemoryItem::new("decision", "keep this", Value::Null);
        let second = MemoryItem::new("preference", "keep that", Value::Null);
        let contents = format!(
            "{}\nnot-json\n{}\n",
            serde_json::to_string(&first).expect("first item"),
            serde_json::to_string(&second).expect("second item")
        );
        fs::write(&path, contents).expect("memory file");

        let store = JsonlMemoryStoreModule::new(path.clone());
        assert_eq!(store.recall(&MemoryQuery::new("keep", 1)).unwrap(), [first]);
        let error = store
            .recall(&MemoryQuery::new("keep", 10))
            .expect_err("malformed memory line must fail");
        assert!(
            error.message.starts_with(&format!(
                "invalid MemoryItem JSON in {} line 2:",
                path.display()
            )),
            "{error}"
        );
    }

    #[test]
    fn jsonl_recall_limit_zero_returns_no_items() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("memory.jsonl");
        fs::write(&path, "not-json\n").unwrap();
        let store = JsonlMemoryStoreModule::new(path);
        for text in ["", "remembered"] {
            assert!(store.recall(&MemoryQuery::new(text, 0)).unwrap().is_empty());
        }
    }
}
