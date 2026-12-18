//! Exact byte accounting without retaining the rendered payload.

use std::io::{self, Write};

pub fn serialized_json_len(value: &impl serde::Serialize) -> serde_json::Result<usize> {
    let mut counter = ByteCounter::default();
    serde_json::to_writer(&mut counter, value)?;
    Ok(counter.into_count())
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
