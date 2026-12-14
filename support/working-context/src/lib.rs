//! Shared private directory for the working-context hook and the shell.
use sha2::{Digest, Sha256};
use std::{
    env, fs,
    io::{self, ErrorKind},
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::{Path, PathBuf},
};

fn private_dir(path: &Path) -> io::Result<()> {
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Err(error) if error.kind() != ErrorKind::AlreadyExists => return Err(error),
        _ => (),
    }
    let stat = fs::symlink_metadata(path)?;
    if !stat.is_dir()
        || stat.uid() != rustix::process::geteuid().as_raw()
        || stat.mode() & 0o077 != 0
    {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "context directory must be private",
        ));
    }
    Ok(())
}

pub fn session_dir(cwd: &Path, session: &str) -> io::Result<PathBuf> {
    let base = env::var_os("PROTEUS_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            env::var_os("HOME").map(|p| PathBuf::from(p).join(".local/state/Proteus-harness"))
        })
        .ok_or_else(|| io::Error::new(ErrorKind::NotFound, "no context data directory"))?;
    create_under(&base, cwd, session)
}

fn create_under(base: &Path, cwd: &Path, session: &str) -> io::Result<PathBuf> {
    if !base.is_absolute()
        || session.is_empty()
        || session.len() > 64
        || !session.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
    {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "invalid context location",
        ));
    }
    let work = cwd.canonicalize()?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(base)?;
    let home = base.canonicalize()?.join("working-context");
    private_dir(&home)?;
    let hash = Sha256::digest(work.as_os_str().as_encoded_bytes());
    let project = home.join(hex::encode(hash));
    private_dir(&project)?;
    let path = project.join(session);
    private_dir(&path)?;
    for child in ["work", "archive", "archive/blocks"] {
        private_dir(&path.join(child))?;
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn private_project_siblings_reject_aliases_and_traversal() {
        let store = tempfile::tempdir().unwrap();
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let path = |work: &Path, id: &str| create_under(store.path(), work, id);
        let root = path(a.path(), "a1").unwrap();
        assert_eq!(root.parent(), path(a.path(), "b2").unwrap().parent());
        assert_ne!(root, path(b.path(), "a1").unwrap());
        assert!(path(a.path(), "../a1").is_err());
        assert!(root.join("archive/blocks").is_dir());
        assert_eq!(fs::metadata(&root).unwrap().mode() & 0o777, 0o700);
        fs::remove_dir(root.join("work")).unwrap();
        std::os::unix::fs::symlink(b.path(), root.join("work")).unwrap();
        assert!(path(a.path(), "a1").is_err());
    }
}
