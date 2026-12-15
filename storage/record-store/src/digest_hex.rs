//! Canonical lowercase encoding shared by independent persisted formats.
const HEX: &[u8; 16] = b"0123456789abcdef";

/// Text shape only. Each reader still authenticates the bytes it owns.
#[cfg(any(feature = "sealed-jsonl", all(unix, feature = "sqlite-row-io")))]
pub(super) fn is_lower_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn digest_matches(digest: ring::digest::Digest, expected: &str) -> bool {
    lower_hex_matches(digest.as_ref(), expected)
}

/// Compare binary bytes to their canonical lowercase hexadecimal representation.
pub fn lower_hex_matches(bytes: &[u8], expected: &str) -> bool {
    let expected = expected.as_bytes();
    expected.len() == bytes.len() * 2
        && bytes
            .iter()
            .zip(expected.chunks_exact(2))
            .all(|(&byte, hex)| {
                hex[0] == HEX[(byte >> 4) as usize] && hex[1] == HEX[(byte & 0x0f) as usize]
            })
}

pub fn digest_hex(digest: ring::digest::Digest) -> String {
    lower_hex(digest.as_ref())
}

pub(crate) fn lower_hex(bytes: &[u8]) -> String {
    let mut encoded = String::with_capacity(bytes.len() * 2);
    append_lower_hex(&mut encoded, bytes);
    encoded
}

pub fn append_digest_hex(encoded: &mut String, digest: ring::digest::Digest) {
    append_lower_hex(encoded, digest.as_ref());
}

fn append_lower_hex(encoded: &mut String, bytes: &[u8]) {
    for &byte in bytes {
        encoded.push(char::from(HEX[(byte >> 4) as usize]));
        encoded.push(char::from(HEX[(byte & 0x0f) as usize]));
    }
}
