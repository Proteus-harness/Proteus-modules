//! One bounded physical candidate reader, shared by archive and journal codecs.

use std::io::{self, BufRead};

use anyhow::Result;

// This is an allocation retention cap, not a record size limit.
const MAX_RETAINED_LINE_CAPACITY: usize = 128 * 1024;

/// Visit one candidate with its literal LF, if present. The selected codec
/// must reject a partial or oversized frame. None means no bytes were read.
pub fn with_bounded_lf_frame<T>(
    reader: &mut impl BufRead,
    spill: &mut Vec<u8>,
    max_frame_bytes: usize,
    visit: impl FnOnce(&[u8]) -> Result<T>,
) -> Result<Option<T>> {
    let cap = max_frame_bytes.saturating_add(1);
    match reader.fill_buf() {
        Ok(bytes) => {
            let inspected = &bytes[..bytes.len().min(cap)];
            if let Some(end) = memchr::memchr(b'\n', inspected)
                && end < max_frame_bytes
            {
                let count = end + 1;
                let result = visit(&inspected[..count]);
                reader.consume(count);
                return result.map(Some);
            }

            spill.clear();
            if inspected.is_empty() {
                return Ok(None);
            }
            // These bytes contain no usable complete frame. Keep them once,
            // then resume read_until at the first byte not already inspected.
            let count = inspected.len();
            spill.extend_from_slice(inspected);
            reader.consume(count);
        }
        // The bounded read_until below retries interrupted reads.
        Err(error) if error.kind() == io::ErrorKind::Interrupted => spill.clear(),
        Err(error) => return Err(error.into()),
    }

    let result = (|| {
        let remaining = cap - spill.len();
        if remaining != 0 {
            io::Read::take(reader, remaining as u64).read_until(b'\n', spill)?;
        }
        if spill.is_empty() {
            return Ok(None);
        }
        visit(spill).map(Some)
    })();
    // Apply the retention cap after read failures as well as callback errors.
    if spill.capacity() > MAX_RETAINED_LINE_CAPACITY {
        *spill = Vec::new();
    }
    result
}

#[test]
fn interrupted_large_frame_does_not_leave_oversized_reusable_storage() {
    use std::io::Read;

    struct FailedRead(Vec<u8>);
    impl Read for FailedRead {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            unreachable!("the frame reader uses BufRead")
        }
    }
    impl BufRead for FailedRead {
        fn fill_buf(&mut self) -> io::Result<&[u8]> {
            if self.0.is_empty() {
                Err(io::Error::other("test read failure"))
            } else {
                Ok(&self.0)
            }
        }
        fn consume(&mut self, count: usize) {
            assert_eq!(count, self.0.len());
            self.0.clear();
        }
    }
    let mut reader = FailedRead(vec![b'a'; 256 * 1024]);
    let mut spill = Vec::new();
    let error = with_bounded_lf_frame::<()>(&mut reader, &mut spill, 1024 * 1024, |_| {
        panic!("a failed frame is not a complete candidate")
    })
    .unwrap_err();
    assert_eq!(error.to_string(), "test read failure");
    assert_eq!(spill.capacity(), 0);
    let mut next = io::BufReader::with_capacity(2, &b"ok\n"[..]);
    assert_eq!(
        with_bounded_lf_frame(&mut next, &mut spill, 32, |row| Ok(row.to_vec())).unwrap(),
        Some(b"ok\n".to_vec())
    );
}
