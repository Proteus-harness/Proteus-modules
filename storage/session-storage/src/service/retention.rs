//! Positive, read-only attachment inventory. Every outcome retains all files.
//! Session journals, codec chunks and metadata remain protected as whole trees.
use super::*;
use proteus_contracts::contracts::{
    AttachmentOwner, AttachmentRetention, AttachmentRoot as Root, MAX_RETENTION_IMAGES,
    RetainedAttachment, RetentionHold,
};
use proteus_contracts::model_standard::CanonicalMessage;
use proteus_contracts::storage::journal::JournalEntry;
use record_store::{ExistingSlotLock, ownership_path, regular_unique};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Read,
};

mod generations;

const SCAN_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Default)]
struct Evidence {
    roots: BTreeSet<Root>,
    bytes: Option<u64>,
    current_copy: bool,
    donor: bool,
    // Per-scan ordinal, not a persisted generation. Verify each directory
    // before visiting the next, so another copy cannot fill a missing one.
    last_generation: Option<u8>,
}

#[derive(Default)]
struct Inventory {
    images: BTreeMap<String, Evidence>,
    open_turns: u64,
}

// Active and retired generations must inspect the same canonical image
// parts without loading plain text or pinning decoded paged bodies.
fn visit_image_references(
    messages: &[CanonicalMessage],
    cancelled: &dyn Fn() -> bool,
    mut visit: impl FnMut(&proteus_contracts::domain::ImageRef) -> Result<()>,
) -> Result<()> {
    const CHECK_EVERY: usize = 128;
    for (row, message) in messages.iter().enumerate() {
        if row % CHECK_EVERY == 0 {
            catalog::check_cancelled(cancelled)?;
        }
        if message.parts.stored_plain_body_bytes().is_some() {
            continue;
        }
        message.parts.with_parts(|parts| -> Result<()> {
            // One large journal record may own a single very wide
            // message. Its part scan needs its own cancellation fence.
            for (index, part) in parts.iter().enumerate() {
                if index != 0 && index % CHECK_EVERY == 0 {
                    catalog::check_cancelled(cancelled)?;
                }
                if let proteus_contracts::model_standard::ContentPart::Image { image } =
                    &part.payload
                {
                    visit(image)?;
                }
            }
            Ok(())
        })?;
    }
    Ok(())
}

impl Inventory {
    fn image(&mut self, id: &str) -> Result<&mut Evidence> {
        ensure!(
            crate::io::is_lower_sha256(id),
            "invalid attachment identity"
        );
        ensure!(
            self.images.len() < MAX_RETENTION_IMAGES || self.images.contains_key(id),
            "attachment inventory exceeds budget"
        );
        Ok(self.images.entry(id.to_owned()).or_default())
    }

