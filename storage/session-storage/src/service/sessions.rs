use super::*;

#[cfg(test)]
std::thread_local! {
    static CANDIDATE_PATH_QUEUE: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Enumerate identities and metadata without reading canonical records.
pub(super) fn candidates(
    kind: BackendKind,
    conversation_only: bool,
    root: &Path,
    workspace: Option<&Path>,
    strict: bool,
    cancelled: &dyn Fn() -> bool,
) -> Result<Vec<StorageSessionDescriptor>> {
    catalog::check_cancelled(cancelled)?;
    let mut result = Vec::new();
    let mut open = |path: PathBuf| {
        catalog::check_cancelled(cancelled)?;
        let entry = descriptor::open_selected(kind, &path, conversation_only);
        if let Some(descriptor) = catalog_item(entry, strict)? {
            result.push(descriptor);
        }
        Ok(())
    };
    if strict {
        // Strict discovery reports traversal errors before attempting any
        // descriptor, preserving its diagnostic precedence.
        let mut paths = Vec::new();
        visit_candidate_paths(root, workspace, true, cancelled, |path| {
            paths.push(path);
            Ok(())
        })?;
        #[cfg(test)]
        CANDIDATE_PATH_QUEUE.with(|count| count.set(paths.len()));
        for path in paths {
            open(path)?;
        }
    } else {
        // Best-effort discovery consumes each leaf immediately; it does not
        // hold a second copy of every path while descriptors accumulate.
        visit_candidate_paths(root, workspace, false, cancelled, open)?;
    }
    catalog::check_cancelled(cancelled)?;
    sort_catalog(&mut result, catalog_order);
    catalog::check_cancelled(cancelled)?;
    Ok(result)
}

fn catalog_order(a: &StorageSessionDescriptor, b: &StorageSessionDescriptor) -> std::cmp::Ordering {
    b.updated_at_ms
        .cmp(&a.updated_at_ms)
        .then_with(|| b.session.key.cmp(&a.session.key))
}

// The stable item sort needs scratch proportional to these wide rows.
fn sort_catalog<T>(rows: &mut [T], compare: impl Fn(&T, &T) -> std::cmp::Ordering) {
    const MIN_INDEXED_ROWS: usize = 512;
    if rows.len() < MIN_INDEXED_ROWS {
        rows.sort_by(compare);
        return;
    }
    if rows.is_sorted_by(|a, b| !compare(a, b).is_gt()) {
        return;
    }
    if rows.is_sorted_by(|a, b| compare(a, b).is_gt()) {
        // Strictly descending order has no ties to reverse by accident.
        rows.reverse();
        return;
    }
    // Sort only the narrow indices, stably so equal keys (e.g. aliases)
    // keep discovery order without a wide temporary row buffer.
    let mut order: Vec<_> = (0..rows.len()).collect();
    order.sort_by(|&a, &b| compare(&rows[a], &rows[b]));
    for start in 0..order.len() {
        // The order maps new slots to old slots. Walk each cycle, marking
        // finished slots in place without allocating a second row list.
        let mut slot = start;
        loop {
            let next = std::mem::replace(&mut order[slot], slot);
            if next == start {
                break;
            }
            rows.swap(slot, next);
            slot = next;
        }
    }
}

// Audit must report a failed directory entry or a failed summary.
fn catalog_item<T>(entry: Result<T, impl Into<anyhow::Error>>, audit: bool) -> Result<Option<T>> {
    match entry {
        Ok(entry) => Ok(Some(entry)),
        Err(error) if audit => Err(error.into()),
        Err(_) => Ok(None),
    }
}

// A path can disappear after read_dir. Other metadata failures mean an
// audit could not establish whether a listed entry contained session data.
#[cfg(test)]
thread_local! {
    static DIRECTORY_METADATA_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn catalog_directory(path: &Path, audit: bool) -> Result<bool> {
    #[cfg(test)]
    DIRECTORY_METADATA_READS.update(|count| count + 1);
    let entry = match std::fs::metadata(path) {
        Err(error) if audit && error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        entry => entry,
    };
    Ok(catalog_item(entry, audit)?.is_some_and(|meta| meta.is_dir()))
}

// Both directory levels use the same audit and cancellation policy.
fn visit_child_directories(
    parent: &Path,
    audit: bool,
    leaf: bool,
    cancelled: &dyn Fn() -> bool,
    mut visit: impl FnMut(PathBuf) -> Result<()>,
) -> Result<()> {
    let entries = match std::fs::read_dir(parent) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    for entry in entries {
        catalog::check_cancelled(cancelled)?;
        let Some(entry) = catalog_item(entry, audit)? else {
            continue;
        };
        // Ordinary leaf paths are opened and checked again by the session
        // descriptor. Use their directory-entry type for discovery only;
        // links, workspace traversal, and audit keep the metadata path.
        if leaf
            && !audit
            && let Ok(kind) = entry.file_type()
            && !kind.is_symlink()
        {
            if kind.is_dir() {
                visit(entry.path())?;
            }
            continue;
        }
        let path = entry.path();
        if catalog_directory(&path, audit)? {
            visit(path)?;
        }
    }
    Ok(())
}

fn visit_candidate_paths(
    root: &Path,
    workspace: Option<&Path>,
    audit: bool,
    cancelled: &dyn Fn() -> bool,
    mut visit: impl FnMut(PathBuf) -> Result<()>,
) -> Result<()> {
    let sessions = root.join("sessions");
    if let Some(workspace) = workspace {
        let dir = sessions.join(workspace_dir::encode_workspace_path(workspace)?);
        catalog::check_cancelled(cancelled)?;
        return visit_child_directories(&dir, audit, true, cancelled, visit);
    }
    // Finish workspace discovery before publishing any candidate session.
    let mut directories = Vec::new();
    visit_child_directories(&sessions, audit, false, cancelled, |dir| {
        directories.push(dir);
        Ok(())
    })?;
    for dir in directories {
        catalog::check_cancelled(cancelled)?;
        visit_child_directories(&dir, audit, true, cancelled, &mut visit)?;
    }
    Ok(())
}

impl StorageService {
    fn prioritize_catalog_paths(
        &self,
        paths: &mut [PathBuf],
        audit: bool,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<()> {
        if audit || paths.len() <= MAX_CATALOG_ENTRIES {
            return Ok(());
        }
        // Process possible hits before misses can evict them. This advisory
        // snapshot never skips a path or substitutes for catalog validation.
        let resident = self
            .state
            .try_lock()
            .map(|state| state.resident_catalog_paths())
            .unwrap_or_default();
        if resident.is_empty() {
            return Ok(());
        }
        let mut next = 0;
        for index in 0..paths.len() {
            if index % 128 == 0 {
                catalog::check_cancelled(cancelled)?;
            }
            if resident.contains(&paths[index]) {
                paths.swap(next, index);
                next += 1;
            }
        }
        Ok(())
    }

    pub(super) fn list(
        &self,
        root: &Path,
        workspace: Option<&Path>,
        audit: bool,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<SessionStorageResponse> {
        let _scan = lock_for_read(&self.catalog_scan, cancelled)?;
        // Full catalog scans still collect paths before validating journals:
        // audit error order and resident-first scheduling depend on that.
        let mut paths = Vec::new();
        visit_candidate_paths(root, workspace, audit, cancelled, |path| {
            paths.push(path);
            Ok(())
        })?;
        self.prioritize_catalog_paths(&mut paths, audit, cancelled)?;
        catalog::check_cancelled(cancelled)?;
        let mut result = Vec::new();
        for path in paths {
            let summary = self.catalog_summary(&path, audit, cancelled);
            // Unlike a damaged candidate in a normal list, cancellation ends
            // the whole scan. Never return a partial catalog as successful.
            catalog::check_cancelled(cancelled)?;
            if let Some(summary) = catalog_item(summary, audit)? {
                result.push(summary);
            }
        }
        // A commit can reorder sessions while the list is being built. Sort the
        // descriptors we actually return, not timestamps from discovery.
        sort_catalog(&mut result, |a, b| {
            catalog_order(&a.descriptor, &b.descriptor)
        });
        catalog::check_cancelled(cancelled)?;
        Ok(SessionStorageResponse::Sessions { sessions: result })
    }
}

impl State {
    pub(super) fn acquire(&mut self, session: SessionLocator) -> Result<SessionStorageResponse> {
        if let Some(writer) = self.writers.get_mut(&session) {
            return writer.issue_lease(session, self.kind, &mut self.suspended);
        }
        let input = locator::decode(&session)?;
        let descriptor = self.describe_input(&input)?;
        let path = &input.checked()?.path;
        crate::io::create_dir_all_durable(path.parent().context("session has no parent")?)?;
        let ownership = SessionWriteOwnership::acquire_slot(path)?;
        let mut control = super::control::load(path)?;
        let key = input.address()?;
        ensure!(
            key.incarnation == super::control::locator_incarnation(&control),
            "session locator incarnation is retired"
        );
        ensure!(
            !control.deletes.values().any(|d| !d.complete),
            "session has an unfinished deletion; reconcile it before writing"
        );
        let created = match std::fs::create_dir(path) {
            Ok(()) => true,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => false,
            Err(error) => return Err(error.into()),
        };
        identity::ensure_writable_identity(
            path,
            session.session_id,
            descriptor.parent_session_id,
            &descriptor.workspace_path,
            created,
        )?;
        std::fs::File::open(path.join(identity::SESSION_METADATA_FILE))?.sync_all()?;
        crate::io::sync_directory(path)?;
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
            super::control::save(path, &control)?;
            Some(receiver::initialize_empty(path, &descriptor, &mut control)?)
        } else {
            None
        };
        super::control::save(path, &control)?;
        #[cfg(all(unix, feature = "private-conversation"))]
        drop(genesis);
        // The durable generation is settled. Keep the ownership guard, not
        // the admission data and delete receipts, through history recovery.
        drop((control.deletes, descriptor, input));
        let physical = || WriterSource::Journal {
            journal: self.kind.backend(),
            head: None,
        };
        #[cfg(all(unix, feature = "private-conversation"))]
        let (backend, fold) = match control.conversation {
            Some(owner) => {
                let (backend, fold) =
                    conversation::WriterBackend::open(owner, &mut self.admission)?;
                (WriterSource::Conversation(backend), fold)
            }
            None if self.conversation_only => bail!("missing Conversation owner"),
            None => (physical(), None),
        };
        #[cfg(not(all(unix, feature = "private-conversation")))]
        let (backend, fold) = (physical(), None);
        let mut writer = Writer {
            generation: control.generation,
            tokens: HashSet::new(),
            _ownership: ownership,
            backend,
            fold,
        };
        if let Some(fold) = &mut writer.fold {
            fold.evict_history();
        }
        // Keep ownership through recovery, but never admit a failed writer.
        let key = session.clone();
        let response = writer.issue_lease(session, self.kind, &mut self.suspended)?;
        self.writers.insert(key, writer);
        Ok(response)
    }
}

impl Writer {
    fn issue_lease(
        &mut self,
        session: SessionLocator,
        kind: BackendKind,
        suspended: &mut Option<suspended::SuspendedWriter>,
    ) -> Result<SessionStorageResponse> {
        let revision = self.recovered_fold(&session, kind, suspended)?.revision();
        let lease = StorageWriterLease {
            session,
            token: Uuid::new_v4(),
            generation: self.generation,
        };
        self.tokens.insert(lease.token);
        Ok(SessionStorageResponse::Writer { lease, revision })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::Fixture;

    #[test]
    fn catalog_index_sort_preserves_discovery_order_for_equal_keys() {
        for len in [0, 1, 511, 512, 513, 4_096] {
            for (stride, rank_count) in [(0, 17), (1, len + 1), (117, 31), (61, 113)] {
                let mut rows: Vec<_> = (0..len)
                    .rev()
                    .map(|i| ((i * stride) % rank_count, i))
                    .collect();
                let mut expected = rows.clone();
                expected.sort_by_key(|row| row.0);
                sort_catalog(&mut rows, |a, b| a.0.cmp(&b.0));
                assert_eq!(rows, expected);
            }
        }
    }

    #[test]
    fn audit_propagates_the_same_directory_entry_error_everywhere() {
        use std::io::{Error, ErrorKind};
        let missing = || Err::<(), _>(Error::new(ErrorKind::PermissionDenied, "fixture"));
        assert!(catalog_item(missing(), false).unwrap().is_none());
        let error = catalog_item(missing(), true).unwrap_err();
        assert_eq!(
            error.downcast_ref::<Error>().unwrap().kind(),
            ErrorKind::PermissionDenied
        );
        assert_eq!(catalog_item(Ok::<_, Error>(3), true).unwrap(), Some(3));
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
                visit_candidate_paths(root.path(), None, audit, &|| false, |p| {
                    paths.push(p);
                    Ok(())
                })?;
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

    #[cfg(unix)]
    #[test]
    fn ordinary_leaf_discovery_avoids_extra_metadata_but_follows_directory_links() {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("sessions/workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let mut expected = Vec::new();
        for n in 0..128 {
            let dir = workspace.join(format!("chat-{n}"));
            std::fs::create_dir(&dir).unwrap();
            expected.push(dir);
        }
        std::fs::write(workspace.join("notes.txt"), b"local note").unwrap();
        let alias = workspace.join("alias");
        std::os::unix::fs::symlink(&expected[0], &alias).unwrap();
        expected.push(alias);
        expected.sort();
        for (audit, max_reads) in [(true, 131), (false, 2)] {
            DIRECTORY_METADATA_READS.set(0);
            let mut paths = Vec::new();
            visit_candidate_paths(root.path(), None, audit, &|| false, |p| {
                paths.push(p);
                Ok(())
            })
            .unwrap();
            paths.sort();
            assert_eq!(paths, expected);
            let reads = DIRECTORY_METADATA_READS.get();
            assert_eq!(reads, max_reads, "audit={audit}");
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
        f.service
            .prioritize_catalog_paths(&mut paths, true, &|| false)
            .unwrap();
        assert_eq!(paths, original, "audit preserves discovery order");
        f.service
            .prioritize_catalog_paths(&mut paths[1..], false, &|| false)
            .unwrap();
        assert_eq!(paths, original, "in-capacity scan needs no scheduling");

        let error = f
            .service
            .prioritize_catalog_paths(&mut paths, false, &|| true)
            .unwrap_err();
        assert_eq!(error.to_string(), "storage catalog scan canceled");
        assert_eq!(paths, original, "cancellation precedes advisory reordering");

        f.service
            .prioritize_catalog_paths(&mut paths, false, &|| false)
            .unwrap();
        assert_eq!(paths[0], cached);
        paths.sort();
        let mut expected = original;
        expected.sort();
        assert_eq!(paths, expected);
    }

    #[test]
    fn ordinary_candidate_discovery_does_not_queue_all_leaf_paths() {
        for kind in [BackendKind::Jsonl, BackendKind::Sqlite] {
            let f = Fixture::new(kind);
            let workspace = f.descriptor.local_path.as_ref().unwrap().parent().unwrap();
            for index in 0..384 {
                std::fs::create_dir(workspace.join(format!("empty-{index:04}"))).unwrap();
            }
            CANDIDATE_PATH_QUEUE.with(|count| count.set(0));
            crate::diagnostics::reset();
            let response = f
                .service
                .execute(SessionStorageRequest::ListCandidates {
                    config_root: f.root.path().into(),
                    workspace_path: Some(f.descriptor.workspace_path.clone()),
                })
                .unwrap();
            let SessionStorageResponse::Candidates { sessions } = response else {
                panic!("expected candidates");
            };
            assert_eq!(sessions.len(), 1);
            assert_eq!(sessions[0].session, f.descriptor.session);
            assert_eq!(crate::diagnostics::get().decoded, 0);
            CANDIDATE_PATH_QUEUE.with(|count| assert_eq!(count.get(), 0));
        }
    }
}
