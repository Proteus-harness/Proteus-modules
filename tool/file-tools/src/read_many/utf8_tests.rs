use super::*;

#[test]
fn observed_eof_is_strict_even_when_old_metadata_claims_more_bytes() {
    let mut scratch = Vec::new();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tail.txt");
    std::fs::write(&path, b"valid\xc3").unwrap();
    for original_bytes in [6, 100] {
        for limit in [6, 10] {
            let error = read_text_prefix(&path, limit, original_bytes, &mut scratch).unwrap_err();
            assert!(error.contains("failed to decode"));
            assert_eq!(
                read_single_raw(&path, ["== ", "tail.txt", " ==\n"], limit, original_bytes)
                    .unwrap_err(),
                error
            );
        }
    }
}

#[test]
fn byte_cut_allows_only_incomplete_tail_and_preserves_conservative_metadata() {
    let mut scratch = Vec::new();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("text.txt");
    std::fs::write(&path, "valid😀tail").unwrap();
    for limit in 6..9 {
        let read = read_text_prefix(&path, limit, 13, &mut scratch).unwrap();
        assert_eq!(read.text, "valid");
        assert!(read.truncated);
        let raw = read_single_raw(&path, ["== ", "🦀", " ==\n"], limit, 13).unwrap();
        assert_eq!(raw, ("== 🦀 ==\nvalid".into(), true));
    }
    std::fs::write(&path, b"valid\xfftail").unwrap();
    assert!(read_text_prefix(&path, 7, 10, &mut scratch).is_err());
    std::fs::write(&path, "short").unwrap();
    let read = read_text_prefix(&path, 10, 100, &mut scratch).unwrap();
    assert_eq!(read.text, "short");
    let raw = read_single_raw(&path, ["", "", ""], 10, 100).unwrap();
    assert_eq!(raw, ("short".into(), true));
    assert!(
        read.truncated,
        "retain the existing conservative metadata claim"
    );
}

#[test]
fn batch_prefix_borrows_one_scratch_buffer_across_large_and_small_files() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("text.txt");
    let large = "Ж🦀".repeat(12_000);
    let mut scratch = Vec::new();
    let mut previous = None;
    for (text, budget) in [
        (large.as_str(), 100 * 1024),
        ("small", 16),
        (&large, 100 * 1024),
    ] {
        std::fs::write(&path, text).unwrap();
        let read = read_text_prefix(&path, budget, text.len(), &mut scratch).unwrap();
        assert_eq!(read.text, text);
        assert!(!read.truncated);
        let address = read.text.as_ptr();
        assert_eq!(address, scratch.as_ptr());
        let storage = (address, scratch.capacity());
        if let Some(previous) = previous {
            assert_eq!(storage, previous);
        }
        previous = Some(storage);
    }
}

#[test]
fn small_batch_files_do_not_reserve_the_whole_input_quota() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("text.txt");
    let mut scratch = Vec::new();
    let text = "short 🦀\n";
    std::fs::write(&path, text).unwrap();
    let read = read_text_prefix(&path, 100 * 1024, text.len(), &mut scratch).unwrap();
    assert_eq!(read.text, text);
    assert!(!read.truncated);
    let cap = scratch.capacity();
    println!("scratch capacity for small file: {cap}");
    assert!(cap <= 256, "tiny file reserved the input quota: {cap}");
}

#[test]
fn a_small_size_hint_does_not_clip_a_file_that_grew() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("text.txt");
    let text = "🦀".repeat(64);
    std::fs::write(&path, &text).unwrap();
    let mut scratch = Vec::new();
    let read = read_text_prefix(&path, 65, 1, &mut scratch).unwrap();
    assert_eq!(read.text, &text[..64]);
    let raw = read_single_raw(&path, ["", "", ""], 65, 1).unwrap();
    assert_eq!(raw, (text[..64].into(), true));
    assert!(read.truncated);
}

#[test]
fn single_raw_incomplete_tail_witness_keeps_header_and_error_offsets() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("wide.txt");
    let header = ["== ", "🦀файл", " ==\n"];
    let prefix = "Я界🦀".repeat(10_000);
    let text = format!("{prefix}🦀tail");
    std::fs::write(&path, &text).unwrap();
    let mut scratch = Vec::new();
    for omitted in 1..4 {
        let limit = prefix.len() + omitted;
        let read = read_text_prefix(&path, limit, text.len(), &mut scratch).unwrap();
        assert_eq!(read.text, prefix);
        let raw = read_single_raw(&path, header, limit, text.len()).unwrap();
        assert_eq!(raw.0, format!("{}{prefix}", header.concat()));
        assert!(raw.1);
    }

    // The metadata hint is not evidence that the byte budget was hit.
    let mut invalid = prefix.into_bytes();
    invalid.extend_from_slice(&"🦀".as_bytes()[..2]);
    std::fs::write(&path, &invalid).unwrap();
    let expected = read_text_prefix(&path, invalid.len(), invalid.len() + 5, &mut scratch)
        .unwrap_err();
    assert_eq!(
        read_single_raw(&path, header, invalid.len(), invalid.len() + 5).unwrap_err(),
        expected
    );

    // An interior invalid byte must retain the body-relative error even
    // when the file really does exceed the budget.
    invalid[0] = 0xff;
    std::fs::write(&path, &invalid).unwrap();
    let expected = read_text_prefix(&path, invalid.len() - 1, invalid.len(), &mut scratch)
        .unwrap_err();
    assert_eq!(
        read_single_raw(&path, header, invalid.len() - 1, invalid.len()).unwrap_err(),
        expected
    );
}
