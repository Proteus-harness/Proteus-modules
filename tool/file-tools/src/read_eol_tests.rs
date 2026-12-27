use super::*;

#[test]
fn complete_file_count_matches_lines_for_mixed_boundaries() {
    let segments = ["", "a", "\n", "\r", "\r\n", "🦀\u{2028}"];
    for mut pattern in 0..segments.len().pow(5) {
        let mut text = String::new();
        for _ in 0..5 {
            text.push_str(segments[pattern % segments.len()]);
            pattern /= segments.len();
        }
        assert_eq!(complete_file_line_count(&text), text.lines().count());
    }
}
use std::io::Cursor;

#[test]
fn unnumbered_ranges_preserve_selected_inter_line_endings() {
    for (source, start_line, limit, expected) in [
        ("one\r\ntwo\r\nthree\r\n", 1, Some(2), "one\r\ntwo"),
        ("one\r\ntwo\r\nthree\r\n", 2, None, "two\r\nthree"),
        (
            "skip\none\r\ntwo\nthree\r\nlast",
            2,
            Some(3),
            "one\r\ntwo\nthree",
        ),
        ("skip\r\n\r\n\r\nlast\r", 2, None, "\r\n\r\nlast\r"),
        ("one\r\r\ntwo\r\n", 1, None, "one\r\r\ntwo"),
        ("one\rtwo\r", 1, None, "one\rtwo\r"),
        ("one\ntwo\n", 1, None, "one\ntwo"),
        ("one\r\n", 1, Some(1), "one"),
        ("\r\n\r\n", 1, None, "\r\n"),
        ("", 1, None, ""),
        ("one\r\n", 2, None, ""),
    ] {
        let (output, _) = render_range(
            Cursor::new(source.as_bytes()),
            Path::new("eol-fixture"),
            ReadOptions {
                start_line: Some(start_line),
                limit,
                line_numbers: false,
            },
        )
        .unwrap();
        assert_eq!(output, expected, "source={source:?}, start={start_line}");
        assert!(source.contains(output.as_str()), "{source:?}: {output:?}");
    }
}

#[test]
fn numbered_ranges_keep_the_existing_lf_display_projection() {
    for source in [
        "skip\none\ntwo\nthree\n",
        "skip\r\none\r\ntwo\r\nthree\r\n",
        "skip\none\r\ntwo\nthree\r\n",
    ] {
        let (output, metadata) = render_range(
            Cursor::new(source.as_bytes()),
            Path::new("numbered-eol-fixture"),
            ReadOptions {
                start_line: Some(2),
                limit: Some(2),
                line_numbers: true,
            },
        )
        .unwrap();
        assert_eq!(output, "2\tone\n3\ttwo");
        assert_eq!(metadata["returned_lines"], 2);
        assert_eq!(metadata["truncation_reason"], "line_limit");
        assert!(metadata["total_lines"].is_null());
    }
}

#[test]
fn unnumbered_range_counts_whole_crlf_separator_against_output_budget() {
    let limit = MAX_READ_FILE_BYTES as usize;
    let first = "x".repeat(limit - 4);
    let source = format!("{first}\r\néZ\n");
    let (output, metadata) = render_range(
        Cursor::new(source.as_bytes()),
        Path::new("budget-eol-fixture"),
        ReadOptions {
            start_line: Some(1),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(output, format!("{first}\r\né"));
    assert_eq!(output.len(), limit);
    assert!(source.starts_with(output.as_str()));
    assert_eq!(metadata["returned_lines"], 2);
    assert_eq!(metadata["truncation_reason"], "output_budget");
    assert!(metadata["total_lines"].is_null());

    for spare in [1, 2] {
        let first = "x".repeat(limit - spare);
        let source = format!("{first}\r\ny\n");
        let (output, metadata) = render_range(
            Cursor::new(source.as_bytes()),
            Path::new("separator-does-not-fit"),
            ReadOptions {
                start_line: Some(1),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(output, first, "spare={spare}");
        assert_eq!(metadata["returned_lines"], 1);
        assert_eq!(metadata["truncation_reason"], "output_budget");
    }
}

#[test]
fn range_metadata_keeps_raw_scan_counts_and_existing_final_eol_policy() {
    let source = "skip\r\nold\r\nkeep\r\n";
    let (output, metadata) = render_range(
        Cursor::new(source.as_bytes()),
        Path::new("metadata-eol-fixture"),
        ReadOptions {
            start_line: Some(2),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(output, "old\r\nkeep");
    assert_eq!(metadata["scanned_bytes"], source.len());
    assert_eq!(metadata["total_lines"], 3);
    assert_eq!(metadata["start_line"], 2);
    assert_eq!(metadata["end_line"], 3);
    assert_eq!(metadata["returned_lines"], 2);
    assert_eq!(metadata["truncated"], false);
}

#[test]
fn buffered_runs_match_scalar_ranges_and_raw_eols() {
    let source = [
        "the first kind\r\n",
        "длиннее 🦀\n",
        "\r\n",
        "carry an extra return\r\r\n",
        "a wide but still ordinary line here\n",
        "\n",
    ]
    .concat()
    .repeat(115);
    let source = format!("{source}unterminated хвост");
    for numbered in [false, true] {
        for start in [1, 5, 31, 129] {
            for limit in [
                Some(1),
                Some(7),
                Some(8),
                Some(16),
                Some(127),
                Some(128),
                Some(129),
                None,
            ] {
                let options = ReadOptions {
                    start_line: Some(start),
                    limit,
                    line_numbers: numbered,
                };
                let path = Path::new("mixed-eols");
                let expected = render_range(
                    BufReader::with_capacity(47, Cursor::new(source.as_bytes())),
                    path,
                    options,
                )
                .unwrap();
                for capacity in [512, 1024, 8192] {
                    let got = render_range(
                        BufReader::with_capacity(capacity, Cursor::new(source.as_bytes())),
                        path,
                        options,
                    )
                    .unwrap();
                    assert_eq!(
                        got, expected,
                        "start {start}, limit {limit:?}, capacity {capacity}, numbered={numbered}"
                    );
                }
            }
        }
    }
}

#[test]
fn buffered_batch_preserves_invalid_row_error_and_does_not_require_unselected_text() {
    let mut raw = "ж🙂\r\nword\n".repeat(122).into_bytes();
    raw.extend_from_slice(b"prefix\xf0\x9f\n");
    raw.extend_from_slice("more rows\r\n".repeat(550).as_bytes());
    for numbered in [false, true] {
        for limit in [Some(9), Some(243), Some(244), Some(245), Some(300), None] {
            for start_line in [1, 11, 246] {
                let options = ReadOptions {
                    start_line: Some(start_line),
                    limit,
                    line_numbers: numbered,
                };
                let path = Path::new("invalid-row");
                let expected = render_range(
                    BufReader::with_capacity(31, Cursor::new(&raw)),
                    path,
                    options,
                );
                let got = render_range(
                    BufReader::with_capacity(8192, Cursor::new(&raw)),
                    path,
                    options,
                );
                assert_eq!(
                    got, expected,
                    "start {start_line}, limit {limit:?}, numbered={numbered}"
                );
            }
        }
    }
}
