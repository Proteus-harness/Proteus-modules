use super::*;

#[test]
fn final_unterminated_line_at_row_limit_is_known_to_be_complete() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("draft.txt");
    std::fs::write(&path, "skip\r\nfirst\r\nконец 😀").unwrap();
    for line_numbers in [false, true] {
        let (output, metadata) = render_read_output_streaming(
            &path,
            ReadOptions {
                start_line: Some(2),
                limit: Some(2),
                line_numbers,
            },
        )
        .unwrap();
        assert_eq!(
            output,
            if line_numbers {
                "2\tfirst\n3\tконец 😀"
            } else {
                "first\r\nконец 😀"
            }
        );
        assert_eq!(metadata["truncated"], false);
        assert_eq!(metadata["total_lines"], 3);
        assert_eq!(metadata["returned_lines"], 2);
        assert_eq!(metadata["end_line"], 3);
        assert!(metadata["truncation_reason"].is_null());
    }
}

#[test]
fn full_output_budget_does_not_hide_already_observed_eof() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("report.txt");
    let budget = MAX_READ_FILE_BYTES as usize;
    let text = "a".repeat(budget);
    let options = ReadOptions {
        start_line: Some(1),
        ..Default::default()
    };
    std::fs::write(&path, &text).unwrap();
    let (output, metadata) = render_read_output_streaming(&path, options).unwrap();
    assert_eq!(output, text);
    assert_eq!(metadata["scanned_bytes"], budget);
    assert_eq!(metadata["truncated"], false);
    assert_eq!(metadata["total_lines"], 1);

    // A genuinely cut row and a row ending in LF do not prove EOF.
    for suffix in ["b", "\n"] {
        std::fs::write(&path, format!("{text}{suffix}")).unwrap();
        let (output, metadata) = render_read_output_streaming(&path, options).unwrap();
        assert_eq!(output, text);
        assert_eq!(metadata["truncation_reason"], "output_budget");
        assert!(metadata["total_lines"].is_null());
    }
}
