//! Session journal framing and encoded record size limits.
use anyhow::Result;
pub(crate) use record_store::object_io::{
    append_digest_hex, atomic_write, bounded_file_eq, bounded_read, bounded_read_into,
    bounded_read_with_size_hint, digest_hex, digest_matches, is_lower_sha256, lower_hex_matches,
    sha256_hex, sha256_matches,
};
pub(crate) use record_store::{create_dir_all_durable, sync_directory};
use std::{
    borrow::{Borrow, Cow},
    path::{Path, PathBuf},
};

/// Name inside the journal blob directory, without normalizing hash spelling.
pub(crate) fn journal_blob_stem(path: &std::path::Path) -> Option<&[u8]> {
    use std::path::Component::Normal;

    let mut parts = path.components();
    match (parts.next(), parts.next(), parts.next()) {
        (Some(Normal(dir)), Some(Normal(file)), None) if dir == "blobs" => {
            file.as_encoded_bytes().strip_suffix(b".json")
        }
        _ => None,
    }
}

/// Optional stored documents treat only a missing file as absent.
pub(crate) fn optional_file(read: Result<Vec<u8>>) -> Result<Option<Vec<u8>>> {
    read.map(Some)
        .or_else(|error| match error.downcast_ref::<std::io::Error>() {
            Some(io) if io.kind() == std::io::ErrorKind::NotFound => Ok(None),
            _ => Err(error),
        })
}

#[derive(Default)]
pub(crate) struct FileIdentity {
    pub device: u64,
    pub inode: u64,
    pub changed: (i64, i64),
}

/// Extract the Unix identity of an already observed file, without restatting it.
pub(crate) fn file_identity(metadata: &std::fs::Metadata) -> Option<FileIdentity> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(FileIdentity {
            device: metadata.dev(),
            inode: metadata.ino(),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        })
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        None
    }
}

/// Shape only: legacy on-disk references allow either hex case. Each caller
/// still owns path spelling and content verification.
pub(crate) fn is_sha256_hex(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

// Both codecs share a directory and suffix, not their admission policy.
const SHARED_OBJECTS: &str = "shared";

pub(crate) fn shared_object_dir(session: &Path) -> PathBuf {
    let mut path = session.join("blobs");
    path.push(SHARED_OBJECTS);
    path
}

pub(crate) enum SharedObject {
    BlobChunk,
    MessageNode,
}

impl SharedObject {
    pub(crate) fn push_file(self, path: &mut PathBuf, hash: &str) -> Result<()> {
        match self {
            Self::BlobChunk => anyhow::ensure!(is_sha256_hex(hash), "invalid shared blob hash"),
            Self::MessageNode => {
                anyhow::ensure!(is_lower_sha256(hash), "invalid shared journal message hash")
            }
        }
        path.push(hash);
        path.set_extension("bin");
        Ok(())
    }

    pub(crate) fn relative(self, hash: &str) -> Result<PathBuf> {
        let mut path = PathBuf::with_capacity(SHARED_OBJECTS.len() + 1 + 64 + ".bin".len());
        path.push(SHARED_OBJECTS);
        self.push_file(&mut path, hash)?;
        Ok(path)
    }
}

/// A text field in a generic read-only projection borrows plain JSON strings
/// and owns escaped ones. The persisted writers still use their original types.
#[derive(serde::Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(transparent)]
pub(crate) struct BorrowedText<'a>(#[serde(borrow)] pub(crate) Cow<'a, str>);

impl Borrow<str> for BorrowedText<'_> {
    fn borrow(&self) -> &str {
        self.0.as_ref()
    }
}

/// Validate all keys and values when a reader does not retain a map.
pub(crate) struct CheckedMap<K, V>(std::marker::PhantomData<fn() -> (K, V)>);

impl<K, V> Default for CheckedMap<K, V> {
    fn default() -> Self {
        Self(std::marker::PhantomData)
    }
}

impl<'de, K: serde::Deserialize<'de>, V: serde::Deserialize<'de>> serde::Deserialize<'de>
    for CheckedMap<K, V>
{
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        deserializer.deserialize_map(Self::default())
    }
}

impl<'de, K: serde::Deserialize<'de>, V: serde::Deserialize<'de>> serde::de::Visitor<'de>
    for CheckedMap<K, V>
{
    type Value = Self;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a map")
    }

    fn visit_map<M: serde::de::MapAccess<'de>>(
        self,
        mut map: M,
    ) -> std::result::Result<Self::Value, M::Error> {
        while map.next_entry::<K, V>()?.is_some() {}
        Ok(self)
    }
}

