//! Prepare a conversation successor under the same slot lease as the donor.
//! Preparation creates an inert, independently verifiable copy. Owner
//! publication must still recheck the donor and its generation under lease.

use super::{
    BackendKind, Context, Fold, Path, Result, SessionId, SessionWriteOwnership, StorageBlobRef,
    StorageRevision, StorageSessionDescriptor, Uuid,
    attachments::check_images,
    control::{self, Control, ConversationOwner},
    ensure,
    prepared::{
        LegacySource, PREPARED_RECEIPT, SOURCE_SCHEMA, carrier, exists, load_prepared,
        managed_root, source_metadata_sha256,
    },
    receiver::{inspect_images, verify_contents, write_receiver},
};
#[cfg(test)]
use super::{PathBuf, SESSION_STORAGE_MAX_BLOB_BYTES};
use crate::{
    backend::{JSONL_JOURNAL_FILE, SQLITE_JOURNAL_FILE},
    io::{atomic_write, sync_directory},
};
use proteus_contracts::record_store::conversation::Sha256;
use record_store::sqlite_conversation::{
    Boundary, ExpectedTip, reserve_canonical_genesis, verify_quiescent,
};
use std::fs::{self, File};

mod rollback;
pub use super::prepared::PreparedConversation;
pub use rollback::rollback_conversation;

pub fn prepare(
    source: &Path,
    expected_id: SessionId,
    destination: &Path,
) -> Result<PreparedConversation> {
    let source = source.canonicalize().context("resolve legacy session")?;
    ensure!(source.is_dir(), "legacy session must be a directory");
    let destination = std::path::absolute(destination)?;
    let parent = destination
        .parent()
        .context("staging directory needs a parent")?
        .canonicalize()?;
    let destination = parent.join(
        destination
            .file_name()
            .context("staging directory needs a name")?,
    );
    ensure!(
        !destination.starts_with(&source) || destination == managed_root(&source),
        "staging inside the legacy session must use its managed Conversation root"
    );

    let _ownership = SessionWriteOwnership::acquire_slot(&source)?;
    ensure!(
        crate::identity::resolve_session_identity(&source)?.session_id == expected_id,
        "legacy session UUID differs"
    );
    let control = control::load_persisted(&source)?;
    prepare_locked(&source, expected_id, &destination, control.as_ref())
}

fn prepare_locked(
    source: &Path,
    expected_id: SessionId,
    destination: &Path,
    control: Option<&Control>,
) -> Result<PreparedConversation> {
    check_legacy_control(control)?;
    let (backend, descriptor) = legacy_descriptor(source, expected_id)?;
    let snapshot = backend.backend().snapshot(source, expected_id)?;
    if exists(destination)? {
        // Older builds assembled the managed receiver in place. Only a
        // confirmed legacy owner may set aside such an unfinished directory.
        ensure!(
            destination == managed_root(source)
                && fs::symlink_metadata(destination)?.is_dir()
                && !exists(&destination.join(PREPARED_RECEIPT))?,
            "conversation staging directory is already occupied"
        );
        let saved = source.join(format!(".conversation-incomplete-{}", Uuid::new_v4()));
        fs::rename(destination, saved)?;
        sync_directory(source)?;
    }
    let manifest = LegacySource {
        schema_version: SOURCE_SCHEMA,
        session_id: expected_id,
        parent_session_id: descriptor.parent_session_id,
        workspace: descriptor.workspace_path,
        session_dir: source.to_owned(),
        incarnation: control.and_then(control::locator_incarnation),
        generation: control.map(|control| control.generation),
        metadata_sha256: Some(source_metadata_sha256(source)?),
        backend,
        extent: snapshot.extent(),
        fingerprint: Sha256::new(snapshot.fingerprint().to_owned())?,
        images: Vec::new(),
    };
    write_receiver(destination, manifest, snapshot)
}

