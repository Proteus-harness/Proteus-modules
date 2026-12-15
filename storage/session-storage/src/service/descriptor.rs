//! Resolve one session or reserve its descriptor. Catalog scans and writer
//! acquisition consume these descriptors, not the other way around.
use super::*;
use crate::backend::FormatCheck;
use std::time::{SystemTime, UNIX_EPOCH};

fn milliseconds(time: SystemTime) -> i64 {
    time.duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().try_into().unwrap_or(i64::MAX))
        .unwrap_or(0)
}

fn journal_files(
    kind: BackendKind,
    path: &Path,
    control: &control::LocatorState,
) -> Result<(PathBuf, Option<PathBuf>)> {
    #[cfg(all(unix, feature = "private-conversation"))]
    if let Some(owner) = control.conversation.as_ref() {
        let binding = prepared::carrier(&owner.launch);
        let journal = record_store::sqlite_conversation::canonical_path(&owner.root, &binding)?;
        let wal = conversation::wal_path(&journal);
        return Ok((journal, Some(wal)));
    }
    let _ = control;
    kind.require_selected(path, FormatCheck::Descriptor)?;
    Ok((
        kind.description_path(path),
        kind.wal_file_name().map(|name| path.join(name)),
    ))
}

pub(super) fn open(kind: BackendKind, path: &Path) -> Result<StorageSessionDescriptor> {
    open_selected(kind, path, false)
}

pub(super) fn open_selected(
    kind: BackendKind,
    path: &Path,
    conversation_only: bool,
) -> Result<StorageSessionDescriptor> {
    let path = if path
        .file_name()
        .and_then(BackendKind::from_journal_file_name)
        .is_some()
    {
        path.parent()
            .context("record location has no session parent")?
    } else {
        path
    };
    let path = canonicalize_unmaterialized_path(path)?;
    let control = super::control::load_locator_state(&path)?;
    if control.deleted || !path.try_exists()? {
        return Err(SessionStorageFailure::MissingSession.into());
    }
    #[cfg(all(unix, feature = "private-conversation"))]
    if conversation_only && control.conversation.is_none() {
        // An interrupted native reservation may finish publishing its owner.
        // Never adopt an unowned directory or resurrect a physical journal.
        ensure!(
            super::control::load_locator_state(&path)?.has_conversation_birth
                && !path.join(crate::backend::JSONL_JOURNAL_FILE).try_exists()?
                && !path
                    .join(crate::backend::SQLITE_JOURNAL_FILE)
                    .try_exists()?,
            "only Conversation chats are supported"
        );
    }
    #[cfg(not(all(unix, feature = "private-conversation")))]
    let _ = conversation_only;
    let identity = identity::resolve_session_identity(&path)?;
    let workspace_path = workspace_dir::workspace_path_from_session_dir(&path)?;
    let meta = std::fs::metadata(&path)?;
    let (journal, wal) = journal_files(kind, &path, &control)?;
    let mut modified = std::fs::metadata(&journal)
        .and_then(|m| m.modified())
        .or_else(|_| meta.modified())?;
    // Read-only SQLite snapshots can create an empty WAL without any change
    // to the session. Like source stamps, recency ignores that empty WAL.
    if let Some(wal) = wal
        && let Ok(wal) = std::fs::metadata(wal)
        && wal.len() != 0
        && let Ok(wal_modified) = wal.modified()
    {
        modified = modified.max(wal_modified);
    }
    #[cfg(all(unix, feature = "private-conversation"))]
    if let Some(append) = control
        .conversation
        .as_ref()
        .and_then(conversation::last_append)
    {
        modified = append;
    }
    let observed = super::control::load_locator_state(&path)?;
    ensure!(
        !observed.deleted && observed.incarnation == control.incarnation,
        SessionStorageFailure::MissingSession
    );
    Ok(StorageSessionDescriptor {
        session: super::locator::make(
            &path,
            &workspace_path,
            identity.session_id,
            identity.parent_session_id,
            control.incarnation,
        )?,
        parent_session_id: identity.parent_session_id,
        workspace_path,
        record_location: Some(journal),
        local_path: Some(path),
        created_at_ms: milliseconds(meta.created().unwrap_or(modified)),
        updated_at_ms: milliseconds(modified),
    })
}

impl State {
    fn reserved_descriptor(
        &self,
        path: PathBuf,
        workspace_path: PathBuf,
        session: SessionLocator,
        parent_session_id: Option<SessionId>,
    ) -> StorageSessionDescriptor {
        StorageSessionDescriptor {
            session,
            parent_session_id,
            workspace_path,
            // A native receiver's physical path is not chosen until acquisition.
            record_location: (!self.conversation_only).then(|| self.kind.description_path(&path)),
            local_path: Some(path),
            created_at_ms: 0,
            updated_at_ms: 0,
        }
    }

    pub(super) fn create(
        &mut self,
        root: PathBuf,
        workspace: PathBuf,
        id: SessionId,
        parent: Option<SessionId>,
    ) -> Result<SessionStorageResponse> {
        ensure!(parent != Some(id), "session cannot be its own parent");
        let workspace = std::fs::canonicalize(workspace)?;
        let encoded = workspace_dir::encode_workspace_path(&workspace)?;
        let path = canonicalize_unmaterialized_path(
            &root
                .join("sessions")
                .join(encoded)
                .join(identity::short_session_directory_name(id)),
        )?;
        let may_create = identity::validate_new_session_target(&path, id)?;
        let control = super::control::load_locator_state(&path)?;
        let session = super::locator::make(&path, &workspace, id, parent, control.incarnation)?;
        let descriptor = if may_create || control.deleted {
            self.kind.require_selected(&path, FormatCheck::Descriptor)?;
            self.reserved_descriptor(path, workspace, session, parent)
        } else {
            let descriptor = self.open(&path)?;
            ensure!(
                descriptor.parent_session_id == parent,
                "session parent identity changed"
            );
            descriptor
        };
        Ok(SessionStorageResponse::Session { descriptor })
    }
    pub(super) fn open(&self, path: &Path) -> Result<StorageSessionDescriptor> {
        open_selected(self.kind, path, self.conversation_only)
    }
    pub(super) fn describe(&self, session: &SessionLocator) -> Result<StorageSessionDescriptor> {
        self.describe_input(&locator::decode(session)?)
    }

    pub(super) fn describe_input(
        &self,
        input: &locator::Input<impl std::borrow::Borrow<SessionLocator>>,
    ) -> Result<StorageSessionDescriptor> {
        let session = input.session();
        let path = &input.checked()?.path;
        if !path.try_exists()? || super::control::load_locator_state(path)?.deleted {
            let key = input.address()?;
            return Ok(self.reserved_descriptor(
                path.clone(),
                key.workspace.clone(),
                session.clone(),
                key.parent_session_id,
            ));
        }
        let descriptor = self.open(path)?;
        ensure!(
            descriptor.session == *session,
            "session locator identity mismatch"
        );
        Ok(descriptor)
    }
}
