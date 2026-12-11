//! Physical append, recovery and pinned reading for complete LF frames.
pub use crate::bounded_jsonl::with_bounded_lf_frame;
use crate::sync_directory;
use anyhow::{Context, Result, bail, ensure};
use std::{
    fs::{File, Metadata, OpenOptions},
    io::{BufRead, BufReader, Read, Seek, SeekFrom, Write},
    path::Path,
};

/// Read-only discovery never repairs an interrupted final JSONL line.
pub fn complete_jsonl_offset(file: &mut File) -> Result<u64> {
    let len = file.metadata()?.len();
    complete_jsonl_offset_within(file, len)
}

fn complete_jsonl_offset_within(file: &mut File, len: u64) -> Result<u64> {
    if len == 0 {
        return Ok(0);
    }
    // A completed append ends at a newline. Only a torn tail needs a scan.
    file.seek(SeekFrom::Start(len - 1))?;
    let mut last = [0];
    file.read_exact(&mut last)?;
    if last == [b'\n'] {
        return Ok(len);
    }
    let mut end = len - 1;
    let mut block = [0_u8; 8192];
    while end != 0 {
        let start = end.saturating_sub(block.len() as u64);
        file.seek(SeekFrom::Start(start))?;
        let count = (end - start) as usize;
        file.read_exact(&mut block[..count])?;
        if let Some(index) = memchr::memrchr(b'\n', &block[..count]) {
            return Ok(start + index as u64 + 1);
        }
        end = start;
    }
    Ok(0)
}

/// Append one already encoded complete frame. The writer holds the slot lock
/// and has restored the trusted offset before encoding. Publish the returned
/// extent only after the existing file and (on creation) directory syncs.
pub fn append_complete_frame(path: &Path, committed: u64, line: &[u8]) -> Result<u64> {
    let next = committed
        .checked_add(line.len() as u64)
        .context("journal offset overflow")?;
    let existed = path.try_exists()?;
    let result = (|| {
        let mut file = OpenOptions::new().create(true).append(true).open(path)?;
        file.write_all(line)?;
        file.sync_data()?;
        if !existed {
            sync_directory(path.parent().unwrap_or_else(|| Path::new("")))?;
        }
        Ok(())
    })();
    if let Err(error) = result {
        restore_offset(path, committed).context("journal rollback failed")?;
        return Err(error);
    }
    Ok(next)
}

