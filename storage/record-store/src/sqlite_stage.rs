//! Offline proof of an opaque conversation carrier using the shared physical rows.
//! The selected launcher supplies the source identity. This never discovers or
//! opens a live session, resumes writes, or activates the destination.

use std::{
    fs::{self, OpenOptions},
    io::ErrorKind,
    path::Path,
};

use anyhow::{Context, Result, ensure};
use ring::digest::{self, SHA256};
use rusqlite::{Connection, OpenFlags, TransactionBehavior, params};
use uuid::Uuid;

use crate::{
    object_io::digest_hex,
    sqlite_rows::{self, PrefixRows, PrefixStatus},
    sync_directory,
};

const STAGE_FORMAT: &str = "sqlite-conversation-stage/v0";
const MAX_MANIFEST_BYTES: usize = 1 << 20;
const MAX_ROW_BYTES: usize = 65 << 20;
const MAX_ROWS: u64 = i64::MAX as u64;
const MANIFEST_SCHEMA: &str = "CREATE TABLE stage_manifest (
    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
    format TEXT NOT NULL, scope TEXT NOT NULL, log_id TEXT NOT NULL,
    incarnation TEXT NOT NULL, source_manifest BLOB NOT NULL,
    row_count INTEGER NOT NULL CHECK(row_count>=0), seal_sha256 TEXT NOT NULL
)";

pub struct StageIdentity<'a> {
    pub scope: &'a str,
    pub log_id: &'a str,
    pub incarnation: &'a str,
    pub source_manifest: &'a [u8],
}

pub struct StageRecord<'a> {
    pub key: &'a str,
    pub body: &'a [u8],
}

#[derive(Debug, PartialEq, Eq)]
pub struct StageReceipt {
    pub rows: u64,
    pub seal_sha256: String,
}

/// Write once to a fresh file in an existing private staging directory. Rolls
/// back uncommitted rows on error and never deletes or reuses that destination.
pub fn write_stage<'a>(
    path: &Path,
    id: &StageIdentity<'_>,
    records: impl IntoIterator<Item = StageRecord<'a>>,
) -> Result<StageReceipt> {
    write_stage_from(path, id, |insert| {
        for record in records {
            insert(record)?;
        }
        Ok(())
    })
}

