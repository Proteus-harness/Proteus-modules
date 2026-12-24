//! UTF-8 policy for bounded raw-byte reads. A real EOF is not a budget cut.

/// Only a read stopped by a byte budget may omit an unfinished trailing scalar.
/// Invalid interior bytes are errors at either boundary. File metadata is not
/// evidence that the actual read stopped before EOF.
pub(crate) fn decode_read_bytes(
    bytes: &[u8],
    at_budget_boundary: bool,
) -> Result<&str, std::str::Utf8Error> {
    if at_budget_boundary {
        // An incomplete UTF-8 scalar occupies at most three trailing bytes.
        // Probe only that suffix before validating the (possibly large) prefix.
        let suffix_start = bytes.len().saturating_sub(3);
        if let Some(last) = bytes[suffix_start..]
            .iter()
            .rposition(|byte| byte & 0xc0 != 0x80)
        {
            let split = suffix_start + last;
            let suffix = &bytes[split..];
            if suffix[0] >= 0xc2
                && validate(suffix).is_err_and(|error| error.error_len().is_none())
                && let Ok(prefix) = validate(&bytes[..split])
            {
                return Ok(prefix);
            }
        }
    }
    // If the prefix was itself invalid, use the full input to preserve the
    // error length even when the first malformed scalar straddled the split.
    validate(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_budget_boundary_can_omit_an_incomplete_scalar() {
        for text in ["я", "€", "😀"] {
            let bytes = text.as_bytes();
            for end in 1..bytes.len() {
                assert!(decode_read_bytes(&bytes[..end], false).is_err());
                assert_eq!(decode_read_bytes(&bytes[..end], true).unwrap(), "");
                let mut prefixed = b"valid".to_vec();
                prefixed.extend_from_slice(&bytes[..end]);
                assert!(decode_read_bytes(&prefixed, false).is_err());
                assert_eq!(decode_read_bytes(&prefixed, true).unwrap(), "valid");
            }
        }
    }

    #[test]
    fn invalid_bytes_are_never_repaired_and_valid_text_is_borrowed() {
        for bytes in [
            &b"valid\xfftail"[..],
            &b"\xc0\xaf"[..],
            &b"\xed\xa0\x80"[..],
        ] {
            for boundary in [false, true] {
                assert!(decode_read_bytes(bytes, boundary).is_err());
            }
        }
        for boundary in [false, true] {
            assert_eq!(decode_read_bytes(b"", boundary).unwrap(), "");
            let bytes = "a😀z".as_bytes();
            let text = decode_read_bytes(bytes, boundary).unwrap();
            assert_eq!(text, "a😀z");
            assert_eq!(text.as_ptr(), bytes.as_ptr());
        }
    }
}

#[cfg(test)]
thread_local! {
    static VALIDATED_BYTES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn validate(bytes: &[u8]) -> Result<&str, std::str::Utf8Error> {
    #[cfg(test)]
    VALIDATED_BYTES.with(|n| n.set(n.get() + bytes.len()));
    std::str::from_utf8(bytes)
}

#[cfg(test)]
#[test]
fn budget_cut_checks_the_large_prefix_only_once() {
    let mut bytes = vec![b'x'; 1024 * 1024];
    bytes.extend_from_slice(&"😀".as_bytes()[..3]);
    VALIDATED_BYTES.set(0);
    assert_eq!(decode_read_bytes(&bytes, true).unwrap().len(), 1024 * 1024);
    assert_eq!(VALIDATED_BYTES.get(), bytes.len());
}

#[cfg(test)]
#[test]
fn budget_cut_does_not_change_the_original_utf8_error() {
    let alphabet = [b'a', 0x80, 0xbf, 0xc0, 0xc2, 0xe0, 0xed, 0xf0, 0xf4, 0xff];
    for mut i in 0..10_000 {
        let mut bytes = [0; 4];
        for byte in &mut bytes {
            *byte = alphabet[i % 10];
            i /= 10;
        }
        let expected = match std::str::from_utf8(&bytes) {
            Err(error) if error.error_len().is_none() => {
                std::str::from_utf8(&bytes[..error.valid_up_to()])
            }
            result => result,
        };
        assert_eq!(decode_read_bytes(&bytes, true), expected, "{bytes:x?}");
    }
}
