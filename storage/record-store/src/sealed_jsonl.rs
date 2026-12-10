//! One canonical seal and one append-only row prefix for the private JSONL format.
//! The caller holds the slot lease continuously. A verified view never outlives
//! that lease: a complete seal is only a candidate until adoption sync succeeds.
use std::{
    collections::HashMap,
    fmt::Write as _,
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context as _, Result, ensure};
use ring::digest::{self, SHA256};
use serde::Deserialize;
use uuid::Uuid;

use crate::{bounded_jsonl::with_bounded_lf_frame, sync_directory};

/// Static layout selected by the trusted adapter, never inferred from a file.
#[derive(Clone, Copy)]
pub struct SealedLayout {
    format: &'static str,
    file_name: &'static str,
    max_rows: u64,
    max_frame_bytes: usize,
}

impl SealedLayout {
    pub const fn new(
        format: &'static str,
        file_name: &'static str,
        max_rows: u64,
        max_frame_bytes: usize,
    ) -> Self {
        assert!(plain_label(format.as_bytes(), true));
        let name = file_name.as_bytes();
        assert!(plain_label(name, false) && name[0] != b'.');
        assert!(max_frame_bytes > 0 && max_frame_bytes < usize::MAX && max_rows > 0);
        // Leave room for the fixed header in the byte extent.
        assert!(max_rows <= (u64::MAX - 1024) / max_frame_bytes as u64);
        Self {
            format,
            file_name,
            max_rows,
            max_frame_bytes,
        }
    }

    pub const fn file_name(self) -> &'static str {
        self.file_name
    }
}

const fn plain_label(bytes: &[u8], format: bool) -> bool {
    // A format label is interpolated unescaped into the canonical seal.
    // A basename is exactly one relative name, never a path component list.
    if bytes.is_empty() || bytes.len() > 128 {
        return false;
    }
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if !(b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-') || format && b == b'/') {
            return false;
        }
        i += 1;
    }
    true
}

#[derive(Clone, Copy)]
pub struct SealBinding {
    pub scope: Uuid,
    pub log_id: Uuid,
    pub incarnation: Uuid,
    pub layout: SealedLayout,
}

/// Borrowed raw frame; the trusted caller owns the canonical body codec.
pub struct FrameView<'a> {
    pub key: Uuid,
    pub sequence: u64,
    pub body: &'a [u8],
}

// The sealed byte extent is fixed before the scan. Keep one byte of read-ahead
// even for an empty prefix: visit_verified must still observe the real EOF.
fn frame_reader(file: &mut File, frame_bytes: u64) -> BufReader<&mut File> {
    BufReader::with_capacity(frame_bytes.clamp(1, 8 * 1024) as usize, file)
}

fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        write!(s, "{b:02x}").unwrap();
    }
    s
}

fn seal(id: &SealBinding, head: u64, end: u64, prefix: &str) -> Vec<u8> {
    let mut body = format!(
        r#"{{"format":"{}","scope":"{}","log":"{}","generation":"{}","head":"{head:016x}","end":"{end:016x}","prefix":"{prefix}"}}"#,
        id.layout.format, id.scope, id.log_id, id.incarnation
    );
    let checksum = hex(digest::digest(&SHA256, body.as_bytes()).as_ref());
    body.pop(); // Seal the complete canonical object above, then append its checksum.
    writeln!(body, r#","seal":"{checksum}"}}"#).unwrap();
    body.into_bytes()
}

fn parse_seal(raw: &[u8], id: &SealBinding) -> Result<(u64, u64, String)> {
    #[derive(Deserialize)]
    struct Fields<'a> {
        head: &'a str,
        end: &'a str,
        prefix: &'a str,
    }
    let f: Fields<'_> = serde_json::from_slice(raw)?;
    let n = u64::from_str_radix(f.head, 16)?;
    let end = u64::from_str_radix(f.end, 16)?;
    ensure!(
        n <= id.layout.max_rows
            && end >= raw.len() as u64
            && end - raw.len() as u64 <= n * id.layout.max_frame_bytes as u64
            && f.prefix.len() == 64
            && f.prefix
                .bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
            && seal(id, n, end, f.prefix) == raw,
        "invalid RecordStore seal"
    );
    Ok((n, end, f.prefix.to_owned()))
}

