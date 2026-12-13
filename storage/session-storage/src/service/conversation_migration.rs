//! Prepare a conversation successor under the same slot lease as the donor.
//! Preparation creates an inert, independently verifiable copy. Owner
//! publication must still recheck the donor and its generation under lease.

use std::{
    fs::{self, File, Permissions},
    io::{ErrorKind, Read},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use proteus_contracts::{
    contracts::{
        SESSION_STORAGE_MAX_BLOB_BYTES, StorageBlobRef, StorageRevision, StorageSessionDescriptor,
    },
    domain::SessionId,
    model_standard::CanonicalMessage,
    record_store::{
        LogId,
        conversation::{Binding, ExpectedHead, Launch, LaunchMode, Sha256},
    },
    storage::journal::{JournalEntry, JournalRecord},
};
use record_store::{
    sqlite_conversation::{
        Boundary, ConversationBinding, ExpectedTip, SqliteConversationWriter,
        reserve_canonical_genesis, verify_quiescent,
    },
    sqlite_stage::{StageIdentity, StageRecord, verify_stage, write_stage_from},
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::control::{self, Control, ConversationOwner};
use crate::{
    backend::{BackendKind, JSONL_JOURNAL_FILE, SQLITE_JOURNAL_FILE},
    identity::SESSION_METADATA_FILE,
    io::{atomic_write, bounded_read, sha256_matches, sync_directory},
    lease::SessionWriteOwnership,
    snapshot::Fold,
};

const SOURCE_MANIFEST: &str = "legacy-source.json";
const PREPARED_RECEIPT: &str = "prepared-conversation.json";
const MAX_MANIFEST_BYTES: usize = 1 << 20;
const MANAGED_ROOT: &str = ".conversation";
const SOURCE_SCHEMA: u32 = 2;

mod rollback;
pub use rollback::rollback_conversation;

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacySource {
    schema_version: u32,
    session_id: SessionId,
    parent_session_id: Option<SessionId>,
    workspace: PathBuf,
    session_dir: PathBuf,
    incarnation: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    generation: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    metadata_sha256: Option<Sha256>,
    backend: BackendKind,
    extent: u64,
    fingerprint: Sha256,
    images: Vec<StorageBlobRef>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreparedConversation {
    pub source_revision: StorageRevision,
    pub rows: u64,
    pub launch: Launch,
}

pub(super) fn managed_root(source: &Path) -> PathBuf {
    source.join(MANAGED_ROOT)
}

pub(super) fn stage_path(root: &Path) -> PathBuf {
    root.join("legacy-history.sqlite")
}

/// A legacy session can predate the ledger. Its offline preparation and an
/// interrupted activation must remain retryable until the receiver has writes.
pub(super) fn check_missing_control(dir: &Path) -> Result<()> {
    let root = managed_root(dir);
    if !exists(&root)? {
        return Ok(());
    }
    const MISSING: &str = "missing storage control for Conversation";
    ensure!(
        exists(&dir.join(JSONL_JOURNAL_FILE))? || exists(&dir.join(SQLITE_JOURNAL_FILE))?,
        MISSING
    );
    if !exists(&root.join(PREPARED_RECEIPT))? {
        return Ok(());
    }
    let artifact = load_prepared(&root)?;
    ensure!(
        artifact.root == root
            && artifact.manifest.session_dir == dir
            && artifact.manifest.generation.is_none()
            && artifact.manifest.incarnation.is_none(),
        MISSING
    );
    let prepared = &artifact.prepared;
    let binding = carrier(&prepared.launch);
    let base = prepared.source_revision.session_seq;
    match record_store::sqlite_conversation::CanonicalSnapshot::open(&root, &binding, base) {
        Ok(snapshot) => ensure!(snapshot.head().session_seq == base, MISSING),
        Err(_) => verify_quiescent(
            &root,
            &binding,
            ExpectedTip {
                boundary: Boundary {
                    sequence: 0,
                    history_revision: prepared.source_revision.history_revision,
                },
                terminal: None,
            },
        )?,
    }
    Ok(())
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
        !destination.starts_with(&source) || destination == managed_root(&source),
        "staging inside the legacy session must use its managed Conversation root"
    );

    let _ownership = SessionWriteOwnership::acquire_slot(&source)?;
    ensure!(
        crate::identity::resolve_session_identity(&source)?.session_id == expected_id,
        "legacy session UUID differs"
    );
    let control = control::load_persisted(&source)?;
    prepare_locked(&source, expected_id, &destination, control.as_ref())
}

// Do not treat dangling symlinks as missing receipts or available destinations.
fn exists(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn prepare_locked(
    source: &Path,
    expected_id: SessionId,
    destination: &Path,
    control: Option<&Control>,
) -> Result<PreparedConversation> {
    check_legacy_control(control)?;
    let (backend, descriptor) = legacy_descriptor(source, expected_id)?;
    let snapshot = backend.backend().snapshot(source, expected_id)?;
    if exists(destination)? {
        // Older builds assembled the managed receiver in place. Only a
        // confirmed legacy owner may set aside such an unfinished directory.
        ensure!(
            destination == managed_root(source)
                && fs::symlink_metadata(destination)?.is_dir()
                && !exists(&destination.join(PREPARED_RECEIPT))?,
            "conversation staging directory is already occupied"
        );
        let saved = source.join(format!(".conversation-incomplete-{}", Uuid::new_v4()));
        fs::rename(destination, saved)?;
        sync_directory(source)?;
    }
    let manifest = LegacySource {
        schema_version: SOURCE_SCHEMA,
        session_id: expected_id,
        parent_session_id: descriptor.parent_session_id,
        workspace: descriptor.workspace_path,
        session_dir: source.to_owned(),
        incarnation: control.and_then(control::locator_incarnation),
        generation: control.map(|control| control.generation),
        metadata_sha256: Some(source_metadata_sha256(source)?),
        backend,
        extent: snapshot.extent(),
        fingerprint: Sha256::new(snapshot.fingerprint().to_owned())?,
        images: Vec::new(),
    };
    write_receiver(destination, manifest, snapshot)
}

fn write_receiver(
    destination: &Path,
    mut manifest: LegacySource,
    mut snapshot: Box<dyn crate::backend::RecordSnapshot>,
) -> Result<PreparedConversation> {
    // Only a complete, durable receiver gets the public name. A crash can
    // leave an unrelated private sibling but cannot block a fresh attempt.
    let parent = destination
        .parent()
        .context("staging directory needs a parent")?;
    let temporary = tempfile::Builder::new()
        .prefix(".conversation-staging-")
        .permissions(Permissions::from_mode(0o700))
        .tempdir_in(parent)?;
    let staging = temporary.path();
    let expected_id = manifest.session_id;
    manifest.images = inspect_images(&manifest.session_dir, Some(staging))?;
    let source_manifest = serde_json::to_vec(&manifest)?;
    let binding = Binding {
        scope: Uuid::new_v4(),
        log_id: LogId::from_uuid(Uuid::new_v4()),
        session_id: expected_id,
        incarnation: Uuid::new_v4(),
    };
    let mut revision = StorageRevision::default();
    let receipt = write_stage_from(
        &stage_path(staging),
        &StageIdentity {
            scope: &binding.scope.to_string(),
            log_id: &binding.log_id.into_uuid().to_string(),
            incarnation: &binding.incarnation.to_string(),
            source_manifest: &source_manifest,
        },
        |emit| {
            // Only the verified revision is needed when sealing the stage
            // and creating the new writer. Keep the donor snapshot pinned.
            let mut fold = Fold::default();
            let mut scratch = Vec::new();
            let mut encoded = Vec::new();
            let mut key_buffer = Uuid::encode_buffer();
            while let Some(record) = snapshot.next_with_scratch(&mut scratch)? {
                check_images(&manifest.images, &record.entry)?;
                encoded.clear();
                serde_json::to_writer(&mut encoded, &record)?;
                let key = record.record_id.hyphenated().encode_lower(&mut key_buffer);
                fold.apply_validated_owned(expected_id, record)?;
                emit(StageRecord {
                    key,
                    body: &encoded,
                })?;
            }
            ensure!(
                snapshot.consumed_fingerprint() == manifest.fingerprint.as_str(),
                "legacy journal changed during preparation"
            );
            revision = fold.revision();
            Ok(())
        },
    )?;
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
        staging,
        &carrier(&prepared.launch),
    )?);
    atomic_write(&staging.join(SOURCE_MANIFEST), &source_manifest)?;
    atomic_write(
        &staging.join(PREPARED_RECEIPT),
        &serde_json::to_vec(&prepared)?,
    )?;
    sync_directory(staging)?;
    ensure!(
        !exists(destination)?,
        "conversation staging directory is already occupied"
    );
    fs::rename(temporary.keep(), destination)?;
    sync_directory(parent)?;
    Ok(prepared)
}

fn legacy_descriptor(
    source: &Path,
    expected_id: SessionId,
) -> Result<(BackendKind, StorageSessionDescriptor)> {
    let backend = match (
        source.join(JSONL_JOURNAL_FILE).try_exists()?,
        source.join(SQLITE_JOURNAL_FILE).try_exists()?,
    ) {
        (true, false) => BackendKind::Jsonl,
        (false, true) => BackendKind::Sqlite,
        _ => anyhow::bail!("expected one canonical journal in the legacy session"),
    };
    let descriptor = super::sessions::open(backend, source)?;
    ensure!(
        descriptor.session.session_id == expected_id,
        "legacy session UUID differs"
    );
    Ok((backend, descriptor))
}

/// Materialize an explicitly reserved new chat without creating a legacy
/// journal. The caller already holds the slot and keeps the returned writer
/// through the final Control publication.
pub(super) fn initialize_empty(
    dir: &Path,
    descriptor: &StorageSessionDescriptor,
    control: &mut Control,
) -> Result<record_store::sqlite_conversation::CanonicalWriter> {
    let birth = control
        .conversation_birth
        .as_ref()
        .context("missing Conversation reservation")?;
    let id = descriptor.session.session_id;
    ensure!(
        birth.session_id == id
            && birth.incarnation == control.incarnation
            && control.conversation.is_none()
            && !control.deleted
            && !exists(&dir.join(JSONL_JOURNAL_FILE))?
            && !exists(&dir.join(SQLITE_JOURNAL_FILE))?
            && inspect_images(dir, None)?.is_empty(),
        "Conversation reservation collides with existing session data"
    );
    let root = managed_root(dir);
    let manifest = LegacySource {
        schema_version: SOURCE_SCHEMA,
        session_id: id,
        parent_session_id: descriptor.parent_session_id,
        workspace: descriptor.workspace_path.clone(),
        session_dir: dir.to_owned(),
        incarnation: control.incarnation,
        generation: Some(control.generation),
        metadata_sha256: Some(source_metadata_sha256(dir)?),
        backend: birth.backend,
        extent: 0,
        fingerprint: Sha256::new(crate::io::sha256_hex(&[]))?,
        images: Vec::new(),
    };
    let prepared = if exists(&root)? {
        // The previous worker may have died just before or after reserving
        // canonical genesis. Never adopt a different prepared receiver.
        let artifact = load_prepared(&root)?;
        ensure!(
            artifact.root == root
                && artifact.source_manifest == serde_json::to_vec(&manifest)?
                && artifact.prepared.source_revision == StorageRevision::default(),
            "prepared Conversation does not match this reservation"
        );
        verify_contents(&artifact)?;
        artifact.prepared
    } else {
        let empty = birth.backend.backend().snapshot(dir, id)?;
        write_receiver(&root, manifest, empty)?
    };
    let receiver = reserve_canonical_genesis(&root, &carrier(&prepared.launch), 0)?;
    control.generation = prepared.launch.binding.incarnation;
    control.conversation = Some(ConversationOwner {
        root,
        launch: prepared.launch,
        source_revision: prepared.source_revision,
    });
    Ok(receiver)
}

fn check_legacy_control(control: Option<&Control>) -> Result<()> {
    if let Some(control) = control {
        ensure!(
            !control.deleted && control.deletes.values().all(|delete| delete.complete),
            "legacy session is being deleted or retired"
        );
        ensure!(
            control.conversation.is_none(),
            "legacy session already transferred to Conversation"
        );
        ensure!(
            control.conversation_birth.is_none(),
            "Conversation creation is in progress"
        );
    }
    Ok(())
}

fn source_metadata_sha256(source: &Path) -> Result<Sha256> {
    let bytes = read_regular(&source.join(SESSION_METADATA_FILE), MAX_MANIFEST_BYTES)?;
    Sha256::new(crate::io::sha256_hex(&bytes))
}

pub(super) struct PreparedArtifact {
    pub root: PathBuf,
    pub prepared: PreparedConversation,
    source_manifest: Vec<u8>,
    manifest: LegacySource,
}

impl PreparedArtifact {
    pub(super) fn source_images(&self, session_dir: &Path) -> Result<&[StorageBlobRef]> {
        ensure!(
            self.manifest.session_dir == session_dir,
            "Conversation was prepared for another session directory"
        );
        Ok(&self.manifest.images)
    }

    pub(super) fn stage_path(&self) -> PathBuf {
        stage_path(&self.root)
    }

    pub(super) fn with_stage_identity<T>(&self, visit: impl FnOnce(StageIdentity<'_>) -> T) -> T {
        let binding = self.prepared.launch.binding;
        visit(StageIdentity {
            scope: &binding.scope.to_string(),
            log_id: &binding.log_id.into_uuid().to_string(),
            incarnation: &binding.incarnation.to_string(),
            source_manifest: &self.source_manifest,
        })
    }
}

/// Check the sealed prefix and the independently opened receiver before
/// publishing ownership. Reading the staged data never consults the donor.
pub fn verify_prepared(destination: &Path) -> Result<PreparedConversation> {
    let artifact = load_prepared(destination)?;
    verify_contents(&artifact)?;
    let launch = &artifact.prepared.launch;
    verify_quiescent(
        &artifact.root,
        &carrier(launch),
        ExpectedTip {
            boundary: Boundary {
                sequence: 0,
                history_revision: launch.base_history_revision,
            },
            terminal: None,
        },
    )?;
    Ok(artifact.prepared)
}

/// Parse the small birth documents before opening their sealed row stream.
/// The caller must still authenticate the stage against the published seal.
pub(super) fn load_prepared(destination: &Path) -> Result<PreparedArtifact> {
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
        (manifest.schema_version == 1
            || manifest.schema_version == SOURCE_SCHEMA && manifest.metadata_sha256.is_some())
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
    Ok(PreparedArtifact {
        root: destination,
        prepared,
        source_manifest,
        manifest,
    })
}

fn verify_contents(artifact: &PreparedArtifact) -> Result<()> {
    let manifest = &artifact.manifest;
    let prepared = &artifact.prepared;
    ensure!(
        inspect_images(&artifact.root, None)? == manifest.images,
        "prepared attachment inventory differs"
    );

    let mut fold = Fold::default();
    let staged = artifact.with_stage_identity(|identity| {
        verify_stage(
            &artifact.stage_path(),
            &identity,
            prepared.launch.base_seal_sha256.as_str(),
            |sequence, key, bytes| {
                let record: JournalRecord = serde_json::from_slice(bytes)?;
                ensure!(
                    sequence == record.session_seq && Uuid::parse_str(key)? == record.record_id,
                    "prepared record identity differs"
                );
                check_images(&manifest.images, &record.entry)?;
                fold.apply_validated_owned(manifest.session_id, record)
            },
        )
    })?;
    ensure!(
        staged.rows == prepared.rows && fold.revision() == prepared.source_revision,
        "prepared conversation revision differs"
    );
    Ok(())
}

/// Transfer one managed receiver to the normal slot under the very same
/// lease used by legacy append. The source Control replacement is the
/// authority change. Receiver reservation before it is retryable and inert.
pub(super) fn publish_owner(
    source: &Path,
    expected_id: SessionId,
    destination: &Path,
) -> Result<ConversationOwner> {
    let source = source.canonicalize().context("resolve legacy session")?;
    let _source_ownership = SessionWriteOwnership::acquire_slot(&source)?;
    ensure!(
        crate::identity::resolve_session_identity(&source)?.session_id == expected_id,
        "legacy session UUID differs"
    );
    let managed = managed_root(&source);
    ensure!(
        destination == managed && (!exists(&managed)? || fs::symlink_metadata(&managed)?.is_dir()),
        "activation requires the original session's managed Conversation root"
    );
    let mut persisted = control::load_persisted(&source)?;
    if let Some(control) = &persisted
        && control.conversation.is_none()
        && exists(&managed)?
    {
        rollback::archive_retired(&source, expected_id, control)?;
    }
    if !exists(&managed.join(PREPARED_RECEIPT))? {
        prepare_locked(&source, expected_id, &managed, persisted.as_ref())?;
    }
    let artifact = load_prepared(&managed)?;
    let manifest = &artifact.manifest;
    ensure!(
        manifest.schema_version == SOURCE_SCHEMA
            && manifest.session_dir == source
            && manifest.session_id == expected_id
            && artifact.root == managed,
        "prepared artifact does not identify this legacy session"
    );
    let prepared = &artifact.prepared;
    let owner = ConversationOwner {
        root: managed,
        launch: prepared.launch.clone(),
        source_revision: prepared.source_revision,
    };
    if let Some(control) = &persisted
        && let Some(existing) = &control.conversation
    {
        ensure!(
            !control.deleted
                && control.deletes.values().all(|delete| delete.complete)
                && existing == &owner,
            "session already transferred to another or retired Conversation owner"
        );
        // If a previous publication reported an error after rename, make
        // the already observed owner durable before acknowledging the retry.
        sync_directory(source.parent().context("session has no parent")?)?;
        return Ok(owner);
    }
    check_legacy_control(persisted.as_ref())?;
    ensure!(
        persisted.as_ref().map(|control| control.generation) == manifest.generation
            && persisted.as_ref().and_then(control::locator_incarnation) == manifest.incarnation,
        "legacy source generation changed since preparation"
    );

    verify_legacy_source(&source, manifest, prepared.source_revision)?;
    verify_contents(&artifact)?;
    let _receiver_ownership = reserve_canonical_genesis(
        &owner.root,
        &carrier(&owner.launch),
        owner.source_revision.session_seq,
    )?;
    let control = persisted.get_or_insert_with(Control::default);
    let generation = owner.launch.binding.incarnation;
    control.generation = generation;
    control.incarnation = Some(generation);
    control.conversation = Some(owner.clone());
    control::save(&source, control)?;
    Ok(owner)
}

fn verify_legacy_source(
    source: &Path,
    manifest: &LegacySource,
    revision: StorageRevision,
) -> Result<()> {
    let (backend, descriptor) = legacy_descriptor(source, manifest.session_id)?;
    ensure!(
        std::mem::discriminant(&backend) == std::mem::discriminant(&manifest.backend)
            && descriptor.parent_session_id == manifest.parent_session_id
            && descriptor.workspace_path == manifest.workspace
            && Some(source_metadata_sha256(source)?) == manifest.metadata_sha256,
        "legacy source identity or metadata changed since preparation"
    );
    let mut snapshot = backend.backend().snapshot(source, manifest.session_id)?;
    ensure!(
        snapshot.extent() == manifest.extent
            && snapshot.fingerprint() == manifest.fingerprint.as_str(),
        "legacy source journal changed since preparation"
    );
    ensure!(
        inspect_images(source, None)? == manifest.images,
        "legacy source attachment inventory changed since preparation"
    );
    let mut fold = Fold::default();
    let mut scratch = Vec::new();
    while let Some(record) = snapshot.next_with_scratch(&mut scratch)? {
        check_images(&manifest.images, &record.entry)?;
        fold.apply_validated_owned(manifest.session_id, record)?;
    }
    ensure!(
        fold.revision() == revision
            && snapshot.consumed_fingerprint() == manifest.fingerprint.as_str(),
        "legacy source journal changed during publication"
    );
    Ok(())
}

pub(super) fn carrier(launch: &Launch) -> ConversationBinding {
    ConversationBinding {
        scope: launch.binding.scope,
        log_id: launch.binding.log_id.into_uuid(),
        session_id: launch.binding.session_id,
        generation: launch.binding.incarnation,
        base_history_revision: launch.base_history_revision,
        base_seal_sha256: launch.base_seal_sha256.as_str().to_owned(),
    }
}

fn check_regular(path: &Path) -> Result<()> {
    ensure!(
        fs::symlink_metadata(path)?.is_file(),
        "expected regular file {}",
        path.display()
    );
    Ok(())
}

fn read_regular(path: &Path, limit: usize) -> Result<Vec<u8>> {
    check_regular(path)?;
    bounded_read(path, limit)
}

fn check_images(images: &[StorageBlobRef], entry: &JournalEntry) -> Result<()> {
    super::attachments::visit_messages(entry, |_, messages| {
        for image in messages.iter().flat_map(CanonicalMessage::image_refs) {
            ensure!(
                images
                    .binary_search_by(|copied| copied.sha256.cmp(&image.id))
                    .is_ok(),
                "legacy attachment is missing from its session object store"
            );
        }
        Ok(())
    })
}

// Verification needs only the digest and actual byte count. Consume the
// opened regular file through EOF or limit + 1, just like bounded_read.
fn verify_image(path: &Path, expected: &str) -> Result<u64> {
    check_regular(path)?;
    let file = File::open(path)?;
    ensure!(
        file.metadata()?.is_file(),
        "storage object must be a regular file"
    );
    let mut hash = crate::io::Sha256Writer::new();
    let bytes = std::io::copy(
        &mut file.take(SESSION_STORAGE_MAX_BLOB_BYTES + 1),
        &mut hash,
    )?;
    ensure!(
        bytes <= SESSION_STORAGE_MAX_BLOB_BYTES,
        "storage object exceeds {SESSION_STORAGE_MAX_BLOB_BYTES} bytes"
    );
    ensure!(
        hash.finish_hex() == expected,
        "legacy attachment hash differs"
    );
    Ok(bytes)
}

fn inspect_images(source: &Path, destination: Option<&Path>) -> Result<Vec<StorageBlobRef>> {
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
    // Read all entries before copying, but sort only actual object names.
    let mut images = Vec::new();
    for entry in fs::read_dir(&source)? {
        if let Ok(name) = entry?.file_name().into_string()
            && valid_sha256(&name)
        {
            images.push(StorageBlobRef {
                sha256: name,
                bytes: 0,
            });
        }
    }
    images.sort_unstable_by(|a, b| a.sha256.cmp(&b.sha256));
    for image in &mut images {
        let name = &image.sha256;
        let path = source.join(name);
        image.bytes = if let Some(destination) = destination {
            let bytes = read_regular(&path, SESSION_STORAGE_MAX_BLOB_BYTES as usize)?;
            ensure!(
                sha256_matches(&bytes, name),
                "legacy attachment hash differs"
            );
            let target = destination.join("images").join(name);
            if exists(&target)? {
                ensure!(
                    verify_image(&target, name)? == bytes.len() as u64,
                    "attachment collision at rollback destination"
                );
            } else {
                atomic_write(&target, &bytes)?;
            }
            bytes.len() as u64
        } else {
            verify_image(&path, name)?
        };
    }
    if let Some(destination) = destination {
        File::open(destination)?.sync_all()?;
    }
    Ok(images)
}

fn valid_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::Fixture;
    use proteus_contracts::{
        contracts::{SessionStorageRequest, SessionStorageResponse},
        model_standard::MessageRole,
        storage::journal::ModelResponseOutcome,
    };

    fn prepared_fixture(kind: BackendKind) -> (Fixture, PathBuf, PathBuf, PreparedConversation) {
        let mut fixture = Fixture::new(kind);
        fixture.append(vec![CanonicalMessage::text(
            MessageRole::User,
            "before preparation",
        )]);
        fixture
            .service
            .execute(SessionStorageRequest::ReleaseWriter {
                lease: fixture.lease.clone(),
            })
            .unwrap();
        let source = fixture.descriptor.local_path.clone().unwrap();
        let destination = managed_root(&source);
        let prepared =
            prepare(&source, fixture.descriptor.session.session_id, &destination).unwrap();
        (fixture, source, destination, prepared)
    }

    fn control_bytes(source: &Path) -> Vec<u8> {
        serde_json::to_vec(&control::load_persisted(source).unwrap().unwrap()).unwrap()
    }

    #[test]
    fn failed_response_requires_attachments_from_its_completed_messages() {
        use proteus_contracts::{
            domain::{ImageRef, new_exchange_id},
            model_standard::{ContentPart, ModelFailure},
            storage::journal::ModelResponseRecorded,
        };

        let blob = StorageBlobRef {
            sha256: crate::io::sha256_hex(b"image"),
            bytes: 5,
        };
        let image = ImageRef {
            id: blob.sha256.clone(),
            path: Path::new("images").join(&blob.sha256),
            name: "fixture.png".into(),
            mime_type: "image/png".into(),
        };
        let message =
            CanonicalMessage::new(MessageRole::Assistant, vec![ContentPart::Image { image }]);
        let entry = JournalEntry::ModelResponseRecorded(ModelResponseRecorded {
            exchange_id: new_exchange_id(),
            outcome: ModelResponseOutcome::Error {
                failure: ModelFailure::other("interrupted").with_completed_messages(vec![message]),
            },
        });
        assert!(check_images(&[], &entry).is_err());
        check_images(&[blob], &entry).unwrap();
    }

    #[test]
    fn newer_ordinary_append_wins_against_prepared_owner() {
        for kind in [BackendKind::Jsonl, BackendKind::Sqlite] {
            let (mut fixture, source, destination, prepared) = prepared_fixture(kind);
            let original = control_bytes(&source);
            // Simulate interruption after creating the reserved recipient and
            // before replacing Control. The ordinary legacy writer still wins.
            drop(
                reserve_canonical_genesis(
                    &destination,
                    &carrier(&prepared.launch),
                    prepared.source_revision.session_seq,
                )
                .unwrap(),
            );
            let session = fixture.descriptor.session.clone();
            let SessionStorageResponse::Writer { lease, .. } = fixture
                .service
                .execute(SessionStorageRequest::AcquireWriter {
                    session: session.clone(),
                })
                .unwrap()
            else {
                panic!("original session must still be writable")
            };
            fixture.lease = lease;
            fixture.append(vec![CanonicalMessage::text(
                MessageRole::User,
                "after preparation",
            )]);
            fixture
                .service
                .execute(SessionStorageRequest::ReleaseWriter {
                    lease: fixture.lease.clone(),
                })
                .unwrap();
            let error = publish_owner(&source, session.session_id, &destination).unwrap_err();
            assert!(error.to_string().contains("journal changed"), "{error:#}");
            assert_eq!(control_bytes(&source), original);
            assert!(control::load(&source).unwrap().conversation.is_none());
        }
    }

    #[test]
    fn receiver_contention_leaves_control_unchanged_and_canonical_retry_publishes_once() {
        for kind in [BackendKind::Jsonl, BackendKind::Sqlite] {
            let (fixture, source, destination, prepared) = prepared_fixture(kind);
            let id = fixture.descriptor.session.session_id;
            let journal = kind.description_path(&source);
            let original_journal = fs::read(&journal).unwrap();
            let original_control = control_bytes(&source);
            let binding = carrier(&prepared.launch);
            let receiver = reserve_canonical_genesis(
                &destination,
                &binding,
                prepared.source_revision.session_seq,
            )
            .unwrap();
            let error = publish_owner(&source, id, &destination).unwrap_err();
            assert!(format!("{error:#}").contains("active writer"), "{error:#}");
            assert_eq!(control_bytes(&source), original_control);
            drop(receiver);

            let owner = publish_owner(&source, id, &destination).unwrap();
            let control = control::load(&source).unwrap();
            assert_eq!(control.conversation, Some(owner.clone()));
            assert_eq!(control.generation, prepared.launch.binding.incarnation);
            assert_eq!(control.incarnation, Some(control.generation));
            assert_eq!(fs::read(&journal).unwrap(), original_journal);
            let published = control_bytes(&source);
            assert_eq!(publish_owner(&source, id, &destination).unwrap(), owner);
            assert_eq!(control_bytes(&source), published);
        }
    }

    #[test]
    fn rollback_requires_both_the_slot_and_the_canonical_writer() {
        use record_store::sqlite_conversation::CanonicalWriter;
        for kind in [BackendKind::Jsonl, BackendKind::Sqlite] {
            let (fixture, source, destination, prepared) = prepared_fixture(kind);
            let id = fixture.descriptor.session.session_id;
            let owner = publish_owner(&source, id, &destination).unwrap();
            let before = control_bytes(&source);
            let receiver = CanonicalWriter::open(
                &destination,
                &carrier(&owner.launch),
                prepared.source_revision.session_seq,
            )
            .unwrap();
            let error = rollback_conversation(&source, id).unwrap_err();
            assert!(format!("{error:#}").contains("active writer"), "{error:#}");
            assert_eq!(control_bytes(&source), before);
            drop(receiver);
            assert_eq!(
                rollback_conversation(&source, id).unwrap(),
                prepared.source_revision
            );
            assert!(control::load(&source).unwrap().conversation.is_none());
        }
    }

    #[test]
    fn verify_inventory_matches_copy_and_checks_actual_bytes_before_digest() {
        let source = tempfile::tempdir().unwrap();
        let destination = tempfile::tempdir().unwrap();
        let bytes = vec![23; 32 * 1024 + 1];
        let image = source
            .path()
            .join("images")
            .join(crate::io::sha256_hex(&bytes));
        atomic_write(&image, &bytes).unwrap();
        let copied = inspect_images(source.path(), Some(destination.path())).unwrap();
        assert_eq!(inspect_images(source.path(), None).unwrap(), copied);
        assert_eq!(inspect_images(destination.path(), None).unwrap(), copied);
        fs::write(&image, b"changed").unwrap();
        assert_eq!(
            inspect_images(source.path(), None).unwrap_err().to_string(),
            "legacy attachment hash differs"
        );
        File::create(&image)
            .unwrap()
            .set_len(SESSION_STORAGE_MAX_BLOB_BYTES + 1)
            .unwrap();
        assert_eq!(
            inspect_images(source.path(), None).unwrap_err().to_string(),
            format!("storage object exceeds {SESSION_STORAGE_MAX_BLOB_BYTES} bytes")
        );
    }

    #[test]
    fn attachment_inventory_filters_names_and_sorts_before_copying() {
        use std::os::unix::ffi::OsStrExt;
        let root = tempfile::tempdir().unwrap();
        let images = root.path().join("images");
        fs::create_dir(&images).unwrap();
        for skipped in [b"scratch".as_slice(), &[b'A'; 64], &[0xff; 64]] {
            fs::write(
                images.join(std::ffi::OsStr::from_bytes(skipped)),
                b"ignored",
            )
            .unwrap();
        }
        let mut expected = Vec::new();
        for bytes in [b"one".as_slice(), b"two", b"three"] {
            let sha256 = crate::io::sha256_hex(bytes);
            fs::write(images.join(&sha256), bytes).unwrap();
            expected.push(StorageBlobRef {
                sha256,
                bytes: bytes.len() as u64,
            });
        }
        expected.sort_unstable_by(|a, b| a.sha256.cmp(&b.sha256));
        assert_eq!(inspect_images(root.path(), None).unwrap(), expected);
        let out = tempfile::tempdir().unwrap();
        fs::write(images.join(&expected[1].sha256), b"modified").unwrap();
        assert_eq!(
            inspect_images(root.path(), Some(out.path()))
                .unwrap_err()
                .to_string(),
            "legacy attachment hash differs"
        );
        assert_eq!(inspect_images(out.path(), None).unwrap(), &expected[..1]);
    }

    #[test]
    fn edited_source_metadata_and_changed_attachment_inventory_keep_legacy_owner() {
        let (fixture, source, destination, _) = prepared_fixture(BackendKind::Jsonl);
        let id = fixture.descriptor.session.session_id;
        let original = control_bytes(&source);
        let metadata = source.join("session.json");
        let mut bytes = fs::read(&metadata).unwrap();
        bytes.push(b' ');
        fs::write(&metadata, &bytes).unwrap();
        let error = publish_owner(&source, id, &destination).unwrap_err();
        assert!(error.to_string().contains("metadata changed"), "{error:#}");
        assert_eq!(control_bytes(&source), original);
        bytes.pop();
        fs::write(&metadata, bytes).unwrap();

        let data = b"new content-addressed object";
        atomic_write(
            &source.join("images").join(crate::io::sha256_hex(data)),
            data,
        )
        .unwrap();
        let error = publish_owner(&source, id, &destination).unwrap_err();
        assert!(
            error.to_string().contains("attachment inventory changed"),
            "{error:#}"
        );
        assert_eq!(control_bytes(&source), original);
    }
}
