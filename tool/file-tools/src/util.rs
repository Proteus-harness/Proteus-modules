//! Общие утилиты для всех file-tools: workspace containment, парсинг аргументов,
//! сериализация результатов.

use std::{io::BufRead, process::Command, time::Duration};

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
    call_json: &str,
    context_json: &str,
) -> ProcessModuleResult<(ToolCallDto, ToolModuleInvocationContext)> {
    let call = parse_call(call_json).map_err(ProcessModuleError::new)?;
    let context = parse_invocation_context(context_json).map_err(ProcessModuleError::new)?;
    Ok((call, context))
}

pub(crate) fn run_lines_limited(
    command: Command,
    max_results: usize,
    timeout: Duration,
    render_line: fn(&str) -> &str,
    cancelled: impl Fn() -> std::io::Result<bool>,
) -> std::io::Result<(String, usize)> {
    let (mut output, count) = if max_results == 0 {
        (String::new(), 0)
    } else {
        rg_capture::capture_cancellable(command, timeout, "command", cancelled, move |reader| {
            let (output, count) = collect_lines(reader, max_results, render_line)?;
            Ok(((output, count), count >= max_results))
        })?
    };
    if count == 0 {
        output.push_str("(no matches)");
    } else {
        // Discard spare capture capacity before serializing the tool reply.
        output.shrink_to_fit();
    }
    Ok((output, count))
}

fn collect_lines(
    reader: impl BufRead,
    max_results: usize,
    render_line: fn(&str) -> &str,
) -> std::io::Result<(String, usize)> {
    let mut output = String::new();
    let mut first = true;
    let count = rg_capture::visit_bounded_lines(reader, max_results, usize::MAX, |line| {
        if !first {
            output.push('\n');
        }
        first = false;
        output.push_str(render_line(line));
        true
    })?;
    Ok((output, count))
}
#[cfg(test)]
mod tests {
    use super::collect_lines;
    use std::io::{BufReader, Cursor, ErrorKind};

    #[test]
    fn capture_keeps_blank_lines_and_matches_lines_endings() {
        let input = "./one\r\n./Строка\n\r\r\n\n./tail\r";
        let reader = BufReader::with_capacity(3, Cursor::new(input));
        let (output, count) =
            collect_lines(reader, 8, |line| line.strip_prefix("./").unwrap_or(line)).unwrap();
        assert_eq!(output, "one\nСтрока\n\r\n\ntail\r");
        assert_eq!(count, 5);
    }

    #[test]
    fn capture_stops_at_cap_without_decoding_later_lines() {
        let input = &b"a\n\n\xff\n"[..];
        assert_eq!(
            collect_lines(Cursor::new(input), 2, |line| line).unwrap(),
            ("a\n".to_owned(), 2)
        );
        assert_eq!(
            collect_lines(Cursor::new(input), 3, |line| line)
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidData
        );
    }
}
