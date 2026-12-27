use super::*;

fn update(original: &str, patch: &str) -> Result<String, String> {
    let operations = crate::parse_patch(patch)?;
    let [
        PatchOperation::Update {
            hunks,
            no_newline_at_eof,
            ..
        },
    ] = operations.as_slice()
    else {
        panic!("fixture must contain one update");
    };
    apply_hunks(original, hunks, *no_newline_at_eof)
}

const REPLACE_FIRST: &str =
    "*** Begin Patch\n*** Update File: file.txt\n@@\n-old\n+new\n keep\n*** End Patch";

#[test]
fn source_eol_not_patch_eol_controls_uniform_updates() {
    for source_eol in ["\n", "\r\n"] {
        for patch_eol in ["\n", "\r\n"] {
            let original = format!("old{source_eol}keep{source_eol}");
            let patch = REPLACE_FIRST.replace('\n', patch_eol);
            assert_eq!(
                update(&original, &patch).unwrap(),
                format!("new{source_eol}keep{source_eol}")
            );
        }
    }
}

#[test]
fn crlf_insert_remove_and_multiple_hunks_keep_the_source_delimiter() {
    let patch = "*** Begin Patch\n*** Update File: file.txt\n@@\n old\n+inserted\n keep\n@@\n-remove\n+replacement\n tail\n*** End Patch";
    assert_eq!(
        update("old\r\nkeep\r\nremove\r\ntail\r\n", patch).unwrap(),
        "old\r\ninserted\r\nkeep\r\nreplacement\r\ntail\r\n"
    );
}

#[test]
fn unterminated_and_explicit_eof_updates_do_not_leave_a_stray_carriage_return() {
    assert_eq!(update("old\r\nkeep", REPLACE_FIRST).unwrap(), "new\r\nkeep");
    let patch = REPLACE_FIRST.replace("*** End Patch", "*** End of File\n*** End Patch");
    assert_eq!(update("old\r\nkeep\r\n", &patch).unwrap(), "new\r\nkeep");

    let append =
        "*** Begin Patch\n*** Update File: file.txt\n@@\n-drop\n last\n+added\n*** End Patch";
    assert_eq!(update("drop\r\nlast", append).unwrap(), "last\r\nadded");
}

#[test]
fn empty_blank_and_no_hunk_roundtrips_keep_existing_newline_semantics() {
    for source in [
        "",
        "plain",
        "bare\r",
        "\r\n",
        "a\r\n\r\n",
        "a\n",
        "a\nother\r\n",
    ] {
        assert_eq!(apply_hunks(source, &[], false).unwrap(), source);
    }
    let remove = "*** Begin Patch\n*** Update File: file.txt\n@@\n-old\n*** End Patch";
    assert_eq!(update("old\r\n", remove).unwrap(), "");
    let blank =
        "*** Begin Patch\n*** Update File: file.txt\n@@\n-old\n+new\n \n keep\n*** End Patch";
    assert_eq!(
        update("old\r\n\r\nkeep\r\n", blank).unwrap(),
        "new\r\n\r\nkeep\r\n"
    );
}

#[test]
fn bare_carriage_returns_remain_data_and_no_eol_source_uses_lf() {
    let first_only = "*** Begin Patch\n*** Update File: file.txt\n@@\n-old\n+new\n*** End Patch";
    assert_eq!(
        update("old\r\nliteral\r", first_only).unwrap(),
        "new\r\nliteral\r"
    );
    assert!(update("old\r", first_only).is_err());
    let internal =
        "*** Begin Patch\n*** Update File: file.txt\n@@\n-left\rmid\n+right\rmid\n*** End Patch";
    assert_eq!(update("left\rmid\r\n", internal).unwrap(), "right\rmid\r\n");
    let insert =
        "*** Begin Patch\n*** Update File: file.txt\n@@\n-old\n+new\n+second\n*** End Patch";
    assert_eq!(update("old", insert).unwrap(), "new\nsecond");
}

#[test]
fn mixed_eol_keeps_legacy_matching_and_untouched_bytes() {
    let first_only = "*** Begin Patch\n*** Update File: file.txt\n@@\n-old\n+new\n*** End Patch";
    assert_eq!(
        update("old\nkeep\r\n", first_only).unwrap(),
        "new\nkeep\r\n"
    );
    assert!(update("old\r\nkeep\n", first_only).is_err());
    assert!(update("old\nkeep\r\n", REPLACE_FIRST).is_err());
}

#[test]
fn add_file_content_still_uses_lf_even_when_patch_text_is_crlf() {
    let operations = crate::parse_patch(
        "*** Begin Patch\r\n*** Add File: new.txt\r\n+one\r\n+two\r\n*** End Patch",
    )
    .unwrap();
    let [PatchOperation::Add { content, .. }] = operations.as_slice() else {
        panic!("fixture must contain one add");
    };
    assert_eq!(content.render(), "one\ntwo\n");
}

#[test]
fn multiple_hunks_do_not_rematch_identical_lines_before_the_cursor() {
    let patch = concat!(
        "*** Begin Patch\n*** Update File: file.txt\n",
        "@@\n-repeat\n+repeat\n+новая строка 🦀\n",
        "@@\n-repeat\n+last\n tail\n*** End Patch",
    );
    assert_eq!(
        update("header\nrepeat\nmiddle\nrepeat\ntail", patch).unwrap(),
        "header\nrepeat\nновая строка 🦀\nmiddle\nlast\ntail"
    );
}

