use super::*;

fn request(offset: usize, limit: usize) -> Arguments {
    Arguments {
        url: "https://example.com/docs".into(),
        format: Format::Text,
        timeout: 30,
        offset,
        limit,
    }
}

// Reference for the original char-by-char whitespace algorithm, with a
// complete string rather than delayed separators and a sliced page.
#[derive(Clone, Copy)]
enum Token {
    Text(&'static str),
    Block,
}

fn reference(tokens: &[Token]) -> String {
    let mut out = String::new();
    for step in tokens {
        match step {
            Token::Text(text) => {
                for c in text.chars() {
                    if !c.is_whitespace() {
                        out.push(c);
                    } else if !out.is_empty() && !out.ends_with([' ', '\n']) {
                        out.push(' ');
                    }
                }
            }
            Token::Block => {
                if out.ends_with(' ') {
                    out.pop();
                }
                if !out.is_empty() && !out.ends_with('\n') {
                    out.push('\n');
                }
            }
        }
    }
    out
}

#[test]
fn page_boundaries_match_the_original_whitespace_rules_for_every_slice() {
    use Token::{Block, Text};
    for tokens in [
        vec![Block, Text("  "), Block],
        vec![
            Text("a "),
            Block,
            Text(" b"),
            Block,
            Block,
            Text("🦀　 λ"),
            Text("  "),
        ],
        vec![
            Text(" before\t"),
            Text("e"),
            Text("\u{0301}x"),
            Block,
            Text("👩‍💻 y\n"),
            Block,
        ],
        vec![
            Text("a  "),
            Text(" "),
            Text("b \u{2003}"),
            Text(""),
            Text("\t"),
        ],
        vec![Text("a "), Block],
    ] {
        let rendered = reference(&tokens);
        let n = rendered.chars().count();
        for offset in 0..=n + 1 {
            for limit in 1..=n + 2 {
                let mut page = PlainPage {
                    offset,
                    limit,
                    ..PlainPage::default()
                };
                for t in &tokens {
                    match t {
                        Text(text) => page.write(text),
                        Block => page.newline(),
                    }
                }
                let actual = page.finish().map_err(|e| e.to_string());
                let expected = document_page(rendered.clone(), false, &request(offset, limit))
                    .map_err(|e| e.to_string());
                assert_eq!(actual, expected, "offset {offset}, limit {limit}");
            }
        }
    }
}

#[test]
fn complete_validation_still_runs_after_the_requested_window() {
    let source = Url::parse("https://example.com/docs").unwrap();
    let html = format!(
        "<p>peek</p>{}deep{}",
        "<div>".repeat(97),
        "</div>".repeat(97)
    );
    let error = Page::render(
        source,
        "text/html".into(),
        html.into_bytes(),
        &request(0, 1),
    )
    .err()
    .expect("depth check");
    assert_eq!(error.to_string(), "HTML is nested too deeply");

    // The size guard refers to the whole normalized UTF-8 result and exact
    // bound, not just the one kept scalar or the decoded character count.
    let chunk = "🦀".repeat(64 * 1024);
    let mut page = PlainPage {
        limit: 1,
        ..PlainPage::default()
    };
    for _ in 0..16 {
        page.write(&chunk);
    }
    assert_eq!(page.bytes, MAX_RENDERED);
    assert_eq!(page.text, "🦀");
    page.write("a");
    assert_eq!(
        page.finish().unwrap_err().to_string(),
        "converted document is too large"
    );
}
