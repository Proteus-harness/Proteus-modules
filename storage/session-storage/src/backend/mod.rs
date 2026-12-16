//! Independent durable representations. Semantic validation is shared, not a file format.
use crate::codec::ReplayReadCache;
use crate::fold::Fold;
use anyhow::Result;
use proteus_contracts::domain::SessionId;
use proteus_contracts::storage::journal::{
    JOURNAL_SCHEMA_VERSION, JournalReadRecord, JournalRecord,
};
use serde::{Deserialize, Serialize};
use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
};

mod jsonl;
mod sqlite;
pub(crate) use jsonl::Jsonl;
pub(crate) use sqlite::Sqlite;

// Basenames of the canonical records in a session directory.
pub(crate) const JSONL_JOURNAL_FILE: &str = "journal.jsonl";
pub(crate) const SQLITE_JOURNAL_FILE: &str = "journal.sqlite";

pub(crate) fn is_legacy_journal_name(name: &OsStr) -> bool {
    name == JSONL_JOURNAL_FILE || name == SQLITE_JOURNAL_FILE
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackendKind {
    #[default]
    Jsonl,
    Sqlite,
}

// One alternate-journal observation; callers keep their existing context
// and still perform the check at their original admission point.
pub(crate) enum FormatCheck {
    Descriptor,
    Probe,
    Replay,
    Recover,
}

impl BackendKind {
    pub(crate) fn require_selected(self, dir: &Path, check: FormatCheck) -> Result<()> {
        let (alternate, name) = match self {
            Self::Jsonl => (SQLITE_JOURNAL_FILE, "a SQLite journal"),
            Self::Sqlite => (JSONL_JOURNAL_FILE, "a JSONL journal"),
        };
        if !dir.join(alternate).try_exists()? {
            return Ok(());
        }
        let noun = match check {
            FormatCheck::Descriptor => "another canonical journal format",
            _ => name,
        };
        let detail = match check {
            FormatCheck::Descriptor | FormatCheck::Replay => {
                "; select its storage implementation or explicitly migrate it"
            }
            FormatCheck::Probe => "",
            FormatCheck::Recover => "; storage implementations cannot silently replace it",
        };
        anyhow::bail!("session contains {noun}{detail}");
    }

    pub(crate) fn description_path(self, dir: &Path) -> PathBuf {
        dir.join(match self {
            Self::Jsonl => JSONL_JOURNAL_FILE,
            Self::Sqlite => SQLITE_JOURNAL_FILE,
        })
    }

    pub(crate) fn wal_file_name(self) -> Option<&'static str> {
        match self {
            Self::Jsonl => None,
            Self::Sqlite => Some("journal.sqlite-wal"),
        }
    }

    pub(crate) fn backend(self) -> Box<dyn JournalBackend> {
        match self {
            Self::Jsonl => Box::new(Jsonl::new()),
            Self::Sqlite => Box::new(Sqlite::default()),
        }
    }

    // Only the two physical readers use catalog hints. A live Conversation
    // writer pins its own verified prefix, never a legacy catalog entry.
    pub(crate) fn snapshot_warm(
        self,
        dir: &Path,
        id: SessionId,
        hint: &PrefixHint,
    ) -> Result<Box<dyn RecordSnapshot>> {
        match self {
            Self::Jsonl => Jsonl::snapshot_warm(dir, id, hint),
            Self::Sqlite => Sqlite::snapshot_warm(dir, id, hint),
        }
    }

    // The physical readers own the restart and validation order. A consumer
    // can initialize from the JSONL byte extent and request the terminal hint.
    pub(crate) fn replay_projected<T, const REPORT_END: bool>(
        self,
        dir: &Path,
        id: SessionId,
        cut: Option<u64>,
        initialize: impl Fn(Option<u64>) -> T,
        apply: impl Fn(&mut T, JournalReadRecord, Option<String>, bool) -> Result<()>,
    ) -> Result<(Box<dyn RecordSnapshot>, T)> {
        match self {
            Self::Jsonl => Jsonl::replay_snapshot_with(
                dir,
                id,
                cut,
                |extent| initialize(Some(extent)),
                |fold, record, hash, source| {
                    apply(fold, record, hash, REPORT_END && source.at_pinned_end())
                },
            )
            .map(|(source, fold)| (Box::new(source) as Box<dyn RecordSnapshot>, fold)),
            Self::Sqlite => Sqlite::replay_snapshot_owned(
                dir,
                id,
                cut,
                || initialize(None),
                |fold, record, hash, at_end| apply(fold, record.into(), hash, REPORT_END && at_end),
            ),
        }
    }
}

