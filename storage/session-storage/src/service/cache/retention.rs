//! Opportunistic eviction hints only. These references never authorize a read,
//! select a journal generation or exempt a file from the hard cache quota.
use super::path;
use serde::Deserialize;
use std::{
    borrow::Cow,
    collections::HashSet,
    ffi::{OsStr, OsString},
    path::Path,
    time::SystemTime,
};

const HEAD: &str = "display-view-v2-head";
const MAX_INDEX_BYTES: usize = 8 * 1024 * 1024;

// Skip the usage ledger and all payloads. Unknown layouts fall back to age.
#[derive(Deserialize)]
struct Envelope<'a> {
    #[serde(borrow)]
    value: Index<'a>,
}

#[derive(Deserialize)]
struct Index<'a> {
    #[serde(borrow)]
    transcript: Section<'a>,
    #[serde(borrow)]
    conversation: Section<'a>,
    #[serde(borrow)]
    context: Section<'a>,
}

#[derive(Deserialize)]
struct Section<'a> {
    #[serde(borrow)]
    pages: Vec<Leaf<'a>>,
    #[serde(default, borrow)]
    packs: Vec<Leaf<'a>>,
}

#[derive(Deserialize)]
struct Leaf<'a> {
    #[serde(borrow)]
    hash: Cow<'a, str>,
}

impl Section<'_> {
    fn names(self) -> impl Iterator<Item = OsString> {
        const PREFIX: &str = "display-data-";
        // Borrow ordinary hashes from the index and keep one transient key
        // per section. The returned set still owns exactly the cache names.
        let mut key = String::new();
        self.pages
            .into_iter()
            .chain(self.packs)
            .filter_map(move |leaf| {
                if !crate::io::is_sha256_hex(&leaf.hash) {
                    return None;
                }
                key.truncate(PREFIX.len());
                if key.is_empty() {
                    key.push_str(PREFIX);
                }
                key.push_str(&leaf.hash);
                Some(name(&key))
            })
    }
}

fn name(key: &str) -> OsString {
    path(Path::new(""), key).into_os_string()
}

pub(super) struct Display {
    published: SystemTime,
    transcript: HashSet<OsString>,
    other: HashSet<OsString>,
}

impl Display {
    pub(super) fn read(dir: &Path) -> Option<Self> {
        let head = path(dir, HEAD);
        let meta = head.symlink_metadata().ok()?;
        if !meta.is_file() || meta.len() > MAX_INDEX_BYTES as u64 {
            return None;
        }
        let raw =
            crate::io::bounded_read_with_size_hint(&head, MAX_INDEX_BYTES, MAX_INDEX_BYTES).ok()?;
        let index = serde_json::from_slice::<Envelope>(&raw).ok()?.value;
        let mut transcript: HashSet<_> = index.transcript.names().collect();
        transcript.insert(name(HEAD));
        transcript.insert(name("display-view-v2-prefix"));
        Some(Self {
            published: meta.modified().ok()?,
            transcript,
            other: index
                .conversation
                .names()
                .chain(index.context.names())
                .collect(),
        })
    }

    pub(super) fn priority(&self, name: &OsStr, modified: SystemTime) -> u8 {
        if self.transcript.contains(name) {
            2
        } else if modified >= self.published || self.other.contains(name) {
            // A newer page may still be waiting for its index to be published.
            1
        } else {
            0
        }
    }
}

#[cfg(test)]
#[test]
fn retention_hints_keep_escaped_hash_spelling_and_publication_priority() {
    let root = tempfile::tempdir().unwrap();
    let transcript = "A".repeat(64);
    let conversation = "b".repeat(64);
    let escaped = format!(r"\u0041{}", &transcript[1..]);
    let body = format!(
        r#"{{"value":{{"transcript":{{"pages":[{{"hash":"{escaped}"}}]}},
        "conversation":{{"pages":[],"packs":[{{"hash":"{conversation}"}}]}},
        "context":{{"pages":[{{"hash":"invalid"}}]}}}}}}"#
    );
    let head = path(root.path(), HEAD);
    std::fs::write(&head, body).unwrap();
    let display = Display::read(root.path()).unwrap();
    let old = SystemTime::UNIX_EPOCH;
    assert_eq!(
        display.priority(&name(&format!("display-data-{transcript}")), old),
        2
    );
    assert_eq!(
        display.priority(&name(&format!("display-data-{conversation}")), old),
        1
    );
    assert_eq!(display.priority(&name("display-data-invalid"), old), 0);
    assert_eq!(display.priority(&name("unlisted"), display.published), 1);

    std::fs::write(
        head,
        r#"{"value":{"transcript":{"pages":[{"hash":42}]},
        "conversation":{"pages":[]},"context":{"pages":[]}}}"#,
    )
    .unwrap();
    assert!(Display::read(root.path()).is_none());
}
