//! Workspace path boundary retained from the existing patch module.
use std::{
    fs,
    io::ErrorKind,
    path::{Component, Path, PathBuf},
};

fn outside(workspace: &Path, path: &Path) -> String {
    format!(
        "path escapes workspace: {path:?}. Patch root: {workspace:?}. \
         Use a path inside this root without '..'. Shell permissions do not extend apply_patch."
    )
}

pub(super) fn checked_target_path(workspace: &Path, path: &Path) -> Result<PathBuf, String> {
    let relative = if path.is_absolute() {
        path.strip_prefix(workspace)
            .map_err(|_| outside(workspace, path))?
    } else {
        path
    };
    let clean = clean_relative_path(workspace, relative)?;
    let target = workspace.join(&clean);
    let mut current = workspace.to_path_buf();
    if let Some(parent) = clean.parent() {
        for component in parent.components() {
            let Component::Normal(part) = component else {
                return Err(outside(workspace, path));
            };
            current.push(part);
            match fs::symlink_metadata(&current) {
                Ok(metadata) if metadata.file_type().is_symlink() => {
                    return Err(format!(
                        "refusing to operate through symlink: {}",
                        current.display()
                    ));
                }
                Ok(metadata) if !metadata.is_dir() => {
                    return Err(format!(
                        "path parent is not a directory: {}",
                        current.display()
                    ));
                }
                Ok(_) => {}
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(format!("failed to inspect {}: {error}", current.display()));
                }
            }
        }
    }
    if let Ok(metadata) = fs::symlink_metadata(&target)
        && metadata.file_type().is_symlink()
    {
        return Err(format!(
            "refusing to operate on symlink path: {}",
            path.display()
        ));
    }
    Ok(target)
}

fn clean_relative_path(workspace: &Path, path: &Path) -> Result<PathBuf, String> {
    if path.is_absolute() {
        return Err(format!(
            "absolute patch paths are not allowed: {}",
            path.display()
        ));
    }
    let mut clean = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => clean.push(part),
            Component::CurDir => {}
            Component::ParentDir => {
                return Err(outside(workspace, path));
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(format!(
                    "absolute patch paths are not allowed: {}",
                    path.display()
                ));
            }
        }
    }
    if clean.as_os_str().is_empty() {
        return Err("patch path must not be empty".to_owned());
    }
    Ok(clean)
}