/// Cache identity for a prefix, deliberately independent from a live handle ID.
pub(crate) fn snapshot_prefix_identity(
    snapshot: &proteus_contracts::contracts::StorageSnapshot,
) -> (
    &proteus_contracts::contracts::SessionLocator,
    proteus_contracts::contracts::StorageRevision,
    &str,
) {
    (
        &snapshot.session,
        snapshot.revision,
        &snapshot.content_sha256,
    )
}

#[derive(Clone)]
pub(crate) struct PrefixHint {
    pub extent: u64,
    pub fingerprint: String,
}

pub(crate) struct Append {
    pub extent: u64,
    pub bytes: Vec<u8>,
    pub blobs: Vec<PathBuf>,
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct SourceVersion {
    pub bytes: u64,
    pub modified: std::time::SystemTime,
    pub changed: (i64, i64),
}

type SequentialRowVisitor<'a> = dyn FnMut(JournalRecord, Option<String>) -> Result<()> + 'a;

/// Physical position and incremental digest within one pinned snapshot.
#[derive(Clone)]
pub(crate) struct PageCursor {
    pub(crate) position: u64,
    pub(crate) hash: ring::digest::Context,
}

impl PageCursor {
    // A fresh read hashes only the rows consumed from this position.
    // Restoring a saved cursor instead resumes its existing digest.
    pub(crate) fn fresh(position: u64) -> Self {
        Self {
            position,
            hash: ring::digest::Context::new(&ring::digest::SHA256),
        }
    }
}

pub(crate) trait RecordSnapshot: Send {
    fn page_cursor(&self) -> PageCursor;
    /// Position in a pinned complete extent, not a substitute for EOF checks.
    fn at_pinned_end(&self) -> bool {
        false
    }
    fn restore_page_cursor(&mut self, cursor: PageCursor) -> Result<()>;
    /// None means the backend transaction already pins an immutable view.
    fn source_version(&self) -> Result<Option<SourceVersion>> {
        Ok(None)
    }
    /// Verify the pinned bytes after physical metadata changes. Appended suffixes
    /// are allowed; mutations of the fixed prefix are not.
    fn verify_fixed_prefix(&self) -> Result<()> {
        Ok(())
    }
    fn reset(&mut self) -> Result<()> {
        self.restore_page_cursor(PageCursor::fresh(0))
    }
    /// One boundary recorded during a full validation of this immutable source.
    fn remember_page_boundary(&mut self, _after: u64) {}
    fn reset_for_page(&mut self, _after: u64) -> Result<()> {
        self.reset()
    }
    /// Digest from the same validation stream used for the semantic fold.
    fn consumed_fingerprint(&self) -> String {
        crate::io::digest_hex(self.read_hash().finish())
    }
    /// Reconfirm all canonical data before reusing semantic validation.
    fn confirm_verified_data(&self) -> Result<bool> {
        Ok(false)
    }
    fn next(&mut self) -> Result<Option<JournalRecord>>;
    /// Full sequential replay may lend reusable raw-record storage. It is not
    /// part of the snapshot identity and is not needed by every backend.
    fn next_with_scratch(&mut self, _line: &mut Vec<u8>) -> Result<Option<JournalRecord>> {
        self.next()
    }
    fn next_replaying(
        &mut self,
        line: &mut Vec<u8>,
        _cache: &mut ReplayReadCache,
    ) -> Result<Option<JournalReadRecord>> {
        Ok(self.next_with_scratch(line)?.map(Into::into))
    }
    fn next_capturing_external(
        &mut self,
        line: &mut Vec<u8>,
        _witness: &mut Option<crate::codec::ExternalWitness>,
    ) -> Result<Option<JournalRecord>> {
        self.next_with_scratch(line)
    }
    fn next_reauthenticating_external(
        &mut self,
        _witness: crate::codec::ExternalWitness,
        record: JournalRecord,
    ) -> Result<Option<JournalRecord>> {
        drop(record);
        self.next()
    }
    /// Opt in to a backend-specific validation stream. False means that
    /// no rows or cursor state have been touched and the caller must replay.
    fn try_visit_rows(
        &mut self,
        _cut: Option<u64>,
        _visit: &mut SequentialRowVisitor<'_>,
    ) -> Result<bool> {
        Ok(false)
    }
    fn fingerprint(&self) -> &str;
    /// Digest of bytes consumed by `next`. A complete validated replay seeds the writer head.
    fn read_hash(&self) -> ring::digest::Context {
        self.page_cursor().hash
    }
    fn extent(&self) -> u64;
    fn prefix_fingerprint(&mut self, sequence: u64) -> Result<Option<String>>;
    fn projected_usage(&self) -> Result<Option<proteus_contracts::domain::SessionUsageSnapshot>> {
        Ok(None)
    }
}

pub(crate) trait JournalBackend: Send {
    // A prepared Conversation binds its image paths to this writer's owner.
    #[cfg(all(unix, feature = "private-conversation"))]
    fn conversation_root(&self) -> Option<&Path> {
        None
    }

