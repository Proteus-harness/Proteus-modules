//! Persistent generation and deletion receipts live beside the never-unlinked lock.
use super::*;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

const CONTROL_MAX_BYTES: usize = 1024 * 1024;
// Ordinary ledgers are small; size and EOF are still checked on the open file.
const CONTROL_READ_HINT: usize = 16 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Control<Deletes = BTreeMap<Uuid, DeleteReceipt>> {
    pub generation: Uuid,
    #[serde(default)]
    pub incarnation: Option<Uuid>,
    pub deleted: bool,
    pub deletes: Deletes,
    // Preserve the legacy serialized shape until a receiver actually owns
    // the slot. An older reader rejects this field once ownership transfers.
    #[cfg(all(unix, feature = "private-conversation"))]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation: Option<ConversationOwner>,
    // Only for birth directly in Conversation. The descriptor returned by
    // read-only Create must survive first acquisition (including a restart).
    #[cfg(all(unix, feature = "private-conversation"))]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_birth: Option<ConversationBirth>,
}

#[cfg(all(unix, feature = "private-conversation"))]
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ConversationBirth {
    pub session_id: SessionId,
    pub backend: BackendKind,
    pub incarnation: Option<Uuid>,
}

#[cfg(all(unix, feature = "private-conversation"))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ConversationOwner {
    pub root: PathBuf,
    pub launch: proteus_contracts::record_store::conversation::Launch,
    pub source_revision: StorageRevision,
}

