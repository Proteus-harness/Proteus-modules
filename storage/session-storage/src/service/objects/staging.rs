//! Content-addressed media is published exactly once. A failed stage can only
//! discard its own temporary file. Never unlink a published hash on a late error.
use anyhow::{Context, Result, ensure};
#[cfg(target_os = "linux")]
use std::fs::File;
use std::{io::Write, path::Path};

pub(super) struct Staged(Stage);

enum Stage {
    Named(NamedStage),
    #[cfg(target_os = "linux")]
    Anonymous(AnonymousStage),
}

fn checked_parent(path: &Path) -> Result<&Path> {
    let parent = path.parent().context("missing attachment directory")?;
    crate::io::create_dir_all_durable(parent)?;
    ensure!(
        std::fs::symlink_metadata(parent)?.is_dir() && parent.canonicalize()? == parent,
        "invalid attachment directory"
    );
    Ok(parent)
}

pub(super) fn prepare(path: &Path, bytes: &[u8]) -> Result<Staged> {
    let parent = checked_parent(path)?;
    #[cfg(target_os = "linux")]
    if let Some(stage) = prepare_anonymous(parent, |file| file.write_all(bytes))? {
        return Ok(Staged(Stage::Anonymous(stage)));
    }
    Ok(Staged(Stage::Named(prepare_named(parent, |file| {
        file.write_all(bytes)
    })?)))
}

impl Staged {
    pub(super) fn publish(self, path: &Path) -> Result<()> {
        match self.0 {
            Stage::Named(stage) => stage.publish(path),
            #[cfg(target_os = "linux")]
            Stage::Anonymous(mut stage) => {
                if stage.link(path)? {
                    return Ok(());
                }
                // Some filesystems can create an anonymous inode but cannot
                // link it. Fall back without retaining the original blob bytes.
                use std::io::Seek as _;
                let parent = checked_parent(path)?;
                stage.file.rewind()?;
                prepare_named(parent, |file| {
                    std::io::copy(&mut stage.file, file).map(|_| ())
                })?
                .publish(path)
            }
        }
    }
}

struct NamedStage(Option<tempfile::NamedTempFile>);

impl Drop for NamedStage {
    fn drop(&mut self) {
        if let Some(stage) = self.0.take() {
            discard_named(stage);
        }
    }
}

impl NamedStage {
    fn publish(mut self, path: &Path) -> Result<()> {
        #[cfg(unix)]
        {
            let file = self.0.as_ref().expect("unpublished stage");
            record_store::check_same_lock(file.path(), file.as_file())
                .context("attachment stage moved")?;
        }
        match self
            .0
            .take()
            .expect("unpublished stage")
            .persist_noclobber(path)
        {
            Ok(_file) => {
                #[cfg(unix)]
                record_store::check_same_lock(path, &_file)
                    .context("published attachment moved")?;
                crate::io::sync_directory(path.parent().context("missing attachment directory")?)
            }
            Err(error) => {
                discard_named(error.file);
                Err(error.error.into())
            }
        }
    }
}

fn prepare_named(
    parent: &Path,
    write: impl FnOnce(&mut std::fs::File) -> std::io::Result<()>,
) -> Result<NamedStage> {
    let mut stage = tempfile::Builder::new()
        .prefix(".storage-")
        .suffix(".tmp")
        .tempfile_in(parent)?;
    // Never let a plain path destructor remove an unrelated replacement.
    stage.disable_cleanup(true);
    let mut stage = NamedStage(Some(stage));
    let file = stage.0.as_mut().expect("unpublished stage").as_file_mut();
    write(file)?;
    file.sync_all()?;
    Ok(stage)
}

fn discard_named(stage: tempfile::NamedTempFile) {
    if record_store::check_same_lock(stage.path(), stage.as_file()).is_ok() {
        let _ = stage.close();
    }
}

#[cfg(target_os = "linux")]
struct AnonymousStage {
    directory: File,
    file: File,
}

