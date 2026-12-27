//! Exact byte accounting without retaining the rendered payload.

use std::io::{self, Write};

pub fn serialized_json_len(value: &impl serde::Serialize) -> serde_json::Result<usize> {
    let mut counter = ByteCounter::default();
    serde_json::to_writer(&mut counter, value)?;
    Ok(counter.into_count())
}

/// Exact byte count of a compact JSON string, including its two quotes.
pub fn serialized_json_str_len(text: &str) -> usize {
    let len = text.len();
    if !(32..=(isize::MAX as usize - 2) / 6).contains(&len) {
        // Short strings use the stock serializer. Very large ones preserve
        // its checked capacity behavior rather than overflowing arithmetic.
        return serialized_json_len(&text).expect("counting JSON string bytes");
    }

    // The compact writer preserves UTF-8 bytes except for these ASCII
    // escapes. Counting fixed blocks avoids a generic serializer traversal.
    fn extra(byte: u8) -> u8 {
        let escaped = (byte < 32) | (byte == b'"') | (byte == b'\\');
        let long_control = (byte < 8) | ((byte >= 14) & (byte < 32)) | (byte == 11);
        u8::from(escaped) + 4 * u8::from(long_control)
    }

    // A control escape contributes at most five extra bytes. Each subtotal
    // (32 * 5 at most) fits in a byte, allowing the compiler to vectorize it.
    let (blocks, tail) = text.as_bytes().as_chunks::<32>();
    let subtotal = |bytes: &[u8]| usize::from(bytes.iter().copied().map(extra).sum::<u8>());
    2 + len + blocks.iter().map(|block| subtotal(block)).sum::<usize>() + subtotal(tail)
}

#[cfg(test)]
#[test]
fn string_count_matches_compact_json_for_each_escape_and_block_boundary() {
    let every_ascii: String = (0..=127).map(char::from).collect();
    for prefix in 0..65 {
        for padding in [0, 1, 31, 32, 33, 67, 129] {
            let text = format!(
                "{}{every_ascii}日本語 пример 👩‍🚀 \u{2028}\u{2029} {padding}/{}",
                "x".repeat(prefix),
                "я".repeat(padding),
            );
            assert_eq!(
                serialized_json_str_len(&text),
                serde_json::to_vec(&text).unwrap().len()
            );
        }
    }
    for input in [
        "",
        "\"",
        "\\",
        "\0",
        " \r\n\t",
        "中文",
        "\u{7f}",
        "\u{10ffff}",
    ] {
        assert_eq!(
            serialized_json_str_len(input),
            serde_json::to_vec(input).unwrap().len()
        );
    }
}

#[derive(Default)]
pub struct ByteCounter(usize);

impl ByteCounter {
    pub fn into_count(self) -> usize {
        self.0
    }
}

impl Write for ByteCounter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        // Match the representable capacity of the owned rendering.
        self.0 = self
            .0
            .checked_add(bytes.len())
            .filter(|length| *length <= isize::MAX as usize)
            .expect("capacity overflow");
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
#[test]
fn counter_accepts_all_bytes_and_preserves_capacity_overflow_as_panic() {
    let mut counter = ByteCounter(0);
    assert_eq!(counter.write("中😀".as_bytes()).unwrap(), 7);
    assert_eq!(counter.0, 7);
    assert_eq!(counter.write(b"").unwrap(), 0);
    assert!(counter.flush().is_ok());

    let mut counter = ByteCounter(isize::MAX as usize - 1);
    assert_eq!(counter.write(b"x").unwrap(), 1);
    assert_eq!(counter.0, isize::MAX as usize);
    assert_eq!(counter.write(b"").unwrap(), 0);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| counter.write(b"x")));
    assert!(
        result.is_err(),
        "capacity overflow must not become an ignored error"
    );
    assert_eq!(counter.0, isize::MAX as usize);

    // Also exercise arithmetic overflow directly without allocating huge input.
    let mut counter = ByteCounter(usize::MAX);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| counter.write(b"x")));
    assert!(result.is_err());
    assert_eq!(counter.0, usize::MAX);
}