    /// Active Conversation writers maintain their own rolling digest.
    #[cfg(all(unix, feature = "private-conversation"))]
    fn matches_conversation_tip(
        &self,
        _source: &proteus_contracts::contracts::StorageSnapshot,
    ) -> bool {
        false
    }

    #[cfg(all(unix, feature = "private-conversation"))]
    fn has_working_state(&self) -> bool {
        false
    }

    #[cfg(all(unix, feature = "private-conversation"))]
    fn checkpoint_conversation(&self, _file: &std::fs::File) {}

    #[cfg(all(unix, feature = "private-conversation"))]
    fn verified_conversation_files(&self) -> bool {
        false
    }

    fn snapshot(&mut self, dir: &Path, id: SessionId) -> Result<Box<dyn RecordSnapshot>>;
    /// Caller holds the persistent writer lease. Only recovery may repair a torn tail.
    fn recover(&mut self, dir: &Path, id: SessionId) -> Result<()>;
    #[cfg(all(unix, feature = "private-conversation"))]
    fn restore_suspended_fold(&mut self, _fold: &Fold) -> bool {
        false
    }
    /// Drop only read projections tied to the suspended fold, never its writer lease.
    fn discard_fold_projection(&mut self) {}
    fn restore_fold(&mut self, _id: SessionId) -> Result<Option<Fold>> {
        Ok(None)
    }
    fn seed_fold(&mut self, _id: SessionId, _fold: &Fold, _fingerprint: &str) -> Result<()> {
        Ok(())
    }
    /// Live commits supply the validated fold; copying an already verified
    /// suffix back to legacy storage skips only the optional projection.
    fn append(&mut self, dir: &Path, row: &JournalRecord, fold: Option<&Fold>) -> Result<Append>;
}

pub(crate) fn replay_records_with<T>(
    source: &mut dyn RecordSnapshot,
    cut: Option<u64>,
    mut fold: T,
    apply: &impl Fn(&mut T, JournalReadRecord, Option<String>, &dyn RecordSnapshot) -> Result<()>,
) -> Result<T> {
    let mut line = Vec::new();
    let mut cache = ReplayReadCache::default();
    while let Some(record) = source.next_replaying(&mut line, &mut cache)? {
        if source.at_pinned_end() {
            // The final record owns its decoded data. Reclaim buffers that only a later
            // record could reuse before building the last projection; still verify EOF.
            line = Vec::new();
            cache = ReplayReadCache::default();
        }
        let boundary = (cut == Some(record.session_seq)).then(|| {
            source.remember_page_boundary(record.session_seq);
            source.consumed_fingerprint()
        });
        apply(&mut fold, record, boundary, source)?;
    }
    Ok(fold)
}
