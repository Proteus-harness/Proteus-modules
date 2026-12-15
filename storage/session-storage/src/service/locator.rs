//! Opaque, stable reservation identity. No process-local pending table is required.
use super::*;
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Key<P = PathBuf> {
    version: u32,
    pub path: P,
    pub workspace: P,
    pub parent_session_id: Option<SessionId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incarnation: Option<Uuid>,
}
pub(super) fn make(
    path: &Path,
    workspace: &Path,
    id: SessionId,
    parent_session_id: Option<SessionId>,
    incarnation: Option<Uuid>,
) -> Result<SessionLocator> {
    let key = serde_json::to_string(&Key {
        version: 1,
        path,
        workspace,
        parent_session_id,
        incarnation,
    })?;
    Ok(SessionLocator {
        session_id: id,
        key,
    })
}

// The wire key is immutable during one request. The filesystem and the
// owner are not: resolve them again at each original observation point.
pub(super) struct Input<S = SessionLocator> {
    session: S,
    key: Key,
}

pub(super) fn decode<S: std::borrow::Borrow<SessionLocator>>(source: S) -> Result<Input<S>> {
    let session = source.borrow();
    ensure!(
        session.key.len() <= 64 * 1024,
        "storage locator exceeds maximum"
    );
    let key: Key =
        serde_json::from_str(&session.key).context("invalid opaque storage session locator")?;
    ensure!(key.version == 1, "unsupported storage locator version");
    ensure!(
        key.parent_session_id != Some(session.session_id),
        "session cannot be its own parent"
    );
    Ok(Input {
        session: source,
        key,
    })
}

impl<S: std::borrow::Borrow<SessionLocator>> Input<S> {
    pub(super) fn session(&self) -> &SessionLocator {
        self.session.borrow()
    }

    // This checks the address only. A caller holding the slot may need
    // the full ledger for receipts, not a provisional owner observation.
    pub(super) fn address(&self) -> Result<&Key> {
        let key = &self.key;
        let session = self.session();
        ensure!(
            canonicalize_unmaterialized_path(&key.path)? == key.path,
            "noncanonical storage session path"
        );
        ensure!(
            std::fs::canonicalize(&key.workspace)? == key.workspace,
            "noncanonical storage workspace path"
        );
        ensure!(
            key.path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| identity::matches_short_session_directory_name(
                    name,
                    session.session_id
                )),
            "storage locator id/path mismatch"
        );
        ensure!(
            workspace_dir::workspace_path_from_session_dir(&key.path)? == key.workspace,
            "storage locator workspace/path mismatch"
        );
        Ok(key)
    }

    pub(super) fn check_identity(&self, incarnation: Option<Uuid>) -> Result<()> {
        let key = &self.key;
        let session = self.session();
        ensure!(
            key.incarnation == incarnation,
            "session locator incarnation is retired"
        );
        if !key.path.try_exists()? {
            return Ok(());
        }
        let identity = identity::resolve_session_identity(&key.path)?;
        ensure!(
            identity.session_id == session.session_id
                && identity.parent_session_id == key.parent_session_id,
            "session locator identity changed"
        );
        Ok(())
    }

    pub(super) fn into_path(self) -> PathBuf {
        self.key.path
    }
}

impl Input {
    pub(super) fn into_session(self) -> SessionLocator {
        self.session
    }
}
