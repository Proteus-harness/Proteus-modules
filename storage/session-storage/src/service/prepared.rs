//! Read the prepared receiver and its receipts without taking ownership.
//! Readers must still authenticate sealed rows and check the current owner.
use crate::{
    backend::{BackendKind, JSONL_JOURNAL_FILE, SQLITE_JOURNAL_FILE},
    identity::SESSION_METADATA_FILE,
    io::bounded_read,
};
use anyhow::{Context, Result, ensure};
use proteus_contracts::{
    contracts::{StorageBlobRef, StorageRevision},
    domain::SessionId,
    record_store::conversation::{Binding, ExpectedHead, Launch, LaunchMode, Sha256},
};
use record_store::{
    sqlite_conversation::{Boundary, ConversationBinding, ExpectedTip, verify_quiescent},
    sqlite_stage::{PinnedStage, StageIdentity},
};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};
use uuid::Uuid;

pub(super) const SOURCE_MANIFEST: &str = "legacy-source.json";
pub(super) const PREPARED_RECEIPT: &str = "prepared-conversation.json";
pub(super) const MAX_MANIFEST_BYTES: usize = 1 << 20;
const MANAGED_ROOT: &str = ".conversation";
pub(super) const SOURCE_SCHEMA: u32 = 2;

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct LegacySource {
    pub(super) schema_version: u32,
    pub(super) session_id: SessionId,
    pub(super) parent_session_id: Option<SessionId>,
    pub(super) workspace: PathBuf,
    pub(super) session_dir: PathBuf,
    pub(super) incarnation: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) generation: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) metadata_sha256: Option<Sha256>,
    pub(super) backend: BackendKind,
    pub(super) extent: u64,
    pub(super) fingerprint: Sha256,
    pub(super) images: Vec<StorageBlobRef>,
}

pub(super) const ROLLBACK_RECEIPT: &str = "rolled-back.json";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Receipt {
    pub(super) binding: Binding,
    pub(super) generation: Uuid,
    pub(super) revision: StorageRevision,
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

// Encode the same identity for staging and both kinds of reader.
pub(super) fn with_stage_address<T>(
    root: &Path,
    binding: Binding,
    source_manifest: &[u8],
    use_stage: impl FnOnce(&Path, &StageIdentity<'_>) -> Result<T>,
) -> Result<T> {
    let [scope, log_id, incarnation] = &mut [Uuid::encode_buffer(); 3];
    let identity = StageIdentity {
        scope: binding.scope.hyphenated().encode_lower(scope),
        log_id: binding.log_id.into_uuid().hyphenated().encode_lower(log_id),
        incarnation: binding.incarnation.hyphenated().encode_lower(incarnation),
        source_manifest,
    };
    use_stage(&stage_path(root), &identity)
}

// The physical tail is empty even when the independently sealed base has rows.
pub(super) fn empty_receiver_tip(history_revision: u64) -> ExpectedTip<'static> {
    ExpectedTip {
        boundary: Boundary {
            sequence: 0,
            history_revision,
        },
        terminal: None,
    }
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
            empty_receiver_tip(prepared.source_revision.history_revision),
        )?,
    }
    Ok(())
}

// Do not treat dangling symlinks as missing receipts or available destinations.
pub(super) fn exists(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

pub(super) fn source_metadata_sha256(source: &Path) -> Result<Sha256> {
    let bytes = read_regular(&source.join(SESSION_METADATA_FILE), MAX_MANIFEST_BYTES)?;
    Sha256::new(crate::io::sha256_hex(&bytes))
}

pub(super) struct PreparedArtifact {
    pub root: PathBuf,
    pub prepared: PreparedConversation,
    source_manifest: Vec<u8>,
    pub(super) manifest: LegacySource,
}

impl PreparedArtifact {
    pub(super) fn matches_reservation(&self, root: &Path, manifest: &LegacySource) -> Result<bool> {
        Ok(self.root == root
            && self.source_manifest == serde_json::to_vec(manifest)?
            && self.prepared.source_revision == StorageRevision::default())
    }

    pub(super) fn source_images(&self, session_dir: &Path) -> Result<&[StorageBlobRef]> {
        ensure!(
            self.manifest.session_dir == session_dir,
            "Conversation was prepared for another session directory"
        );
        Ok(&self.manifest.images)
    }

    // Both consumers authenticate the same bytes. Only a live reader keeps the pin.
    pub(super) fn open_stage(
        &self,
        visit: impl FnMut(u64, &str, &[u8]) -> Result<()>,
    ) -> Result<PinnedStage> {
        let launch = &self.prepared.launch;
        with_stage_address(
            &self.root,
            launch.binding,
            &self.source_manifest,
            |path, id| PinnedStage::open(path, id, launch.base_seal_sha256.as_str(), visit),
        )
    }
}

impl PreparedArtifact {
    // An older archive's generation no longer equals the current control.
    // Its own binding and exact handback revision are still mandatory.
    pub(super) fn retired_revision(&self) -> Result<StorageRevision> {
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

pub(super) fn check_regular(path: &Path) -> Result<()> {
    ensure!(
        fs::symlink_metadata(path)?.is_file(),
        "expected regular file {}",
        path.display()
    );
    Ok(())
}

pub(super) fn read_regular(path: &Path, limit: usize) -> Result<Vec<u8>> {
    check_regular(path)?;
    bounded_read(path, limit)
}
