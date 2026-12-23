//! Bound plain-text output without making the call, steering or its status
//! disappear. The host checks the exact marker and original head and tail.
use super::{Block, Store, blocks, reread};
use proteus_contracts::domain::ToolResult;
use proteus_contracts::model_standard::{
    CanonicalMessage, CanonicalPart, ContentPart, MessageRole, PartProvenance, PartScope,
};
use ring::digest::{Context, SHA256};
use std::collections::{HashMap, HashSet};

pub(super) const CAPABILITY: &str = "proteus/result_excerpt_v1";
const RECENT: usize = 32;
const MAX_ARCHIVE_BYTES: usize = 32 * 1024 * 1024;
const MAX_OUTPUT_BYTES: usize = 2 * 1024 * 1024;

#[derive(Default)]
pub(super) struct Plan {
    pub keep: HashSet<usize>,
    pub savings: HashMap<usize, usize>,
    pub count: usize,
    pub bytes: usize,
    pub unavailable: usize,
    pub repeated: bool,
    pub recovered: bool,
    pub short_reads: Option<reread::Receipts>,
}

fn archive_id(text: &str) -> String {
    let mut hash = Context::new(&SHA256);
    hash.update(b"proteus/ocm/output-v1\0");
    hash.update(text.as_bytes());
    hex::encode(&hash.finish().as_ref()[..12])
}

fn excerpt(result: &ToolResult, id: &str, side: usize) -> CanonicalPart {
    let text = &result.output;
    let head = &text[..text.floor_char_boundary(side)];
    let tail = &text[text.ceil_char_boundary(text.len() - side)..];
    let output = format!(
        "{head}\n[OCM: middle omitted; original $PROTEUS_CONTEXT/archive/blocks/{id}.txt]\n{tail}"
    );
    let result =
        ToolResult::ok(result.call_id.clone(), output).with_metadata(result.metadata.clone());
    CanonicalPart::new(
        PartProvenance::ContextBuilder,
        PartScope::Request,
        ContentPart::ToolResult { result },
    )
}

// Roll over at most once per batch, never rewrite the oldest surviving prefix
// on every append. Count original tool rows, including indexed placeholders.
fn boundaries(original: &[CanonicalMessage]) -> (usize, usize) {
    let total = original
        .iter()
        .filter(|m| m.role == MessageRole::Tool)
        .count();
    let recent = total.saturating_sub(RECENT);
    let cutoff = recent / RECENT * RECENT;
    let at = |n: usize| {
        if n == 0 {
            0
        } else {
            original
                .iter()
                .enumerate()
                .filter(|(_, m)| m.role == MessageRole::Tool)
                .nth(n - 1)
                .map_or(0, |(i, _)| i + 1)
        }
    };
    (at(recent), at(cutoff))
}

pub(super) fn apply(
    original: &[CanonicalMessage],
    visible: &mut [CanonicalMessage],
    blocks: &[Block],
    store: &Store,
) -> Plan {
    let mut plan = Plan::default();
    let (recent, cutoff) = boundaries(original);
    // Suggestions protect recent evidence and decisions. Never silently
    // override an explicit restore or an existing accepted exclusion.
    let mut answers = 0;
    for block in blocks.iter().rev() {
        let keep = if block.label == "assistant" {
            answers += 1;
            answers <= 2
        } else {
            block.range.end > recent
        };
        if keep {
            plan.keep.insert(block.range.start);
        }
    }
    let counts = blocks::counts(original);
    let pairs = blocks::exchanges(original, &counts);
    let previous = store.short_reads();
    let mut receipts = reread::Receipts::new();
    let mut reads = reread::Reads::default();
    let tail = original
        .iter()
        .rposition(|m| m.role != MessageRole::Tool)
        .map_or(0, |i| i + 1);
    let closed = blocks::completed(original, &pairs);
    let mut rows: HashMap<_, _> = visible
        .iter_mut()
        .filter(|m| m.role == MessageRole::Tool)
        .map(|m| (m.id, m))
        .collect();
    let mut groups = blocks.iter().peekable();
    let mut remaining = MAX_ARCHIVE_BYTES;
    for pair in &pairs {
        let result = pair.result;
        let bytes = result.output.len();
        if !result.content.is_empty() {
            continue;
        }
        let meta = &result.metadata;
        let settled = meta["exited"] == true && meta["session_id"].is_null();
        let complete = match pair.call.name.as_str() {
            "exec_command" | "write_stdin" => settled || closed.contains(&pair.end),
            "read_file" | "grep_files" | "list_dir" | "shell" | "shell_command" | "bash" => {
                meta["session_id"].is_null()
                    && meta["exited"] != false
                    && !result
                        .output
                        .lines()
                        .take(2)
                        .any(|line| line.starts_with("Process running with session ID "))
            }
            _ => false,
        };
        if !complete {
            continue;
        }
        let Some(row) = rows.remove(&original[pair.end].id) else {
            continue;
        };
        let read = reads.consider(original, pair);
        let recovered = read.as_ref().is_some_and(|r| r.matches);
        // Old results are compact. Keep a generous, stable first view, even
        // when the latest call belongs to a large parallel batch.
        let side = if pair.end < cutoff && bytes > 4096 {
            768
        } else if bytes > 24 * 1024 {
            8192
        } else {
            // A recent copy can fit naturally even if the old one was cut.
            plan.recovered |= recovered && pair.end >= tail;
            continue;
        };
        // Excluded rows (including indexed placeholders) never need an archive here.
        while groups.peek().is_some_and(|b| b.range.end <= pair.end) {
            groups.next();
        }
        let group = groups.peek().filter(|b| b.range.contains(&pair.end));
        let id = archive_id(&result.output);
        let receipt = read.as_ref().and_then(|r| r.receipt(&result.call_id, &id));
        let published = receipt.as_ref().is_some_and(|key| previous.contains(key));
        // Once a reread was shown whole, do not cut it again merely because
        // the earlier excerpt was excluded. Age it with the other recent rows.
        // A hint cannot restore hidden rows or opt a different payload in.
        let full = receipt.as_ref().map(|key| format!("full:{key}"));
        let retained =
            bytes <= reread::MAX_BYTES && full.as_ref().is_some_and(|key| previous.contains(key));
        if pair.end >= cutoff && (recovered || retained) && !published {
            if let Some(key) = full {
                receipts.insert(key);
            }
            plan.recovered |= pair.end >= tail;
            continue;
        }
        if bytes > remaining
            || bytes > MAX_OUTPUT_BYTES
            || store.archive_output(&id, &result.output).is_err()
        {
            plan.unavailable += 1;
            continue;
        }
        remaining -= bytes;
        if let (Some(read), Some(receipt)) = (read, receipt) {
            if published {
                read.remember(&mut reads);
            }
            receipts.insert(receipt);
        }
        let part = excerpt(result, &id, side);
        let ContentPart::ToolResult { result: short } = &part.payload else {
            unreachable!()
        };
        let saved = bytes - short.output.len();
        if let Some(block) = group {
            *plan.savings.entry(block.range.start).or_default() += saved;
        }
        plan.bytes += saved;
        plan.count += 1;
        row.parts = vec![part].into();
    }
    plan.short_reads = (previous != receipts).then_some(receipts);
    plan.repeated = !plan.recovered && super::overlap::repeated(original, &pairs);
    plan
}