#[cfg(all(unix, feature = "private-conversation"))]
impl ConversationOwner {
    pub(super) fn validate_for(
        &self,
        dir: &Path,
        generation: Uuid,
        incarnation: Option<Uuid>,
        birth: Option<&ConversationBirth>,
    ) -> Result<()> {
        self.launch.validate()?;
        let binding = self.launch.binding;
        let expected = if let Some(birth) = birth {
            ensure!(
                birth.session_id == binding.session_id
                    && self.source_revision == StorageRevision::default(),
                "invalid initial Conversation owner"
            );
            birth.incarnation
        } else {
            Some(binding.incarnation)
        };
        ensure!(
            self.root == super::conversation_migration::managed_root(dir)
                && generation == binding.incarnation
                && incarnation == expected
                && matches!(
                    self.launch.expected_head,
                    proteus_contracts::record_store::conversation::ExpectedHead::SealedBase {}
                )
                && self.launch.mode
                    == proteus_contracts::record_store::conversation::LaunchMode::ContinueExisting
                && self.launch.base_history_revision == self.source_revision.history_revision,
            "invalid published Conversation owner"
        );
        Ok(())
    }
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DeleteReceipt {
    pub generation: Uuid,
    pub session_id: SessionId,
    pub complete: bool,
}
impl<Deletes: Default> Default for Control<Deletes> {
    fn default() -> Self {
        Self {
            generation: Uuid::new_v4(),
            incarnation: None,
            deleted: false,
            deletes: Deletes::default(),
            #[cfg(all(unix, feature = "private-conversation"))]
            conversation: None,
            #[cfg(all(unix, feature = "private-conversation"))]
            conversation_birth: None,
        }
    }
}
fn path(dir: &Path) -> Result<PathBuf> {
    let name = dir
        .file_name()
        .context("session has no basename")?
        .to_string_lossy();
    Ok(dir
        .parent()
        .context("session has no parent")?
        .join(format!(".{name}.storage-control.json")))
}
fn read<Deletes: serde::de::DeserializeOwned>(dir: &Path) -> Result<Option<Control<Deletes>>> {
    let path = path(dir)?;
    match crate::io::bounded_read_with_size_hint(&path, CONTROL_MAX_BYTES, CONTROL_READ_HINT) {
        Ok(bytes) => {
            let control: Control<Deletes> = serde_json::from_slice(&bytes)?;
            #[cfg(all(unix, feature = "private-conversation"))]
            if let Some(owner) = &control.conversation {
                // Deletion retains the same owner through receipt settlement;
                // a later recreation must clear it along with retirement.
                owner.validate_for(
                    dir,
                    control.generation,
                    control.incarnation,
                    control.conversation_birth.as_ref(),
                )?;
            }
            Ok(Some(control))
        }
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
        {
            // A copied session directory may have lost its sibling ledger.
            // Never turn that into permission to fork a new legacy journal.
            #[cfg(all(unix, feature = "private-conversation"))]
            super::conversation_migration::check_missing_control(dir)?;
            #[cfg(not(all(unix, feature = "private-conversation")))]
            ensure!(
                !dir.join(".conversation").try_exists()?,
                "missing storage control for Conversation"
            );
            Ok(None)
        }
        Err(error) => Err(error),
    }
}
pub(super) fn load(dir: &Path) -> Result<Control> {
    Ok(read(dir)?.unwrap_or_default())
}

pub(super) fn load_persisted(dir: &Path) -> Result<Option<Control>> {
    read(dir)
}

#[derive(Default)]
pub(super) struct LocatorState {
    pub deleted: bool,
    pub incarnation: Option<Uuid>,
    #[cfg(all(unix, feature = "private-conversation"))]
    pub conversation: Option<ConversationOwner>,
}

/// A read-only descriptor needs the retirement fence, not the receipts.
pub(super) fn load_locator_state(dir: &Path) -> Result<LocatorState> {
    let Some(control) = read::<crate::io::CheckedMap<Uuid, DeleteReceipt>>(dir)? else {
        // A missing ledger has no active incarnation. Only a full control
        // load needs a new generation for a prospective writer.
        return Ok(LocatorState::default());
    };
    Ok(LocatorState {
        deleted: control.deleted,
        incarnation: locator_incarnation(&control),
        #[cfg(all(unix, feature = "private-conversation"))]
        conversation: control.conversation,
    })
}

pub(super) fn save(dir: &Path, control: &Control) -> Result<()> {
    #[cfg(all(unix, feature = "private-conversation"))]
    if let Some(owner) = &control.conversation {
        owner.validate_for(
            dir,
            control.generation,
            control.incarnation,
            control.conversation_birth.as_ref(),
        )?;
    }
    // A compact receipt with its key and separator uses at most 162 bytes
    // today. This is a hint only: charge the actual bytes, including the
    // optional Conversation owner, against the same limit as before.
    let header = if control.incarnation.is_some() {
        136
    } else {
        128
    };
    let hint = control
        .deletes
        .len()
        .saturating_mul(162)
        .saturating_add(header);
    let mut bytes = Vec::with_capacity(hint.min(CONTROL_MAX_BYTES));
    const TOO_LARGE: &str = "session generation/deletion ledger exceeds maximum";
    let writer = crate::io::limited_writer(&mut bytes, CONTROL_MAX_BYTES, TOO_LARGE);
    if let Err(error) = serde_json::to_writer(writer, control) {
        if !error.is_io() {
            return Err(error.into());
        }
        // Only the byte limit can fail a Vec write. Preserve any later
        // serialization error (e.g. a non-Unicode owner path) ahead of size.
        serde_json::to_writer(std::io::sink(), control)?;
        anyhow::bail!(TOO_LARGE);
    }
    crate::io::atomic_write(&path(dir)?, &bytes)
}

/// A fresh Create after retirement names the next incarnation; stale locators
/// continue to name the old one and cannot materialize another directory.
pub(super) fn locator_incarnation<Deletes>(control: &Control<Deletes>) -> Option<Uuid> {
    if control.deleted {
        Some(control.generation)
    } else {
        control.incarnation
    }
}

#[cfg(test)]
#[test]
fn missing_control_is_unmaterialized_on_read_and_has_a_generation_on_full_load() {
    let dir = tempfile::tempdir().unwrap();
    let session = dir.path().join("0000000001");
    let state = load_locator_state(&session).unwrap();
    assert!(!state.deleted && state.incarnation.is_none());
    let full = load(&session).unwrap();
    assert_eq!(full.generation.get_version_num(), 4);
    assert!(!full.deleted && full.incarnation.is_none() && full.deletes.is_empty());
    assert!(!path(&session).unwrap().exists());
}
