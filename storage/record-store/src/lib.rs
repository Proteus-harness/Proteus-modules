//! Shared filesystem mechanics for legacy journal and host-owned record slots.
use std::{fs::File, path::Path};

use anyhow::{Context, Result};

#[cfg(any(feature = "jsonl-frame-io", feature = "sealed-jsonl"))]
mod bounded_jsonl;
#[cfg(any(feature = "object-io", feature = "sealed-jsonl"))]
mod digest_hex;
#[cfg(feature = "jsonl-frame-io")]
pub mod jsonl_frames;
mod lease;
#[cfg(feature = "object-io")]
pub mod object_io;
#[cfg(feature = "sealed-jsonl")]
pub mod sealed_jsonl;
#[cfg(all(unix, feature = "object-io", feature = "sqlite-row-io"))]
#[doc(hidden)]
pub mod sqlite_conversation;
#[cfg(feature = "sqlite-row-io")]
pub mod sqlite_rows;
#[cfg(all(unix, feature = "object-io", feature = "sqlite-row-io"))]
#[doc(hidden)]
pub mod sqlite_stage;
#[cfg(feature = "sealed-jsonl")]
pub use lease::{ExistingSlotLock, check_same_lock, regular_unique};
pub use lease::{SlotWriterLease, ownership_path};

#[cfg(all(test, unix, feature = "object-io", feature = "sqlite-row-io"))]
fn private_test_dir() -> tempfile::TempDir {
    use std::os::unix::fs::PermissionsExt;
    tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap()
}

pub fn sync_directory(path: &Path) -> Result<()> {
    File::open(path)?
        .sync_all()
        .with_context(|| format!("sync directory {}", path.display()))
}

#[cfg(any(
    feature = "sealed-jsonl",
    all(unix, feature = "object-io", feature = "sqlite-row-io")
))]
fn reserve_private_file(path: &Path, read: bool) -> std::io::Result<File> {
    let mut options = File::options();
    options.read(read).write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
}

/// Persist each newly created directory entry before its children are committed.
pub fn create_dir_all_durable(path: &Path) -> Result<()> {
    let mut missing = Vec::new();
    let mut current = path;
    while !current.try_exists()? {
        missing.push(current.to_path_buf());
        current = current
            .parent()
            .context("directory has no existing ancestor")?;
    }
    for dir in missing.iter().rev() {
        match std::fs::create_dir(dir) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
        sync_directory(dir.parent().context("created directory has no parent")?)?;
    }
    Ok(())
}
