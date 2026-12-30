//! A reusable, private image for a writer waiting on the model. This is not
//! a durable checkpoint. Each block is authenticated by an in-memory digest;
//! neither the lengths nor the file nor the page handles come from the client.
use super::*;
use anyhow::{Context, ensure};
use proteus_contracts::model_standard::MessageParts;
use std::{
    fs::File,
    io::{Read, Seek, Write},
};

const MIN_ROWS: usize = 4096;
const MAX_ROWS: usize = 65536;
const MAX_BYTES: usize = 16 << 20;
const BLOCK: usize = 256 << 10;
const REFRESH: usize = 1024;

mod codec;
use codec::{Decoder, encode};

pub(super) struct Image {
    file: File,
    // Only this process reads the image. Journal, checkpoint and IPC hashes
    // are independent of this disposable block-integrity check.
    blocks: Vec<(usize, blake3::Hash)>,
    // Cold payloads already live in private files. Preserve the actual page
    // handles, not paths or reconstructed client-supplied offsets.
    pages: Vec<(usize, MessageParts)>,
    pub(super) rows: usize,
}

impl Image {
    fn capture(dir: &std::path::Path, rows: &[CanonicalMessage]) -> Result<Self> {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let file = tempfile::tempfile_in(dir)?;
        // Never write even a single envelope before verifying that the
        // filesystem actually unlinked the fallback file.
        ensure!(file.metadata()?.nlink() == 0, "named standby file");
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        let mut image = Self {
            file,
            blocks: Vec::new(),
            pages: Vec::new(),
            rows: rows.len(),
        };
        let mut block = Vec::with_capacity(BLOCK);
        let decoder = Decoder::new();
        let mut bytes = Vec::new();
        let mut check = Vec::new();
        let mut left = MAX_BYTES;
        for (index, original) in rows.iter().enumerate() {
            let mut envelope;
            let row = if original.parts.is_cold() {
                envelope = original.clone();
                image
                    .pages
                    .push((index, std::mem::take(&mut envelope.parts)));
                &envelope
            } else {
                original
            };
            encode(row, &mut bytes)?;
            let decoded = decoder.decode(&bytes)?;
            encode(&decoded, &mut check)?;
            ensure!(decoded == *row && check == bytes, "lossy staged row");
            left = left
                .checked_sub(bytes.len() + 4)
                .context("image too large")?;
            if block.len() + bytes.len() + 4 > BLOCK {
                image.write(&block)?;
                block.clear();
            }
            block.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
            block.extend_from_slice(&bytes);
        }
        image.write(&block)?;
        Ok(image)
    }

    fn write(&mut self, block: &[u8]) -> Result<()> {
        self.file.write_all(block)?;
        self.blocks.push((block.len(), blake3::hash(block)));
        Ok(())
    }

    fn read(&mut self, suffix: usize) -> Result<Vec<CanonicalMessage>> {
        let decoder = Decoder::new();
        self.file.rewind()?;
        // Leave room for the next few model/tool messages. Restoring to
        // exact capacity forces a large reallocation on the first append.
        let mut rows = Vec::with_capacity(self.rows + suffix + 8);
        let mut buffer = vec![0; BLOCK];
        for &(len, expected) in &self.blocks {
            let block = &mut buffer[..len];
            self.file.read_exact(block)?;
            ensure!(blake3::hash(block) == expected, "corrupt parked image");
            let mut data = &block[..];
            while !data.is_empty() {
                let (n, rest) = data.split_at_checked(4).context("missing frame length")?;
                let (row, rest) = rest
                    .split_at_checked(u32::from_le_bytes(n.try_into()?) as usize)
                    .context("missing frame")?;
                rows.push(decoder.decode(row)?);
                data = rest;
            }
        }
        ensure!(
            rows.len() == self.rows && self.file.read(&mut buffer[..1])? == 0,
            "image extent changed"
        );
        for (i, parts) in &self.pages {
            rows[*i].parts = parts.clone();
        }
        Ok(rows)
    }
}

// Keep a detached validator inaccessible until ALL its messages are back.
pub(crate) struct Parked {
    detached: Box<Fold>,
    oversized_display: bool,
}

impl Parked {
    pub(crate) fn prepare(dir: &std::path::Path, fold: &mut Fold) -> bool {
        let rows = fold.validation.history();
        if !(MIN_ROWS..=MAX_ROWS).contains(&rows.len()) || !fold.can_keep_paged() {
            return false;
        }
        if fold.residency.declined.is_some() {
            return false;
        }
        let slot = &mut fold.residency.image;
        if slot
            .as_ref()
            .is_some_and(|p| (p.rows..p.rows + REFRESH).contains(&rows.len()))
        {
            return true;
        }
        // Bound re-encoding work on a full filesystem or a non-roundtripping
        // prefix. Retry only after a replacement or a new paging pass.
        *slot = None;
        *slot = Image::capture(dir, rows).ok().map(Box::new);
        if slot.is_none() {
            fold.residency.declined = Some(rows.len());
        }
        slot.is_some()
    }

    pub(crate) fn freeze(mut fold: Fold) -> Self {
        use proteus_contracts::contracts::session_storage::SESSION_STORAGE_MAX_DISPLAY_STATE_BYTES;
        let n = fold.residency.image.as_ref().expect("prepared image").rows;
        let oversized_display = fold.payload_at_least(SESSION_STORAGE_MAX_DISPLAY_STATE_BYTES);
        fold.validation = fold.validation.checkpoint_suffix(n);
        Self {
            detached: Box::new(fold),
            oversized_display,
        }
    }

    pub(crate) fn revision(&self) -> StorageRevision {
        self.detached.revision()
    }

    pub(crate) fn oversized_display(&self) -> bool {
        self.oversized_display
    }

    pub(crate) fn usage(&self) -> &UsageProjection {
        &self.detached.usage
    }

    pub(crate) fn thaw(self) -> Option<Fold> {
        let mut fold = *self.detached;
        let rows = fold
            .residency
            .image
            .as_mut()?
            .read(fold.validation.history().len())
            .ok()?;
        fold.validation.restore_checkpoint_prefix(rows).ok()?;
        Some(fold)
    }
}

#[cfg(test)]
mod tests;
