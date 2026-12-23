//! Materialize and validate a receiver for both new chats and legacy donors.
//! The caller owns the slot lease and publishes Control.
use super::{
    Context, Fold, JournalRecord, Path, Result, SESSION_STORAGE_MAX_BLOB_BYTES, StorageBlobRef,
    StorageRevision, StorageSessionDescriptor, Uuid,
    attachments::check_images,
    control::{Control, ConversationOwner},
    ensure,
    prepared::{
        LegacySource, PREPARED_RECEIPT, PreparedArtifact, PreparedConversation, SOURCE_MANIFEST,
        SOURCE_SCHEMA, carrier, check_regular, exists, load_prepared, managed_root, read_regular,
        source_metadata_sha256, with_stage_address,
    },
};
use crate::{
    backend::{JSONL_JOURNAL_FILE, SQLITE_JOURNAL_FILE},
    io::{atomic_write, sha256_matches, sync_directory},
};
use proteus_contracts::record_store::{
    LogId,
    conversation::{Binding, ExpectedHead, Launch, LaunchMode, Sha256},
};
use record_store::{
    sqlite_conversation::{SqliteConversationWriter, reserve_canonical_genesis},
    sqlite_stage::{StageRecord, write_stage_from},
};
use std::{
    fs::{self, File, Permissions},
    io::{ErrorKind, Read},
    os::unix::fs::PermissionsExt,
};

pub(super) fn write_receiver(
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
    let receipt = with_stage_address(staging, binding, &source_manifest, |path, id| {
        write_stage_from(path, id, |emit| {
            // Only the verified revision is needed when sealing the stage
            // and creating the new writer. Keep the donor snapshot pinned.
            let mut fold = Fold::default();
            let mut scratch = Vec::new();
            let mut encoded = Vec::new();
            let mut key_buffer = Uuid::encode_buffer();
            while let Some(mut record) = snapshot.next_with_scratch(&mut scratch)? {
                check_images(&manifest.images, &mut record.entry)?;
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
        })
    })?;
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
    promote_receiver(temporary, destination)?;
    sync_directory(parent)?;
    Ok(prepared)
}

fn promote_receiver(temporary: tempfile::TempDir, destination: &Path) -> std::io::Result<()> {
    // Keep cleanup armed until the receiver owns its published name.
    fs::rename(temporary.path(), destination)?;
    drop(temporary.keep());
    Ok(())
}

#[cfg(test)]
mod stage_publication_tests {
    use super::*;

    #[test]
    fn failed_receiver_promotion_removes_unpublished_staging_data() {
        let root = tempfile::tempdir().unwrap();
        let temporary = tempfile::tempdir_in(root.path()).unwrap();
        let original_path = temporary.path().to_owned();
        fs::write(original_path.join("prepared"), b"staged rows").unwrap();

        let destination = root.path().join("now-occupied");
        fs::create_dir(&destination).unwrap();
        fs::write(destination.join("existing"), b"previous rows").unwrap();

        assert!(promote_receiver(temporary, &destination).is_err());
        assert!(!original_path.exists());
        assert_eq!(
            fs::read(destination.join("existing")).unwrap(),
            b"previous rows"
        );
    }

    #[test]
    fn successful_receiver_promotion_preserves_the_new_tree() {
        let root = tempfile::tempdir().unwrap();
        let temporary = tempfile::tempdir_in(root.path()).unwrap();
        let original_path = temporary.path().to_owned();
        fs::write(original_path.join("prepared"), b"staged rows").unwrap();
        let destination = root.path().join("published");

        promote_receiver(temporary, &destination).unwrap();
        assert!(!original_path.exists());
        assert_eq!(
            fs::read(destination.join("prepared")).unwrap(),
            b"staged rows"
        );
    }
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
            artifact.matches_reservation(&root, &manifest)?,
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

pub(super) fn verify_contents(artifact: &PreparedArtifact) -> Result<()> {
    let manifest = &artifact.manifest;
    let prepared = &artifact.prepared;
    ensure!(
        inspect_images(&artifact.root, None)? == manifest.images,
        "prepared attachment inventory differs"
    );

    let mut fold = Fold::default();
    let rows = artifact
        .open_stage(|sequence, key, bytes| {
            let mut record: JournalRecord = serde_json::from_slice(bytes)?;
            ensure!(
                sequence == record.session_seq && Uuid::parse_str(key)? == record.record_id,
                "prepared record identity differs"
            );
            check_images(&manifest.images, &mut record.entry)?;
            fold.apply_validated_owned(manifest.session_id, record)
        })?
        .rows();
    ensure!(
        rows == prepared.rows && fold.revision() == prepared.source_revision,
        "prepared conversation revision differs"
    );
    Ok(())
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

pub(super) fn inspect_images(
    source: &Path,
    destination: Option<&Path>,
) -> Result<Vec<StorageBlobRef>> {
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
            && crate::io::is_lower_sha256(&name)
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
