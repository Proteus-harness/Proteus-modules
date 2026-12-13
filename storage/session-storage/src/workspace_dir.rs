use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use proteus_session_semantics::workspace_name;

pub fn encode_workspace_path(path: &Path) -> Result<String> {
    let canonical = std::fs::canonicalize(path).ok();
    let path = canonical.as_deref().unwrap_or(path);
    if !path.is_absolute() {
        bail!("workspace path must be absolute: {}", path.display());
    }

    let components = path.components().filter_map(|component| match component {
        Component::RootDir | Component::CurDir => None,
        Component::Normal(part) => Some(part.to_str().ok_or_else(|| {
            anyhow!(
                "workspace path contains a non-UTF-8 component: {}",
                path.display()
            )
        })),
        Component::ParentDir | Component::Prefix(_) => Some(Err(anyhow!(
            "unsupported workspace path: {}",
            path.display()
        ))),
    });
    workspace_name::encode(components, path.as_os_str().len())
}

pub fn decode_workspace_path(encoded: &str) -> Result<PathBuf> {
    let mut path = PathBuf::from("/");
    workspace_name::visit_components(encoded, |encoded_part, part| {
        let mut components = Path::new(part).components();
        if !matches!(components.next(), Some(Component::Normal(_))) || components.next().is_some() {
            bail!("invalid encoded workspace path component {encoded_part:?}");
        }
        path.push(part);
        Ok(())
    })?;

    let canonical = std::fs::canonicalize(&path)
        .with_context(|| format!("encoded workspace path does not exist: {}", path.display()))?;
    let canonical_encoded = encode_workspace_path(&canonical)?;
    if canonical_encoded != encoded {
        bail!(
            "workspace directory name {encoded:?} is not canonical for {} (expected {canonical_encoded:?})",
            canonical.display()
        );
    }
    Ok(canonical)
}

pub(crate) fn workspace_path_from_session_dir(session_dir: &Path) -> Result<PathBuf> {
    let workspace_dir = session_dir.parent().ok_or_else(|| {
        anyhow!(
            "session directory has no workspace parent: {}",
            session_dir.display()
        )
    })?;
    let encoded = workspace_dir
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| {
            anyhow!(
                "session workspace directory must have a UTF-8 name: {}",
                workspace_dir.display()
            )
        })?;
    decode_workspace_path(encoded)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn workspace_encoding_preserves_canonical_name_for_escapes_and_unicode() {
        let parent = tempfile::tempdir().unwrap();
        let base = encode_workspace_path(parent.path()).unwrap();
        let real = parent
            .path()
            .join("ordinary.alpha")
            .join("исследование_日本語")
            .join("percent% | 🤖 room");
        std::fs::create_dir_all(&real).unwrap();
        let exact = format!(
            "{base}|ordinary.alpha|исследование_日本語|percent%25%20%7C%20%F0%9F%A4%96%20room"
        );
        assert_eq!(encode_workspace_path(&real).unwrap(), exact);
        assert_eq!(
            decode_workspace_path(&exact).unwrap(),
            std::fs::canonicalize(&real).unwrap(),
        );
        let alias = parent.path().join("alias");
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        assert_eq!(encode_workspace_path(&alias).unwrap(), exact);
        assert_eq!(encode_workspace_path(Path::new("/")).unwrap(), "%2F");
        assert_eq!(decode_workspace_path("%2F").unwrap(), Path::new("/"));
        for (name, reason) in [
            ("%41", "workspace component is not canonically encoded:"),
            ("%2f", "invalid percent escape in workspace component"),
            ("%FF", "workspace component is not valid UTF-8:"),
            ("%2F", "invalid encoded workspace path component"),
            (".", "invalid encoded workspace path component"),
            ("..", "invalid encoded workspace path component"),
        ] {
            assert_eq!(
                decode_workspace_path(&format!("{base}|{name}"))
                    .unwrap_err()
                    .to_string(),
                format!("{reason} {name:?}")
            );
        }
    }
}
