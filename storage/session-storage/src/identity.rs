use std::{
    io::ErrorKind,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};

use proteus_contracts::domain::SessionId;

use proteus_contracts::storage::journal::JOURNAL_SCHEMA_VERSION;

pub(crate) const SESSION_METADATA_FILE: &str = "session.json";
const SESSION_SCHEMA_VERSION: u32 = 4;
const SHORT_SESSION_ID_MODULUS: u128 = 10_000_000_000;
const SHORT_SESSION_ID_LEN: usize = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ResolvedSessionIdentity {
    pub session_id: SessionId,
    pub parent_session_id: Option<SessionId>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SessionMetadata<Workspace = PathBuf> {
    schema_version: u32,
    session_id: SessionId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    parent_session_id: Option<SessionId>,
    workspace_path: Workspace,
    journal_schema_version: u32,
}

fn short_session_number(session_id: SessionId) -> u128 {
    session_id.as_u128() % SHORT_SESSION_ID_MODULUS
}

pub(crate) fn short_session_directory_name(session_id: SessionId) -> String {
    format!("{:010}", short_session_number(session_id))
}

pub(crate) fn matches_short_session_directory_name(name: &str, session_id: SessionId) -> bool {
    parse_short_session_number(name) == Some(short_session_number(session_id))
}

pub(crate) fn validate_new_session_target(
    session_dir: &Path,
    session_id: SessionId,
) -> Result<bool> {
    match std::fs::symlink_metadata(session_dir) {
        Ok(_) => {
            let existing = resolve_session_identity(session_dir)?;
            if existing.session_id != session_id {
                bail!(
                    "short session directory collision at {}: existing session {}, new session {}",
                    session_dir.display(),
                    existing.session_id,
                    session_id
                );
            }
            Ok(false)
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(true),
        Err(error) => Err(error)
            .with_context(|| format!("failed to inspect session target {}", session_dir.display())),
    }
}

pub(crate) fn resolve_session_identity(session_dir: &Path) -> Result<ResolvedSessionIdentity> {
    let filesystem_metadata = std::fs::metadata(session_dir).with_context(|| {
        format!(
            "failed to inspect session directory {}",
            session_dir.display()
        )
    })?;
    if !filesystem_metadata.is_dir() {
        bail!("session path is not a directory: {}", session_dir.display());
    }

    let name = session_dir
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| {
            anyhow!(
                "session directory must have a UTF-8 basename: {}",
                session_dir.display()
            )
        })?;

    let Some(number) = parse_short_session_number(name) else {
        bail!(
            "session directory basename must be a 10-digit id for session schema v4: {}",
            session_dir.display()
        );
    };
    let path = metadata_path(session_dir);
    let metadata = read_optional_metadata(&path)?.ok_or_else(|| {
        anyhow!(
            "10-digit session directory requires metadata: {}",
            path.display()
        )
    })?;
    let expected_id = short_session_number(metadata.session_id);
    if number != expected_id {
        bail!(
            "session directory basename {name} does not match session {} short id {expected_id:010}: {}",
            metadata.session_id,
            session_dir.display()
        );
    }
    Ok(metadata)
}

pub(crate) fn ensure_writable_identity(
    session_dir: &Path,
    session_id: SessionId,
    parent_session_id: Option<SessionId>,
    workspace_path: &Path,
    directory_was_created: bool,
) -> Result<()> {
    let path = metadata_path(session_dir);
    match read_optional_metadata(&path)? {
        Some(metadata) => {
            if metadata.session_id != session_id {
                bail!(
                    "short session directory collision at {}: metadata belongs to {}, attempted {}",
                    session_dir.display(),
                    metadata.session_id,
                    session_id
                );
            }
            anyhow::ensure!(
                metadata.parent_session_id == parent_session_id,
                "session parent identity changed"
            );
            Ok(())
        }
        None => {
            if !directory_was_created && directory_has_entries(session_dir)? {
                bail!(
                    "short session directory is missing required metadata and already contains data: {}",
                    session_dir.display()
                );
            }
            write_metadata(&path, session_id, parent_session_id, workspace_path)
        }
    }
}

fn parse_short_session_number(name: &str) -> Option<u128> {
    if name.len() != SHORT_SESSION_ID_LEN {
        return None;
    }
    // Exactly ten ASCII digits: this is the same fixed-width spelling
    // produced by the formatter, including any leading zeroes.
    name.bytes().try_fold(0, |number, byte| {
        byte.is_ascii_digit()
            .then(|| number * 10 + u128::from(byte - b'0'))
    })
}

fn metadata_path(session_dir: &Path) -> PathBuf {
    session_dir.join(SESSION_METADATA_FILE)
}

fn read_optional_metadata(path: &Path) -> Result<Option<ResolvedSessionIdentity>> {
    match std::fs::read_to_string(path) {
        Ok(content) => parse_session_identity(path, &content).map(Some),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("failed to read {}", path.display())),
    }
}

