//! JSONL memory reference process module.
//!
//! Provides `jsonl_memory` tools and an automatic recall context provider.

use std::{
    borrow::Cow,
    fs::{self, OpenOptions},
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    sync::Mutex,
};

use anyhow::{Context, Result, anyhow};
use proteus_contracts::{
    domain::{MemoryItem, MemoryQuery},
    process_module::{ModuleRegistry, ProcessModuleError},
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
            .and_then(|line| self.append_line(&line))
            .map_err(|error| ProcessModuleError::new(format!("{error:#}")))
    }
    fn recall(&self, query: &MemoryQuery) -> Result<Vec<MemoryItem>, ProcessModuleError> {
        recall_impl(&self.path, query)
            .map_err(|error| ProcessModuleError::new(format!("{error:#}")))
    }
}

// These shapes have neither floating-point normalization nor unbounded nesting.
// Keep dollar-prefixed map keys on the old path: serde_json can reserve them
// for special representations depending on the enabled feature set.
fn stable_metadata(metadata: &serde_json::Value) -> bool {
    let scalar = |value: &serde_json::Value| {
        matches!(
            value,
            serde_json::Value::Null | serde_json::Value::Bool(_) | serde_json::Value::String(_)
        )
    };
    match metadata {
        serde_json::Value::Object(fields) => {
            fields.iter().all(|(k, v)| !k.starts_with('$') && scalar(v))
        }
        value => scalar(value),
    }
}

fn encode_memory_line(item: &MemoryItem) -> Result<Vec<u8>> {
    let item_json = serde_json::to_string(item)?;
    // Preserve legacy numeric/depth normalization for nontrivial metadata.
    let mut line = if stable_metadata(&item.metadata) {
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
    fn append_line(&self, line: &[u8]) -> Result<()> {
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
            .append(true)
            .open(&self.path)
            .with_context(|| format!("failed to open memory {}", self.path.display()))?;
        file.write_all(line)?;
        file.flush()?;
        Ok(())
    }
}

fn recall_impl(path: &PathBuf, query: &MemoryQuery) -> Result<Vec<MemoryItem>> {
    if query.limit == 0 {
        return Ok(Vec::new());
    }
    let file = match OpenOptions::new().read(true).open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    recall_lines(BufReader::new(file), path, query)
}

fn recall_lines(
    mut reader: BufReader<impl Read>,
    path: &Path,
    query: &MemoryQuery,
) -> Result<Vec<MemoryItem>> {
    let mut items = Vec::new();
    let mut line = String::new();
    for line_number in 1usize.. {
        let bytes_read = reader
            .read_line(&mut line)
            .with_context(|| format!("failed to read JSONL memory line {line_number}"))?;
        if bytes_read == 0 {
            break;
        }
        // Match BufRead::lines: an unpaired CR at EOF is not a delimiter.
        let text = match line.strip_suffix('\n') {
            Some(text) => text.strip_suffix('\r').unwrap_or(text),
            None => &line,
        };
        let item = recall_line(text, &query.text).with_context(|| {
            format!(
                "invalid MemoryItem JSON in {} line {line_number}",
                path.display()
            )
        })?;
        if let Some(item) = item {
            items.push(item);
        }
        if items.len() >= query.limit {
            break;
        }
        // Never retain a large outlier as scratch for all following records.
        if line.capacity() > reader.capacity() {
            line = String::new();
        } else {
            line.clear();
        }
    }
    Ok(items)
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
