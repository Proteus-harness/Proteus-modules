//! Only the model's draft lives in work/. The last accepted state and
//! content-addressed archive sit outside that writable directory.
use super::blocks::{self, Block};
use proteus_contracts::model_standard::CanonicalMessage;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    fs::{File, OpenOptions},
    io::{self, BufRead, BufReader, Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;

const MEMORY_LIMIT: u64 = 512 * 1024;
const NOTES_LIMIT: usize = 64 * 1024;
const MAX_BLOCKS: usize = 16_384;
const DRAFT: &str = "work/memory.json";
const GOOD: &str = "last-good.json";
const INDEX: &str = "index.jsonl";

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Memory {
    version: u8,
    #[serde(rename = "sessionID")]
    session: String,
    #[serde(rename = "baseRevision")]
    pub revision: u64,
    pub notes: String,
    pub exclude: Vec<String>,
}

impl Memory {
    fn initial(session: &str) -> Self {
        Self {
            version: 1,
            session: session.to_owned(),
            revision: 0,
            notes: String::new(),
            exclude: Vec::new(),
        }
    }
    fn valid(&self, session: &str) -> bool {
        if self.version != 1
            || self.session != session
            || self.notes.len() > NOTES_LIMIT
            || self.exclude.len() > MAX_BLOCKS
        {
            return false;
        }
        let mut unique = HashSet::new();
        self.exclude.iter().all(|id| {
            id.len() == 24 && id.bytes().all(|b| b.is_ascii_hexdigit()) && unique.insert(id)
        })
    }
}

pub(super) struct Store {
    path: PathBuf,
    _lock: File,
    pub memory: Memory,
    pub rejected: bool,
}

fn regular(path: &Path, create: bool) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(create)
        .create(create)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .mode(0o600)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.nlink() != 1 {
        return Err(io::Error::other("expected a private context file"));
    }
    Ok(file)
}

fn read_memory(path: &Path) -> io::Result<Option<Memory>> {
    let file = match regular(path, false) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let mut buf = Vec::new();
    file.take(MEMORY_LIMIT + 1).read_to_end(&mut buf)?;
    if buf.len() as u64 > MEMORY_LIMIT {
        return Err(io::Error::other("memory.json is too large"));
    }
    serde_json::from_slice(&buf)
        .map(Some)
        .map_err(|_| io::Error::other("invalid working memory"))
}

fn replace(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = NamedTempFile::new_in(path.parent().unwrap())?;
    file.write_all(bytes)?;
    file.persist(path)?;
    Ok(())
}

impl Store {
    pub fn open(path: PathBuf, session: &str) -> io::Result<Self> {
        let lock = regular(&path.join("context.lock"), true)?;
        lock.lock()?;
        let memory = match read_memory(&path.join(GOOD))? {
            Some(m) if m.valid(session) => m,
            Some(_) => return Err(io::Error::other("invalid last accepted memory")),
            None => {
                let m = Memory::initial(session);
                let initial = serde_json::to_vec(&m)?;
                replace(&path.join(GOOD), &initial)?;
                replace(&path.join(DRAFT), &initial)?;
                m
            }
        };
        let rejected = path.join("edit-rejected").try_exists()?;
        Ok(Self {
            path,
            _lock: lock,
            memory,
            rejected,
        })
    }

    // No block IDs are needed for a clean, unfiltered preflight. Invalid
    // drafts must still pass through update() for rejection and repair.
    pub fn requires_projection(&self) -> bool {
        !self.memory.exclude.is_empty()
            || !matches!(
                read_memory(&self.path.join(DRAFT)), Ok(Some(m)) if m == self.memory
            )
    }

    fn permitted(&self, next: &Memory, blocks: &[Block]) -> io::Result<bool> {
        if !next.valid(&self.memory.session) || self.memory.revision != next.revision {
            return Ok(false);
        }
        if next.exclude.is_empty() {
            return Ok(true);
        }
        let mut requested = next
            .exclude
            .iter()
            .map(String::as_str)
            .collect::<HashSet<_>>();
        if blocks
            .iter()
            .filter(|b| requested.contains(b.id.as_str()))
            .count()
            != requested.len()
        {
            return Ok(false);
        }
        #[derive(Deserialize)]
        struct Entry {
            id: String,
        }
        let index = regular(&self.path.join(INDEX), false)?;
        for line in BufReader::new(index).lines() {
            let entry: Entry = serde_json::from_str(&line?)?;
            requested.remove(entry.id.as_str());
            if requested.is_empty() {
                break;
            }
        }
        Ok(requested.is_empty())
    }