fn parse_session_identity(path: &Path, content: &str) -> Result<ResolvedSessionIdentity> {
    // serde can decode structs from positional arrays too; the persisted
    // format has always required an object with a named schema_version.
    if content.trim_start().starts_with('{')
        && let Ok(metadata) =
            serde_json::from_str::<SessionMetadata<crate::io::BorrowedText<'_>>>(content)
        && metadata.schema_version == SESSION_SCHEMA_VERSION
    {
        return validate_metadata(path, metadata);
    }
    // Keep legacy duplicate-key handling and schema/error precedence.
    parse_legacy_metadata(path, content)
}

fn parse_legacy_metadata(path: &Path, content: &str) -> Result<ResolvedSessionIdentity> {
    let value: serde_json::Value = serde_json::from_str(content)
        .with_context(|| format!("failed to parse {}", path.display()))?;
    let schema_version = value
        .get("schema_version")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| {
            anyhow!(
                "session metadata in {} is missing schema_version",
                path.display()
            )
        })?;
    if schema_version != u64::from(SESSION_SCHEMA_VERSION) {
        bail!(
            "unsupported session schema_version {} in {}; expected {}",
            schema_version,
            path.display(),
            SESSION_SCHEMA_VERSION
        );
    }
    let metadata: SessionMetadata = serde_json::from_value(value)
        .with_context(|| format!("failed to parse {}", path.display()))?;
    validate_metadata(path, metadata)
}

fn validate_metadata<Workspace>(
    path: &Path,
    metadata: SessionMetadata<Workspace>,
) -> Result<ResolvedSessionIdentity> {
    anyhow::ensure!(
        metadata.parent_session_id != Some(metadata.session_id),
        "session cannot be its own parent"
    );
    if metadata.journal_schema_version != JOURNAL_SCHEMA_VERSION {
        bail!(
            "unsupported journal_schema_version {} in {}; expected {}",
            metadata.journal_schema_version,
            path.display(),
            JOURNAL_SCHEMA_VERSION
        );
    }
    Ok(ResolvedSessionIdentity {
        session_id: metadata.session_id,
        parent_session_id: metadata.parent_session_id,
    })
}

fn directory_has_entries(session_dir: &Path) -> Result<bool> {
    let mut entries = std::fs::read_dir(session_dir)
        .with_context(|| format!("failed to read {}", session_dir.display()))?;
    entries
        .next()
        .transpose()
        .map(|entry| entry.is_some())
        .map_err(Into::into)
}