pub(crate) const MAX_PAYLOAD_BYTES: usize = 64 * 1024 * 1024;

/// Refuse an oversized chunk before delegating; charge only bytes actually written.
pub(crate) struct Limited<W> {
    pub(crate) out: W,
    pub(crate) remaining: u64,
    pub(crate) exceeded: &'static str,
}

impl<W: std::io::Write> std::io::Write for Limited<W> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() as u64 > self.remaining {
            return Err(std::io::Error::other(self.exceeded));
        }
        let written = self.out.write(bytes)?;
        self.remaining -= written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.out.flush()
    }
}

pub(crate) fn limited_writer<W: std::io::Write>(
    out: W,
    remaining: usize,
    exceeded: &'static str,
) -> Limited<W> {
    Limited {
        out,
        remaining: remaining as u64,
        exceeded,
    }
}

pub(crate) fn compact_json_len(value: &impl serde::Serialize) -> Result<usize> {
    let mut count = limited_writer(std::io::sink(), usize::MAX, "encoded record size overflow");
    serde_json::to_writer(&mut count, value)?;
    Ok(usize::MAX - count.remaining as usize)
}

/// SHA-256 over an optional prefix and the bytes successfully written.
pub(crate) struct Sha256Writer<W = std::io::Sink> {
    out: W,
    hash: ring::digest::Context,
}

impl Sha256Writer {
    pub(crate) fn new() -> Self {
        Self::with_output(std::io::sink())
    }
}

impl<W> Sha256Writer<W> {
    pub(crate) fn with_output(out: W) -> Self {
        Self {
            out,
            hash: ring::digest::Context::new(&ring::digest::SHA256),
        }
    }

    pub(crate) fn with_prefix(out: W, prefix: &[u8]) -> Self {
        let mut writer = Self::with_output(out);
        writer.hash.update(prefix);
        writer
    }

    pub(crate) fn finish(self) -> ring::digest::Digest {
        self.hash.finish()
    }

    pub(crate) fn finish_hex(self) -> String {
        digest_hex(self.finish())
    }
}

impl<W: std::io::Write> std::io::Write for Sha256Writer<W> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let written = self.out.write(bytes)?;
        self.hash.update(&bytes[..written]);
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.out.flush()
    }
}

#[cfg(test)]
#[test]
fn encoded_bytes_matches_compact_json_after_deserialization() {
    for raw in [
        r#" { "name" : "\u3053\u3093", "a": null, "name" : "é" } "#,
        r#"[1e1, -0.0, 1e-300, 18446744073709551615]"#,
        r#""\u0000\t\r\b\f\n\"\\\/😺""#,
        r#"{"empty":{},"array":[[],true,null,false]}"#,
    ] {
        let value: serde_json::Value = serde_json::from_str(raw).unwrap();
        assert_eq!(
            compact_json_len(&value).unwrap(),
            serde_json::to_vec(&value).unwrap().len()
        );
    }
}

#[cfg(test)]
#[test]
fn bounded_read_default_and_zero_hint_preserve_limits_and_object_checks() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("record");
    let edge = vec![b'x'; 64 * 1024 + 1];
    for data in [
        b"".as_slice(),
        b"small value",
        &edge[..512],
        &edge[..64 * 1024],
        &edge[..],
    ] {
        std::fs::write(&path, data).unwrap();
        assert_eq!(bounded_read(&path, data.len()).unwrap(), data);
        assert_eq!(
            bounded_read_with_size_hint(&path, data.len(), 0).unwrap(),
            data
        );
        if !data.is_empty() {
            let maximum = data.len() - 1;
            assert_eq!(
                bounded_read_with_size_hint(&path, maximum, 0)
                    .unwrap_err()
                    .to_string(),
                bounded_read(&path, maximum).unwrap_err().to_string()
            );
        }
    }
    for other in [dir.path().join("absent"), dir.path().to_path_buf()] {
        assert!(bounded_read(&other, 128).is_err());
        assert!(bounded_read_with_size_hint(&other, 128, 0).is_err());
    }
}

#[cfg(test)]
#[test]
fn sha256_hex_matches_persisted_lowercase_format() {
    assert_eq!(
        sha256_hex(b""),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        sha256_hex(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
}
