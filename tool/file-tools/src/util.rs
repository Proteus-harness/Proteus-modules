//! Общие утилиты для всех file-tools: workspace containment, парсинг аргументов,
//! сериализация результатов.

use std::{io::BufRead, ops::ControlFlow, process::Command, time::Duration};

use proteus_contracts::{
    process_module::{ProcessModuleError, ProcessModuleResult, ToolModuleInvocationContext},
    tool_support::{ToolCallDto, parse_call, parse_invocation_context},
};

pub(crate) use proteus_contracts::tool_support::{
    err_result, ok_result, optional_positive_usize, optional_string_array, required_string,
    workspace_file_for_atomic_write, workspace_path,
};

/// Decode the call before the context, so malformed calls keep error priority.
pub(crate) fn parse_invocation(
    call_json: String,
    context_json: String,
) -> ProcessModuleResult<(ToolCallDto, ToolModuleInvocationContext)> {
    let call = parse_call(&call_json).map_err(ProcessModuleError::new)?;
    // The decoded call owns its arguments. Keep neither raw RPC buffer alive
    // through filesystem work; edit/write payloads can already be large.
    drop(call_json);
    let context = parse_invocation_context(&context_json).map_err(ProcessModuleError::new)?;
    Ok((call, context))
}

// Build the SDK's success envelope with an empty output, so callers can
// size their reply without rendering the body or copying its ownership.
pub(crate) fn read_reply_shell(
    id: &str,
    name: &str,
    metadata: serde_json::Value,
) -> ProcessModuleResult<(serde_json::Value, usize)> {
    use proteus_contracts::domain::ToolResult;
    use proteus_json_byte_count::serialized_json_len;
    use serde_json::{Map, Value};

    let mut metadata = match metadata {
        Value::Object(entries) => entries,
        _ => Map::new(),
    };
    metadata.insert("tool".to_owned(), Value::from(name));
    let mut envelope = serde_json::to_value(ToolResult::ok(id.into(), ""))
        .map_err(|error| ProcessModuleError::new(error.to_string()))?;
    envelope["metadata"] = Value::Object(metadata);
    let shell = serialized_json_len(&envelope)
        .map_err(|error| ProcessModuleError::new(error.to_string()))?;
    Ok((envelope, shell))
}

pub(crate) fn exact_batch_read_result(
    id: &str,
    name: &str,
    output: String,
    metadata: serde_json::Value,
) -> ProcessModuleResult<String> {
    const MIN_BODY_BYTES: usize = 96 * 1024;
    if output.len() < MIN_BODY_BYTES {
        return ok_result(id, name, output, metadata);
    }
    let (mut envelope, shell) = read_reply_shell(id, name, metadata)?;
    // Count the escaped string once using the same shared JSON byte rules
    // used for search result limits. The empty envelope already has quotes.
    let capacity = shell + proteus_json_byte_count::serialized_json_str_len(&output) - 2;
    let mut reply = Vec::with_capacity(capacity);
    envelope["output"] = serde_json::Value::String(output);
    serde_json::to_writer(&mut reply, &envelope)
        .map_err(|error| ProcessModuleError::new(error.to_string()))?;
    String::from_utf8(reply).map_err(|error| ProcessModuleError::new(error.to_string()))
}

const MAX_JSON_OUTPUT_BYTES: usize = 1024 * 1024;
const OUTPUT_TRUNCATED: &str = "[Output truncated at 1 MiB. Narrow the query or search scope.]";

pub(crate) fn run_lines_limited(
    command: Command,
    max_results: usize,
    timeout: Duration,
    render_line: fn(&str) -> &str,
    cancelled: impl Fn() -> std::io::Result<bool>,
) -> std::io::Result<(String, usize, bool)> {
    let (mut output, count, byte_limited) = if max_results == 0 {
        (String::new(), 0, false)
    } else {
        rg_capture::capture_cancellable(command, timeout, "command", cancelled, move |reader| {
            let result = collect_lines(reader, max_results, render_line)?;
            let stop = result.1 >= max_results || result.2;
            Ok((result, stop))
        })?
    };
    if count == 0 && !byte_limited {
        output.push_str("(no matches)");
    } else {
        // Discard spare capture capacity before serializing the tool reply.
        output.shrink_to_fit();
    }
    Ok((output, count, byte_limited))
}