/// Stage a fallible stream of borrowed records. The source may reuse its
/// storage as soon as the sink returns. A failed source read rolls back the
/// same transaction as a rejected record; neither leaves a committed manifest.
pub fn write_stage_from(
    path: &Path,
    id: &StageIdentity<'_>,
    stream: impl FnOnce(&mut dyn FnMut(StageRecord<'_>) -> Result<()>) -> Result<()>,
) -> Result<StageReceipt> {
    let mut scan = Seal::new(id)?;
    let parent = private_parent(path)?;
    refuse_sidecars(path)?;
    let mut create = OpenOptions::new();
    create.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        create.mode(0o600);
    }
    let file = create.open(path).context("reserve new SQLite stage")?;
    let mut db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    // The offline artifact is one independently readable file. Unlike the
    // legacy/live SQLite writer, its transient rollback journal cannot survive
    // a successful staging commit or accompany a cold read.
    db.execute_batch(
        "PRAGMA journal_mode=DELETE; PRAGMA synchronous=FULL; PRAGMA trusted_schema=OFF;",
    )?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute_batch(sqlite_rows::WRITER_JOURNAL_SCHEMA)?;
    tx.execute_batch(MANIFEST_SCHEMA)?;
    let mut rejected = false;
    stream(&mut |row| {
        let seq = scan.rows + 1;
        let result = scan
            .push(seq, row.key, row.body)
            .and_then(|()| sqlite_rows::insert_next(&tx, seq, row.key, row.body));
        rejected |= result.is_err();
        result
    })?;
    ensure!(!rejected, "SQLite stage source ignored a rejected row");
    let receipt = scan.finish();
    tx.execute(
        "INSERT INTO stage_manifest (singleton,format,scope,log_id,incarnation,source_manifest,row_count,seal_sha256)
         VALUES(1,?1,?2,?3,?4,?5,?6,?7)",
        params![
            STAGE_FORMAT,
            id.scope,
            id.log_id,
            id.incarnation,
            id.source_manifest,
            i64::try_from(receipt.rows)?,
            receipt.seal_sha256,
        ],
    )?;
    tx.commit()?;
    db.close().map_err(|(_, error)| error)?;
    refuse_sidecars(path)?;
    file.sync_all()?;
    sync_directory(parent)?;
    Ok(receipt)
}

/// Verify the exact expected identity, manifest and ordered content in one
/// read-only snapshot. A visitor may stage provisional observations; it must
/// not act on or publish them unless this function returns successfully.
pub fn verify_stage(
    path: &Path,
    id: &StageIdentity<'_>,
    expected_seal_sha256: &str,
    visit: impl FnMut(u64, &str, &[u8]) -> Result<()>,
) -> Result<StageReceipt> {
    let stage = PinnedStage::open(path, id, expected_seal_sha256, visit)?;
    Ok(StageReceipt {
        rows: stage.rows(),
        seal_sha256: expected_seal_sha256.to_owned(),
    })
}

/// Verified staged rows stay tied to the same read transaction used for the
/// seal. Paging can then seek by sequence without reopening a mutable path.
pub struct PinnedStage {
    db: Connection,
    end: u64,
}

impl PinnedStage {
    pub fn open(
        path: &Path,
        id: &StageIdentity<'_>,
        expected_seal_sha256: &str,
        visit: impl FnMut(u64, &str, &[u8]) -> Result<()>,
    ) -> Result<Self> {
        open_stage(path, id, expected_seal_sha256, visit)
    }

    /// Free evictable pager pages without ending the authenticated read transaction.
    pub fn release_read_cache(&self) {
        let _ = self.db.release_memory();
    }

    pub fn rows(&self) -> u64 {
        self.end
    }

    pub fn read<T>(&self, sequence: u64, read: impl FnOnce(&str, &[u8]) -> Result<T>) -> Result<T> {
        ensure!(
            (1..=self.end).contains(&sequence),
            "sequence outside pinned SQLite stage"
        );
        let mut query = self
            .db
            .prepare_cached("SELECT record_id, payload FROM journal WHERE sequence=?1")?;
        let mut rows = query.query([i64::try_from(sequence)?])?;
        let row = rows.next()?.context("missing pinned SQLite stage row")?;
        read(
            row.get_ref(0)?.as_str()?,
            sqlite_rows::payload_bytes(row, 1)?,
        )
    }
}

fn open_stage(
    path: &Path,
    id: &StageIdentity<'_>,
    expected_seal_sha256: &str,
    mut visit: impl FnMut(u64, &str, &[u8]) -> Result<()>,
) -> Result<PinnedStage> {
    let mut scan = Seal::new(id)?;
    private_parent(path)?;
    require_regular_file(path)?;
    refuse_sidecars(path)?;
    ensure!(
        expected_seal_sha256.len() == 64
            && expected_seal_sha256
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "invalid expected stage seal"
    );
    let db = sqlite_rows::open_pinned(path)?;
    db.execute_batch("PRAGMA trusted_schema=OFF;")?;
    ensure!(
        sqlite_rows::is_writer_journal(&db)
            && db.query_row(
                "SELECT count(*) FROM main.sqlite_schema
                 WHERE type='table' AND name='stage_manifest' AND rootpage>0 AND sql=?1",
                [MANIFEST_SCHEMA],
                |row| row.get::<_, i64>(0),
            )? == 1,
        "incorrect SQLite stage schema"
    );
    let head = db.query_row(
        "SELECT format,scope,log_id,incarnation,source_manifest,row_count,seal_sha256
         FROM main.stage_manifest WHERE singleton=1",
        [],
        |row| {
            let matches = row.get_ref(0)?.as_str()? == STAGE_FORMAT
                && row.get_ref(1)?.as_str()? == id.scope
                && row.get_ref(2)?.as_str()? == id.log_id
                && row.get_ref(3)?.as_str()? == id.incarnation
                && sqlite_rows::payload_bytes(row, 4)? == id.source_manifest
                && row.get_ref(6)?.as_str()? == expected_seal_sha256;
            Ok((matches, row.get::<_, i64>(5)?))
        },
    )?;
    let (matches, head) = head;
    let head = u64::try_from(head).context("negative SQLite stage row count")?;
    ensure!(
        matches && head <= MAX_ROWS,
        "SQLite stage manifest mismatch"
    );
    ensure!(
        sqlite_rows::visit_strict_prefix(&db, head, PrefixRows::AllWithKey, |seq, row| {
            let key = row.get_ref(1)?.as_str()?;
            let body = sqlite_rows::payload_bytes(row, 2)?;
            scan.push(seq, key, body)?;
            visit(seq, key, body)
        })? == PrefixStatus::Complete,
        "incomplete or noncontiguous SQLite stage"
    );
    let observed = scan.finish();
    ensure!(
        observed.seal_sha256 == expected_seal_sha256,
        "SQLite stage content seal mismatch"
    );
    refuse_sidecars(path)?;
    Ok(PinnedStage { db, end: head })
}

fn canonical_uuid(text: &str) -> bool {
    Uuid::parse_str(text).is_ok_and(|id| {
        !id.is_nil() && id.hyphenated().encode_lower(&mut Uuid::encode_buffer()) == text
    })
}

struct Seal {
    hash: digest::Context,
    rows: u64,
}

impl Seal {
    fn new(id: &StageIdentity<'_>) -> Result<Self> {
        ensure!(
            [id.scope, id.log_id, id.incarnation]
                .into_iter()
                .all(canonical_uuid),
            "noncanonical SQLite stage identity"
        );
        ensure!(
            !id.source_manifest.is_empty() && id.source_manifest.len() <= MAX_MANIFEST_BYTES,
            "SQLite stage source manifest outside byte budget"
        );
        let mut hash = digest::Context::new(&SHA256);
        hash.update(b"proteus-record-store\0");
        for field in [
            STAGE_FORMAT.as_bytes(),
            id.scope.as_bytes(),
            id.log_id.as_bytes(),
            id.incarnation.as_bytes(),
            id.source_manifest,
        ] {
            digest_field(&mut hash, field);
        }
        Ok(Self { hash, rows: 0 })
    }

    fn push(&mut self, seq: u64, key: &str, body: &[u8]) -> Result<()> {
        ensure!(
            seq == self.rows + 1 && seq <= MAX_ROWS && canonical_uuid(key),
            "invalid SQLite stage record identity or ordinal"
        );
        ensure!(
            !body.is_empty() && body.len() <= MAX_ROW_BYTES,
            "SQLite stage row outside byte budget"
        );
        self.hash.update(&[1]);
        self.hash.update(&seq.to_be_bytes());
        digest_field(&mut self.hash, key.as_bytes());
        digest_field(&mut self.hash, body);
        self.rows = seq;
        Ok(())
    }

    fn finish(mut self) -> StageReceipt {
        self.hash.update(&[0]);
        self.hash.update(&self.rows.to_be_bytes());
        StageReceipt {
            rows: self.rows,
            seal_sha256: digest_hex(self.hash.finish()),
        }
    }
}

fn digest_field(hash: &mut digest::Context, bytes: &[u8]) {
    hash.update(&(bytes.len() as u64).to_be_bytes());
    hash.update(bytes);
}

fn private_parent(path: &Path) -> Result<&Path> {
    let parent = path.parent().context("missing SQLite stage directory")?;
    let metadata = fs::symlink_metadata(parent)?;
    #[cfg(unix)]
    let private = {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o077 == 0
    };
    #[cfg(not(unix))]
    let private = false;
    ensure!(
        path.is_absolute()
            && path.file_name().is_some()
            && metadata.is_dir()
            && private
            && parent == parent.canonicalize()?,
        "SQLite stage needs an absolute path in a canonical private directory"
    );
    Ok(parent)
}

fn require_regular_file(path: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    #[cfg(unix)]
    let single_link = {
        use std::os::unix::fs::MetadataExt;
        metadata.nlink() == 1
    };
    #[cfg(not(unix))]
    let single_link = false;
    ensure!(
        metadata.is_file() && single_link,
        "SQLite stage is not a regular single-linked file"
    );
    Ok(())
}

fn refuse_sidecars(path: &Path) -> Result<()> {
    for suffix in ["-journal", "-wal", "-shm"] {
        let mut name = path.as_os_str().to_os_string();
        name.push(suffix);
        match fs::symlink_metadata(Path::new(&name)) {
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
            Ok(_) => anyhow::bail!("SQLite stage has an unexpected sidecar {suffix}"),
        }
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests;
