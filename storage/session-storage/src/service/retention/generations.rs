//! A second activation archives the previous Conversation alongside the
//! managed root. Keep its media and reject partially staged or unknown owners.
use super::*;

pub(super) struct Generation {
    pub root: PathBuf,
    lock_path: PathBuf,
    guard: ExistingSlotLock,
}

impl Generation {
    pub fn recheck(&self) -> Result<()> {
        self.guard.check_named(&self.lock_path)
    }
}

pub(super) fn acquire(
    dir: &Path,
    id: SessionId,
    active: Option<&Path>,
    cancelled: &dyn Fn() -> bool,
) -> Result<Vec<Generation>> {
    let mut roots = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        catalog::check_cancelled(cancelled)?;
        let entry = entry?;
        if !entry
            .file_name()
            .as_encoded_bytes()
            .starts_with(b".conversation")
        {
            continue;
        }
        ensure!(roots.len() < 16, "too many Conversation generations");
        roots.push(open(entry.path(), id)?);
    }
    ensure!(
        active.is_none_or(|root| roots.iter().any(|generation| generation.root == root)),
        "active Conversation generation is missing"
    );
    Ok(roots)
}

#[cfg(all(unix, feature = "private-conversation"))]
fn open(root: PathBuf, id: SessionId) -> Result<Generation> {
    ensure!(
        std::fs::symlink_metadata(&root)?.is_dir() && root.canonicalize()? == root,
        "invalid Conversation directory"
    );
    let artifact = conversation_migration::load_prepared(&root)?;
    let launch = &artifact.prepared.launch;
    ensure!(
        launch.binding.session_id == id,
        "different Conversation session"
    );
    let name = root
        .file_name()
        .and_then(|name| name.to_str())
        .context("invalid generation name")?;
    ensure!(
        name == ".conversation"
            || name == format!(".conversation-retired-{}", launch.binding.incarnation),
        "unrecognized Conversation generation"
    );
    let journal = record_store::sqlite_conversation::canonical_path(
        &root,
        &conversation_migration::carrier(launch),
    )?;
    let slot = journal.parent().context("invalid Conversation slot")?;
    let guard = ExistingSlotLock::take(slot, false)?;
    Ok(Generation {
        root,
        lock_path: ownership_path(slot)?,
        guard,
    })
}

#[cfg(not(all(unix, feature = "private-conversation")))]
fn open(_: PathBuf, _: SessionId) -> Result<Generation> {
    bail!("unsupported Conversation generation")
}