pub fn restore_offset(path: &Path, committed: u64) -> Result<()> {
    match std::fs::metadata(path) {
        Ok(meta) => {
            ensure!(
                meta.len() >= committed,
                "journal shortened below committed offset"
            );
            if meta.len() != committed {
                let file = OpenOptions::new().write(true).open(path)?;
                file.set_len(committed)?;
                file.sync_data()?;
            }
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound && committed == 0 => Ok(()),
        Err(error) => Err(error.into()),
    }
}

pub enum ReadFrame<T> {
    /// No file was open when this snapshot was pinned.
    Absent,
    /// The present file reached its complete pinned extent.
    End,
    Decoded(T),
}

pub struct PinnedLfFrames {
    file: Option<BufReader<std::io::Take<File>>>,
    length: u64,
    consumed: u64,
}

impl PinnedLfFrames {
    pub fn pin<V>(
        path: &Path,
        warm_extent: Option<u64>,
        version_from_metadata: impl FnOnce(&Metadata) -> Result<V>,
    ) -> Result<(Self, Option<V>)> {
        let mut file = match File::open(path) {
            Ok(file) => Some(file),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        let mut version = None;
        let length = if let Some(file) = &mut file {
            let metadata = file.metadata()?;
            ensure!(metadata.is_file(), "journal is not a regular file");
            version = Some(version_from_metadata(&metadata)?);
            if let Some(extent) = warm_extent {
                ensure!(
                    metadata.len() >= extent,
                    "journal shortened below cached prefix"
                );
                extent
            } else {
                // Pin EOF at the same observation as the source version.
                // A concurrent append belongs to the next snapshot.
                complete_jsonl_offset_within(file, metadata.len())?
            }
        } else {
            0
        };
        if let Some(file) = &mut file {
            file.seek(SeekFrom::Start(0))?;
        }
        let file = file.map(|file| {
            // Even after a rewind this reader cannot leave its pinned extent.
            BufReader::with_capacity(length.min(64 * 1024) as usize, file.take(length))
        });
        let source = Self {
            file,
            length,
            consumed: 0,
        };
        Ok((source, version))
    }
    /// Visit a prefix of the pinned extent, preserving the buffered cursor.
    pub fn visit_prefix(&self, length: u64, mut visit: impl FnMut(&[u8])) -> Result<()> {
        ensure!(
            length <= self.length,
            "journal prefix exceeds pinned extent"
        );
        let Some(reader) = &self.file else {
            return Ok(());
        };
        let file = reader.get_ref().get_ref();
        ensure!(
            file.metadata()?.len() >= length,
            "journal shortened below snapshot prefix"
        );
        let mut offset = 0;
        let mut block = [0_u8; 64 * 1024];
        #[cfg(not(unix))]
        let mut fallback = file.try_clone()?;
        #[cfg(not(unix))]
        let saved_position = fallback.stream_position()?;
        let verification = (|| {
            while offset < length {
                let count = (length - offset).min(block.len() as u64) as usize;
                #[cfg(unix)]
                let read = {
                    use std::os::unix::fs::FileExt;
                    file.read_at(&mut block[..count], offset)?
                };
                #[cfg(not(unix))]
                let read = {
                    fallback.seek(SeekFrom::Start(offset))?;
                    fallback.read(&mut block[..count])?
                };
                ensure!(read > 0, "journal shortened during prefix verification");
                visit(&block[..read]);
                offset += read as u64;
            }
            Ok(())
        })();
        #[cfg(not(unix))]
        fallback.seek(SeekFrom::Start(saved_position))?;
        verification
    }
    /// Rewind or restore a previously recorded position within this pinned extent.
    pub fn position(&mut self, offset: u64) -> Result<()> {
        ensure!(
            offset <= self.length,
            "journal cursor exceeds pinned extent"
        );
        if let Some(reader) = &mut self.file {
            reader.get_mut().get_mut().seek(SeekFrom::Start(offset))?;
            reader.consume(reader.buffer().len());
            reader.get_mut().set_limit(self.length - offset);
        }
        self.consumed = offset;
        Ok(())
    }

    pub fn length(&self) -> u64 {
        self.length
    }

    pub fn offset(&self) -> u64 {
        self.consumed
    }

    pub fn at_pinned_end(&self) -> bool {
        self.consumed == self.length
    }

    pub fn buffer_capacity(&self) -> Option<usize> {
        self.file.as_ref().map(BufReader::capacity)
    }

    pub fn metadata(&self) -> Result<Option<Metadata>> {
        self.file
            .as_ref()
            .map(|reader| reader.get_ref().get_ref().metadata())
            .transpose()
            .map_err(Into::into)
    }

    pub fn next<T>(
        &mut self,
        line: &mut Vec<u8>,
        max_frame_bytes: usize,
        decode_frame: impl FnOnce(&[u8], &[u8]) -> Result<T>,
    ) -> Result<ReadFrame<T>> {
        let Some(reader) = &mut self.file else {
            return Ok(ReadFrame::Absent);
        };
        let frame = with_bounded_lf_frame(reader, line, max_frame_bytes, |line| {
            ensure!(
                line.len() <= max_frame_bytes,
                "journal line exceeds maximum"
            );
            let Some(payload) = line.strip_suffix(b"\n") else {
                bail!("journal snapshot lost a complete line");
            };
            self.consumed += line.len() as u64;
            decode_frame(line, payload)
        })?;
        match frame {
            Some(decoded) => Ok(ReadFrame::Decoded(decoded)),
            None => {
                ensure!(
                    self.consumed == self.length && reader.get_ref().limit() == 0,
                    "journal shortened during snapshot read"
                );
                Ok(ReadFrame::End)
            }
        }
    }
}

#[test]
fn cold_pin_does_not_adopt_an_append_after_observing_its_version() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("frames");
    std::fs::write(&path, b"one\npartial").unwrap();

    let (source, observed_bytes) = PinnedLfFrames::pin(&path, None, |metadata| {
        OpenOptions::new()
            .append(true)
            .open(&path)?
            .write_all(b"\n")?;
        Ok(metadata.len())
    })
    .unwrap();

    assert_eq!(observed_bytes, Some(11));
    assert_eq!(source.length(), 4);
    let (next, _) = PinnedLfFrames::pin(&path, None, |_| Ok(())).unwrap();
    assert_eq!(next.length(), 12);
}