#[test]
fn borrowed_spans_keep_exact_blank_lines_prefix_suffix_and_output_capacity() {
    let source_head = "\r\n".repeat(16_384);
    let source_tail = "код: русский текст 🦀\r\n".repeat(16_384);
    let source = format!("{source_head}remove\r\n\r\nold\r\n{source_tail}\r\n");
    let patch = concat!(
        "*** Begin Patch\n*** Update File: file.txt\n",
        "@@\n-remove\n",
        "@@\n-old\n+new 🦀\n+\n",
        "*** End Patch",
    );
    let target = update(&source, patch).unwrap();
    assert_eq!(
        target,
        format!("{source_head}\r\nnew 🦀\r\n\r\n{source_tail}\r\n")
    );
    assert_eq!(target.capacity(), target.len());
}

#[test]
fn wide_anchor_requires_whole_source_lines_and_keeps_first_valid_match() {
    let anchor = "    let выбранная_настройка = \"исходная 🦀\";";
    let changed = "    let выбранная_настройка = \"новая 🧪\";";
    let patch = format!(
        "*** Begin Patch\n*** Update File: file.txt\n@@\n-{anchor}\n+{changed}\n expected next line\n*** End Patch",
    );
    for ending in ["\n", "\r\n"] {
        let prefix = format!("fn example_line() {{ call_with_argument(\"source\"); }}{ending}")
            .repeat(2_100);
        let wrong = format!(
            "not a line start {anchor}{ending}{anchor} suffix{ending}{anchor}{ending}wrong context{ending}",
        );
        let context = "expected next line";
        let input =
            format!("{prefix}{wrong}{anchor}{ending}{context}{ending}{anchor}{ending}{context}");
        assert_eq!(
            update(&input, &patch).unwrap(),
            format!("{prefix}{wrong}{changed}{ending}{context}{ending}{anchor}{ending}{context}"),
        );
    }
}

#[test]
fn dense_wide_anchor_fallback_keeps_the_next_valid_context_at_eof() {
    let anchor = "the complete anchor for a regular file update";
    let changed = "the new line is intentionally different";
    let context = "final context";
    let patch = format!(
        "*** Begin Patch\n*** Update File: file.txt\n@@\n-{anchor}\n+{changed}\n {context}\n*** End Patch",
    );
    let prefix = "a simple preceding source line without any marker\n".repeat(2_200);
    let repeated = format!("{anchor}\nthe context does not match\n").repeat(9);
    let original = format!("{prefix}{repeated}{anchor}\n{context}");
    assert_eq!(
        update(&original, &patch).unwrap(),
        format!("{prefix}{repeated}{changed}\n{context}"),
    );
    let nowhere = format!("{prefix}{repeated}{anchor}\nmore unmatched context");
    assert_eq!(
        update(&nowhere, &patch).unwrap_err(),
        "failed to match update hunk against current file content",
    );
}

#[test]
fn adjacent_full_line_anchors_share_their_delimiter() {
    let anchor = "the repeated unicode anchor 🦀";
    let changed = "the second anchor was changed";
    let patch = format!(
        "*** Begin Patch\n*** Update File: file.txt\n@@\n-{anchor}\n+{changed}\n tail context\n*** End Patch",
    );
    for ending in ["\n", "\r\n"] {
        let prefix =
            format!("a typical line well before the requested edits{ending}").repeat(1_600);
        let input = format!("{prefix}{anchor}{ending}{anchor}{ending}tail context");
        assert_eq!(
            update(&input, &patch).unwrap(),
            format!("{prefix}{anchor}{ending}{changed}{ending}tail context"),
        );
    }
}

#[test]
fn line_ending_probe_matches_original_policy_for_all_short_layouts() {
    let forms = ["", "a", "茶🧪", "\r", "\n", "\r\n"];
    let historical = |text: &str| {
        if text.contains("\r\n")
            && text
                .split_inclusive('\n')
                .all(|line| !line.ends_with('\n') || line.ends_with("\r\n"))
        {
            "\r\n"
        } else {
            "\n"
        }
    };
    for a in forms {
        for b in forms {
            for c in forms {
                for d in forms {
                    let text = [a, b, c, d].concat();
                    assert_eq!(source_line_ending(&text), historical(&text), "{text:?}");
                }
            }
        }
    }
    let lf_first = format!("first\n{}last\r\n", "содержимое\n".repeat(32 * 1024));
    let lf_last = format!("first\r\n{}last\n", "содержимое\r\n".repeat(32 * 1024));
    assert_eq!(source_line_ending(&lf_first), "\n");
    assert_eq!(source_line_ending(&lf_last), "\n");
    assert_eq!(source_line_ending(&lf_last[..lf_last.len() - 1]), "\r\n");
    for header in [
        String::new(),
        "я".repeat(127),
        "x".repeat(255),
        "x".repeat(256),
        "x".repeat(250_000),
    ] {
        let mixed = format!("{header}\n{}\r\n", "y".repeat(12_000));
        let crlf = format!("{header}\r\n{}\r\n", "y".repeat(12_000));
        assert_eq!(source_line_ending(&mixed), historical(&mixed));
        assert_eq!(source_line_ending(&crlf), historical(&crlf));
    }
}
