//! One bounded physical candidate reader, shared by archive and journal codecs.

use std::io::{self, BufRead};

use anyhow::Result;

// This is an allocation retention cap, not a record size limit.
const MAX_RETAINED_LINE_CAPACITY: usize = 128 * 1024;
// Older inline records can exceed a MiB. Keep ordinary frames on their
// existing growth classes; a final partial block is meaningful at this size.
const WIDE_SPILL: usize = 1024 * 1024;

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
            // then continue at the first byte not already inspected.
            let count = inspected.len();
            spill.extend_from_slice(inspected);
            reader.consume(count);
        }
        // The bounded spill reader below retries interrupted reads.
        Err(error) if error.kind() == io::ErrorKind::Interrupted => spill.clear(),
        Err(error) => return Err(error.into()),
    }

    let result = (|| {
        finish_frame(reader, spill, cap)?;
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

fn finish_frame(reader: &mut impl BufRead, spill: &mut Vec<u8>, cap: usize) -> io::Result<()> {
    while spill.len() < cap {
        let bytes = match reader.fill_buf() {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        if bytes.is_empty() {
            break;
        }
        let remaining = cap - spill.len();
        let bytes = &bytes[..bytes.len().min(remaining)];
        let lf = memchr::memchr(b'\n', bytes);
        let count = lf.map_or(bytes.len(), |end| end + 1);
        let last = lf.is_some() || count == remaining;
        if last && spill.len() >= WIDE_SPILL {
            // The final extent is now known. Do not double a wide buffer
            // just to fit its last partial block before the decoder runs.
            spill.reserve_exact(count);
        }
        spill.extend_from_slice(&bytes[..count]);
        reader.consume(count);
        if last {
            break;
        }
    }
    Ok(())
}

#[test]
fn wide_candidate_fills_only_its_known_final_block_before_decode() {
    // A wide legacy row fills whole reader blocks before its short ending.
    // The following frame is already buffered alongside the end of this one.
    const BLOCK: usize = 64 * 1024;
    let mut input = vec![b'x'; WIDE_SPILL];
    input.extend_from_slice("строка 🦀\nnext\n".as_bytes());
    let length = input.len() - b"next\n".len();

    let mut terminal_spill = vec![b'x'; WIDE_SPILL];
    let mut tail = &input[WIDE_SPILL..];
    finish_frame(&mut tail, &mut terminal_spill, length + 1).unwrap();
    assert_eq!(terminal_spill, &input[..length]);
    assert!(terminal_spill.capacity() < WIDE_SPILL + BLOCK);
    assert_eq!(tail, b"next\n");

    let mut reader = io::BufReader::with_capacity(BLOCK, input.as_slice());
    let mut spill = Vec::new();
    let row = with_bounded_lf_frame(&mut reader, &mut spill, length, |row| {
        // Keep decoder observations and the physical frame contract exact.
        assert_eq!(row, &input[..length]);
        Ok(row.len())
    })
    .unwrap();
    assert_eq!(row, Some(length));
    assert_eq!(spill.capacity(), 0);
    let next = with_bounded_lf_frame(&mut reader, &mut spill, length, |row| Ok(row.to_vec()));
    assert_eq!(next.unwrap().as_deref(), Some(b"next\n".as_slice()));

    // An oversized candidate still consumes exactly cap + 1 bytes for
    // codec rejection, even if the buffer already contains a later LF.
    let mut reader = io::BufReader::with_capacity(BLOCK, input.as_slice());
    let mut spill = Vec::new();
    let too_wide = with_bounded_lf_frame::<()>(&mut reader, &mut spill, WIDE_SPILL, |row| {
        assert_eq!(row, &input[..WIDE_SPILL + 1]);
        anyhow::bail!("codec rejected oversized record");
    });
    assert_eq!(
        too_wide.unwrap_err().to_string(),
        "codec rejected oversized record"
    );
    assert_eq!(spill.capacity(), 0);
    assert_eq!(reader.fill_buf().unwrap(), &input[WIDE_SPILL + 1..]);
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