    pub fn update(
        &mut self,
        blocks: &[Block],
        messages: &[CanonicalMessage],
        publish: bool,
    ) -> io::Result<()> {
        let draft = read_memory(&self.path.join(DRAFT));
        let mut next = match draft {
            Ok(Some(m)) if m == self.memory => m,
            Ok(Some(m)) if self.permitted(&m, blocks)? => m,
            _ => {
                // Never let a bad edit unhide previously excluded data, discard
                // notes or inject new text. Tell the next direct request.
                self.rejected = true;
                replace(&self.path.join("edit-rejected"), b"")?;
                replace(&self.path.join(DRAFT), &serde_json::to_vec(&self.memory)?)?;
                self.memory.clone()
            }
        };
        if publish && !next.exclude.is_empty() {
            let live = blocks.iter().map(|b| b.id.as_str()).collect::<HashSet<_>>();
            next.exclude.retain(|id| live.contains(id.as_str()));
        }
        if next != self.memory {
            let old = self.memory.exclude.iter().collect::<HashSet<_>>();
            let removed = next
                .exclude
                .iter()
                .filter(|id| !old.contains(*id))
                .collect::<HashSet<_>>();
            for block in blocks.iter().filter(|b| removed.contains(&b.id)) {
                self.archive(block, messages)?;
            }
            next.revision = next
                .revision
                .checked_add(1)
                .ok_or_else(|| io::Error::other("revision overflow"))?;
            let encoded = serde_json::to_vec(&next)?;
            if encoded.len() as u64 > MEMORY_LIMIT {
                return Err(io::Error::other("accepted memory exceeds size limit"));
            }
            replace(&self.path.join(GOOD), &encoded)?;
            replace(&self.path.join(DRAFT), &encoded)?;
            self.memory = next;
        }
        Ok(())
    }

    pub fn archive(&self, block: &Block, messages: &[CanonicalMessage]) -> io::Result<()> {
        let path = self
            .path
            .join("archive/blocks")
            .join(format!("{}.txt", block.id));
        let text = blocks::archive(block, messages);
        if text.is_empty() {
            return Err(io::Error::other("unavailable context block"));
        }
        // Content-addressed, never follow a link or trust a partial file.
        if let Ok(file) = regular(&path, false) {
            let mut bytes = Vec::new();
            file.take(text.len() as u64 + 1).read_to_end(&mut bytes)?;
            if bytes == text.as_bytes() {
                return Ok(());
            }
        }
        replace(&path, text.as_bytes())
    }

    // A placement hint, never a source of text or a permission to remove data.
    // Pin the note to a complete group, not a mutable array offset. A stale
    // hint after restoring a checkpoint may only choose a new safe boundary.
    pub fn note_boundary(&self, blocks: &[Block]) -> io::Result<usize> {
        let path = self.path.join("notes-position");
        // A change to exclusions alone must not move unchanged notes. The
        // hint is disposable: a partial or stale file cannot poison a turn.
        let key = hex::encode(ring::digest::digest(
            &ring::digest::SHA256,
            self.memory.notes.as_bytes(),
        ));
        let mut previous = Vec::new();
        if let Ok(file) = regular(&path, false) {
            file.take(96).read_to_end(&mut previous)?;
        }
        if let Ok(previous) = std::str::from_utf8(&previous)
            && let Some(id) = previous.strip_prefix(&key)
        {
            if id.is_empty() {
                return Ok(0);
            }
            if let Some(block) = blocks.iter().find(|b| b.id == id) {
                return Ok(block.range.end);
            }
        }
        let (id, after) = blocks
            .last()
            .map_or(("", 0), |b| (b.id.as_str(), b.range.end));
        replace(&path, format!("{key}{id}").as_bytes())?;
        Ok(after)
    }

    // Telemetry is disposable. Only numeric fields and result identities
    // are read; malformed or oversized hints never invalidate the draft.
    fn hint<T: serde::de::DeserializeOwned + Default>(&self, name: &str, limit: u64) -> T {
        let read = || -> Option<T> {
            let file = regular(&self.path.join(name), false).ok()?;
            let mut bytes = Vec::new();
            file.take(limit + 1).read_to_end(&mut bytes).ok()?;
            if bytes.len() as u64 > limit {
                return None;
            }
            serde_json::from_slice(&bytes).ok()
        };
        read().unwrap_or_default()
    }

    pub fn last_meter(&self) -> super::advice::Previous {
        self.hint("meter.json", 4096)
    }

    pub fn readings(&self) -> super::steps::Readings {
        self.hint("step-usage.json", 2 * 1024 * 1024)
    }

    pub fn save_readings(&self, readings: &super::steps::Readings) {
        if let Ok(bytes) = serde_json::to_vec(readings) {
            let _ = replace(&self.path.join("step-usage.json"), &bytes);
        }
    }

    pub fn publish(&self, blocks: &[Block], meter: &serde_json::Value) -> io::Result<()> {
        let excluded = self.memory.exclude.iter().collect::<HashSet<_>>();
        let mut index = Vec::new();
        for block in blocks {
            serde_json::to_writer(
                &mut index,
                &serde_json::json!({
                    "id":block.id, "label":block.label, "bytes":block.bytes, "preview":block.preview,
                    "excluded":excluded.contains(&block.id),
                    "first":block.range.start, "end":block.range.end,
                    "terminalUnavailable":block.unbound
                }),
            )?;
            index.push(b'\n');
        }
        replace(&self.path.join(INDEX), &index)?;
        replace(&self.path.join("meter.json"), &serde_json::to_vec(meter)?)?;
        if self.rejected {
            std::fs::remove_file(self.path.join("edit-rejected"))?;
        }
        Ok(())
    }
}
