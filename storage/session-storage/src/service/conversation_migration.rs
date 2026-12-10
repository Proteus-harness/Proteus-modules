//! Prepare a conversation successor under the same slot lease as the donor.
//! Preparation creates an inert, independently verifiable copy. Owner
//! publication must still recheck the donor and its generation under lease.

use std::{
    fs::{self, DirBuilder, File},
    io::ErrorKind,
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use proteus_contracts::{
    contracts::{SESSION_STORAGE_MAX_BLOB_BYTES, StorageBlobRef, StorageRevision},
    domain::SessionId,
    model_standard::CanonicalMessage,
    record_store::{
        LogId,
        conversation::{Binding, ExpectedHead, Launch, LaunchMode, Sha256},
    },
    storage::journal::{JournalEntry, JournalRecord, ModelResponseOutcome},
};
use record_store::{
    sqlite_conversation::{
        Boundary, ConversationBinding, ExpectedTip, SqliteConversationWriter, verify_quiescent,
    },
    sqlite_stage::{StageIdentity, StageRecord, verify_stage, write_stage_from},
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    backend::{BackendKind, JSONL_JOURNAL_FILE, SQLITE_JOURNAL_FILE},
    io::{atomic_write, bounded_read, sha256_matches, sync_directory},
    lease::SessionWriteOwnership,
    snapshot::Fold,
};

const SOURCE_MANIFEST: &str = "legacy-source.json";
const SOURCE_ROWS: &str = "legacy-history.sqlite";
const PREPARED_RECEIPT: &str = "prepared-conversation.json";
const MAX_MANIFEST_BYTES: usize = 1 << 20;

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacySource {
    schema_version: u32,
    session_id: SessionId,
    parent_session_id: Option<SessionId>,
    workspace: PathBuf,
    session_dir: PathBuf,
    incarnation: Option<Uuid>,
    backend: BackendKind,
    extent: u64,
    fingerprint: Sha256,
    images: Vec<StorageBlobRef>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreparedConversation {
    pub source_revision: StorageRevision,
    pub rows: u64,
    pub launch: Launch,
}

pub fn prepare(
    source: &Path,
    expected_id: SessionId,
    destination: &Path,
) -> Result<PreparedConversation> {
    let source = source.canonicalize().context("resolve legacy session")?;
    ensure!(source.is_dir(), "legacy session must be a directory");
    let destination = std::path::absolute(destination)?;
    let parent = destination
        .parent()
        .context("staging directory needs a parent")?
        .canonicalize()?;
    let destination = parent.join(
        destination
            .file_name()
            .context("staging directory needs a name")?,
    );
    ensure!(
        !destination.starts_with(&source),
        "staging must be outside the legacy session"
    );

    ensure!(
        crate::identity::resolve_session_identity(&source)?.session_id == expected_id,
        "legacy session UUID differs"
    );
    let _ownership = SessionWriteOwnership::acquire_slot(&source)?;
    let control = super::control::load(&source)?;
    ensure!(
        !control.deleted && control.deletes.values().all(|delete| delete.complete),
        "legacy session is being deleted or retired"
    );
    let backend = match (
        source.join(JSONL_JOURNAL_FILE).try_exists()?,
        source.join(SQLITE_JOURNAL_FILE).try_exists()?,
    ) {
        (true, false) => BackendKind::Jsonl,
        (false, true) => BackendKind::Sqlite,
        _ => anyhow::bail!("expected one canonical journal in the legacy session"),
    };
    let descriptor = super::sessions::open(backend, &source)?;
    ensure!(
        descriptor.session.session_id == expected_id,
        "legacy session UUID differs"
    );
    let mut snapshot = backend.backend().snapshot(&source, expected_id)?;

    // The final receipt is written last; an interrupted preparation needs a
    // fresh destination and can never look like a published owner.
    DirBuilder::new()
        .mode(0o700)
        .create(&destination)
        .context("reserve fresh conversation staging directory")?;
    sync_directory(&parent)?;
    let images = copy_images(&source, &destination)?;
    let manifest = LegacySource {
        schema_version: 1,
        session_id: expected_id,
        parent_session_id: descriptor.parent_session_id,
        workspace: descriptor.workspace_path,
        session_dir: source,
        incarnation: super::control::locator_incarnation(&control),
        backend,
        extent: snapshot.extent(),
        fingerprint: Sha256::new(snapshot.fingerprint().to_owned())?,
        images,
    };
    let source_manifest = serde_json::to_vec(&manifest)?;
    let binding = Binding {
        scope: Uuid::new_v4(),
        log_id: LogId::from_uuid(Uuid::new_v4()),
        session_id: expected_id,
        incarnation: Uuid::new_v4(),
    };
    let mut fold = Fold::default();
    let mut scratch = Vec::new();
    let mut encoded = Vec::new();
    let receipt = write_stage_from(
        &destination.join(SOURCE_ROWS),
        &StageIdentity {
            scope: &binding.scope.to_string(),
            log_id: &binding.log_id.into_uuid().to_string(),
            incarnation: &binding.incarnation.to_string(),
            source_manifest: &source_manifest,
        },
        |emit| {
            while let Some(record) = snapshot.next_with_scratch(&mut scratch)? {
                check_images(&manifest.images, &record.entry)?;
                encoded.clear();
                serde_json::to_writer(&mut encoded, &record)?;
                let key = record
                    .record_id
                    .hyphenated()
                    .encode_lower(&mut Uuid::encode_buffer())
                    .to_owned();
                fold.apply_validated_owned(expected_id, record)?;
                emit(StageRecord {
                    key: &key,
                    body: &encoded,
                })?;
            }
            ensure!(
                snapshot.consumed_fingerprint() == manifest.fingerprint.as_str(),
                "legacy journal changed during preparation"
            );
            Ok(())
        },
    )?;
    let revision = fold.revision();
    ensure!(
        receipt.rows == revision.session_seq,
        "staged record count differs"
    );

    let prepared = PreparedConversation {
        source_revision: revision,
        rows: receipt.rows,
        launch: Launch {
            binding,
            base_history_revision: revision.history_revision,
            base_seal_sha256: Sha256::new(receipt.seal_sha256)?,
            expected_head: ExpectedHead::SealedBase {},
            mode: LaunchMode::ContinueExisting,
        },
    };
    prepared.launch.validate()?;
    drop(SqliteConversationWriter::create(
        &destination,
        &carrier(&prepared.launch),
    )?);
    atomic_write(&destination.join(SOURCE_MANIFEST), &source_manifest)?;
    atomic_write(
        &destination.join(PREPARED_RECEIPT),
        &serde_json::to_vec(&prepared)?,
    )?;
    Ok(prepared)
}

/// Check the sealed prefix and the independently opened receiver before
/// publishing ownership. Reading the staged data never consults the donor.
pub fn verify_prepared(destination: &Path) -> Result<PreparedConversation> {
    let destination = destination
        .canonicalize()
        .context("resolve prepared conversation")?;
    let prepared: PreparedConversation = serde_json::from_slice(&read_regular(
        &destination.join(PREPARED_RECEIPT),
        MAX_MANIFEST_BYTES,
    )?)?;
    let source_manifest = read_regular(&destination.join(SOURCE_MANIFEST), MAX_MANIFEST_BYTES)?;
    let manifest: LegacySource = serde_json::from_slice(&source_manifest)?;
    let launch = &prepared.launch;
    launch.validate()?;
    ensure!(
        manifest.schema_version == 1
            && manifest.session_id == launch.binding.session_id
            && matches!(launch.expected_head, ExpectedHead::SealedBase {})
            && launch.mode == LaunchMode::ContinueExisting
            && prepared.rows == prepared.source_revision.session_seq
            && launch.base_history_revision == prepared.source_revision.history_revision,
        "invalid prepared conversation identity"
    );
    ensure!(
        manifest
            .images
            .windows(2)
            .all(|pair| pair[0].sha256 < pair[1].sha256),
        "prepared attachment inventory is not ordered and unique"
    );
    for image in &manifest.images {
        ensure!(
            valid_sha256(&image.sha256),
            "invalid prepared attachment identity"
        );
        let bytes = read_regular(
            &destination.join("images").join(&image.sha256),
            SESSION_STORAGE_MAX_BLOB_BYTES as usize,
        )?;
        ensure!(
            bytes.len() as u64 == image.bytes && sha256_matches(&bytes, &image.sha256),
            "prepared attachment size or hash differs"
        );
    }

    let binding = &launch.binding;
    let mut fold = Fold::default();
    let staged = verify_stage(
        &destination.join(SOURCE_ROWS),
        &StageIdentity {
            scope: &binding.scope.to_string(),
            log_id: &binding.log_id.into_uuid().to_string(),
            incarnation: &binding.incarnation.to_string(),
            source_manifest: &source_manifest,
        },
        launch.base_seal_sha256.as_str(),
        |sequence, key, bytes| {
            let record: JournalRecord = serde_json::from_slice(bytes)?;
            ensure!(
                sequence == record.session_seq && Uuid::parse_str(key)? == record.record_id,
                "prepared record identity differs"
            );
            check_images(&manifest.images, &record.entry)?;
            fold.apply_validated_owned(manifest.session_id, record)
        },
    )?;
    ensure!(
        staged.rows == prepared.rows && fold.revision() == prepared.source_revision,
        "prepared conversation revision differs"
    );
    verify_quiescent(
        &destination,
        &carrier(launch),
        ExpectedTip {
            boundary: Boundary {
                sequence: 0,
                history_revision: launch.base_history_revision,
            },
            terminal: None,
        },
    )?;
    Ok(prepared)
}

fn carrier(launch: &Launch) -> ConversationBinding {
    ConversationBinding {
        scope: launch.binding.scope,
        log_id: launch.binding.log_id.into_uuid(),
        session_id: launch.binding.session_id,
        generation: launch.binding.incarnation,
        base_history_revision: launch.base_history_revision,
        base_seal_sha256: launch.base_seal_sha256.as_str().to_owned(),
    }
}

fn read_regular(path: &Path, limit: usize) -> Result<Vec<u8>> {
    ensure!(
        fs::symlink_metadata(path)?.is_file(),
        "expected regular file {}",
        path.display()
    );
    bounded_read(path, limit)
}

fn check_images(images: &[StorageBlobRef], entry: &JournalEntry) -> Result<()> {
    let messages = match entry {
        JournalEntry::HistoryMutated(delta) => &delta.messages[..],
        JournalEntry::ModelRequestRecorded(call) => &call.request.messages[..],
        JournalEntry::ModelMessageRecorded(item) => std::slice::from_ref(&item.message),
        JournalEntry::ModelResponseRecorded(call) => match &call.outcome {
            ModelResponseOutcome::Response { response } => &response.messages[..],
            ModelResponseOutcome::Error { .. } => &[],
        },
        _ => &[],
    };
    for image in messages.iter().flat_map(CanonicalMessage::image_refs) {
        ensure!(
            images
                .binary_search_by(|copied| copied.sha256.cmp(&image.id))
                .is_ok(),
            "legacy attachment is missing from its session object store"
        );
    }
    Ok(())
}

fn copy_images(source: &Path, destination: &Path) -> Result<Vec<StorageBlobRef>> {
    let source = source.join("images");
    let existing = match fs::symlink_metadata(&source) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    ensure!(
        existing.is_dir(),
        "legacy attachment store is not a directory"
    );
    let mut files = fs::read_dir(&source)?.collect::<std::io::Result<Vec<_>>>()?;
    files.sort_unstable_by_key(|file| file.file_name());
    let mut images = Vec::new();
    for entry in files {
        let name = entry.file_name();
        let Some(name) = name.to_str().filter(|name| valid_sha256(name)) else {
            continue;
        };
        let bytes = read_regular(&entry.path(), SESSION_STORAGE_MAX_BLOB_BYTES as usize)?;
        ensure!(
            sha256_matches(&bytes, name),
            "legacy attachment hash differs"
        );
        let target = destination.join("images").join(name);
        atomic_write(&target, &bytes)?;
        images.push(StorageBlobRef {
            sha256: name.to_owned(),
            bytes: bytes.len() as u64,
        });
    }
    File::open(destination)?.sync_all()?;
    Ok(images)
}

fn valid_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}