fn legacy_descriptor(
    source: &Path,
    expected_id: SessionId,
) -> Result<(BackendKind, StorageSessionDescriptor)> {
    let backend = match (
        source.join(JSONL_JOURNAL_FILE).try_exists()?,
        source.join(SQLITE_JOURNAL_FILE).try_exists()?,
    ) {
        (true, false) => BackendKind::Jsonl,
        (false, true) => BackendKind::Sqlite,
        _ => anyhow::bail!("expected one canonical journal in the legacy session"),
    };
    let descriptor = super::descriptor::open(backend, source)?;
    ensure!(
        descriptor.session.session_id == expected_id,
        "legacy session UUID differs"
    );
    Ok((backend, descriptor))
}

fn check_legacy_control(control: Option<&Control>) -> Result<()> {
    if let Some(control) = control {
        ensure!(
            !control.is_retired_or_deleting(),
            "legacy session is being deleted or retired"
        );
        ensure!(
            control.conversation.is_none(),
            "legacy session already transferred to Conversation"
        );
        ensure!(
            control.conversation_birth.is_none(),
            "Conversation creation is in progress"
        );
    }
    Ok(())
}

/// Check the sealed prefix and the independently opened receiver before
/// publishing ownership. Reading the staged data never consults the donor.
pub fn verify_prepared(destination: &Path) -> Result<PreparedConversation> {
    let artifact = load_prepared(destination)?;
    verify_contents(&artifact)?;
    let launch = &artifact.prepared.launch;
    verify_quiescent(
        &artifact.root,
        &carrier(launch),
        ExpectedTip {
            boundary: Boundary {
                sequence: 0,
                history_revision: launch.base_history_revision,
            },
            terminal: None,
        },
    )?;
    Ok(artifact.prepared)
}

/// Transfer one managed receiver to the normal slot under the very same
/// lease used by legacy append. The source Control replacement is the
/// authority change. Receiver reservation before it is retryable and inert.
pub(super) fn publish_owner(
    source: &Path,
    expected_id: SessionId,
    destination: &Path,
) -> Result<ConversationOwner> {
    let source = source.canonicalize().context("resolve legacy session")?;
    let _source_ownership = SessionWriteOwnership::acquire_slot(&source)?;
    ensure!(
        crate::identity::resolve_session_identity(&source)?.session_id == expected_id,
        "legacy session UUID differs"
    );
    let managed = managed_root(&source);
    ensure!(
        destination == managed && (!exists(&managed)? || fs::symlink_metadata(&managed)?.is_dir()),
        "activation requires the original session's managed Conversation root"
    );
    let mut persisted = control::load_persisted(&source)?;
    if let Some(control) = &persisted
        && control.conversation.is_none()
        && exists(&managed)?
    {
        rollback::archive_retired(&source, expected_id, control)?;
    }
    if !exists(&managed.join(PREPARED_RECEIPT))? {
        prepare_locked(&source, expected_id, &managed, persisted.as_ref())?;
    }
    let artifact = load_prepared(&managed)?;
    let manifest = &artifact.manifest;
    ensure!(
        manifest.schema_version == SOURCE_SCHEMA
            && manifest.session_dir == source
            && manifest.session_id == expected_id
            && artifact.root == managed,
        "prepared artifact does not identify this legacy session"
    );
    let prepared = &artifact.prepared;
    let owner = ConversationOwner {
        root: managed,
        launch: prepared.launch.clone(),
        source_revision: prepared.source_revision,
    };
    if let Some(control) = &persisted
        && let Some(existing) = &control.conversation
    {
        ensure!(
            !control.is_retired_or_deleting() && existing == &owner,
            "session already transferred to another or retired Conversation owner"
        );
        // If a previous publication reported an error after rename, make
        // the already observed owner durable before acknowledging the retry.
        sync_directory(source.parent().context("session has no parent")?)?;
        return Ok(owner);
    }
    check_legacy_control(persisted.as_ref())?;
    ensure!(
        persisted.as_ref().map(|control| control.generation) == manifest.generation
            && persisted.as_ref().and_then(control::locator_incarnation) == manifest.incarnation,
        "legacy source generation changed since preparation"
    );

    verify_legacy_source(&source, manifest, prepared.source_revision)?;
    verify_contents(&artifact)?;
    let _receiver_ownership = reserve_canonical_genesis(
        &owner.root,
        &carrier(&owner.launch),
        owner.source_revision.session_seq,
    )?;
    let control = persisted.get_or_insert_with(Control::default);
    let generation = owner.launch.binding.incarnation;
    control.generation = generation;
    control.incarnation = Some(generation);
    control.conversation = Some(owner.clone());
    control::save(&source, control)?;
    Ok(owner)
}

