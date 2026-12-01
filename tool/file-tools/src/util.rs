//! Общие утилиты для всех file-tools: workspace containment, парсинг аргументов,
//! сериализация результатов.

use std::{io::BufRead, process::Command, time::Duration};

pub(crate) use proteus_contracts::tool_support::{
    err_result, module_error, ok_result, optional_positive_usize, optional_string_array,
    parse_call, parse_invocation_context, required_string, workspace_file_for_atomic_write,
    workspace_path,
};

pub(crate) fn run_lines_limited(
    command: Command,
    max_results: usize,
    timeout: Duration,
) -> std::io::Result<Vec<String>> {
    if max_results == 0 {
        return Ok(Vec::new());
    }
    rg_capture::capture(command, timeout, "command", move |reader| {
        let mut lines = Vec::new();
        for line in reader.lines() {
            lines.push(line?);
            if lines.len() >= max_results {
                return Ok((lines, true));
            }
        }
        Ok((lines, false))
    })
}
