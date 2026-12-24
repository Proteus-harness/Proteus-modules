//! A second plain read may need the middle of the first one. Match the
//! original bytes, not the two ends of the excerpt or an overlap score.
use super::{CanonicalMessage, MessageRole, blocks::Exchange};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap};

pub(super) const MAX_BYTES: usize = 32_000;
pub(super) const BULK: usize = 8;

// Only opaque receipt IDs survive a request. In particular an archive file
// alone is not a receipt: preflight may have written it without a model call.
pub(super) type Receipts = BTreeSet<String>;

#[derive(Clone, Copy, Hash, Eq, PartialEq)]
struct Command<'a> {
    name: &'a str,
    args: &'a Value,
    workdir: &'a Value,
    path: &'a Value,
}

fn plain(cmd: &str) -> bool {
    // Deliberately not a shell parser. No expansions, pipes, redirects,
    // interpreters, follow mode or context-management commands.
    if cmd.contains("PROTEUS_")
        || !cmd
            .chars()
            .all(|c| c.is_alphanumeric() || " ./_-+:,@'\"\t".contains(c))
    {
        return false;
    }
    let mut words = cmd.split_ascii_whitespace();
    let Some(tool @ ("cat" | "head" | "tail" | "nl" | "sed")) = words.next() else {
        return false;
    };
    if tool == "sed" {
        // Accept only a numeric print range, never a general sed script.
        if words.next() != Some("-n") {
            return false;
        }
        let Some(range) = words
            .next()
            .and_then(|s| s.trim_matches(['\'', '"']).strip_suffix('p'))
        else {
            return false;
        };
        if !range
            .splitn(2, ',')
            .all(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        {
            return false;
        }
    }
    let mut file = false;
    while let Some(word) = words.next() {
        match word {
            "-n" if tool == "cat" => (),
            "--" => (),
            "-n" | "-c" if matches!(tool, "head" | "tail") => {
                if !words.next().is_some_and(|n| n.parse::<u64>().is_ok()) {
                    return false;
                }
            }
            n if n.trim_start_matches(['\'', '"']).starts_with('-') => {
                if !matches!(tool, "head" | "tail")
                    || !n
                        .strip_prefix('-')
                        .is_some_and(|s| s.parse::<u64>().is_ok())
                {
                    return false;
                }
            }
            _ => file = true,
        }
    }
    file
}

// Compare only the command's bytes. Unified exec can emit a different
// capture handle and elapsed time on every run. Consume exactly its header,
// never search for an Output: line in the body or skip arbitrary text.
fn exec_body<'a>(output: &'a str, meta: &Value) -> Option<&'a str> {
    if meta["exited"] != true
        || output
            .lines()
            .take(2)
            .any(|s| s.starts_with("Process running with session ID "))
    {
        return None;
    }
    let Some(rest) = output.strip_prefix("Wall time: ") else {
        return meta.get("source_capture").is_none().then_some(output);
    };
    let (time, mut rest) = rest.split_once(" seconds\nProcess exited with code 0\n")?;
    if !time.parse::<f64>().is_ok_and(|t| t.is_finite() && t >= 0.0) {
        return None;
    }
    if let Some(capture) = meta.get("source_capture") {
        let (line, following) = rest.split_once('\n')?;
        let handle = capture["handle"].as_str()?;
        let state = capture["storage_state"].as_str()?;
        let complete = capture["complete_stream"].as_bool()?;
        if line
            != format!(
                "Source capture: {handle} (state={state}, complete_stream={complete}); use read_exec_capture to inspect status or read a sealed retained prefix. This is independent of the command exit code."
            )
        {
            return None;
        }
        rest = following;
    }
    let body = rest.strip_prefix("Output:\n")?;
    if meta
        .get("output_bytes")
        .is_some_and(|n| n.as_u64() != Some(body.len() as u64))
    {
        return None;
    }
    Some(body)
}

