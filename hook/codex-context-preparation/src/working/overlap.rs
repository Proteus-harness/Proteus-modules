//! A prompt hint, never a tool policy. Different ranges, file lists or shell
//! wrappers can return substantially the same source. Keep neither commands
//! nor source text in telemetry or in the persistent selection cache.
use super::{CanonicalMessage, MessageRole, blocks::Exchange};
use std::collections::HashSet;
use std::hash::{DefaultHasher, Hash, Hasher};

pub(super) const NOTICE: &str = "Recent reads mostly returned lines already seen. Reuse the evidence, read only the missing range, or report the specific blocker. Do not repeat a broad check without a change.";

fn read_output<'a>(pair: &Exchange<'a>) -> Option<&'a str> {
    let meta = &pair.result.metadata;
    if meta["exited"] == false
        || !meta["session_id"].is_null()
        || meta["exit_code"].as_i64().is_some_and(|code| code != 0)
    {
        return None;
    }
    let output = pair.result.output.as_str();
    match pair.call.name.as_str() {
        "read_file" | "grep_files" | "list_dir" => Some(output),
        "exec_command" | "shell" | "shell_command" | "bash" => {
            let cmd = pair.call.args["cmd"]
                .as_str()
                .or_else(|| pair.call.args["command"].as_str())?;
            if cmd.contains("PROTEUS_") || cmd.contains(['>', ';', '\n', '&']) {
                return None;
            }
            let mut words = cmd.split_ascii_whitespace();
            match words.next()? {
                "rg" | "sed" | "cat" | "head" | "tail" | "nl" | "grep" | "awk" => (),
                "git" if matches!(words.next(), Some("show" | "diff" | "grep")) => (),
                _ => return None,
            }
            Some(
                output
                    .split_once("\nOutput:\n")
                    .map_or(output, |(_, body)| body),
            )
        }
        _ => None,
    }
}

pub(super) fn repeated(messages: &[CanonicalMessage], pairs: &[Exchange<'_>]) -> bool {
    let Some(last) = pairs.last() else {
        return false;
    };
    if last.end + 1 != messages.len() || read_output(last).is_none() {
        return false;
    }
    let mut start = messages.len().saturating_sub(96);
    if let Some(index) = messages[start..].iter().rposition(super::user_message) {
        start += index + 1;
    }
    let mut seen = HashSet::new();
    let mut streak = 0;
    let mut previous = None;
    let mut previous_windows = None;
    for pair in &pairs[pairs.len().saturating_sub(24)..] {
        if pair.start < start {
            continue;
        }
        // A mutation, failed call, prompt repair or unseen result breaks the
        // comparison. Never fetch an archived body just to check repetition.
        if let Some(end) = previous
            && messages[end..pair.end]
                .iter()
                .any(|m| m.role == MessageRole::Tool)
        {
            seen.clear();
            streak = 0;
            previous_windows = None;
        }
        previous = Some(pair.end + 1);
        let Some(body) = read_output(pair) else {
            seen.clear();
            streak = 0;
            previous_windows = None;
            continue;
        };
        let body = &body[..body.floor_char_boundary(body.len().min(64 * 1024))];
        if let Some((prior, count)) = previous_windows
            && body == prior
        {
            // All of this exact body's windows are already in seen. Keep
            // only the borrowed body and count, never another window set.
            streak = if count >= 6 { streak + 1 } else { 0 };
            continue;
        }
        let lines: Vec<_> = body.lines().take(1024).map(str::trim_end).collect();
        let windows: HashSet<_> = lines
            .windows(5)
            .filter(|w| w.iter().map(|s| s.len()).sum::<usize>() >= 48)
            .map(|window| {
                let mut hash = DefaultHasher::new();
                window.hash(&mut hash);
                hash.finish()
            })
            .collect();
        let repeated =
            windows.len() >= 6 && windows.intersection(&seen).count() * 2 > windows.len();
        streak = if repeated { streak + 1 } else { 0 };
        previous_windows = Some((body, windows.len()));
        seen.extend(windows);
    }
    streak == 2
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::working::blocks;
    use proteus_contracts::{
        domain::{ToolCall, ToolResult},
        model_standard::ContentPart,
    };
    use serde_json::Value;

    fn check(outputs: &[Option<&str>]) -> bool {
        let mut rows = vec![CanonicalMessage::text(
            MessageRole::User,
            "read the project",
        )];
        for (index, body) in outputs.iter().enumerate() {
            let Some(body) = body else {
                // An intervening tool result not represented by any exchange
                // must invalidate both the seen windows and a remembered body.
                rows.push(CanonicalMessage::text(MessageRole::Tool, "unpaired result"));
                continue;
            };
            let id = index.to_string();
            rows.push(CanonicalMessage::new(
                MessageRole::Assistant,
                vec![ContentPart::ToolCall {
                    call: ToolCall::new(id.clone(), "read_file", Value::Null),
                }],
            ));
            rows.push(CanonicalMessage::new(
                MessageRole::Tool,
                vec![ContentPart::ToolResult {
                    result: ToolResult::ok(id, *body),
                }],
            ));
        }
        let counts = blocks::counts(&rows);
        repeated(&rows, &blocks::exchanges(&rows, &counts))
    }

    #[test]
    fn identical_reads_still_need_the_same_streak_and_uninterrupted_evidence() {
        let body = (0..40)
            .map(|i| format!("visible source line {i:03}: проверка\r\n"))
            .collect::<String>();
        let a = Some(body.as_str());
        assert!(check(&[a, a, a]));
        assert!(!check(&[a, a]));
        assert!(!check(&[a, a, a, a]));
        assert!(!check(&[a, a, None, a, a]));
        assert!(check(&[a, a, None, a, a, a]));
        assert!(!check(&[Some("a"), Some("a"), Some("a")]));
    }
}
