//! Atomic writes, bounded reads, and digests for local storage objects.
pub use crate::digest_hex::{append_digest_hex, digest_hex, digest_matches, lower_hex_matches};
use crate::{create_dir_all_durable, sync_directory};
use anyhow::{Context, Result, bail, ensure};
use ring::digest::{SHA256, digest};
use std::{
    fs::{File, OpenOptions},
    io::{Read, Write},
    path::Path,
};

pub fn sha256_hex(bytes: &[u8]) -> String {
    digest_hex(digest(&SHA256, bytes))
}

pub fn sha256_matches(bytes: &[u8], expected: &str) -> bool {
    digest_matches(digest(&SHA256, bytes), expected)
}

pub fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().context("storage object has no parent")?;
    create_dir_all_durable(parent)?;
    let temp = parent.join(format!(".storage-{}.tmp", uuid::Uuid::new_v4()));
    publish_staged(&temp, path, bytes)?;
    // Once renamed, a failed directory sync must not unlink a new occupant
    // of the former staging name.
    sync_directory(parent)
}

fn publish_staged(temp: &Path, path: &Path, bytes: &[u8]) -> Result<()> {
    // A failed create_new never acquired this name in the first place.
    let mut file = OpenOptions::new().create_new(true).write(true).open(temp)?;
    let result = file
        .write_all(bytes)
        .and_then(|()| file.sync_all())
        .and_then(|()| std::fs::rename(temp, path));
    #[cfg(unix)]
    if result.is_err() {
        discard_owned_stage(temp, &file);
    }
    result.map_err(Into::into)
}

#[cfg(unix)]
fn discard_owned_stage(temp: &Path, file: &File) {
    use std::os::unix::fs::MetadataExt;
    let (Ok(named), Ok(opened)) = (std::fs::symlink_metadata(temp), file.metadata()) else {
        return;
    };
    if named.is_file()
        && named.nlink() == 1
        && opened.nlink() == 1
        && (named.dev(), named.ino()) == (opened.dev(), opened.ino())
    {
        let _ = std::fs::remove_file(temp);
    }
}

fn open_regular(path: &Path) -> Result<File> {
    open_regular_with_metadata(path).map(|(file, _)| file)
}

fn open_regular_with_metadata(path: &Path) -> Result<(File, std::fs::Metadata)> {
    let file = File::open(path)?;
    let metadata = file.metadata()?;
    ensure!(metadata.is_file(), "storage object must be a regular file");
    Ok((file, metadata))
}

