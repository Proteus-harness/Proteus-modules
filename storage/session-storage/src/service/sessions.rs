use super::*;
use std::time::{SystemTime, UNIX_EPOCH};

fn milliseconds(time: SystemTime) -> i64 {
    time.duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().try_into().unwrap_or(i64::MAX))
        .unwrap_or(0)
}

fn check_selected_format(kind: BackendKind, path: &Path) -> Result<()> {
    let other = match kind {
        BackendKind::Jsonl => BackendKind::Sqlite,
        BackendKind::Sqlite => BackendKind::Jsonl,
    }
    .description_path(path);
    ensure!(
        !other.try_exists()?,
        "session contains another canonical journal format; select its storage implementation or explicitly migrate it"
    );
    Ok(())
}

fn journal_files(
    kind: BackendKind,
    path: &Path,
    control: &control::LocatorState,
) -> Result<(PathBuf, Option<PathBuf>)> {
    #[cfg(all(unix, feature = "private-conversation"))]
    if let Some(owner) = control.conversation.as_ref() {
        let binding = conversation_migration::carrier(&owner.launch);
        let journal = record_store::sqlite_conversation::canonical_path(&owner.root, &binding)?;
        let wal = conversation::wal_path(&journal);
        return Ok((journal, Some(wal)));
    }
    let _ = control;
    check_selected_format(kind, path)?;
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
            super::control::load(&path)?.conversation_birth.is_some()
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

/// Enumerate identities and metadata without reading canonical records.
pub(super) fn candidates(
    kind: BackendKind,
    conversation_only: bool,
    root: &Path,
    workspace: Option<&Path>,
    cancelled: &dyn Fn() -> bool,
) -> Result<Vec<StorageSessionDescriptor>> {
    catalog::check_cancelled(cancelled)?;
    let mut result = Vec::new();
    visit_candidate_paths(root, workspace, false, cancelled, |path| {
        if let Ok(descriptor) = open_selected(kind, &path, conversation_only) {
            result.push(descriptor);
        }
    })?;
    catalog::check_cancelled(cancelled)?;
    result.sort_by(catalog_order);
    catalog::check_cancelled(cancelled)?;
    Ok(result)
}

fn catalog_order(a: &StorageSessionDescriptor, b: &StorageSessionDescriptor) -> std::cmp::Ordering {
    b.updated_at_ms
        .cmp(&a.updated_at_ms)
        .then_with(|| b.session.key.cmp(&a.session.key))
}

// Audit must not silently omit a failed directory entry at either level.
fn catalog_entry<T>(entry: std::io::Result<T>, audit: bool) -> Result<Option<T>> {
    match entry {
        Ok(entry) => Ok(Some(entry)),
        Err(error) if audit => Err(error.into()),
        Err(_) => Ok(None),
    }
}

// A path can disappear after read_dir. Other metadata failures mean an
// audit could not establish whether a listed entry contained session data.
fn catalog_directory(path: &Path, audit: bool) -> Result<bool> {
    match std::fs::metadata(path) {
        Ok(meta) => Ok(meta.is_dir()),
        Err(error) if audit && error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
        Err(_) => Ok(false),
    }
}

// Both directory levels use the same audit and cancellation policy.
fn visit_child_directories(
    parent: &Path,
    audit: bool,
    cancelled: &dyn Fn() -> bool,
    mut visit: impl FnMut(PathBuf),
) -> Result<()> {
    let entries = match std::fs::read_dir(parent) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    for entry in entries {
        catalog::check_cancelled(cancelled)?;
        let Some(entry) = catalog_entry(entry, audit)? else {
            continue;
        };
        let path = entry.path();
        if catalog_directory(&path, audit)? {
            visit(path);
        }
    }
    Ok(())
}

fn visit_candidate_paths(
    root: &Path,
    workspace: Option<&Path>,
    audit: bool,
    cancelled: &dyn Fn() -> bool,
    mut visit: impl FnMut(PathBuf),
) -> Result<()> {
    let sessions = root.join("sessions");
    if let Some(workspace) = workspace {
        let dir = sessions.join(workspace_dir::encode_workspace_path(workspace)?);
        catalog::check_cancelled(cancelled)?;
        return visit_child_directories(&dir, audit, cancelled, visit);
    }
    // Finish workspace discovery before publishing any candidate session.
    let mut directories = Vec::new();
    visit_child_directories(&sessions, audit, cancelled, |dir| directories.push(dir))?;
    for dir in directories {
        catalog::check_cancelled(cancelled)?;
        visit_child_directories(&dir, audit, cancelled, &mut visit)?;
    }
    Ok(())
}

impl StorageService {
    fn prioritize_catalog_paths(&self, paths: &mut [PathBuf], audit: bool) {
        if audit || paths.len() <= MAX_CATALOG_ENTRIES {
            return;
        }
        // Process possible hits before misses can evict them. This advisory
        // snapshot never skips a path or substitutes for catalog validation.
        let resident = self
            .state
            .try_lock()
            .map(|state| state.resident_catalog_paths())
            .unwrap_or_default();
        if resident.is_empty() {
            return;
        }
        let mut next = 0;
        for index in 0..paths.len() {
            if resident.contains(&paths[index]) {
                paths.swap(next, index);
                next += 1;
            }
        }
    }

    pub(super) fn list(
        &self,
        root: &Path,
        workspace: Option<&Path>,
        audit: bool,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<SessionStorageResponse> {
        let _scan = display::lock_for_read(&self.catalog_scan, cancelled)?;
        // Full catalog scans still collect paths before validating journals:
        // audit error order and resident-first scheduling depend on that.
        let mut paths = Vec::new();
        visit_candidate_paths(root, workspace, audit, cancelled, |path| paths.push(path))?;
        self.prioritize_catalog_paths(&mut paths, audit);
        let mut result = Vec::new();
        for path in paths {
            let summary = self.catalog_summary(&path, audit, cancelled);
            // Unlike a damaged candidate in a normal list, cancellation ends
            // the whole scan. Never return a partial catalog as successful.
            catalog::check_cancelled(cancelled)?;
            match summary {
                Ok(summary) => result.push(summary),
                Err(error) if audit => return Err(error),
                Err(_) => continue,
            }
        }
        // A commit can reorder sessions while the list is being built. Sort the
        // descriptors we actually return, not timestamps from discovery.
        result.sort_by(|a, b| catalog_order(&a.descriptor, &b.descriptor));
        catalog::check_cancelled(cancelled)?;
        Ok(SessionStorageResponse::Sessions { sessions: result })
    }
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
            check_selected_format(self.kind, &path)?;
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
        let path = self.checked_path(session)?;
        if !path.try_exists()? || super::control::load_locator_state(&path)?.deleted {
            let key = super::locator::parse(session)?;
            return Ok(self.reserved_descriptor(
                path,
                key.workspace,
                session.clone(),
                key.parent_session_id,
            ));
        }
        let descriptor = self.open(&path)?;
        ensure!(
            descriptor.session == *session,
            "session locator identity mismatch"
        );
        Ok(descriptor)
    }
    pub(super) fn acquire(&mut self, session: SessionLocator) -> Result<SessionStorageResponse> {
        if let Some(writer) = self.writers.get_mut(&session) {
            // Do not publish a token until all fallible recovery has succeeded.
            let revision = writer
                .recovered_fold(&session, self.kind, &mut self.suspended)?
                .revision();
            let lease = StorageWriterLease {
                session,
                token: Uuid::new_v4(),
                generation: writer.generation,
            };
            writer.tokens.insert(lease.token);
            return Ok(SessionStorageResponse::Writer { lease, revision });
        }
        let descriptor = self.describe(&session)?;
        let path = self.checked_path(&session)?;
        crate::io::create_dir_all_durable(path.parent().context("session has no parent")?)?;
        let ownership = SessionWriteOwnership::acquire_slot(&path)?;
        let mut control = super::control::load(&path)?;
        let key = super::locator::parse(&session)?;
        ensure!(
            key.incarnation == super::control::locator_incarnation(&control),
            "session locator incarnation is retired"
        );
        ensure!(
            !control.deletes.values().any(|d| !d.complete),
            "session has an unfinished deletion; reconcile it before writing"
        );
        let created = match std::fs::create_dir(&path) {
            Ok(()) => true,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => false,
            Err(error) => return Err(error.into()),
        };
        identity::ensure_writable_identity(
            &path,
            session.session_id,
            descriptor.parent_session_id,
            &descriptor.workspace_path,
            created,
        )?;
        std::fs::File::open(path.join(identity::SESSION_METADATA_FILE))?.sync_all()?;
        crate::io::sync_directory(&path)?;
        if created {
            crate::io::sync_directory(path.parent().expect("parent validated"))?;
        }
        if created || control.deleted {
            control.generation = Uuid::new_v4();
            control.incarnation = key.incarnation;
            control.deleted = false;
            #[cfg(all(unix, feature = "private-conversation"))]
            {
                control.conversation = None;
                control.conversation_birth =
                    self.conversation_only
                        .then_some(control::ConversationBirth {
                            session_id: session.session_id,
                            backend: self.kind,
                            incarnation: key.incarnation,
                        });
            }
        }
        ensure!(!control.deleted, "session generation is retired");
        #[cfg(all(unix, feature = "private-conversation"))]
        let genesis = if control.conversation_birth.is_some() && control.conversation.is_none() {
            // Persist the selected owner before creating any receiver data.
            // Even a differently configured worker must finish the same birth.
            super::control::save(&path, &control)?;
            Some(conversation_migration::initialize_empty(
                &path,
                &descriptor,
                &mut control,
            )?)
        } else {
            None
        };
        super::control::save(&path, &control)?;
        #[cfg(all(unix, feature = "private-conversation"))]
        drop(genesis);
        // The durable generation is settled. Keep the ownership guard, not
        // the admission data and delete receipts, through history recovery.
        drop((control.deletes, descriptor, key, path));
        let lease = StorageWriterLease {
            session,
            token: Uuid::new_v4(),
            generation: control.generation,
        };
        #[cfg(all(unix, feature = "private-conversation"))]
        let conversation_root = control
            .conversation
            .as_ref()
            .map(|owner| owner.root.clone());
        #[cfg(all(unix, feature = "private-conversation"))]
        let backend = match control.conversation {
            Some(owner) => conversation::WriterBackend::open(owner)?,
            None if self.conversation_only => bail!("missing Conversation owner"),
            None => self.kind.backend(),
        };
        #[cfg(not(all(unix, feature = "private-conversation")))]
        let backend = self.kind.backend();
        self.writers.insert(
            lease.session.clone(),
            Writer {
                generation: lease.generation,
                #[cfg(all(unix, feature = "private-conversation"))]
                conversation_root,
                tokens: HashSet::from([lease.token]),
                _ownership: ownership,
                backend,
                fold: None,
                head: None,
            },
        );
        let result = self.writer_fold(&lease).map(|fold| fold.revision());
        match result {
            Ok(revision) => Ok(SessionStorageResponse::Writer { lease, revision }),
            Err(error) => {
                self.writers.remove(&lease.session);
                Err(error)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::Fixture;

    #[test]
    fn audit_propagates_the_same_directory_entry_error_everywhere() {
        use std::io::{Error, ErrorKind};
        let missing = || Err::<(), _>(Error::new(ErrorKind::PermissionDenied, "fixture"));
        assert!(catalog_entry(missing(), false).unwrap().is_none());
        let error = catalog_entry(missing(), true).unwrap_err();
        assert_eq!(
            error.downcast_ref::<Error>().unwrap().kind(),
            ErrorKind::PermissionDenied
        );
        assert_eq!(catalog_entry(Ok(3), true).unwrap(), Some(3));
    }

    #[cfg(unix)]
    #[test]
    fn audit_reports_unclassifiable_directory_entries_at_either_depth() {
        use std::os::unix::fs::symlink;
        for at_workspace_depth in [true, false] {
            let root = tempfile::tempdir().unwrap();
            let sessions = root.path().join("sessions");
            let workspace = sessions.join("workspace");
            std::fs::create_dir_all(workspace.join("ordinary")).unwrap();
            let dir = if at_workspace_depth {
                &sessions
            } else {
                &workspace
            };
            let bad = dir.join("loop");
            symlink("loop", &bad).unwrap();
            let expected = std::fs::metadata(&bad).unwrap_err();
            let collect = |audit| {
                let mut paths = Vec::new();
                visit_candidate_paths(root.path(), None, audit, &|| false, |p| paths.push(p))?;
                Ok::<_, anyhow::Error>(paths)
            };
            assert_eq!(collect(false).unwrap(), vec![workspace.join("ordinary")]);
            let error = collect(true).unwrap_err();
            assert_eq!(
                error.downcast_ref::<std::io::Error>().unwrap().kind(),
                expected.kind()
            );
            std::fs::remove_file(&bad).unwrap();
            symlink("absent", &bad).unwrap();
            assert_eq!(collect(true).unwrap(), vec![workspace.join("ordinary")]);
        }
    }

    #[test]
    fn oversized_catalog_schedules_resident_paths_without_dropping_candidates() {
        let f = Fixture::new(BackendKind::Jsonl);
        let cached = f.descriptor.local_path.clone().unwrap();
        f.service.prime_catalog(&cached).unwrap();
        let mut paths: Vec<_> = (0..MAX_CATALOG_ENTRIES)
            .map(|i| PathBuf::from(format!("unknown-{i}")))
            .collect();
        paths.push(cached.clone());
        let original = paths.clone();
        f.service.prioritize_catalog_paths(&mut paths, true);
        assert_eq!(paths, original, "audit preserves discovery order");
        f.service.prioritize_catalog_paths(&mut paths[1..], false);
        assert_eq!(paths, original, "in-capacity scan needs no scheduling");

        f.service.prioritize_catalog_paths(&mut paths, false);
        assert_eq!(paths[0], cached);
        paths.sort();
        let mut expected = original;
        expected.sort();
        assert_eq!(paths, expected);
    }
}
