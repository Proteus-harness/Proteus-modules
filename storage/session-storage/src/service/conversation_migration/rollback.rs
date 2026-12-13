//! Offline handback. The donor journal stays inert until its complete contents
//! have been compared with the still-owned Conversation. A retry may find an
//! exact prefix left by a stopped handback. Never truncate a committed row.

use super::*;
use crate::{
    backend::RecordSnapshot,
    service::{conversation, objects},
};
use record_store::sqlite_conversation::CanonicalWriter;

const ROLLBACK_RECEIPT: &str = "rolled-back.json";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    binding: Binding,
    generation: Uuid,
    revision: StorageRevision,
}

impl PreparedArtifact {
    // An older archive's generation no longer equals the current control.
    // Its own binding and exact handback revision are still mandatory.
    pub(in crate::service) fn retired_revision(&self) -> Result<StorageRevision> {
        let receipt: Receipt = serde_json::from_slice(&read_regular(
            &self.root.join(ROLLBACK_RECEIPT),
            MAX_MANIFEST_BYTES,
        )?)?;
        ensure!(
            receipt.binding == self.prepared.launch.binding && !receipt.generation.is_nil(),
            "retired Conversation binding differs"
        );
        Ok(receipt.revision)
    }
}

fn completed(root: &Path, id: SessionId, control: &Control) -> Result<Option<Receipt>> {
    check_legacy_control(Some(control))?;
    let path = root.join(ROLLBACK_RECEIPT);
    if !exists(&path)? {
        return Ok(None);
    }
    let receipt: Receipt = serde_json::from_slice(&read_regular(&path, MAX_MANIFEST_BYTES)?)?;
    ensure!(
        receipt.binding.session_id == id
            && receipt.generation == control.generation
            && control.incarnation == Some(receipt.generation),
        "rollback receipt belongs to a different session or generation"
    );
    Ok(Some(receipt))
}

/// A later activation needs a fresh binding. Keep the whole retired copy
/// instead of reusing its previously committed rows as an empty receiver.
pub(super) fn archive_retired(dir: &Path, id: SessionId, control: &Control) -> Result<()> {
    let root = managed_root(dir);
    let Some(receipt) = completed(&root, id, control)? else {
        return Ok(());
    };
    let artifact = load_prepared(&root)?;
    let prepared = artifact.prepared;
    ensure!(
        artifact.root == root
            && artifact.manifest.session_dir == dir
            && receipt.binding == prepared.launch.binding,
        "retired Conversation identity changed"
    );
    let writer = CanonicalWriter::open(
        &root,
        &carrier(&prepared.launch),
        prepared.source_revision.session_seq,
    )?;
    let head = writer.head()?;
    ensure!(
        head.session_seq == receipt.revision.session_seq
            && head.history_revision == receipt.revision.history_revision,
        "retired Conversation received unexpected writes"
    );
    let archive = dir.join(format!(
        ".conversation-retired-{}",
        receipt.binding.incarnation
    ));
    ensure!(
        !exists(&archive)?,
        "retired Conversation archive already exists"
    );
    fs::rename(&root, archive)?;
    sync_directory(dir)?;
    Ok(())
}

fn includes_images(all: &[StorageBlobRef], required: &[StorageBlobRef]) -> bool {
    required.iter().all(|image| {
        all.binary_search_by(|candidate| candidate.sha256.cmp(&image.sha256))
            .is_ok_and(|index| all[index] == *image)
    })
}

/// Stream and fully authenticate the active source, including its sealed
/// stage, then retain the very same read transaction for copying the suffix.
/// The dormant journal must include the complete original byte prefix and
/// may only extend it with the exact records from an interrupted rollback.
fn verify_prefix(
    dir: &Path,
    owner: &ConversationOwner,
    manifest: &LegacySource,
    images: &[StorageBlobRef],
) -> Result<(conversation::ConversationSnapshot, StorageRevision, u64)> {
    let id = manifest.session_id;
    let mut legacy = manifest.backend.backend().snapshot(dir, id)?;
    let base = owner.source_revision.session_seq;
    let mut copied = 0;
    let mut scratch = Vec::new();
    let mut at_end = false;
    let (snapshot, fold) = conversation::replay(owner, id, &|| false, |fold, mut record| {
        check_images(images, &mut record.entry)?;
        objects::bind_image_paths(dir, &mut record.entry)?;
        if !at_end {
            if let Some(existing) = legacy.next_with_scratch(&mut scratch)? {
                ensure!(
                    existing == record,
                    "legacy journal diverged from Conversation"
                );
                copied += 1;
                if copied == base {
                    ensure!(
                        legacy.consumed_fingerprint() == manifest.fingerprint.as_str(),
                        "legacy journal original prefix changed"
                    );
                }
            } else {
                at_end = true;
            }
        }
        fold.apply_validated_owned(id, record)
    })?;
    ensure!(copied >= base, "legacy journal is missing original records");
    ensure!(
        (at_end || legacy.next_with_scratch(&mut scratch)?.is_none())
            && legacy.consumed_fingerprint() == legacy.fingerprint(),
        "legacy journal has unexpected records or changed during rollback"
    );
    Ok((snapshot, fold.revision(), copied))
}