#[cfg(target_os = "linux")]
fn prepare_anonymous(
    parent: &Path,
    write: impl FnOnce(&mut File) -> std::io::Result<()>,
) -> Result<Option<AnonymousStage>> {
    use rustix::fs::{self, Mode, OFlags};
    use rustix::io::Errno;

    let directory = File::from(fs::open(
        parent,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?);
    let mut file = match fs::openat(
        &directory,
        ".",
        OFlags::TMPFILE | OFlags::RDWR | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    ) {
        Ok(fd) => File::from(fd),
        Err(Errno::NOTSUP | Errno::ISDIR | Errno::INVAL | Errno::NOENT) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    // Before linkat there is no directory entry to clean up or race against.
    // Dropping the descriptor (including process death) frees this inode.
    write(&mut file)?;
    file.sync_all()?;
    Ok(Some(AnonymousStage { directory, file }))
}

#[cfg(target_os = "linux")]
impl AnonymousStage {
    fn link(&self, path: &Path) -> Result<bool> {
        use rustix::fs::{self, AtFlags};
        use rustix::io::Errno;
        use std::os::fd::AsRawFd;

        let name = path.file_name().context("missing attachment hash")?;
        let result = fs::linkat(&self.file, "", &self.directory, name, AtFlags::EMPTY_PATH);
        match result {
            Ok(()) => {}
            Err(Errno::NOENT | Errno::PERM | Errno::ACCESS | Errno::INVAL) => {
                // Unprivileged kernels can try publishing this exact open
                // inode via the process descriptor, as in the original path.
                let fd = format!("/proc/self/fd/{}", self.file.as_raw_fd());
                match fs::linkat(fs::CWD, fd, &self.directory, name, AtFlags::SYMLINK_FOLLOW) {
                    Ok(()) => {}
                    Err(Errno::NOENT | Errno::PERM | Errno::ACCESS | Errno::NOTSUP) => {
                        return Ok(false);
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            Err(error) => return Err(error.into()),
        }
        self.directory.sync_all()?;
        record_store::check_same_lock(path, &self.file).context("published attachment moved")?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn publish_named(parent: &Path, path: &Path, bytes: &[u8]) -> Result<()> {
        prepare_named(parent, |file| file.write_all(bytes))?.publish(path)
    }

    #[cfg(target_os = "linux")]
    fn publish_anonymous(
        parent: &Path,
        path: &Path,
        write: impl FnOnce(&mut File) -> std::io::Result<()>,
    ) -> Result<bool> {
        match prepare_anonymous(parent, write)? {
            Some(stage) => stage.link(path),
            None => Ok(false),
        }
    }

    #[cfg(unix)]
    #[test]
    fn prepared_named_stage_reclaims_only_its_unpublished_object_on_rejection() {
        let root = tempfile::tempdir().unwrap();
        let accepted = root.path().join("accepted");
        fs::write(&accepted, b"keep the existing object").unwrap();
        let stage = prepare_named(root.path(), |file| file.write_all(b"pending request")).unwrap();
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 2);
        drop(stage);
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
        assert_eq!(fs::read(&accepted).unwrap(), b"keep the existing object");
    }

    #[cfg(unix)]
    #[test]
    fn named_stage_preserves_the_winner_and_discards_only_its_own_failed_write() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("winner");
        let other = root.path().join(".storage-foreign.tmp");
        fs::write(&other, b"another upload").unwrap();
        publish_named(root.path(), &path, b"winner").unwrap();
        assert!(publish_named(root.path(), &path, b"late").is_err());
        assert_eq!(fs::read(&path).unwrap(), b"winner");
        assert_eq!(fs::read(other).unwrap(), b"another upload");
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn named_stage_declines_cleanup_after_replacement() {
        let root = tempfile::tempdir().unwrap();
        let mut file = tempfile::NamedTempFile::new_in(root.path()).unwrap();
        file.disable_cleanup(true);
        let name = file.path().to_owned();
        let moved = root.path().join("moved");
        fs::rename(&name, &moved).unwrap();
        fs::write(&name, b"replacement").unwrap();
        discard_named(file);
        assert_eq!(fs::read(name).unwrap(), b"replacement");
        assert!(moved.exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn anonymous_stage_has_no_name_on_failure_and_cannot_replace_a_racing_upload() {
        use std::os::unix::fs::MetadataExt;
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("winner");
        let failed = publish_anonymous(root.path(), &path, |file| {
            file.write_all(b"partial")?;
            assert_eq!(file.metadata()?.nlink(), 0);
            assert_eq!(fs::read_dir(root.path())?.count(), 0);
            Err(std::io::Error::other("failure before publication"))
        });
        if matches!(failed, Ok(false)) {
            // Filesystems without O_TMPFILE use the separately tested fallback.
            eprintln!("anonymous staging unavailable on this filesystem");
            return;
        }
        assert!(
            failed
                .unwrap_err()
                .to_string()
                .contains("failure before publication")
        );
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);
        let result = publish_anonymous(root.path(), &path, |file| {
            file.write_all(b"late")?;
            fs::write(&path, b"winner")
        });
        assert!(result.is_err());
        assert_eq!(fs::read(&path).unwrap(), b"winner");
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
        let new = root.path().join("new");
        if publish_anonymous(root.path(), &new, |file| file.write_all(b"complete")).unwrap() {
            assert_eq!(fs::metadata(&new).unwrap().nlink(), 1);
            assert_eq!(fs::read(new).unwrap(), b"complete");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn worker_exit_reclaims_anonymous_stage_without_a_cleanup_handler() {
        use std::{
            os::unix::fs::MetadataExt,
            process::{self, Command},
        };
        const CHILD: &str = "PROTEUS_TEST_EXIT_DURING_ANONYMOUS_UPLOAD";
        if std::env::var_os(CHILD).is_some() {
            let dir = std::env::current_dir().unwrap();
            let result = publish_anonymous(&dir, &dir.join("new"), |file| {
                file.write_all(b"partial upload")?;
                assert_eq!(file.metadata()?.nlink(), 0);
                // Exit without unwinding Rust drop handlers.
                process::exit(71)
            })
            .unwrap();
            assert!(!result);
            process::exit(77);
        }
        let root = tempfile::tempdir().unwrap();
        let existing = root.path().join(".storage-another-owner.tmp");
        fs::write(&existing, b"unrelated").unwrap();
        let test = concat!(
            module_path!(),
            "::worker_exit_reclaims_anonymous_stage_without_a_cleanup_handler"
        )
        .split_once("::")
        .unwrap()
        .1;
        let output = Command::new(std::env::current_exe().unwrap())
            .current_dir(root.path())
            .env(CHILD, "1")
            .args(["--exact", test, "--nocapture"])
            .output()
            .unwrap();
        if output.status.code() == Some(77) {
            eprintln!("anonymous staging unavailable on this filesystem");
            return;
        }
        assert_eq!(output.status.code(), Some(71), "{output:?}");
        assert_eq!(fs::read(existing).unwrap(), b"unrelated");
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
    }
}
