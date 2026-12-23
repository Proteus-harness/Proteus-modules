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

fn complete_jsonl_offset_within(file: &mut (impl Read + Seek), len: u64) -> Result<u64> {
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
    if end == 0 {
        return Ok(0);
    }
    let mut small = [0_u8; 8192];
    if let Some(offset) = scan_preceding_block(file, &mut end, &mut small)? {
        return Ok(offset);
    }
    // A large interrupted record can span many blocks. Keep the normal
    // small-tail read, then batch the remaining work into wider reads.
    let mut wide = (end > small.len() as u64).then(|| vec![0_u8; 64 * 1024]);
    let block = wide.as_deref_mut().unwrap_or(&mut small);
    while end != 0 {
        if let Some(offset) = scan_preceding_block(file, &mut end, block)? {
            return Ok(offset);
        }
    }
    Ok(0)
}

fn scan_preceding_block(
    file: &mut (impl Read + Seek),
    end: &mut u64,
    block: &mut [u8],
) -> Result<Option<u64>> {
    let start = end.saturating_sub(block.len() as u64);
    let bytes = &mut block[..(*end - start) as usize];
    file.seek(SeekFrom::Start(start))?;
    file.read_exact(bytes)?;
    *end = start;
    Ok(memchr::memrchr(b'\n', bytes).map(|index| start + index as u64 + 1))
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
        let (file, length, version) = match File::open(path) {
            Ok(mut file) => {
                let metadata = file.metadata()?;
                ensure!(metadata.is_file(), "journal is not a regular file");
                let version = version_from_metadata(&metadata)?;
                let length = if let Some(extent) = warm_extent {
                    ensure!(
                        metadata.len() >= extent,
                        "journal shortened below cached prefix"
                    );
                    extent
                } else {
                    // Pin EOF at the same observation as the source version.
                    // A concurrent append belongs to the next snapshot.
                    complete_jsonl_offset_within(&mut file, metadata.len())?
                };
                file.seek(SeekFrom::Start(0))?;
                // Even after a rewind this reader cannot leave its pinned extent.
                let reader =
                    BufReader::with_capacity(length.min(64 * 1024) as usize, file.take(length));
                (Some(reader), length, Some(version))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (None, 0, None),
            Err(e) => return Err(e.into()),
        };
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

#[test]
fn torn_tail_recovery_batches_reads_without_widening_small_pins() {
    struct Counted {
        source: std::io::Cursor<Vec<u8>>,
        reads: usize,
        widest: usize,
    }
    impl Read for Counted {
        fn read(&mut self, dst: &mut [u8]) -> std::io::Result<usize> {
            self.reads += 1;
            self.widest = self.widest.max(dst.len());
            self.source.read(dst)
        }
    }
    impl Seek for Counted {
        fn seek(&mut self, position: SeekFrom) -> std::io::Result<u64> {
            self.source.seek(position)
        }
    }

    let complete = b"one\ntwo\n";
    for (tail, max_reads, max_width) in [
        (0, 1, 1),
        (4 * 1024, 2, 8 * 1024),
        (8 * 1024 * 1024, 130, 64 * 1024),
    ] {
        let mut bytes = complete.to_vec();
        bytes.extend(std::iter::repeat_n(b'x', tail));
        let pinned = bytes.len() as u64;
        // A later append is outside the original observed extent.
        bytes.extend_from_slice(b"\nlater\n");
        let mut reader = Counted {
            source: std::io::Cursor::new(bytes),
            reads: 0,
            widest: 0,
        };
        assert_eq!(
            complete_jsonl_offset_within(&mut reader, pinned).unwrap(),
            complete.len() as u64
        );
        assert!(
            reader.reads <= max_reads && reader.widest <= max_width,
            "tail {tail}: {} reads (max {max_reads}), {} byte widest read (max {max_width})",
            reader.reads,
            reader.widest
        );
    }
}
