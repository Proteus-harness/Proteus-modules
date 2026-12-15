use crate::domain::{ImageRef, MAX_IMAGE_BYTES, ToolContent, image_mime_type};
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use std::{
    fs::File,
    io::{self, Read},
};

/// Inline tool images in canonical order. The adapter owns the capability
/// decision and the provider-specific wire representation.
pub(super) fn tool_images(content: &[ToolContent]) -> impl Iterator<Item = (&str, &str)> {
    content.iter().filter_map(|part| match part {
        ToolContent::Image { mime_type, data } => Some((mime_type.as_str(), data.as_str())),
        _ => None,
    })
}

// Only the last block may need padding.
const ENCODE_BLOCK: usize = 3 * 64 * 1024;

// The inline tool URL adds its retained payload here. A local attachment uses
// the same prefix and streams the encoded payload into the final buffer.
pub(super) fn data_url_parts<'a>(mime: &'a str, data: &'a str) -> [&'a str; 4] {
    ["data:", mime, ";base64,", data]
}

fn encode_image(image: &ImageRef, prefix: &[&str]) -> Result<String> {
    let read_error = || format!("cannot read attached image '{}'", image.name);
    let len = std::fs::metadata(&image.path)
        .with_context(read_error)?
        .len();
    ensure!(len <= MAX_IMAGE_BYTES as u64, "image exceeds 5 MiB");

    let mut file = File::open(&image.path).with_context(read_error)?;
    let mut block = Vec::with_capacity((len as usize).min(ENCODE_BLOCK));
    let read_block = |file: &mut File, block: &mut Vec<u8>| {
        file.take(ENCODE_BLOCK as u64)
            .read_to_end(block)
            .with_context(read_error)
    };
    read_block(&mut file, &mut block)?;
    // The MIME helper only probes the header of this first block. Even for
    // an invalid header, preserve an I/O error from the rest of the input.
    if image_mime_type(&block) != Some(image.mime_type.as_str()) {
        io::copy(&mut file, &mut io::sink()).with_context(read_error)?;
        anyhow::bail!("invalid attached image format");
    }

    let len_hint = if block.len() < ENCODE_BLOCK {
        block.len()
    } else {
        len as usize
    };
    let capacity = base64::encoded_len(len_hint, true)
        .and_then(|encoded| encoded.checked_add(prefix.iter().map(|part| part.len()).sum()))
        .expect("integer overflow when calculating buffer size");
    let mut output = String::with_capacity(capacity);
    output.extend(prefix.iter().copied());
    loop {
        STANDARD.encode_string(&block, &mut output);
        if block.len() < ENCODE_BLOCK {
            return Ok(output);
        }
        block.clear();
        read_block(&mut file, &mut block)?;
    }
}

pub(super) fn encoded(image: &ImageRef) -> Result<String> {
    encode_image(image, &[])
}

pub(super) fn data_url(image: &ImageRef) -> Result<String> {
    encode_image(image, &data_url_parts(&image.mime_type, ""))
}