fn verify_legacy_source(
    source: &Path,
    manifest: &LegacySource,
    revision: StorageRevision,
) -> Result<()> {
    let (backend, descriptor) = legacy_descriptor(source, manifest.session_id)?;
    ensure!(
        std::mem::discriminant(&backend) == std::mem::discriminant(&manifest.backend)
            && descriptor.parent_session_id == manifest.parent_session_id
            && descriptor.workspace_path == manifest.workspace
            && Some(source_metadata_sha256(source)?) == manifest.metadata_sha256,
        "legacy source identity or metadata changed since preparation"
    );
    let mut snapshot = backend.backend().snapshot(source, manifest.session_id)?;
    ensure!(
        snapshot.extent() == manifest.extent
            && snapshot.fingerprint() == manifest.fingerprint.as_str(),
        "legacy source journal changed since preparation"
    );
    ensure!(
        inspect_images(source, None)? == manifest.images,
        "legacy source attachment inventory changed since preparation"
    );
    let mut fold = Fold::default();
    let mut scratch = Vec::new();
    while let Some(mut record) = snapshot.next_with_scratch(&mut scratch)? {
        check_images(&manifest.images, &mut record.entry)?;
        fold.apply_validated_owned(manifest.session_id, record)?;
    }
    ensure!(
        fold.revision() == revision
            && snapshot.consumed_fingerprint() == manifest.fingerprint.as_str(),
        "legacy source journal changed during publication"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::Fixture;
    use proteus_contracts::{
        contracts::{SessionStorageRequest, SessionStorageResponse},
        model_standard::{CanonicalMessage, MessageRole},
        storage::journal::{JournalEntry, ModelResponseOutcome},
    };

    fn prepared_fixture(kind: BackendKind) -> (Fixture, PathBuf, PathBuf, PreparedConversation) {
        let mut fixture = Fixture::new(kind);
        fixture.append(vec![CanonicalMessage::text(
            MessageRole::User,
            "before preparation",
        )]);
        fixture
            .service
            .execute(SessionStorageRequest::ReleaseWriter {
                lease: fixture.lease.clone(),
            })
            .unwrap();
        let source = fixture.descriptor.local_path.clone().unwrap();
        let destination = managed_root(&source);
        let prepared =
            prepare(&source, fixture.descriptor.session.session_id, &destination).unwrap();
        (fixture, source, destination, prepared)
    }

    fn control_bytes(source: &Path) -> Vec<u8> {
        serde_json::to_vec(&control::load_persisted(source).unwrap().unwrap()).unwrap()
    }

    #[test]
    fn failed_response_requires_attachments_from_its_completed_messages() {
        use proteus_contracts::{
            domain::{ImageRef, new_exchange_id},
            model_standard::{ContentPart, ModelFailure},
            storage::journal::ModelResponseRecorded,
        };

        let blob = StorageBlobRef {
            sha256: crate::io::sha256_hex(b"image"),
            bytes: 5,
        };
        let image = ImageRef {
            id: blob.sha256.clone(),
            path: Path::new("images").join(&blob.sha256),
            name: "fixture.png".into(),
            mime_type: "image/png".into(),
        };
        let message =
            CanonicalMessage::new(MessageRole::Assistant, vec![ContentPart::Image { image }]);
        let mut entry = JournalEntry::ModelResponseRecorded(ModelResponseRecorded {
            exchange_id: new_exchange_id(),
            outcome: ModelResponseOutcome::Error {
                failure: ModelFailure::other("interrupted").with_completed_messages(vec![message]),
            },
        });
        assert!(check_images(&[], &mut entry).is_err());
        check_images(&[blob], &mut entry).unwrap();
    }

    #[test]
    fn newer_ordinary_append_wins_against_prepared_owner() {
        for kind in [BackendKind::Jsonl, BackendKind::Sqlite] {
            let (mut fixture, source, destination, prepared) = prepared_fixture(kind);
            let original = control_bytes(&source);
            // Simulate interruption after creating the reserved recipient and
            // before replacing Control. The ordinary legacy writer still wins.
            drop(
                reserve_canonical_genesis(
                    &destination,
                    &carrier(&prepared.launch),
                    prepared.source_revision.session_seq,
                )
                .unwrap(),
            );
            let session = fixture.descriptor.session.clone();
            let SessionStorageResponse::Writer { lease, .. } = fixture
                .service
                .execute(SessionStorageRequest::AcquireWriter {
                    session: session.clone(),
                })
                .unwrap()
            else {
                panic!("original session must still be writable")
            };
            fixture.lease = lease;
            fixture.append(vec![CanonicalMessage::text(
                MessageRole::User,
                "after preparation",
            )]);
            fixture
                .service
                .execute(SessionStorageRequest::ReleaseWriter {
                    lease: fixture.lease.clone(),
                })
                .unwrap();
            let error = publish_owner(&source, session.session_id, &destination).unwrap_err();
            assert!(error.to_string().contains("journal changed"), "{error:#}");
            assert_eq!(control_bytes(&source), original);
            assert!(control::load(&source).unwrap().conversation.is_none());
        }
    }

    #[test]
    fn receiver_contention_leaves_control_unchanged_and_canonical_retry_publishes_once() {
        for kind in [BackendKind::Jsonl, BackendKind::Sqlite] {
            let (fixture, source, destination, prepared) = prepared_fixture(kind);
            let id = fixture.descriptor.session.session_id;
            let journal = kind.description_path(&source);
            let original_journal = fs::read(&journal).unwrap();
            let original_control = control_bytes(&source);
            let binding = carrier(&prepared.launch);
            let receiver = reserve_canonical_genesis(
                &destination,
                &binding,
                prepared.source_revision.session_seq,
            )
            .unwrap();
            let error = publish_owner(&source, id, &destination).unwrap_err();
            assert!(format!("{error:#}").contains("active writer"), "{error:#}");
            assert_eq!(control_bytes(&source), original_control);
            drop(receiver);

            let owner = publish_owner(&source, id, &destination).unwrap();
            let control = control::load(&source).unwrap();
            assert_eq!(control.conversation, Some(owner.clone()));
            assert_eq!(control.generation, prepared.launch.binding.incarnation);
            assert_eq!(control.incarnation, Some(control.generation));
            assert_eq!(fs::read(&journal).unwrap(), original_journal);
            let published = control_bytes(&source);
            assert_eq!(publish_owner(&source, id, &destination).unwrap(), owner);
            assert_eq!(control_bytes(&source), published);
        }
    }

    #[test]
    fn rollback_requires_both_the_slot_and_the_canonical_writer() {
        use record_store::sqlite_conversation::CanonicalWriter;
        for kind in [BackendKind::Jsonl, BackendKind::Sqlite] {
            let (fixture, source, destination, prepared) = prepared_fixture(kind);
            let id = fixture.descriptor.session.session_id;
            let owner = publish_owner(&source, id, &destination).unwrap();
            let before = control_bytes(&source);
            let receiver = CanonicalWriter::open(
                &destination,
                &carrier(&owner.launch),
                prepared.source_revision.session_seq,
            )
            .unwrap();
            let error = rollback_conversation(&source, id).unwrap_err();
            assert!(format!("{error:#}").contains("active writer"), "{error:#}");
            assert_eq!(control_bytes(&source), before);
            drop(receiver);
            assert_eq!(
                rollback_conversation(&source, id).unwrap(),
                prepared.source_revision
            );
            assert!(control::load(&source).unwrap().conversation.is_none());
        }
    }

    #[test]
    fn verify_inventory_matches_copy_and_checks_actual_bytes_before_digest() {
        let source = tempfile::tempdir().unwrap();
        let destination = tempfile::tempdir().unwrap();
        let bytes = vec![23; 32 * 1024 + 1];
        let image = source
            .path()
            .join("images")
            .join(crate::io::sha256_hex(&bytes));
        atomic_write(&image, &bytes).unwrap();
        let copied = inspect_images(source.path(), Some(destination.path())).unwrap();
        assert_eq!(inspect_images(source.path(), None).unwrap(), copied);
        assert_eq!(inspect_images(destination.path(), None).unwrap(), copied);
        fs::write(&image, b"changed").unwrap();
        assert_eq!(
            inspect_images(source.path(), None).unwrap_err().to_string(),
            "legacy attachment hash differs"
        );
        File::create(&image)
            .unwrap()
            .set_len(SESSION_STORAGE_MAX_BLOB_BYTES + 1)
            .unwrap();
        assert_eq!(
            inspect_images(source.path(), None).unwrap_err().to_string(),
            format!("storage object exceeds {SESSION_STORAGE_MAX_BLOB_BYTES} bytes")
        );
    }

    #[test]
    fn attachment_inventory_filters_names_and_sorts_before_copying() {
        use std::os::unix::ffi::OsStrExt;
        let root = tempfile::tempdir().unwrap();
        let images = root.path().join("images");
        fs::create_dir(&images).unwrap();
        for skipped in [b"scratch".as_slice(), &[b'A'; 64], &[0xff; 64]] {
            fs::write(
                images.join(std::ffi::OsStr::from_bytes(skipped)),
                b"ignored",
            )
            .unwrap();
        }
        let mut expected = Vec::new();
        for bytes in [b"one".as_slice(), b"two", b"three"] {
            let sha256 = crate::io::sha256_hex(bytes);
            fs::write(images.join(&sha256), bytes).unwrap();
            expected.push(StorageBlobRef {
                sha256,
                bytes: bytes.len() as u64,
            });
        }
        expected.sort_unstable_by(|a, b| a.sha256.cmp(&b.sha256));
        assert_eq!(inspect_images(root.path(), None).unwrap(), expected);
        let out = tempfile::tempdir().unwrap();
        fs::write(images.join(&expected[1].sha256), b"modified").unwrap();
        assert_eq!(
            inspect_images(root.path(), Some(out.path()))
                .unwrap_err()
                .to_string(),
            "legacy attachment hash differs"
        );
        assert_eq!(inspect_images(out.path(), None).unwrap(), &expected[..1]);
    }

    #[test]
    fn edited_source_metadata_and_changed_attachment_inventory_keep_legacy_owner() {
        let (fixture, source, destination, _) = prepared_fixture(BackendKind::Jsonl);
        let id = fixture.descriptor.session.session_id;
        let original = control_bytes(&source);
        let metadata = source.join("session.json");
        let mut bytes = fs::read(&metadata).unwrap();
        bytes.push(b' ');
        fs::write(&metadata, &bytes).unwrap();
        let error = publish_owner(&source, id, &destination).unwrap_err();
        assert!(error.to_string().contains("metadata changed"), "{error:#}");
        assert_eq!(control_bytes(&source), original);
        bytes.pop();
        fs::write(&metadata, bytes).unwrap();

        let data = b"new content-addressed object";
        atomic_write(
            &source.join("images").join(crate::io::sha256_hex(data)),
            data,
        )
        .unwrap();
        let error = publish_owner(&source, id, &destination).unwrap_err();
        assert!(
            error.to_string().contains("attachment inventory changed"),
            "{error:#}"
        );
        assert_eq!(control_bytes(&source), original);
    }
}