fn read<'a>(pair: &Exchange<'a>) -> Option<(Command<'a>, &'a str)> {
    let meta = &pair.result.metadata;
    if !meta["session_id"].is_null()
        || meta["exited"] == false
        || meta.get("exit_code").is_some_and(|code| code != 0)
        || meta["timed_out"] == true
        || meta["truncated"] == true
        || meta["stdout_truncated"] == true
        || meta["stderr_truncated"] == true
    {
        return None;
    }
    let cmd = Command {
        name: &pair.call.name,
        args: &pair.call.args,
        workdir: &meta["workdir"],
        path: &meta["path"],
    };
    let mut body = pair.result.output.as_str();
    match cmd.name {
        "read_file" if cmd.args["path"].as_str().is_some_and(|p| !p.is_empty()) => (),
        "exec_command" | "shell" | "shell_command" | "bash" => {
            let command = match (cmd.args.get("cmd"), cmd.args.get("command")) {
                (Some(value), None) | (None, Some(value)) => value.as_str()?,
                _ => return None,
            };
            if !plain(command) {
                return None;
            }
            if cmd.name == "exec_command" {
                body = exec_body(body, meta)?;
            }
        }
        _ => return None,
    }
    Some((cmd, body))
}

#[derive(Default)]
pub(super) struct Reads<'a> {
    earlier: HashMap<Command<'a>, (usize, &'a str)>,
}

impl<'a> Reads<'a> {
    // Match the latest *published excerpt* for this command. A later full
    // result does not consume it; a newer excerpt supersedes it.
    pub fn consider(&self, messages: &[CanonicalMessage], pair: &Exchange<'a>) -> Option<Read<'a>> {
        let (command, body) = read(pair)?;
        let prior = self.earlier.get(&command).copied();
        let matches = pair.result.output.len() <= MAX_BYTES
            && prior.is_some_and(|(end, old)| end < pair.start && old == body)
            && small_batch(messages, pair.end);
        Some(Read {
            command,
            body,
            end: pair.end,
            matches,
        })
    }
}

pub(super) struct Read<'a> {
    command: Command<'a>,
    body: &'a str,
    end: usize,
    pub matches: bool,
}

impl<'a> Read<'a> {
    // Transport message IDs may change on resume. Bind the receipt to the
    // call ID, effective command and exact archived output instead.
    pub fn receipt(&self, call_id: &str, archive_id: &str) -> Option<String> {
        let c = self.command;
        let value = (call_id, c.name, c.args, c.workdir, c.path, archive_id);
        Some(hex::encode(Sha256::digest(
            serde_json::to_vec(&value).ok()?,
        )))
    }

    pub fn remember(self, reads: &mut Reads<'a>) {
        reads.earlier.insert(self.command, (self.end, self.body));
    }
}

fn small_batch(messages: &[CanonicalMessage], at: usize) -> bool {
    let tools = |row: &&CanonicalMessage| row.role == MessageRole::Tool;
    messages[..at]
        .iter()
        .rev()
        .take_while(tools)
        .take(BULK)
        .count()
        + messages[at..].iter().take_while(tools).take(BULK).count()
        < BULK
}

// Only suggest a whole, isolated read. Count peers even when they are too
// recent or shortened: a repeat is evidence that this source still matters.
#[derive(Default)]
pub(super) struct Singles<'a>(HashMap<Command<'a>, Option<usize>>);

impl<'a> Singles<'a> {
    pub fn observe(
        &mut self,
        read: &Read<'a>,
        pair: &Exchange<'a>,
        group: Option<&super::Block>,
        original: &[CanonicalMessage],
    ) {
        let candidate = group
            .filter(|b| {
                b.is_local()
                    && b.range.start <= pair.start
                    && original[b.range.start..pair.start]
                        .iter()
                        .all(super::blocks::prelude)
                    && pair.end == pair.start + 1
                    && b.range.end == pair.end + 1
                    && original[pair.start].parts.len() == 1
                    && !read.body.is_empty()
                    && read.body.len() <= MAX_BYTES
                    && !read.body.lines().any(|line| {
                        let line = line.trim_start();
                        [
                            "error:",
                            "error[",
                            "fatal:",
                            "panic:",
                            "Traceback (",
                            "FAILED",
                            "Exception:",
                        ]
                        .iter()
                        .any(|s| line.starts_with(s))
                    })
            })
            .map(|b| b.range.start);
        self.0
            .entry(read.command)
            .and_modify(|entry| *entry = None)
            .or_insert(candidate);
    }

    pub fn into_candidates(self, plan: &super::excerpts::Plan) -> std::collections::HashSet<usize> {
        self.0
            .into_values()
            .flatten()
            .filter(|i| !plan.keep.contains(i) && !plan.savings.contains_key(i))
            .collect()
    }
}
