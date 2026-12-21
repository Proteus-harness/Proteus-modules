//! Atomic writes, bounded reads, and digests for local storage objects.
pub use crate::digest_hex::{
    append_digest_hex, digest_hex, digest_matches, is_lower_sha256, lower_hex, lower_hex_matches,
};
use crate::{create_dir_all_durable, sync_directory};
use anyhow::{Context, Result, ensure};
use ring::digest::{SHA256, digest};
use std::{
    fs::{File, OpenOptions},
    io::{self, BufWriter, Read, Write},
    path::Path,
};

pub fn sha256_hex(bytes: &[u8]) -> String {
    digest_hex(digest(&SHA256, bytes))
}

/// Digest the written bytes only when they meet the requested size. The
/// in-memory prefix never exceeds that size; large encodings stream through.
pub fn sha256_written_if_at_least(
    minimum: usize,
    encode: impl FnOnce(&mut dyn Write) -> io::Result<()>,
) -> io::Result<Option<String>> {
    struct Hash(ring::digest::Context);
    impl Write for Hash {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.update(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    struct Sink {
        minimum: usize,
        prefix: Vec<u8>,
        streaming: Option<BufWriter<Hash>>,
    }
    impl Write for Sink {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if let Some(hash) = &mut self.streaming {
                return hash.write(bytes);
            }
            if bytes.len() < self.minimum - self.prefix.len() {
                let needed = self.prefix.len() + bytes.len();
                if needed > self.prefix.capacity() {
                    let capacity = self
                        .prefix
                        .capacity()
                        .saturating_mul(2)
                        .max(needed)
                        .min(self.minimum);
                    self.prefix.reserve_exact(capacity - self.prefix.len());
                }
                self.prefix.extend_from_slice(bytes);
                return Ok(bytes.len());
            }
            let mut hash = ring::digest::Context::new(&SHA256);
            hash.update(&std::mem::take(&mut self.prefix));
            // Coalesce small serializer writes; large slices are passed through.
            self.streaming
                .insert(BufWriter::with_capacity(4096, Hash(hash)))
                .write(bytes)
        }
        fn flush(&mut self) -> io::Result<()> {
            match &mut self.streaming {
                Some(hash) => hash.flush(),
                None => Ok(()),
            }
        }
    }
    let mut output = Sink {
        minimum,
        prefix: Vec::with_capacity(minimum.min(128)),
        streaming: None,
    };
    encode(&mut output)?;
    let Some(hash) = output.streaming else {
        return Ok((minimum == 0).then(|| sha256_hex(&[])));
    };
    let Hash(hash) = hash.into_inner().map_err(io::IntoInnerError::into_error)?;
    Ok(Some(digest_hex(hash.finish())))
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
    let (Ok(named), Ok(opened)) = (std::fs::symlink_metadata(temp), file.metadata()) else {
        return;
    };
    if crate::lease::check_same_inode(&named, &opened).is_ok() {
        let _ = std::fs::remove_file(temp);
    }
}

fn open_regular(path: &Path) -> Result<(File, std::fs::Metadata)> {
    let file = File::open(path)?;
    let metadata = file.metadata()?;
    ensure!(metadata.is_file(), "storage object must be a regular file");
    Ok((file, metadata))
}

// Retry interruptions in every bounded path. Only EOF ends a chunk loop;
// one short read is not proof of the object's length.
fn read_chunk(reader: &mut impl Read, output: &mut [u8]) -> std::io::Result<Option<usize>> {
    loop {
        match reader.read(output) {
            Ok(0) => return Ok(None),
            Ok(n) => return Ok(Some(n)),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
}

// The same Take both limits and counts every byte, including the overflow
// probe. The consumer must keep reading until EOF even after a mismatch.
fn scan_object(
    path: &Path,
    maximum: usize,
    consume: impl FnOnce(&mut std::io::Take<File>) -> std::io::Result<()>,
) -> Result<usize> {
    let (source, _) = open_regular(path)?;
    let limit = maximum as u64 + 1;
    let mut reader = source.take(limit);
    consume(&mut reader)?;
    let total = limit - reader.limit();
    ensure!(
        total <= maximum as u64,
        "storage object exceeds {maximum} bytes"
    );
    Ok(total as usize)
}

/// Compare an existing object without retaining a second copy. Read through to
/// EOF (or maximum + 1) even after a mismatch so size and I/O errors still win.
pub fn bounded_file_eq(path: &Path, expected: &[u8], maximum: usize) -> Result<bool> {
    let mut remaining = Some(expected);
    scan_object(path, maximum, |reader| {
        let mut buffer = [0; 16 * 1024];
        while let Some(count) = read_chunk(reader, &mut buffer)? {
            remaining = remaining.and_then(|rest| rest.strip_prefix(&buffer[..count]));
        }
        Ok(())
    })?;
    Ok(remaining == Some(&[]))
}

/// Fill the caller's buffer, then count any trailing bytes through EOF or
/// maximum + 1. Preserve late I/O and limit errors before the caller checks size.
pub fn bounded_read_into(path: &Path, maximum: usize, mut output: &mut [u8]) -> Result<usize> {
    scan_object(path, maximum, move |reader| {
        while !output.is_empty()
            && let Some(count) = read_chunk(reader, output)?
        {
            output = &mut output[count..];
        }
        // On an exact fill, check for EOF without allocating a discard buffer.
        if output.is_empty() && read_chunk(reader, &mut [0])?.is_some() {
            let mut trailing = [0; 8 * 1024];
            while read_chunk(reader, &mut trailing)?.is_some() {}
        }
        Ok(())
    })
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
    let (file, capacity) = sized_regular(path, maximum, max_hint)?;
    read_bounded(file, maximum, capacity)
}

/// Read the same bounded object but let a caller abandon it between chunks.
pub fn cancellable_bounded_read(
    path: &Path,
    maximum: usize,
    max_hint: usize,
    mut cancelled: impl FnMut() -> bool,
) -> Result<Vec<u8>> {
    struct Checked<F> {
        file: File,
        cancelled: F,
    }
    impl<F: FnMut() -> bool> Read for Checked<F> {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            if (self.cancelled)() {
                // Interrupted is reserved for retryable I/O, not cancellation.
                return Err(std::io::Error::other("storage read canceled"));
            }
            const CHUNK: usize = 128 * 1024;
            let limit = buffer.len().min(CHUNK);
            self.file.read(&mut buffer[..limit])
        }
    }
    ensure!(!cancelled(), "storage read canceled");
    let (file, capacity) = sized_regular(path, maximum, max_hint)?;
    read_bounded(Checked { file, cancelled }, maximum, capacity)
}

fn sized_regular(path: &Path, maximum: usize, max_hint: usize) -> Result<(File, usize)> {
    let (file, metadata) = open_regular(path)?;
    // The existing length is an allocation hint from the same file, not an
    // admission check. Large or uncertain reads keep the original growth path.
    let capacity = if metadata.len() <= max_hint.min(maximum) as u64 {
        metadata.len() as usize
    } else {
        0
    };
    Ok((file, capacity))
}

fn read_bounded(mut file: impl Read, maximum: usize, capacity: usize) -> Result<Vec<u8>> {
    let mut bytes = Vec::with_capacity(capacity);
    // Leave the last permitted byte for the stack probe. Otherwise read_to_end
    // can double a full buffer at the limit just to discover EOF.
    let mut bulk = (&mut file).take(maximum.saturating_sub(1) as u64);
    bulk.read_to_end(&mut bytes)?;
    if bulk.limit() == 0 {
        let mut last = [0];
        while read_chunk(&mut file, &mut last)?.is_some() {
            ensure!(
                bytes.len() < maximum,
                "storage object exceeds {maximum} bytes"
            );
            bytes.try_reserve_exact(1).map_err(std::io::Error::from)?;
            bytes.push(last[0]);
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

#[cfg(test)]
#[test]
fn cancellable_read_preserves_exact_limits_and_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("record");
    assert_eq!(
        cancellable_bounded_read(&path, 1, 1, || true)
            .unwrap_err()
            .to_string(),
        "storage read canceled",
    );
    for n in [0, 1, 128 * 1024, 3 * 128 * 1024] {
        let bytes = vec![42; n];
        std::fs::write(&path, &bytes).unwrap();
        for budget in [n, n + 1] {
            assert_eq!(
                cancellable_bounded_read(&path, budget, budget, || false).unwrap(),
                bytes
            );
        }
        if n > 0 {
            assert!(
                cancellable_bounded_read(&path, n - 1, n, || false)
                    .unwrap_err()
                    .to_string()
                    .contains("storage object exceeds")
            );
        }
    }
}
