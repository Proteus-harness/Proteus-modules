//! A second activation archives the previous Conversation alongside the
//! managed root. Keep its media and reject partially staged or unknown owners.
use super::*;
#[cfg(all(unix, feature = "private-conversation"))]
use proteus_contracts::record_store::conversation::Launch;

pub(super) struct Generation {
    pub root: PathBuf,
    lock_path: PathBuf,
    guard: ExistingSlotLock,
}

impl Generation {
    pub fn recheck(&self) -> Result<()> {
        self.guard.check_named(&self.lock_path)
    }

    // The global report merges identical hashes, but one generation's file
    // cannot stand in for a missing copy in another generation.
    pub fn verify(
        &self,
        id: SessionId,
        current: StorageRevision,
        active: bool,
        inventory: &Inventory,
        index: u8,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<()> {
        #[cfg(not(all(unix, feature = "private-conversation")))]
        {
            let _ = (id, current, active, inventory, index, cancelled);
            bail!("unsupported Conversation generation")
        }
        #[cfg(all(unix, feature = "private-conversation"))]
        {
            let dir = self.root.parent().context("missing session directory")?;
            let artifact = prepared::load_prepared(&self.root)?;
            let launch = &artifact.prepared.launch;
            let slot = generation_slot(&self.root, launch)?;
            self.guard.check_named(&ownership_path(&slot)?)?;
            ensure!(
                artifact.root == self.root && launch.binding.session_id == id,
                "Conversation generation changed"
            );
            // The scan checked the length of every copy against this
            // one entry. Require both physical locations for this generation.
            let images = &inventory.images;
            let paired = |hash: &str| {
                let e = images.get(hash)?;
                e.bytes
                    .filter(|_| e.donor && e.last_generation == Some(index))
            };
            const CHECK_EVERY: usize = 128;
            for (position, image) in artifact.source_images(dir)?.iter().enumerate() {
                if position % CHECK_EVERY == 0 {
                    catalog::check_cancelled(cancelled)?;
                }
                ensure!(
                    paired(&image.sha256) == Some(image.bytes),
                    "missing original Conversation attachment"
                );
            }
            if active {
                // Handback also needs every donor file, even a hash with no
                // typed reference. The active journal was already replayed.
                for (position, evidence) in images.values().enumerate() {
                    if position % CHECK_EVERY == 0 {
                        catalog::check_cancelled(cancelled)?;
                    }
                    ensure!(
                        !evidence.donor || evidence.last_generation == Some(index),
                        "legacy attachment inventory diverged"
                    );
                }
                return Ok(());
            }
            let expected = artifact.retired_revision()?;
            let owner = control::ConversationOwner {
                root: self.root.clone(),
                launch: artifact.prepared.launch,
                source_revision: artifact.prepared.source_revision,
            };
            // The manifest stops at activation. Authenticate the archived tail
            // and check each later typed reference against its own directory.
            let fold = conversation::replay_fold(&owner, id, cancelled, |fold, record| {
                attachments::visit_messages(&record.entry, |_, messages| {
                    visit_image_references(messages, cancelled, |image| {
                        ensure!(
                            paired(&image.id).is_some(),
                            "missing retired Conversation attachment"
                        );
                        Ok(())
                    })
                })?;
                fold.apply_validated_owned(id, record)
            })?;
            ensure!(
                fold.revision() == expected
                    && expected.session_seq <= current.session_seq
                    && expected.history_revision <= current.history_revision,
                "retired Conversation revision differs"
            );
            Ok(())
        }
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
fn generation_slot(root: &Path, launch: &Launch) -> Result<PathBuf> {
    let mut slot =
        record_store::sqlite_conversation::canonical_path(root, &prepared::carrier(launch))?;
    ensure!(slot.pop(), "invalid Conversation slot");
    Ok(slot)
}

#[cfg(all(unix, feature = "private-conversation"))]
fn open(root: PathBuf, id: SessionId) -> Result<Generation> {
    ensure!(
        std::fs::symlink_metadata(&root)?.is_dir() && root.canonicalize()? == root,
        "invalid Conversation directory"
    );
    let artifact = prepared::load_prepared(&root)?;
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
    let slot = generation_slot(&root, launch)?;
    let guard = ExistingSlotLock::take(&slot, false)?;
    Ok(Generation {
        root,
        lock_path: ownership_path(&slot)?,
        guard,
    })
}

#[cfg(not(all(unix, feature = "private-conversation")))]
fn open(_: PathBuf, _: SessionId) -> Result<Generation> {
    bail!("unsupported Conversation generation")
}
