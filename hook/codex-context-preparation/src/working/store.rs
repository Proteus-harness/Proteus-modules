//! Only the model's draft lives in work/. The last accepted state and
//! content-addressed archive sit outside that writable directory.
use super::blocks::{self, Block};
use crate::error;
use proteus_contracts::{model_standard::CanonicalMessage, process_module::ProcessModuleError};
use serde::{Deserialize, Serialize};
use std::{
    borrow::Cow,
    collections::HashSet,
    fs::{File, OpenOptions},
    io::{self, BufRead, BufReader, BufWriter, Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};
use tempfile::{NamedTempFile, TempPath};

const MEMORY_LIMIT: u64 = 512 * 1024;
const NOTES_LIMIT: usize = 64 * 1024;
const MAX_BLOCKS: usize = 16_384;
const DRAFT: &str = "work/memory.json";
const GOOD: &str = "last-good.json";
const INDEX: &str = "index.jsonl";
const NOTES_POSITION: &str = "notes-position";
const SHORT_READS: &str = "short-reads.json";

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

pub(super) struct Candidates {
    pub excluded: HashSet<String>,
    pub accepted: HashSet<String>,
    pub needs_staging: bool,
}

// A restart can carry a few newly excluded originals in the normal invocation
// instead of priming *every* row. Published sizes only choose the transport;
// they never prove membership or replace the locked, full draft check.
const PENDING_BUDGET: (usize, usize) = (128, 64 * 1024);

fn charge_pending((rows, bytes): (usize, usize), line: &str) -> Option<(usize, usize)> {
    #[derive(Deserialize)]
    struct Size {
        first: usize,
        end: usize,
        bytes: usize,
    }
    let size: Size = serde_json::from_str(line).ok()?;
    let count = size.end.checked_sub(size.first)?;
    if count == 0 || size.bytes == 0 {
        return None;
    }
    Some((rows.checked_sub(count)?, bytes.checked_sub(size.bytes)?))
}

pub(super) struct Store {
    path: PathBuf,
    _lock: File,
    pub memory: Memory,
    pub rejected: bool,
}

pub(super) struct Edit {
    pub memory: Memory,
    reject: bool,
}

/// A pending file is closed between RPCs. Reject a removed, linked, truncated
/// or replaced file before consuming a draft that would need its contents.
pub(super) struct Staged {
    path: TempPath,
    stamp: (u64, u64, u64, i64, i64),
}

impl Staged {
    fn stamp(meta: &std::fs::Metadata) -> (u64, u64, u64, i64, i64) {
        (
            meta.dev(),
            meta.ino(),
            meta.len(),
            meta.ctime(),
            meta.ctime_nsec(),
        )
    }

    pub fn intact(&self) -> bool {
        self.path.symlink_metadata().is_ok_and(|meta| {
            meta.is_file() && meta.nlink() == 1 && Self::stamp(&meta) == self.stamp
        })
    }
}

pub(super) fn regular(path: &Path, create: bool) -> io::Result<File> {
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
    replace_with(path, |file| file.write_all(bytes))
}

pub(super) fn replace_with(
    path: &Path,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    let mut file = NamedTempFile::new_in(path.parent().unwrap())?;
    write(file.as_file_mut())?;
    file.persist(path)?;
    Ok(())
}

impl Store {
    pub(super) fn session(&self) -> &str {
        &self.memory.session
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    // Prime only previously published IDs. The live scan still has to check
    // eligibility and re-read the actual draft under the store lock.
    pub fn candidates(path: &Path, session: &str) -> Option<Candidates> {
        let good = read_memory(&path.join(GOOD)).ok()??;
        if !good.valid(session) {
            return None;
        }
        let draft = read_memory(&path.join(DRAFT)).ok().flatten();
        let changed = draft.filter(|m| {
            m.valid(session) && m.revision == good.revision && m.exclude != good.exclude
        });
        let accepted: HashSet<_> = good.exclude.into_iter().collect();
        let (excluded, needs_staging) = if let Some(draft) = changed {
            if draft.exclude.is_empty() {
                return None;
            }
            let requested = draft.exclude.iter().map(String::as_str).collect();
            // Without any prior acceptance there is no reusable subset.
            let mut budget = (!accepted.is_empty()).then_some(PENDING_BUDGET);
            let published = Self::published(path, requested, |id, line| {
                if let Some(left) = budget
                    && !accepted.contains(id)
                {
                    budget = charge_pending(left, line);
                }
            });
            if published.unwrap_or(false) {
                (draft.exclude.into_iter().collect(), budget.is_none())
            } else {
                (accepted.clone(), false)
            }
        } else {
            (accepted.clone(), false)
        };
        (!excluded.is_empty()).then_some(Candidates {
            excluded,
            accepted,
            needs_staging,
        })
    }

    #[cfg(test)]
    pub fn open(path: PathBuf, session: &str) -> Result<Self, ProcessModuleError> {
        Self::open_for(path, session, false, || Ok(()))?.ok_or_else(|| error("missing context"))
    }

    pub fn open_for(
        path: PathBuf,
        session: &str,
        indexed: bool,
        mut check: impl FnMut() -> Result<(), ProcessModuleError>,
    ) -> Result<Option<Self>, ProcessModuleError> {
        check()?;
        let lock = regular(&path.join("context.lock"), true).map_err(error)?;
        loop {
            match lock.try_lock() {
                Ok(()) => break,
                Err(std::fs::TryLockError::WouldBlock) => {
                    // Host cancellation cannot interrupt a blocking file lock.
                    check()?;
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(err) => return Err(error(err)),
            }
        }
        check()?;
        Self::read_locked(path, session, indexed, lock).map_err(error)
    }

    fn read_locked(
        path: PathBuf,
        session: &str,
        indexed: bool,
        lock: File,
    ) -> io::Result<Option<Self>> {
        let memory = match read_memory(&path.join(GOOD))? {
            Some(m) if m.valid(session) => m,
            _ if indexed => return Ok(None),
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
        Ok(Some(Self {
            path,
            _lock: lock,
            memory,
            rejected,
        }))
    }

    // No block IDs are needed for a clean, unfiltered preflight. Invalid
    // drafts must still pass through plan() for rejection and repair.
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
        let requested = next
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
        Self::published(&self.path, requested, |_, _| {})
    }

    fn published(
        path: &Path,
        mut requested: HashSet<&str>,
        mut matched: impl FnMut(&str, &str),
    ) -> io::Result<bool> {
        #[derive(Deserialize)]
        struct Entry<'a> {
            #[serde(borrow)]
            id: Cow<'a, str>,
        }
        let index = regular(&path.join(INDEX), false)?;
        let mut reader = BufReader::new(index);
        let mut line = String::new();
        while reader.read_line(&mut line)? != 0 {
            // Match BufRead::lines, including a bare CR on the last line.
            if line.ends_with('\n') {
                line.pop();
                if line.ends_with('\r') {
                    line.pop();
                }
            }
            let entry: Entry<'_> = serde_json::from_str(&line)?;
            let id: &str = entry.id.as_ref();
            if requested.remove(id) {
                matched(id, &line);
            }
            if requested.is_empty() {
                break;
            }
            if line.capacity() > 64 * 1024 {
                line = String::new();
            } else {
                line.clear();
            }
        }
        Ok(requested.is_empty())
    }

    pub fn plan(&self, blocks: &[Block], publish: bool) -> io::Result<Edit> {
        let draft = read_memory(&self.path.join(DRAFT));
        let (mut next, reject) = match draft {
            Ok(Some(m)) if m == self.memory => (m, false),
            Ok(Some(m)) if self.permitted(&m, blocks)? => (m, false),
            _ => (self.memory.clone(), true),
        };
        if publish && !next.exclude.is_empty() {
            let live = blocks.iter().map(|b| b.id.as_str()).collect::<HashSet<_>>();
            next.exclude.retain(|id| live.contains(id.as_str()));
        }
        Ok(Edit {
            memory: next,
            reject,
        })
    }

    // Keep the lock from plan() through commit(). A retry requiring the full
    // history must never reject a draft, consume a revision or write an archive.
    pub fn commit(
        &mut self,
        edit: Edit,
        blocks: &[Block],
        messages: &[CanonicalMessage],
        mut staged: impl FnMut(&Block) -> io::Result<Option<Staged>>,
    ) -> io::Result<()> {
        if edit.reject {
            // Never let a bad edit unhide previously excluded data, discard
            // notes or inject new text. Tell the next direct request.
            self.rejected = true;
            replace(&self.path.join("edit-rejected"), b"")?;
            replace(&self.path.join(DRAFT), &serde_json::to_vec(&self.memory)?)?;
        }
        let mut next = edit.memory;
        if next != self.memory {
            let old = self.memory.exclude.iter().collect::<HashSet<_>>();
            let removed = next
                .exclude
                .iter()
                .filter(|id| !old.contains(*id))
                .collect::<HashSet<_>>();
            for block in blocks.iter().filter(|b| removed.contains(&b.id)) {
                if let Some(file) = staged(block)? {
                    file.path.persist(self.archive_path(block))?;
                } else {
                    self.archive(block, messages)?;
                }
            }
            next.revision = next
                .revision
                .checked_add(1)
                .ok_or_else(|| io::Error::other("revision overflow"))?;
            let encoded = serde_json::to_vec(&next)?;
            if encoded.len() as u64 > MEMORY_LIMIT {
                return Err(io::Error::other("accepted memory exceeds size limit"));
            }
            // Empty notes skip note_boundary. Drop any pre-clear pin before
            // publishing GOOD so a retry cannot reuse it for identical text.
            // If publication fails, the accepted notes are still empty.
            if self.memory.notes.is_empty()
                && !next.notes.is_empty()
                && let Err(err) = std::fs::remove_file(self.path.join(NOTES_POSITION))
                && err.kind() != io::ErrorKind::NotFound
            {
                return Err(err);
            }
            replace(&self.path.join(GOOD), &encoded)?;
            replace(&self.path.join(DRAFT), &encoded)?;
            self.memory = next;
        }
        Ok(())
    }

    /// Publish only the exact public text, never commands, stdin or metadata.
    /// A missing, damaged or unwritable archive must not cost the model its
    /// only copy of a result. Check existing files in bounded chunks.
    pub fn archive_output(&self, id: &str, output: &str) -> io::Result<()> {
        let path = self.path.join("archive/blocks").join(format!("{id}.txt"));
        if let Ok(mut file) = regular(&path, false)
            && file.metadata()?.len() == output.len() as u64
        {
            let mut buf = [0u8; 8192];
            if output.as_bytes().chunks(buf.len()).all(|chunk| {
                file.read_exact(&mut buf[..chunk.len()]).is_ok() && &buf[..chunk.len()] == chunk
            }) {
                return Ok(());
            }
        }
        replace(&path, output.as_bytes())
    }

    fn archive_path(&self, block: &Block) -> PathBuf {
        self.path
            .join("archive/blocks")
            .join(format!("{}.txt", block.id))
    }

    /// Close each staged file immediately; thousands of small exchanges must
    /// not hold thousands of file descriptors. Only commit publishes it.
    pub fn stage(path: &Path, block: &Block, messages: &[CanonicalMessage]) -> io::Result<Staged> {
        let mut file = NamedTempFile::new_in(path)?;
        blocks::write_archive(block, messages, BufWriter::new(file.as_file_mut()))?;
        let stamp = Staged::stamp(&file.as_file().metadata()?);
        Ok(Staged {
            path: file.into_temp_path(),
            stamp,
        })
    }

    pub fn archive(&self, block: &Block, messages: &[CanonicalMessage]) -> io::Result<()> {
        replace_with(&self.archive_path(block), |file| {
            blocks::write_archive(block, messages, BufWriter::new(file))
        })
    }

    // A placement hint, never a source of text or a permission to remove data.
    // Pin the note to a complete group, not a mutable array offset. A stale
    // hint after restoring a checkpoint may only choose a new safe boundary.
    pub fn note_boundary(&self, blocks: &[Block]) -> io::Result<usize> {
        let path = self.path.join(NOTES_POSITION);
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

    pub fn short_reads(&self) -> super::reread::Receipts {
        self.hint(SHORT_READS, 1024 * 1024)
    }

    pub fn readings(&self) -> super::steps::Readings {
        self.hint("step-usage.json", 2 * 1024 * 1024)
    }

    pub fn save_readings(&self, readings: &super::steps::Readings) {
        if let Ok(bytes) = serde_json::to_vec(readings) {
            let _ = replace(&self.path.join("step-usage.json"), &bytes);
        }
    }

    #[cfg(test)]
    pub fn publish(&self, blocks: &[Block], meter: &serde_json::Value) -> io::Result<()> {
        self.publish_plan(
            &super::Selection::new(blocks, &self.memory.exclude),
            meter,
            &Default::default(),
            &[],
        )
    }

    pub fn publish_plan(
        &self,
        selection: &super::Selection<'_>,
        meter: &serde_json::Value,
        plan: &super::excerpts::Plan,
        user_rows: &[usize],
    ) -> io::Result<()> {
        // Serialize borrowed fields straight to the buffered writer. Building a
        // JSON object per archived group needlessly clones every preview on
        // every step even when the rest of the index is fully paged out.
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct IndexLine<'a> {
            id: &'a str,
            label: &'a str,
            bytes: usize,
            preview: &'a str,
            excluded: bool,
            user_turn: usize,
            first: usize,
            end: usize,
            terminal_unavailable: bool,
            keep_recent: bool,
            #[serde(skip_serializing_if = "std::ops::Not::not")]
            review_candidate: bool,
            visible_bytes: usize,
        }
        replace_with(&self.path.join(INDEX), |file| {
            let mut index = BufWriter::new(file);
            let mut user_turn = 0;
            for block in selection.blocks {
                let first = block.range.start;
                while user_rows.get(user_turn).is_some_and(|&row| row < first) {
                    user_turn += 1;
                }
                let hidden = selection.hidden(block);
                let line = IndexLine {
                    id: &block.id,
                    label: &block.label,
                    bytes: block.bytes,
                    preview: &block.preview,
                    excluded: hidden,
                    user_turn,
                    first,
                    end: block.range.end,
                    terminal_unavailable: block.unbound,
                    keep_recent: plan.keep.contains(&first),
                    review_candidate: !hidden && plan.review.contains(&first),
                    visible_bytes: if hidden { 0 } else { plan.visible_bytes(block) },
                };
                serde_json::to_writer(&mut index, &line)?;
                index.write_all(b"\n")?;
            }
            index.flush()
        })?;
        replace(&self.path.join("meter.json"), &serde_json::to_vec(meter)?)?;
        if self.rejected {
            std::fs::remove_file(self.path.join("edit-rejected"))?;
        }
        // Preflight may verify archives, but only the model projection can
        // publish evidence that an excerpt was actually shown.
        if let Some(reads) = &plan.short_reads {
            let path = self.path.join(SHORT_READS);
            if reads.is_empty() {
                let _ = std::fs::remove_file(path);
            } else if let Ok(bytes) = serde_json::to_vec(reads) {
                let _ = replace(&path, &bytes);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proteus_contracts::{
        domain::{ToolCall, ToolResult},
        model_standard::{ContentPart, MessageRole},
    };
    use serde_json::json;

    #[test]
    fn readding_cleared_notes_pins_at_the_latest_settled_exchange() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("work")).unwrap();
        let mut rows = vec![CanonicalMessage::text(MessageRole::User, "check progress")];
        let mut step = |id: &str, notes: Option<&str>| {
            rows.push(CanonicalMessage::new(
                MessageRole::Assistant,
                vec![ContentPart::ToolCall {
                    call: ToolCall::new(id, "exec_command", json!({"cmd":"check"})),
                }],
            ));
            rows.push(
                CanonicalMessage::new(
                    MessageRole::Tool,
                    vec![ContentPart::ToolResult {
                        result: ToolResult::ok(id.into(), "done"),
                    }],
                )
                .with_tool_call_id(id.into()),
            );
            let blocks = blocks::scan(&rows);
            let mut store = Store::open(dir.path().to_owned(), "session").unwrap();
            if let Some(text) = notes {
                let mut draft = store.memory.clone();
                draft.notes = text.to_owned();
                let encoded = serde_json::to_vec(&draft).unwrap();
                replace(&store.path().join(DRAFT), &encoded).unwrap();
            }
            let edit = store.plan(&blocks, true).unwrap();
            store.commit(edit, &blocks, &rows, |_| Ok(None)).unwrap();
            assert!(!store.rejected);
            (!store.memory.notes.is_empty()).then(|| store.note_boundary(&blocks).unwrap())
        };

        // The newest exchange is not selectable yet. An uninterrupted note
        // stays pinned even as more exchanges become available.
        assert_eq!(step("a", Some("ready")), Some(0));
        assert_eq!(step("b", None), Some(0));
        assert_eq!(step("c", Some("")), None);
        assert_eq!(step("d", Some("ready")), Some(7)); // user + three settled pairs
        assert_eq!(step("e", None), Some(7));
    }
}
