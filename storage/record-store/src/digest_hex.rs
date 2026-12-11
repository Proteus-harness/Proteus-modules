//! Canonical lowercase encoding shared by independent persisted formats.
const HEX: &[u8; 16] = b"0123456789abcdef";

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
    let mut encoded = String::with_capacity(digest.as_ref().len() * 2);
    append_digest_hex(&mut encoded, digest);
    encoded
}

pub fn append_digest_hex(encoded: &mut String, digest: ring::digest::Digest) {
    for &byte in digest.as_ref() {
        encoded.push(char::from(HEX[(byte >> 4) as usize]));
        encoded.push(char::from(HEX[(byte & 0x0f) as usize]));
    }
}