fn write_metadata(
    path: &Path,
    session_id: SessionId,
    parent_session_id: Option<SessionId>,
    workspace_path: &Path,
) -> Result<()> {
    let metadata = SessionMetadata {
        schema_version: SESSION_SCHEMA_VERSION,
        session_id,
        parent_session_id,
        workspace_path,
        journal_schema_version: JOURNAL_SCHEMA_VERSION,
    };
    let mut content = serde_json::to_vec_pretty(&metadata)?;
    content.push(b'\n');
    std::fs::write(path, content).with_context(|| format!("failed to write {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use proteus_contracts::domain::new_session_id;
    use serde_json::json;

    #[test]
    fn direct_metadata_read_preserves_values_and_legacy_errors() {
        let id = new_session_id();
        let parent = new_session_id();
        let path = Path::new("session.json");
        let workspace_path = PathBuf::from(r#"/tmp/проект"\tab"#);
        let good = serde_json::to_string_pretty(&SessionMetadata {
            schema_version: SESSION_SCHEMA_VERSION,
            session_id: id,
            parent_session_id: Some(parent),
            workspace_path: workspace_path.clone(),
            journal_schema_version: JOURNAL_SCHEMA_VERSION,
        })
        .unwrap();
        let with_field = |name: &str, value: serde_json::Value| {
            let mut input: serde_json::Value = serde_json::from_str(&good).unwrap();
            input
                .as_object_mut()
                .unwrap()
                .insert(name.to_owned(), value);
            input.to_string()
        };
        let without_field = |name: &str| {
            let mut input: serde_json::Value = serde_json::from_str(&good).unwrap();
            input.as_object_mut().unwrap().remove(name);
            input.to_string()
        };
        let wrong_version = with_field("schema_version", json!(5));
        let inputs = [
            format!("\n\t{good}"),
            without_field("parent_session_id"),
            without_field("schema_version"),
            with_field("parent_session_id", json!(null)),
            with_field("parent_session_id", json!(id)),
            with_field("journal_schema_version", json!(0)),
            with_field("unexpected", json!(null)),
            wrong_version.clone(),
            with_field("schema_version", json!(4294967296_u64)),
            with_field("schema_version", json!(-0.0)),
            with_field("schema_version", json!(4.0)),
            with_field("schema_version", json!("4")),
            format!(r#"{{"schema_version":5,{}"#, &good[1..]),
            format!(r#"{{"schema_version":4,{}"#, &wrong_version[1..]),
            format!(r#"{{"session_id":null,{}"#, &good[1..]),
            format!(r#"{{"unexpected":null,{}"#, &wrong_version[1..]),
            json!([
                SESSION_SCHEMA_VERSION,
                id,
                parent,
                workspace_path,
                JOURNAL_SCHEMA_VERSION
            ])
            .to_string(),
            format!("{good} null"),
        ];
        let normalized =
            |result: Result<ResolvedSessionIdentity>| result.map_err(|error| format!("{error:#}"));
        for input in &inputs {
            assert_eq!(
                normalized(parse_session_identity(path, input)),
                normalized(parse_legacy_metadata(path, input)),
                "{input}"
            );
        }
        assert!(parse_session_identity(path, &good).is_ok());
        assert!(parse_session_identity(path, &inputs[1]).is_ok());
    }

    #[test]
    fn resolving_a_session_checks_the_directory_and_metadata_together() {
        let root = tempfile::tempdir().unwrap();
        let id = SessionId::from_u128(1);
        let legacy = root.path().join(id.to_string());
        let dir = root.path().join("0000000002");
        std::fs::create_dir(&legacy).unwrap();
        std::fs::create_dir(&dir).unwrap();
        let reject = |dir: &Path, reason: &str| {
            let error = resolve_session_identity(dir).unwrap_err();
            assert!(error.to_string().contains(reason), "{error:#}");
        };
        reject(&legacy, "must be a 10-digit id");
        reject(&dir, "requires metadata");
        for (schema, journal, reason) in [
            (3, 1, "unsupported session schema_version 3"),
            (
                SESSION_SCHEMA_VERSION,
                99,
                "unsupported journal_schema_version 99",
            ),
            (
                SESSION_SCHEMA_VERSION,
                JOURNAL_SCHEMA_VERSION,
                "does not match session",
            ),
        ] {
            let metadata = json!({
                "schema_version": schema,
                "session_id": id,
                "workspace_path": "workspace",
                "journal_schema_version": journal
            });
            std::fs::write(metadata_path(&dir), metadata.to_string()).unwrap();
            reject(&dir, reason);
        }
    }

    #[test]
    fn written_metadata_resolves_under_the_short_directory_name() {
        let root = tempfile::tempdir().unwrap();
        let id = SessionId::from_u128(10_000_000_001);
        let dir = root.path().join(short_session_directory_name(id));
        assert_eq!(dir.file_name().unwrap(), "0000000001");
        std::fs::create_dir(&dir).unwrap();
        ensure_writable_identity(&dir, id, None, root.path(), true).unwrap();
        let identity = resolve_session_identity(&dir).unwrap();
        assert_eq!(identity.session_id, id);
        assert_eq!(identity.parent_session_id, None);
        let metadata: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.join(SESSION_METADATA_FILE)).unwrap())
                .unwrap();
        assert_eq!(metadata["schema_version"], SESSION_SCHEMA_VERSION);
        assert_eq!(metadata["journal_schema_version"], JOURNAL_SCHEMA_VERSION);
    }
}
