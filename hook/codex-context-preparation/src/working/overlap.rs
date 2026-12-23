//! A prompt hint, never a tool policy. Different ranges, file lists or shell
//! wrappers can return substantially the same source. Keep neither commands
//! nor source text in telemetry or in the persistent selection cache.
use super::{CanonicalMessage, MessageRole, blocks::Exchange};
use proteus_contracts::model_standard::{PartProvenance, PartScope};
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
    if let Some(index) = messages[start..].iter().rposition(|m| {
        m.role == MessageRole::User
            && m.parts
                .iter()
                .any(|p| p.scope == PartScope::Conversation && p.provenance == PartProvenance::User)
    }) {
        start += index + 1;
    }
    let mut seen = HashSet::new();
    let mut streak = 0;
    let mut previous = None;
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
        }
        previous = Some(pair.end + 1);
        let Some(body) = read_output(pair) else {
            seen.clear();
            streak = 0;
            continue;
        };
        let body = &body[..body.floor_char_boundary(body.len().min(64 * 1024))];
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
        seen.extend(windows);
    }
    streak == 2
}
