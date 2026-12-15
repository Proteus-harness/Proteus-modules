use std::{
    fs::{self, File, OpenOptions, TryLockError},
    io::Write,
    path::Path,
};

use anyhow::{Context, Result, bail};

/// The inode is outside the removable slot directory and is never unlinked.
pub fn ownership_path(slot_dir: &Path) -> Result<std::path::PathBuf> {
    let parent = slot_dir
        .parent()
        .context("session writer slot has no parent")?;
    let parent = fs::canonicalize(parent).with_context(|| {
        format!(
            "failed to resolve session writer parent {}",
            parent.display()
        )
    })?;
    let name = slot_dir
        .file_name()
        .context("session writer slot has no basename")?;
    let mut lock_name = std::ffi::OsString::from(".");
    lock_name.push(name);
    lock_name.push(".write.lock");
    Ok(parent.join(lock_name))
}

#[derive(Debug)]
struct LockedSlotFile {
    file: File,
    owner_pid: u32,
}

impl LockedSlotFile {
    fn try_exclusive(file: File) -> std::result::Result<Self, TryLockError> {
        file.try_lock()?;
        Ok(Self {
            file,
            owner_pid: std::process::id(),
        })
    }

    #[cfg(feature = "sealed-jsonl")]
    fn try_shared(file: File) -> std::result::Result<Self, TryLockError> {
        file.try_lock_shared()?;
        Ok(Self {
            file,
            owner_pid: std::process::id(),
        })
    }
}

impl Drop for LockedSlotFile {
    fn drop(&mut self) {
        // A forked child must only close its inherited descriptor, not unlock
        // the still-live parent's shared open-file-description lease.
        if self.owner_pid == std::process::id() {
            // Close alone can leave a lock held by a transient fork/dup copy.
            // Explicitly end this owner's lease before retirement is signaled;
            // File drop still closes the descriptor if unlock reports an error.
            let _ = self.file.unlock();
        }
    }
}

#[derive(Debug)]
pub struct SlotWriterLease {
    _lock: LockedSlotFile,
}

impl SlotWriterLease {
    pub fn acquire_slot(slot_dir: &Path) -> Result<Self> {
        let path = ownership_path(slot_dir)?;
        reject_symlink(&path)?;
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&path)
            .with_context(|| format!("failed to open session writer lock {}", path.display()))?;
        let ownership = match LockedSlotFile::try_exclusive(file) {
            Ok(ownership) => ownership,
            Err(TryLockError::WouldBlock) => {
                let owner = active_owner_description(&path);
                bail!(
                    "session already has an active writer in another process{owner}; lock: {}",
                    path.display()
                );
            }
            Err(TryLockError::Error(error)) => {
                return Err(error).with_context(|| {
                    format!("failed to acquire session writer lock {}", path.display())
                });
            }
        };

        // Ownership is already guarded so diagnostics cannot leak the lease.
        let mut file = &ownership.file;
        file.set_len(0)
            .with_context(|| format!("failed to reset session writer lock {}", path.display()))?;
        writeln!(file, "pid={}", ownership.owner_pid)
            .with_context(|| format!("failed to identify session writer in {}", path.display()))?;
        // Contending writers read this PID while the kernel lock is held.
        // The next owner replaces it before using the slot.
        Ok(Self { _lock: ownership })
    }
}

fn reject_symlink(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            bail!(
                "session writer lock must not be a symlink: {}",
                path.display()
            )
        }
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => {
            Err(error).with_context(|| format!("failed to inspect writer lock {}", path.display()))
        }
    }
}

fn active_owner_description(path: &Path) -> String {
    fs::read_to_string(path)
        .ok()
        .and_then(|owner| {
            let owner = owner.trim();
            (!owner.is_empty()).then(|| format!(" ({owner})"))
        })
        .unwrap_or_default()
}

#[cfg(any(feature = "sealed-jsonl", all(unix, feature = "object-io")))]
pub fn regular_unique(metadata: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        metadata.is_file() && metadata.nlink() == 1
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        false
    }
}

#[cfg(any(feature = "sealed-jsonl", all(unix, feature = "object-io")))]
pub(super) fn check_same_inode(named: &fs::Metadata, opened: &fs::Metadata) -> Result<()> {
    anyhow::ensure!(
        regular_unique(named) && regular_unique(opened),
        "invalid RecordStore lock"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        anyhow::ensure!(
            (named.dev(), named.ino()) == (opened.dev(), opened.ino()),
            "RecordStore lock moved"
        );
    }
    Ok(())
}

#[cfg(feature = "sealed-jsonl")]
pub use existing::{ExistingSlotLock, check_same_lock};

#[cfg(feature = "sealed-jsonl")]
mod existing {
    use super::{File, LockedSlotFile, Path, Result, fs, ownership_path, regular_unique};
    use anyhow::ensure;

    /// Lock an existing inode without creating it or rewriting its diagnostic PID.
    pub struct ExistingSlotLock(LockedSlotFile);

    pub fn check_same_lock(path: &Path, file: &File) -> Result<()> {
        super::check_same_inode(&fs::symlink_metadata(path)?, &file.metadata()?)
    }

    impl ExistingSlotLock {
        pub fn take(slot: &Path, exclusive: bool) -> Result<Self> {
            let path = ownership_path(slot)?;
            ensure!(
                regular_unique(&fs::symlink_metadata(&path)?),
                "invalid RecordStore lock"
            );
            let file = fs::OpenOptions::new()
                .read(true)
                .write(exclusive)
                .open(&path)?;
            check_same_lock(&path, &file)?;
            let lock = Self(if exclusive {
                LockedSlotFile::try_exclusive(file)?
            } else {
                LockedSlotFile::try_shared(file)?
            });
            lock.check_named(&path)?;
            Ok(lock)
        }

        pub fn check_named(&self, path: &Path) -> Result<()> {
            check_same_lock(path, &self.0.file)
        }
    }
}
