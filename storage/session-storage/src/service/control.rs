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
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}
pub(super) fn load(dir: &Path) -> Result<Control> {
    Ok(read(dir)?.unwrap_or_default())
}

#[derive(Default)]
pub(super) struct LocatorState {
    pub deleted: bool,
    pub incarnation: Option<Uuid>,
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
    })
}

pub(super) fn save(dir: &Path, control: &Control) -> Result<()> {
    let bytes = serde_json::to_vec(control)?;
    ensure!(
        bytes.len() <= CONTROL_MAX_BYTES,
        "session generation/deletion ledger exceeds maximum"
    );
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