    fn messages(
        &mut self,
        messages: &[CanonicalMessage],
        root: Root,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<()> {
        visit_image_references(messages, cancelled, |image| {
            self.image(&image.id)?.roots.insert(root);
            Ok(())
        })
    }

    fn record(&mut self, entry: &JournalEntry, cancelled: &dyn Fn() -> bool) -> Result<()> {
        // The same replay validates unique turn IDs and matches settlements.
        // Workflow interruption markers alone cover already-canceled turns,
        // and cannot identify an opening whose process died before settlement.
        match entry {
            JournalEntry::TurnOpened(_) => self.open_turns += 1,
            JournalEntry::TurnSettled(_) => {
                self.open_turns = self
                    .open_turns
                    .checked_sub(1)
                    .context("unmatched settlement")?;
            }
            _ => {}
        }
        attachments::visit_messages(entry, |root, messages| {
            self.messages(messages, root, cancelled)
        })
    }

    fn directory(
        &mut self,
        root: &Path,
        generation: Option<u8>,
        active: bool,
        remaining: &mut u64,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<()> {
        let path = root.join("images");
        match std::fs::symlink_metadata(&path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            result => ensure!(
                result?.is_dir() && path.canonicalize()? == path,
                "invalid attachment directory"
            ),
        }
        for entry in std::fs::read_dir(&path)? {
            catalog::check_cancelled(cancelled)?;
            let entry = entry?;
            let name = entry.file_name();
            let id = name.to_str().context("invalid attachment name")?;
            let evidence = self.image(id)?;
            let file = entry.path();
            let metadata = std::fs::symlink_metadata(&file)?;
            ensure!(
                regular_unique(&metadata) && metadata.len() <= SESSION_STORAGE_MAX_BLOB_BYTES,
                "invalid attachment file"
            );
            *remaining = remaining
                .checked_sub(metadata.len())
                .context("attachment scan exceeds budget")?;
            let input = std::fs::File::open(&file)?;
            record_store::check_same_lock(&file, &input)?;
            let mut hash = crate::io::Sha256Writer::new();
            let read = std::io::copy(&mut (&input).take(metadata.len() + 1), &mut hash)?;
            record_store::check_same_lock(&file, &input)?;
            ensure!(
                read == metadata.len() && crate::io::digest_matches(hash.finish(), id),
                "attachment content changed"
            );
            ensure!(
                evidence.bytes.is_none_or(|size| size == metadata.len()),
                "attachment length changed"
            );
            evidence.bytes = Some(metadata.len());
            evidence.donor |= generation.is_none();
            evidence.last_generation = generation;
            if active {
                evidence.current_copy = true;
            } else {
                evidence.roots.insert(Root::ArchivedCopy);
            }
        }
        Ok(())
    }

    fn retained(self) -> Result<Vec<RetainedAttachment>> {
        self.images
            .into_iter()
            .map(|(sha256, mut entry)| {
                let bytes = entry.bytes.context("attachment is missing")?;
                if entry.roots.is_empty() {
                    entry.roots.insert(Root::Unattributed);
                }
                ensure!(
                    entry.current_copy || entry.roots.iter().all(|r| *r == Root::ArchivedCopy),
                    "current owner is missing a referenced attachment"
                );
                Ok(RetainedAttachment {
                    image: StorageBlobRef { sha256, bytes },
                    roots: entry.roots.into_iter().collect(),
                })
            })
            .collect()
    }
}

impl StorageService {
    pub(super) fn inspect_attachment_retention(
        &self,
        session: SessionLocator,
        cancelled: &dyn Fn() -> bool,
    ) -> AttachmentRetention {
        let hold = |reason| AttachmentRetention::RetainAll { reason };
        // A second full replay can wait for another explicit inspection. It
        // must not queue behind, or take resources from, foreground traffic.
        let Ok(_inspection) = self.retention_scan.try_lock() else {
            return hold(RetentionHold::Unavailable);
        };
        let Ok(state) = self.state.try_lock() else {
            return hold(RetentionHold::Unavailable);
        };
        let active = state.writers.contains_key(&session)
            || state.preparing_writer.as_ref() == Some(&session)
            || state
                .snapshots
                .values()
                .any(|snapshot| snapshot.identity.session == session);
        drop(state);
        if active {
            return hold(RetentionHold::Active);
        }
        match inspect(self.kind, session, cancelled) {
            Ok(report) => report,
            Err(error)
                if matches!(
                    error.downcast_ref::<std::fs::TryLockError>(),
                    Some(std::fs::TryLockError::WouldBlock)
                ) =>
            {
                hold(RetentionHold::Active)
            }
            Err(_) => hold(RetentionHold::Unverified),
        }
    }
}

fn inspect(
    kind: BackendKind,
    session: SessionLocator,
    cancelled: &dyn Fn() -> bool,
) -> Result<AttachmentRetention> {
    catalog::check_cancelled(cancelled)?;
    let dir = checked_path(&session)?;
    let guard = ExistingSlotLock::take(&dir, false)?;
    let (checked, owner_root) = checked_storage_paths(&session)?;
    ensure!(checked == dir && dir.is_dir(), "attachment owner changed");
    let descriptor = descriptor::open(kind, &dir)?;
    ensure!(descriptor.session == session, "session identity changed");
    let journal = descriptor
        .record_location
        .context("missing session journal")?;
    ensure!(
        regular_unique(&std::fs::symlink_metadata(&journal)?),
        "invalid session journal"
    );
    let control = control::load_persisted(&dir)?.context("missing session owner")?;
    ensure!(!control.is_retired_or_deleting(), "retired session");
    let id = session.session_id;
    let generations = generations::acquire(&dir, id, owner_root.as_deref(), cancelled)?;
    let (fold, mut inventory) = if owner_root.is_some() {
        #[cfg(all(unix, feature = "private-conversation"))]
        {
            let owner = control.conversation.context("missing Conversation owner")?;
            ensure!(
                Some(&owner.root) == owner_root.as_ref(),
                "attachment owner changed"
            );
            let mut images = Inventory::default();
            let fold = conversation::replay_fold(&owner, id, cancelled, |fold, record| {
                images.record(&record.entry, cancelled)?;
                fold.apply_validated_owned(id, record)
            })?;
            (fold, images)
        }
        #[cfg(not(all(unix, feature = "private-conversation")))]
        bail!("unsupported Conversation owner")
    } else {
        let (_, evidence) = kind.replay_projected::<(Fold, Inventory), false>(
            &dir,
            id,
            None,
            |_| Default::default(),
            |(fold, images), record, _, _| {
                catalog::check_cancelled(cancelled)?;
                images.record(&record.entry, cancelled)?;
                fold.apply_validated_owned(id, record)
            },
        )?;
        evidence
    };
    if inventory.open_turns != 0 {
        return Ok(AttachmentRetention::RetainAll {
            reason: RetentionHold::Active,
        });
    }
    inventory.messages(fold.validation.history(), Root::CurrentHistory, cancelled)?;
    let revision = fold.revision();
    drop(fold);
    crate::metadata::visit_blob_receipts(&dir, cancelled, |blob| {
        catalog::check_cancelled(cancelled)?;
        let item = inventory.image(&blob.sha256)?;
        ensure!(
            item.bytes.is_none_or(|n| n == blob.bytes),
            "conflicting upload receipts"
        );
        item.bytes = Some(blob.bytes);
        item.roots.insert(Root::UploadReceipt);
        Ok(())
    })?;
    let mut budget = SCAN_BYTES;
    inventory.directory(&dir, None, owner_root.is_none(), &mut budget, cancelled)?;
    for (index, generation) in generations.iter().enumerate() {
        let index = u8::try_from(index)?;
        let root = &generation.root;
        let active = owner_root.as_ref() == Some(root);
        inventory.directory(root, Some(index), active, &mut budget, cancelled)?;
        generation.verify(id, revision, active, &inventory, index, cancelled)?;
    }
    for generation in &generations {
        generation.recheck()?;
    }
    catalog::check_cancelled(cancelled)?;
    guard.check_named(&ownership_path(&dir)?)?;
    ensure!(
        checked_storage_paths(&session)? == (dir, owner_root.clone()),
        "attachment owner changed"
    );
    let report = AttachmentRetention::Inspected {
        session: session.clone(),
        revision,
        owner: if owner_root.is_some() {
            AttachmentOwner::Conversation
        } else {
            AttachmentOwner::Session
        },
        images: inventory.retained()?,
    };
    report.validate_for(&session)?;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proteus_contracts::{
        domain::{ImageRef, new_exchange_id},
        model_standard::{
            CanonicalModelResponse, ContentPart, FinishReason, MessageRole, ModelFailure,
        },
        storage::journal::{ModelMessageRecorded, ModelResponseOutcome, ModelResponseRecorded},
    };

    #[test]
    fn retention_includes_model_messages_and_completed_failure_parts() {
        let image = ImageRef {
            id: "a".repeat(64),
            path: "ignored".into(),
            name: "fixture".into(),
            mime_type: "image/png".into(),
        };
        let message = CanonicalMessage::new(
            MessageRole::Assistant,
            vec![ContentPart::Image {
                image: image.clone(),
            }],
        );
        let exchange_id = new_exchange_id();
        let mut inventory = Inventory::default();
        inventory
            .record(
                &JournalEntry::ModelMessageRecorded(ModelMessageRecorded {
                    exchange_id,
                    message: message.clone(),
                }),
                &|| false,
            )
            .unwrap();
        assert_eq!(
            inventory.images[&image.id].roots,
            BTreeSet::from([Root::ModelMessage])
        );
        for outcome in [
            ModelResponseOutcome::Response {
                response: CanonicalModelResponse::new(message.clone(), vec![], FinishReason::Stop),
            },
            ModelResponseOutcome::Error {
                failure: ModelFailure::other("interrupted").with_completed_messages(vec![message]),
            },
        ] {
            let mut inventory = Inventory::default();
            inventory
                .record(
                    &JournalEntry::ModelResponseRecorded(ModelResponseRecorded {
                        exchange_id,
                        outcome,
                    }),
                    &|| false,
                )
                .unwrap();
            assert_eq!(
                inventory.images[&image.id].roots,
                BTreeSet::from([Root::ModelResponse])
            );
        }
    }

    #[test]
    fn retention_polls_stop_inside_a_wide_message() {
        let make_image = |index| ContentPart::Image {
            image: ImageRef {
                id: format!("{index:064x}"),
                path: "ignored".into(),
                name: "fixture".into(),
                mime_type: "image/png".into(),
            },
        };
        let message =
            CanonicalMessage::new(MessageRole::Assistant, (0..512).map(make_image).collect());
        let checks = std::cell::Cell::new(0);
        let mut inventory = Inventory::default();
        let error = inventory
            .messages(&[message], Root::CurrentHistory, &|| {
                checks.set(checks.get() + 1);
                checks.get() == 2
            })
            .unwrap_err();
        assert_eq!(error.to_string(), "storage catalog scan canceled");
        assert_eq!(inventory.images.len(), 128);
    }

    #[test]
    fn retention_bounds_work_by_bytes_and_distinct_hashes() {
        let mut inventory = Inventory::default();
        for index in 0..MAX_RETENTION_IMAGES {
            inventory.image(&format!("{index:064x}")).unwrap();
        }
        assert!(inventory.image(&"f".repeat(64)).is_err());
        assert!(inventory.image(&"0".repeat(64)).is_ok());
        let dir = tempfile::tempdir().unwrap();
        let images = dir.path().join("images");
        std::fs::create_dir(&images).unwrap();
        let bytes = b"over budget";
        let path = images.join(crate::io::sha256_hex(bytes));
        std::fs::write(&path, bytes).unwrap();
        let mut remaining = 1;
        assert!(
            Inventory::default()
                .directory(dir.path(), None, true, &mut remaining, &|| false)
                .is_err()
        );
        assert_eq!(std::fs::read(path).unwrap(), bytes);
    }
}

#[cfg(test)]
#[test]
fn attachment_inspection_does_not_queue_behind_foreground_state() {
    use crate::tests::Fixture;
    use std::sync::mpsc;
    use std::time::Duration;

    let fixture = Fixture::new(BackendKind::Jsonl);
    let service = &fixture.service;
    let locator = fixture.descriptor.session.clone();
    let report = std::thread::scope(|scope| {
        let held = service.state.lock().unwrap();
        let (send, receive) = mpsc::channel();
        let locator = locator.clone();
        scope.spawn(move || {
            let _ = send.send(service.inspect_attachment_retention(locator, &|| false));
        });
        let result = receive.recv_timeout(Duration::from_secs(1));
        drop(held);
        result.expect("advisory retention inspection waited for foreground storage")
    });
    assert_eq!(
        report,
        AttachmentRetention::RetainAll {
            reason: RetentionHold::Unavailable
        }
    );
    assert_eq!(
        service.inspect_attachment_retention(locator, &|| false),
        AttachmentRetention::RetainAll {
            reason: RetentionHold::Active
        }
    );
}
