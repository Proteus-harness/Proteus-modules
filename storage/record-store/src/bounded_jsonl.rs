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

    let remaining = cap - spill.len();
    if remaining != 0 {
        io::Read::take(reader, remaining as u64).read_until(b'\n', spill)?;
    }
    if spill.is_empty() {
        return Ok(None);
    }
    let result = visit(spill);
    if spill.capacity() > MAX_RETAINED_LINE_CAPACITY {
        *spill = Vec::new();
    }
    result.map(Some)
}
