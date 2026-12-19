//! Opportunistic eviction hints only. These references never authorize a read,
//! select a journal generation or exempt a file from the hard cache quota.
use super::path;
use serde::Deserialize;
use std::{
    collections::HashSet,
    ffi::{OsStr, OsString},
    path::Path,
    time::SystemTime,
};

const HEAD: &str = "display-view-v2-head";
const MAX_INDEX_BYTES: usize = 8 * 1024 * 1024;

// Skip the usage ledger and all payloads. Unknown layouts fall back to age.
#[derive(Deserialize)]
struct Envelope {
    value: Index,
}

#[derive(Deserialize)]
struct Index {
    transcript: Section,
    conversation: Section,
    context: Section,
}

#[derive(Deserialize)]
struct Section {
    pages: Vec<Leaf>,
    #[serde(default)]
    packs: Vec<Leaf>,
}

#[derive(Deserialize)]
struct Leaf {
    hash: String,
}

impl Section {
    fn names(self) -> impl Iterator<Item = OsString> {
        self.pages.into_iter().chain(self.packs).filter_map(|leaf| {
            let hash = leaf.hash;
            crate::io::is_sha256_hex(&hash).then(|| name(&format!("display-data-{hash}")))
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