// The longest canonical prefix has one hyphenated UUID and one decimal u64.
const MAX_FRAME_PREFIX: usize =
    br#"{"id":"00000000-0000-0000-0000-000000000000","seq":18446744073709551615,"record":"#.len();

fn write_frame_prefix(out: &mut impl Write, id: Uuid, sequence: u64) -> std::io::Result<()> {
    write!(out, r#"{{"id":"{id}","seq":{sequence},"record":"#)
}

fn frame_view(line: &[u8], sequence: u64, layout: SealedLayout) -> Result<FrameView<'_>> {
    ensure!(
        line.len() <= layout.max_frame_bytes,
        "oversized RecordStore frame"
    );
    let key = line
        .strip_prefix(br#"{"id":""#)
        .and_then(|s| s.get(..36))
        .context("invalid RecordStore frame key")?;
    let key = Uuid::try_parse_ascii(key)?;
    ensure!(!key.is_nil(), "nil RecordStore frame key");
    let mut prefix = [0; MAX_FRAME_PREFIX];
    let mut unused = &mut prefix[..];
    write_frame_prefix(&mut unused, key, sequence)?;
    let used = MAX_FRAME_PREFIX - unused.len();
    let payload = line
        .strip_prefix(&prefix[..used])
        .and_then(|s| s.strip_suffix(b"}\n"))
        .context("invalid RecordStore frame sequence or encoding")?;
    Ok(FrameView {
        key,
        sequence,
        body: payload,
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Stamp {
    dev: u64,
    ino: u64,
    len: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
}

// Private roots and the held sibling lease exclude cooperative replacement.
// Refuse stale/aliased handles, forked owners, and out-of-band file changes.
fn stamp(path: &Path, f: &File) -> Result<Stamp> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let disk = fs::symlink_metadata(path)?;
        let own = f.metadata()?;
        ensure!(
            disk.is_file()
                && own.is_file()
                && own.nlink() == 1
                && (disk.dev(), disk.ino()) == (own.dev(), own.ino()),
            "stale or aliased RecordStore file"
        );
        Ok(Stamp {
            dev: own.dev(),
            ino: own.ino(),
            len: own.len(),
            mtime: (own.mtime(), own.mtime_nsec()),
            ctime: (own.ctime(), own.ctime_nsec()),
        })
    }
    #[cfg(not(unix))]
    {
        let _ = (path, f);
        anyhow::bail!("no stable file identity for private JSONL on this platform")
    }
}

#[derive(Clone, Copy)]
struct FrameRef {
    sequence: u64,
    offset: u64,
    size: usize,
    hash: digest::Digest,
}

pub struct RecordFile {
    path: PathBuf,
    file: File,
    identity: SealBinding,
    seal: Vec<u8>,
    frames: HashMap<Uuid, FrameRef>,
    hash: digest::Context,
    stamp: Stamp,
    owner: u32,
    writable: bool,
    poisoned: bool,
}

impl RecordFile {
    // The adapter has already exclusively reserved the empty slot, synced its
    // parent and excluded mixed formats. Never adopt or truncate on create.
    pub fn create(slot: &Path, id: &SealBinding) -> Result<Self> {
        let path = slot.join(id.layout.file_name());
        let mut opts = OpenOptions::new();
        opts.read(true).write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&path)?;
        stamp(&path, &file)?;
        let hash = digest::Context::new(&SHA256);
        let empty = hex(hash.clone().finish().as_ref());
        let header_len = seal(id, 0, 0, &empty).len() as u64;
        let header = seal(id, 0, header_len, &empty);
        file.write_all(&header)?;
        file.sync_all()?;
        sync_directory(slot)?;
        let mark = stamp(&path, &file)?;
        ensure!(
            mark.len == header_len,
            "new RecordStore seal extent changed"
        );
        Ok(Self {
            path,
            file,
            identity: *id,
            seal: header,
            frames: HashMap::new(),
            hash,
            stamp: mark,
            owner: std::process::id(),
            writable: true,
            poisoned: false,
        })
    }

    // A reader uses O_RDONLY and shared exclusion from a writer. Sync adoption
    // changes no logical bytes. A pre-fsync complete seal is not an observation.
    pub fn reopen(
        slot: &Path,
        id: &SealBinding,
        writable: bool,
        mut validate: impl for<'a> FnMut(FrameView<'a>) -> Result<()>,
    ) -> Result<Self> {
        let path = slot.join(id.layout.file_name());
        ensure!(
            fs::symlink_metadata(&path)?.is_file(),
            "invalid RecordStore file"
        );
        let mut file = OpenOptions::new().read(true).write(writable).open(&path)?;
        let initial = stamp(&path, &file)?;
        let mut hash = digest::Context::new(&SHA256);
        let mut header = seal(id, 0, 0, &hex(hash.clone().finish().as_ref()));
        file.read_exact(&mut header)?;
        let (n, end, want) = parse_seal(&header, id)?;
        ensure!(
            initial.len == end,
            "RecordStore suffix missing or unconfirmed; cannot adopt"
        );
        let mut frames = HashMap::new();
        let mut offset = header.len() as u64;
        let mut input = frame_reader(&mut file, end - offset);
        let mut line = Vec::new();
        for sequence in 1..=n {
            with_bounded_lf_frame(&mut input, &mut line, id.layout.max_frame_bytes, |line| {
                let view = frame_view(line, sequence, id.layout)?;
                let key = view.key;
                validate(view)?;
                let frame = FrameRef {
                    sequence,
                    offset,
                    size: line.len(),
                    hash: digest::digest(&SHA256, line),
                };
                ensure!(
                    frames.insert(key, frame).is_none(),
                    "duplicate RecordStore frame key"
                );
                hash.update(line);
                offset += line.len() as u64;
                Ok(())
            })?
            .context("invalid RecordStore frame key")?;
        }
        ensure!(
            offset == end && hex(hash.clone().finish().as_ref()) == want,
            "RecordStore prefix mismatch"
        );
        ensure!(
            initial == stamp(&path, &file)?,
            "RecordStore changed while verifying"
        );
        file.sync_all()?; // explicitly adopt the complete candidate under the lease
        sync_directory(slot)?;
        ensure!(
            initial == stamp(&path, &file)?,
            "RecordStore changed during adoption"
        );
        Ok(Self {
            path,
            file,
            identity: *id,
            seal: header,
            frames,
            hash,
            stamp: initial,
            owner: std::process::id(),
            writable,
            poisoned: false,
        })
    }

    pub fn head(&self) -> u64 {
        self.frames.len() as u64
    }

    fn current(&mut self) -> Result<()> {
        ensure!(
            !self.poisoned && self.owner == std::process::id(),
            "unusable RecordStore handle"
        );
        ensure!(
            self.stamp == stamp(&self.path, &self.file)?,
            "RecordStore changed during lease"
        );
        self.file.rewind()?;
        let mut buffer = [0; 512];
        let mut matches = true;
        for expected in self.seal.chunks(buffer.len()) {
            let bytes = &mut buffer[..expected.len()];
            self.file.read_exact(bytes)?;
            // Finish reading even after a mismatch: an I/O error takes precedence.
            matches &= bytes == expected;
        }
        ensure!(matches, "RecordStore seal changed during lease");
        Ok(())
    }

    /// Recheck a read snapshot under the caller's newly acquired shared lease.
    /// Legitimate growth may update the physical index, but every previously
    /// verified row must still be present, in order, on the same pinned inode.
    /// The caller keeps its own logical upper bound when exposing a page.
    pub fn refresh_read_snapshot(&mut self) -> Result<()> {
        let result = (|| {
            ensure!(
                !self.writable && !self.poisoned && self.owner == std::process::id(),
                "unusable RecordStore read snapshot"
            );
            if self.stamp == stamp(&self.path, &self.file)? {
                return self.current();
            }
            let slot = self.path.parent().context("RecordStore slot missing")?;
            // No application decode of facts outside the caller's frozen head.
            // The old encoded rows were checked before the caller materialized them.
            let next = Self::reopen(slot, &self.identity, false, |_| Ok(()))?;
            ensure!(
                (next.stamp.dev, next.stamp.ino) == (self.stamp.dev, self.stamp.ino)
                    && self.frames.iter().all(|(key, old)| {
                        next.frames.get(key).is_some_and(|new| {
                            old.sequence == new.sequence && old.hash.as_ref() == new.hash.as_ref()
                        })
                    }),
                "RecordStore pinned prefix changed"
            );
            *self = next;
            Ok(())
        })();
        if result.is_err() {
            self.poisoned = true;
        }
        result
    }

    /// Run a private projection on the complete, ordered snapshot. The owner
    /// must discard provisional output if any frame, EOF or final stamp fails.
    /// No cursor, path or unverified frame is exported over the worker protocol.
    pub fn visit_verified(
        &mut self,
        mut visit: impl for<'a> FnMut(FrameView<'a>) -> Result<()>,
    ) -> Result<u64> {
        let result = (|| {
            self.current()?; // pins identity/extent and positions just after the seal
            let head = self.head();
            let frame_bytes = self.stamp.len - self.seal.len() as u64;
            let mut input = frame_reader(&mut self.file, frame_bytes);
            let mut hash = digest::Context::new(&SHA256);
            let mut line = Vec::new();
            for sequence in 1..=head {
                with_bounded_lf_frame(
                    &mut input,
                    &mut line,
                    self.identity.layout.max_frame_bytes,
                    |line| {
                        let view = frame_view(line, sequence, self.identity.layout)?;
                        hash.update(line);
                        visit(view)
                    },
                )?
                .context("invalid RecordStore frame key")?;
            }
            ensure!(
                input.fill_buf()?.is_empty()
                    && hash.finish().as_ref() == self.hash.clone().finish().as_ref(),
                "RecordStore snapshot differs from authenticated prefix"
            );
            self.current()?;
            Ok(head)
        })();
        if result.is_err() {
            self.poisoned = true;
        }
        result
    }

    pub fn find_with<T>(
        &mut self,
        key: Uuid,
        decode: impl for<'a> FnOnce(FrameView<'a>) -> Result<T>,
    ) -> Result<Option<(u64, T)>> {
        let result = (|| {
            self.current()?;
            let Some(frame) = self.frames.get(&key).copied() else {
                return Ok(None);
            };
            self.file.seek(SeekFrom::Start(frame.offset))?;
            let mut line = vec![0; frame.size];
            self.file.read_exact(&mut line)?;
            ensure!(
                digest::digest(&SHA256, &line).as_ref() == frame.hash.as_ref(),
                "RecordStore row changed"
            );
            let view = frame_view(&line, frame.sequence, self.identity.layout)?;
            let found = view.key;
            let stored = decode(view)?;
            ensure!(found == key, "RecordStore key changed");
            Ok(Some((frame.sequence, stored)))
        })();
        if result.is_err() {
            self.poisoned = true;
        }
        result
    }

    pub fn append(
        &mut self,
        key: Uuid,
        bytes: &[u8],
        validate: impl FnOnce(&[u8], u64) -> Result<()>,
    ) -> Result<()> {
        let n = self.head();
        ensure!(
            self.writable
                && !key.is_nil()
                && n < self.identity.layout.max_rows
                && !self.frames.contains_key(&key),
            "invalid RecordStore append"
        );
        validate(bytes, n)?;
        let sequence = n + 1;
        let mut line = Vec::with_capacity(MAX_FRAME_PREFIX);
        write_frame_prefix(&mut line, key, sequence)?;
        line.extend_from_slice(bytes);
        line.extend_from_slice(b"}\n");
        ensure!(
            line.len() <= self.identity.layout.max_frame_bytes,
            "oversized RecordStore frame"
        );
        let start = self.stamp.len;
        let end = start + line.len() as u64;
        let mut next = self.hash.clone();
        next.update(&line);
        let header = seal(
            &self.identity,
            sequence,
            end,
            &hex(next.clone().finish().as_ref()),
        );
        let frame = FrameRef {
            sequence,
            offset: start,
            size: line.len(),
            hash: digest::digest(&SHA256, &line),
        };
        if let Err(err) = self.current() {
            self.poisoned = true;
            return Err(err);
        }
        // Even a failed seal sync may leave fully formed bytes. Never continue
        // from RAM after the first fallible write, or return an old receipt.
        self.poisoned = true;
        self.file.seek(SeekFrom::Start(start))?;
        self.file.write_all(&line)?;
        self.file.sync_data()?;
        self.file.rewind()?;
        self.file.write_all(&header)?;
        self.file.sync_all()?;
        let mark = stamp(&self.path, &self.file)?;
        ensure!(mark.len == end, "RecordStore extent changed during append");
        self.stamp = mark;
        self.seal = header;
        self.hash = next;
        self.frames.insert(key, frame);
        self.poisoned = false;
        Ok(())
    }
}