/// Compare an existing object without retaining a second copy. Read through to
/// EOF (or maximum + 1) even after a mismatch so size and I/O errors still win.
pub fn bounded_file_eq(path: &Path, expected: &[u8], maximum: usize) -> Result<bool> {
    let mut file = open_regular(path)?.take(maximum as u64 + 1);
    let mut buffer = [0; 16 * 1024];
    let mut remaining = Some(expected);
    let mut total = 0;
    loop {
        let count = match file.read(&mut buffer) {
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if count == 0 {
            break;
        }
        total += count;
        remaining = remaining.and_then(|rest| rest.strip_prefix(&buffer[..count]));
    }
    ensure!(total <= maximum, "storage object exceeds {maximum} bytes");
    Ok(remaining == Some(&[]))
}

/// Fill the caller's buffer, then count any trailing bytes through EOF or
/// maximum + 1. Preserve late I/O and limit errors before the caller checks size.
pub fn bounded_read_into(path: &Path, maximum: usize, output: &mut [u8]) -> Result<usize> {
    read_bounded_into(open_regular(path)?, maximum, output)
}

fn read_bounded_into(reader: impl Read, maximum: usize, output: &mut [u8]) -> Result<usize> {
    let mut reader = reader.take(maximum as u64 + 1);
    let mut read = |buffer: &mut [u8]| loop {
        match reader.read(buffer) {
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            result => break result,
        }
    };
    let mut total = 0;
    while total < output.len() {
        let count = read(&mut output[total..])?;
        if count == 0 {
            break;
        }
        total += count;
    }
    // On an exact fill, check for EOF without allocating a discard buffer.
    if total == output.len() && read(&mut [0])? != 0 {
        total += 1;
        let mut trailing = [0; 8 * 1024];
        loop {
            let count = read(&mut trailing)?;
            if count == 0 {
                break;
            }
            total += count;
        }
    }
    ensure!(total <= maximum, "storage object exceeds {maximum} bytes");
    Ok(total)
}

pub fn bounded_read(path: &Path, maximum: usize) -> Result<Vec<u8>> {
    // Most message nodes are small. Reserve only the observed size, never
    // the full limit, and leave large objects on the incremental path.
    bounded_read_with_size_hint(path, maximum, 64 * 1024)
}

pub fn bounded_read_with_size_hint(
    path: &Path,
    maximum: usize,
    max_hint: usize,
) -> Result<Vec<u8>> {
    let (file, metadata) = open_regular_with_metadata(path)?;
    // The existing length is an allocation hint from the same file, not an
    // admission check. Large or uncertain reads keep the original growth path.
    let capacity = if metadata.len() <= max_hint.min(maximum) as u64 {
        metadata.len() as usize
    } else {
        0
    };
    read_bounded(file, maximum, capacity)
}

fn read_bounded(mut file: File, maximum: usize, capacity: usize) -> Result<Vec<u8>> {
    let mut bytes = Vec::with_capacity(capacity);
    // Leave the last permitted byte for the stack probe. Otherwise read_to_end
    // can double a full buffer at the limit just to discover EOF.
    let mut bulk = (&mut file).take(maximum.saturating_sub(1) as u64);
    bulk.read_to_end(&mut bytes)?;
    if bulk.limit() == 0 {
        let mut last = [0];
        loop {
            match file.read(&mut last) {
                Ok(0) => break,
                Ok(_) if bytes.len() == maximum => bail!("storage object exceeds {maximum} bytes"),
                Ok(_) => {
                    bytes.try_reserve_exact(1).map_err(std::io::Error::from)?;
                    bytes.push(last[0]);
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error.into()),
            }
        }
    }
    Ok(bytes)
}

#[cfg(test)]
#[test]
fn bounded_read_checks_actual_bytes_after_an_ordinary_size_change() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("record");
    std::fs::write(&path, b"initial bytes").unwrap();
    let source = File::open(&path).unwrap();
    let size = source.metadata().unwrap().len() as usize;
    OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_len(3)
        .unwrap();
    assert_eq!(read_bounded(source, 64, size).unwrap(), b"ini");

    let source = File::open(&path).unwrap();
    let size = source.metadata().unwrap().len() as usize;
    OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(b" larger")
        .unwrap();
    assert_eq!(read_bounded(source, 64, size).unwrap(), b"ini larger");
    assert!(read_bounded(File::open(&path).unwrap(), 4, size).is_err());
}

#[cfg(all(unix, test))]
#[test]
fn staging_cleanup_requires_successful_creation_and_the_same_unique_inode() {
    let root = tempfile::tempdir().unwrap();
    let temp = root.path().join(".storage-synthetic.tmp");
    let other = root.path().join("other");
    let path = root.path().join("directory");
    std::fs::create_dir(&path).unwrap();
    std::fs::write(&temp, b"someone else").unwrap();
    assert!(publish_staged(&temp, &path, b"new").is_err());
    assert_eq!(std::fs::read(&temp).unwrap(), b"someone else");
    std::fs::remove_file(&temp).unwrap();
    assert!(publish_staged(&temp, &path, b"new").is_err());
    assert!(!temp.exists());

    let file = File::create_new(&temp).unwrap();
    std::fs::rename(&temp, &other).unwrap();
    std::fs::write(&temp, b"replacement").unwrap();
    discard_owned_stage(&temp, &file);
    assert_eq!(std::fs::read(&temp).unwrap(), b"replacement");
    std::fs::remove_file(&temp).unwrap();
    std::fs::hard_link(&other, &temp).unwrap();
    discard_owned_stage(&temp, &file);
    assert!(temp.exists());
    std::fs::remove_file(&temp).unwrap();
    std::os::unix::fs::symlink(&other, &temp).unwrap();
    discard_owned_stage(&temp, &file);
    assert!(temp.is_symlink() && other.exists());
}
