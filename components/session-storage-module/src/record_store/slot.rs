//! The existing private namespace and its launcher-owned location.
use std::{
    fs,
    path::{Path, PathBuf},
};

use ::record_store::{create_dir_all_durable, sync_directory};
use anyhow::{Result, ensure};
use uuid::Uuid;

pub(super) struct LogSlot {
    root: PathBuf,
    namespace: PathBuf,
    owner: PathBuf,
    slot: PathBuf,
}

impl LogSlot {
    pub(super) fn new(root: &Path, scope: Uuid, log_id: Uuid) -> Self {
        let namespace = root.join("record-store-v1");
        let owner = namespace.join(scope.to_string());
        let slot = owner.join(log_id.to_string());
        Self {
            root: root.to_owned(),
            namespace,
            owner,
            slot,
        }
    }

    pub(super) fn path(&self) -> &Path {
        &self.slot
    }

    pub(super) fn prepare_create(&self) -> Result<()> {
        self.check_parents(true)?;
        create_dir_all_durable(&self.owner)?;
        self.check_parents(false)
    }

    /// The caller holds the slot's exclusive writer lease.
    pub(super) fn reserve_new(&self) -> Result<()> {
        // A partial creation already owns this name, even if the slot is empty.
        fs::create_dir(&self.slot)?;
        sync_directory(&self.owner)
    }

    pub(super) fn check_root(root: &Path) -> Result<()> {
        ensure!(
            root.is_absolute() && root == root.canonicalize()?,
            "RecordStore root must be canonical"
        );
        let metadata = fs::symlink_metadata(root)?;
        #[cfg(unix)]
        let private = {
            use std::os::unix::fs::PermissionsExt;
            metadata.permissions().mode() & 0o077 == 0
        };
        // Reject until there is equivalent non-Unix ACL admission.
        #[cfg(not(unix))]
        let private = false;
        ensure!(
            metadata.is_dir() && private,
            "RecordStore root must be private"
        );
        Ok(())
    }

    pub(super) fn check_parents(&self, creating: bool) -> Result<()> {
        Self::check_root(&self.root)?;
        check_directory(&self.namespace, creating)?;
        check_directory(&self.owner, creating)
    }
}

pub(super) fn check_directory(path: &Path, creating: bool) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) => ensure!(meta.is_dir(), "invalid RecordStore directory"),
        Err(e) if creating && e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    Ok(())
}
