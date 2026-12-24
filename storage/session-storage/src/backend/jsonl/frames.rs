//! v21 source identity, incremental digest and diagnostics over one physical reader.
use super::super::{PageCursor, SourceVersion};
use crate::io::{MAX_PAYLOAD_BYTES, digest_hex};
use ::record_store::jsonl_frames::PinnedLfFrames;
pub(super) use ::record_store::jsonl_frames::ReadFrame;
use anyhow::{Result, ensure};
use ring::digest::{Context as HashContext, Digest, SHA256};
use std::path::Path;

pub(crate) struct PinnedFrames {
    source: PinnedLfFrames,
    hash: HashContext,
}

impl PinnedFrames {
    pub(super) fn pin(
        path: &Path,
        warm_extent: Option<u64>,
    ) -> Result<(Self, Option<SourceVersion>)> {
        let (source, version) = PinnedLfFrames::pin(path, warm_extent, version_from_metadata)?;
        Ok((
            Self {
                source,
                hash: HashContext::new(&SHA256),
            },
            version,
        ))
    }

    pub(super) fn hash_fixed_prefix(&self) -> Result<String> {
        self.hash_prefix(self.length()).map(digest_hex)
    }

    pub(super) fn hash_prefix(&self, length: u64) -> Result<Digest> {
        let mut hash = HashContext::new(&SHA256);
        self.source.visit_prefix(length, |bytes| {
            crate::diagnostics::fingerprint(bytes.len());
            hash.update(bytes);
        })?;
        Ok(hash.finish())
    }

    pub(super) fn position(&mut self, offset: u64, hash: HashContext) -> Result<()> {
        self.source.position(offset)?;
        self.hash = hash;
        Ok(())
    }

    pub(super) fn length(&self) -> u64 {
        self.source.length()
    }

    pub(crate) fn writer_head(&self) -> (u64, HashContext) {
        (self.length(), self.hash.clone())
    }

    pub(super) fn cursor(&self) -> PageCursor {
        PageCursor {
            position: self.source.offset(),
            hash: self.hash.clone(),
        }
    }

    pub(super) fn at_pinned_end(&self) -> bool {
        self.source.at_pinned_end()
    }

    #[cfg(test)]
    pub(super) fn buffer_capacity(&self) -> usize {
        self.source.buffer_capacity().unwrap()
    }

    pub(super) fn source_version(&self) -> Result<Option<SourceVersion>> {
        self.source
            .metadata()?
            .as_ref()
            .map(version_from_metadata)
            .transpose()
    }

    pub(super) fn next<T>(
        &mut self,
        line: &mut Vec<u8>,
        cancelled: Option<&dyn Fn() -> bool>,
        decode_payload: impl FnOnce(&[u8]) -> Result<T>,
    ) -> Result<ReadFrame<T>> {
        let check = || {
            if cancelled.is_some_and(|poll| poll()) {
                return Err(std::io::Error::other("display snapshot capture canceled"));
            }
            Ok(())
        };
        self.source.next_checked(
            line,
            MAX_PAYLOAD_BYTES * 2,
            cancelled.map(|_| &check as &dyn Fn() -> std::io::Result<()>),
            |frame, payload| {
                crate::diagnostics::replayed_jsonl(frame.len());
                self.hash.update(frame);
                ensure!(
                    !payload.is_empty(),
                    "journal contains an empty complete line"
                );
                decode_payload(payload)
            },
        )
    }
}

fn version_from_metadata(metadata: &std::fs::Metadata) -> Result<SourceVersion> {
    let changed = crate::io::file_identity(metadata)
        .unwrap_or_default()
        .changed;
    Ok(SourceVersion {
        bytes: metadata.len(),
        modified: metadata.modified()?,
        changed,
    })
}