#[cfg(test)]
thread_local! {
    static JSON_BODY_BYTES_COUNTED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn collect_lines(
    reader: impl BufRead,
    max_results: usize,
    render_line: fn(&str) -> &str,
) -> std::io::Result<(String, usize, bool)> {
    use proteus_json_byte_count::serialized_json_str_len;

    let footer = serialized_json_str_len(OUTPUT_TRUNCATED) - 2;
    // Quotes and the optional escaped newline + footer stay reserved.
    // Even if every UTF-8 byte escaped as `\u00xx`, this raw prefix would fit.
    let fast_raw_cap = (MAX_JSON_OUTPUT_BYTES - 4 - footer) / 6;
    let mut output = String::new();
    let mut encoded = 2; // output string quotes
    let mut exact = false;
    let mut rows = 0;
    let mut with_footer = (0, 0);
    let (count, byte_limited) = rg_capture::visit_bounded_lines_until(
        reader,
        max_results,
        MAX_JSON_OUTPUT_BYTES,
        |line| {
            let line = render_line(line);
            let separator = 2 * usize::from(rows != 0);
            if !exact {
                let raw_end = output
                    .len()
                    .saturating_add(usize::from(rows != 0))
                    .saturating_add(line.len());
                if raw_end <= fast_raw_cap {
                    append_collected_line(&mut output, line, rows != 0);
                    rows += 1;
                    with_footer = (rows, output.len());
                    return ControlFlow::Continue(true);
                }
                // Count the admitted prefix, including its literal LF separators.
                #[cfg(test)]
                JSON_BODY_BYTES_COUNTED.with(|count| count.set(count.get() + output.len()));
                encoded = serialized_json_str_len(&output);
                exact = true;
            }
            // JSON escaping cannot shrink UTF-8. A row whose raw bytes
            // already exceed the remaining budget needs no encoding pass.
            if encoded + separator + line.len() > MAX_JSON_OUTPUT_BYTES {
                return ControlFlow::Break(());
            }
            #[cfg(test)]
            JSON_BODY_BYTES_COUNTED.with(|count| count.set(count.get() + line.len()));
            let body = serialized_json_str_len(line) - 2;
            let next = encoded + body + separator;
            if next > MAX_JSON_OUTPUT_BYTES {
                return ControlFlow::Break(());
            }
            append_collected_line(&mut output, line, rows != 0);
            rows += 1;
            encoded = next;
            if encoded + 2 + footer <= MAX_JSON_OUTPUT_BYTES {
                with_footer = (rows, output.len());
            }
            ControlFlow::Continue(true)
        },
    )?;
    if !byte_limited {
        return Ok((output, count, false));
    }
    // Retain a whole-line prefix with space for the explanatory footer.
    output.truncate(with_footer.1);
    append_collected_line(&mut output, OUTPUT_TRUNCATED, with_footer.0 != 0);
    Ok((output, with_footer.0, true))
}
// The caller already admitted each complete row (or footer) against the
// encoded ceiling. Do not geometrically grow the raw buffer past that budget.
fn append_collected_line(output: &mut String, line: &str, separator: bool) {
    let needed = output.len() + usize::from(separator) + line.len();
    if needed > output.capacity() && output.capacity() > MAX_JSON_OUTPUT_BYTES / 2 {
        // Otherwise the ordinary growth rule still fits and keeps the small
        // and typical replies on precisely their existing allocation path.
        output.reserve_exact(MAX_JSON_OUTPUT_BYTES - output.len());
    }
    if separator {
        output.push('\n');
    }
    output.push_str(line);
}

#[cfg(test)]
mod tests {
    use super::collect_lines;
    use std::io::{BufReader, Cursor, ErrorKind};

    #[test]
    fn capture_keeps_blank_lines_and_matches_lines_endings() {
        let input = "./one\r\n./Строка\n\r\r\n\n./tail\r";
        let reader = BufReader::with_capacity(3, Cursor::new(input));
        let (output, count, byte_limited) =
            collect_lines(reader, 8, |line| line.strip_prefix("./").unwrap_or(line)).unwrap();
        assert_eq!(output, "one\nСтрока\n\r\n\ntail\r");
        assert_eq!(count, 5);
        assert!(!byte_limited);
    }

    #[test]
    fn ordinary_results_need_no_escape_counting_pass() {
        use super::JSON_BODY_BYTES_COUNTED;

        let row = "dir/Строка-🦀-\"x\"-\t";
        let input = format!("{row}\r\n").repeat(4096);
        JSON_BODY_BYTES_COUNTED.with(|count| count.set(0));
        let (output, rows, capped) = collect_lines(Cursor::new(input), 4096, |line| line).unwrap();
        assert_eq!(rows, 4096);
        assert_eq!(output, format!("{row}\n").repeat(rows - 1) + row);
        assert!(!capped);
        assert_eq!(JSON_BODY_BYTES_COUNTED.with(|count| count.get()), 0);
    }

    #[test]
    fn deferred_counting_keeps_the_last_footer_safe_row() {
        use super::{MAX_JSON_OUTPUT_BYTES, OUTPUT_TRUNCATED};
        use proteus_json_byte_count::serialized_json_str_len;

        let footer = serialized_json_str_len(OUTPUT_TRUNCATED) - 2;
        let first = "x".repeat((MAX_JSON_OUTPUT_BYTES - 4 - footer) / 6);
        let remaining = MAX_JSON_OUTPUT_BYTES - 4 - first.len();
        let second = "\0".repeat(remaining / 6) + &"x".repeat(remaining % 6);
        let two_rows = format!("{first}\n{second}");
        let (output, rows, capped) =
            collect_lines(Cursor::new(format!("{two_rows}\n")), 3, |line| line).unwrap();
        assert_eq!((output, rows, capped), (two_rows.clone(), 2, false));
        let (output, rows, capped) =
            collect_lines(Cursor::new(format!("{two_rows}\nx\n")), 3, |line| line).unwrap();
        assert_eq!(
            (output, rows, capped),
            (format!("{first}\n{OUTPUT_TRUNCATED}"), 1, true)
        );
    }

    #[test]
    fn exact_wire_cap_preserves_the_whole_last_row_when_no_overflow() {
        use super::{MAX_JSON_OUTPUT_BYTES, OUTPUT_TRUNCATED};

        let full = "x".repeat(MAX_JSON_OUTPUT_BYTES - 2);
        let (output, rows, capped) =
            collect_lines(Cursor::new(format!("{full}\n")), 9, |line| line).unwrap();
        assert_eq!((output, rows, capped), (full.clone(), 1, false));

        let (output, rows, capped) =
            collect_lines(Cursor::new(format!("{full}\nx\n")), 9, |line| line).unwrap();
        assert_eq!((output.as_str(), rows, capped), (OUTPUT_TRUNCATED, 0, true));
    }

    #[test]
    fn long_result_never_retains_growth_slack_beyond_the_byte_budget() {
        use super::{MAX_JSON_OUTPUT_BYTES, OUTPUT_TRUNCATED};

        // Ripgrep's permitted 2,000-column rows need not make its buffer
        // grow at powers of two. This fixture nears the budget with many rows.
        let row = "x".repeat(1901);
        let input = format!("{row}\n").repeat(660);
        let (output, count, capped) =
            collect_lines(Cursor::new(input.as_bytes()), 660, |line| line).unwrap();
        assert!(capped);
        assert_eq!(output, format!("{row}\n").repeat(count) + OUTPUT_TRUNCATED);
        assert!(count > 500);
        assert!(output.capacity() <= MAX_JSON_OUTPUT_BYTES);
        assert!(serde_json::to_vec(&output).unwrap().len() <= MAX_JSON_OUTPUT_BYTES);
    }

    #[test]
    fn later_overlong_row_can_be_rejected_before_counting_json_escapes() {
        use super::{JSON_BODY_BYTES_COUNTED, OUTPUT_TRUNCATED};

        let first = "abc🙂".repeat(86_000);
        let second = "з".repeat(305_000);
        let input = format!("{first}\n{second}\n");
        JSON_BODY_BYTES_COUNTED.with(|count| count.set(0));
        let (output, count, capped) = collect_lines(Cursor::new(input), 9, |line| line).unwrap();
        assert_eq!((count, capped), (1, true));
        assert!(output == format!("{first}\n{OUTPUT_TRUNCATED}"));
        let visited = JSON_BODY_BYTES_COUNTED.with(std::cell::Cell::get);
        println!("bytes offered to exact JSON escape counter: {visited}");
        assert_eq!(visited, first.len());
    }

    #[test]
    fn normalized_rows_still_count_real_json_expansion() {
        use super::{MAX_JSON_OUTPUT_BYTES, OUTPUT_TRUNCATED};

        let first = "a".repeat(MAX_JSON_OUTPUT_BYTES / 2);
        // It would fit counting decoded UTF-8 alone; it does not fit after
        // accounting for the JSON escapes and existing output.
        let second = "\u{0001}".repeat(MAX_JSON_OUTPUT_BYTES / 8);
        let input = format!("{first}\n./{second}\n");
        let (output, count, capped) = collect_lines(Cursor::new(input), 9, |line| {
            line.strip_prefix("./").unwrap_or(line)
        })
        .unwrap();
        assert_eq!((count, capped), (1, true));
        assert!(output == format!("{first}\n{OUTPUT_TRUNCATED}"));
    }

    #[test]
    fn capture_stops_at_cap_without_decoding_later_lines() {
        let input = &b"a\n\n\xff\n"[..];
        assert_eq!(
            collect_lines(Cursor::new(input), 2, |line| line).unwrap(),
            ("a\n".to_owned(), 2, false)
        );
        assert_eq!(
            collect_lines(Cursor::new(input), 3, |line| line)
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidData
        );
    }
}