/// Return write authority to the original backend, retaining every confirmed
/// operation and its attachments. Both writer leases outlive publication.
pub fn rollback_conversation(source: &Path, expected_id: SessionId) -> Result<StorageRevision> {
    let dir = source
        .canonicalize()
        .context("resolve session for rollback")?;
    let _slot = SessionWriteOwnership::acquire_slot(&dir)?;
    let identity = crate::identity::resolve_session_identity(&dir)?;
    ensure!(identity.session_id == expected_id, "session UUID differs");
    let mut control = control::load_persisted(&dir)?.context("no published Conversation owner")?;
    ensure!(
        !control.deleted && control.deletes.values().all(|delete| delete.complete),
        "session is being deleted or retired"
    );
    let root = managed_root(&dir);
    ensure!(
        fs::symlink_metadata(&root)?.is_dir(),
        "invalid managed Conversation root"
    );
    let Some(owner) = &control.conversation else {
        let prior = completed(&root, expected_id, &control)?
            .context("session is not owned by Conversation")?;
        sync_directory(dir.parent().context("session has no parent")?)?;
        return Ok(prior.revision);
    };
    ensure!(
        owner.launch.binding.session_id == expected_id,
        "owner UUID differs"
    );
    let _receiver = CanonicalWriter::open(
        &root,
        &carrier(&owner.launch),
        owner.source_revision.session_seq,
    )?;
    let artifact = load_prepared(&root)?;
    let manifest = &artifact.manifest;
    ensure!(
        artifact.root == root
            && artifact.prepared.launch == owner.launch
            && artifact.prepared.source_revision == owner.source_revision
            && manifest.session_dir == dir
            && manifest.session_id == expected_id
            && manifest.parent_session_id == identity.parent_session_id
            && manifest.workspace == crate::workspace_dir::workspace_path_from_session_dir(&dir)?
            && manifest.metadata_sha256 == Some(source_metadata_sha256(&dir)?),
        "Conversation rollback source identity or metadata differs"
    );
    let journal = manifest.backend.description_path(&dir);
    if exists(&journal)? {
        check_regular(&journal)?;
    } else {
        ensure!(
            owner.source_revision.session_seq == 0,
            "legacy journal is missing"
        );
    }
    let images = inspect_images(&root, None)?;
    ensure!(
        includes_images(&images, &manifest.images),
        "Conversation lost an original attachment"
    );
    let existing = inspect_images(&dir, None)?;
    ensure!(
        includes_images(&images, &existing),
        "legacy attachment inventory diverged"
    );
    let (mut snapshot, revision, copied) = verify_prefix(&dir, owner, manifest, &images)?;
    ensure!(
        inspect_images(&root, Some(&dir))? == images,
        "Conversation attachments changed during rollback"
    );

    let mut writer = manifest.backend.backend();
    writer.recover(&dir, expected_id)?;
    snapshot.reset_for_page(copied)?;
    while let Some(mut row) = snapshot.next()? {
        objects::bind_image_paths(&dir, &mut row.entry)?;
        writer.append(&dir, &row, None)?;
    }
    drop(writer);
    drop(snapshot);
    if revision.session_seq == 0 && !exists(&journal)? {
        // A native, empty JSONL conversation has no historical donor file.
        ensure!(
            matches!(manifest.backend, BackendKind::Jsonl),
            "missing SQLite journal"
        );
        File::create_new(&journal)?.sync_all()?;
    }
    sync_directory(&dir)?;

    let (_, verified, total) = verify_prefix(&dir, owner, manifest, &images)?;
    ensure!(
        total == revision.session_seq
            && verified == revision
            && inspect_images(&dir, None)? == images,
        "legacy readback failed after rollback"
    );
    let receipt = Receipt {
        binding: owner.launch.binding,
        generation: Uuid::new_v4(),
        revision,
    };
    // Receipt first. Until Control names its fresh generation this is only an
    // interrupted attempt. New Conversation commits can still safely follow it.
    atomic_write(&root.join(ROLLBACK_RECEIPT), &serde_json::to_vec(&receipt)?)?;
    control.conversation = None;
    control.conversation_birth = None;
    control.generation = receipt.generation;
    control.incarnation = Some(receipt.generation);
    control::save(&dir, &control)?;
    Ok(revision)
}
