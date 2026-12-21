//! A completed terminal stays readable by cursor even after its model session
//! has gone away. Compress independent blocks so a late read inflates at most two.
use super::{READ_LIMIT, encode_parts};
use anyhow::{Result, ensure};
use miniz_oxide::{deflate::compress_to_vec_zlib, inflate::decompress_to_vec_zlib_with_limit};

pub(super) struct Archive {
    pub(super) len: usize,
    blocks: Vec<Box<[u8]>>,
}

impl Archive {
    pub(super) fn pack(bytes: &[u8]) -> Option<Self> {
        let mut blocks = Vec::with_capacity(bytes.len().div_ceil(READ_LIMIT));
        let mut stored = 0;
        for block in bytes.chunks(READ_LIMIT) {
            let packed = compress_to_vec_zlib(block, 1);
            // Skip further work on random or already compressed streams.
            if blocks.is_empty() && packed.len() >= block.len() {
                return None;
            }
            stored += packed.len();
            if stored >= bytes.len() * 7 / 8 {
                return None;
            }
            blocks.push(packed.into_boxed_slice());
        }
        Some(Self {
            len: bytes.len(),
            blocks,
        })
    }

    fn unpack(&self, index: usize) -> Result<Vec<u8>> {
        let expected = READ_LIMIT.min(self.len - index * READ_LIMIT);
        let bytes = decompress_to_vec_zlib_with_limit(&self.blocks[index], expected)
            .map_err(|_| anyhow::anyhow!("invalid packed terminal output"))?;
        ensure!(bytes.len() == expected, "truncated packed terminal output");
        Ok(bytes)
    }

    pub(super) fn encode(&self, offset: usize, count: usize) -> Result<String> {
        if count == 0 {
            return Ok(String::new());
        }
        let index = offset / READ_LIMIT;
        let first = self.unpack(index)?;
        let first = &first[offset % READ_LIMIT..];
        if count <= first.len() {
            return Ok(encode_parts(&first[..count], &[]));
        }
        let second = self.unpack(index + 1)?;
        Ok(encode_parts(first, &second[..count - first.len()]))
    }
}
