//! Bound plain-text output without making the call, steering or its status
//! disappear. The host checks the exact marker and original head and tail.
use super::{Block, Selection, Store, blocks, reread};
use proteus_contracts::domain::{MessageId, ToolResult};
use proteus_contracts::model_standard::{
    CanonicalMessage, CanonicalPart, ContentPart, MessageRole, PartProvenance, PartScope,
};
use ring::digest::{Context, SHA256};
use std::collections::{HashMap, HashSet};

pub(super) const CAPABILITY: &str = "proteus/result_excerpt_v1";
const RECENT: usize = 32;
const MIN_RECENT: usize = 8;
const MAX_ARCHIVE_BYTES: usize = 32 * 1024 * 1024;
const MAX_OUTPUT_BYTES: usize = 2 * 1024 * 1024;

#[derive(Default)]
pub(super) struct Plan {
    pub keep: HashSet<usize>,
    pub savings: HashMap<usize, usize>,
    // Offsets into the verified original, never an instruction to hide rows.
    pub eligible: HashSet<usize>,
    pub review: HashSet<usize>,
    pub count: usize,
    pub bytes: usize,
    pub unavailable: usize,
    pub repeated: bool,
    pub recovered: bool,
    pub short_reads: Option<reread::Receipts>,
}

impl Plan {
    /// Text remaining in an included block, after all of its excerpts.
    pub(super) fn visible_bytes(&self, block: &Block) -> usize {
        block
            .bytes
            .saturating_sub(self.savings.get(&block.range.start).copied().unwrap_or(0))
    }
}

fn archive_id(text: &str) -> String {
    let mut hash = Context::new(&SHA256);
    hash.update(b"proteus/ocm/output-v1\0");
    hash.update(text.as_bytes());
    hex::encode(&hash.finish().as_ref()[..12])
}

const MARKER_START: &str = "\n[OCM: middle omitted; original $PROTEUS_CONTEXT/archive/blocks/";
const MARKER_END: &str = ".txt]\n";

struct Excerpt<'a> {
    head: &'a str,
    tail: &'a str,
    id: &'a str,
}

impl<'a> Excerpt<'a> {
    fn new(text: &'a str, id: &'a str, side: usize) -> Self {
        Self {
            head: &text[..text.floor_char_boundary(side)],
            tail: &text[text.ceil_char_boundary(text.len() - side)..],
            id,
        }
    }

    fn pieces(&self) -> [&str; 5] {
        [self.head, MARKER_START, self.id, MARKER_END, self.tail]
    }

    fn len(&self) -> usize {
        self.pieces().into_iter().map(str::len).sum()
    }

    fn part(self, result: &ToolResult) -> CanonicalPart {
        let result = ToolResult::ok(result.call_id.clone(), self.pieces().concat())
            .with_metadata(result.metadata.clone());
        CanonicalPart::new(
            PartProvenance::ContextBuilder,
            PartScope::Request,
            ContentPart::ToolResult { result },
        )
    }
}

// Like CCM v13 (Kiwunaka/codex-context-manager, 6133fb8), select a
// view on first presentation. Only immutable evidence up to this result can
// affect its size. In particular the recent boundary is not a display rule.
fn first_view(
    original: &[CanonicalMessage],
    pair: &blocks::Exchange<'_>,
    plain: bool,
) -> Option<usize> {
    let text = pair.result.output.as_str();
    if text.len() <= 4096 {
        return None;
    }
    let args = &pair.call.args;
    if ["cmd", "command"]
        .iter()
        .any(|k| args[*k].as_str().is_some_and(|s| s.contains("# CCM_FULL")))
    {
        return None;
    }
    if plain {
        // Use only preceding members of a parallel drain: appending a peer
        // must not retroactively change a result that has already been sent.
        let bulk = original[..pair.end]
            .iter()
            .rev()
            .take_while(|m| m.role == MessageRole::Tool)
            .take(reread::BULK - 1)
            .count()
            == reread::BULK - 1;
        if bulk || repetitive(text) {
            return Some(768);
        }
        if text.len() > 12 * 1024 && text.len() <= 24 * 1024 && pair.call.name != "read_file" {
            return Some(4096);
        }
    }
    (text.len() > 24 * 1024).then_some(8192)
}

// Shorten an identical line run, not a diagnostic with an unusual middle.
fn repetitive(text: &str) -> bool {
    let mut lines = text.lines();
    let Some(first) = lines.next() else {
        return false;
    };
    let mut count = 1;
    for line in lines {
        if line != first {
            return false;
        }
        count += 1;
    }
    count >= 8
}

pub(super) fn apply(
    original: &[CanonicalMessage],
    visible: &mut [CanonicalMessage],
    selection: &Selection<'_>,
    store: &Store,
    target: u32,
) -> Plan {
    let rows = visible
        .iter_mut()
        .filter(|message| message.role == MessageRole::Tool)
        .map(|message| (message.id, message))
        .collect();
    let (mut plan, singles) = visit(
        original,
        rows,
        selection.blocks,
        store,
        |row, result, excerpt| {
            row.parts = vec![excerpt.part(result)].into();
        },
    );
    if !selection.blocks.is_empty() {
        // The budget must see the excerpts actually written above.
        protect_recent(&mut plan, original, visible, selection, target);
    }
    plan.eligible = singles.into_candidates(&plan);
    plan
}

/// Preflight checks the same archive and reread rules as real projection,
/// but needs only the projected token count, never a second conversation.
pub(super) fn preview_tokens(
    original: &[CanonicalMessage],
    visible: &[CanonicalMessage],
    store: &Store,
) -> Option<u32> {
    let rows: HashMap<_, _> = visible
        .iter()
        .enumerate()
        .filter(|(_, message)| message.role == MessageRole::Tool)
        .map(|(index, message)| (message.id, index))
        .collect();
    if rows.is_empty() {
        return None;
    }
    let mut lengths = Vec::new();
    visit(original, rows, &[], store, |index, _, excerpt| {
        lengths.push((index, excerpt.len()))
    });
    crate::remote_history::estimate_excerpt_projection(visible, lengths)
}

fn visit<'a, T>(
    original: &'a [CanonicalMessage],
    mut rows: HashMap<MessageId, T>,
    blocks: &[Block],
    store: &Store,
    mut replace: impl FnMut(T, &ToolResult, Excerpt<'_>),
) -> (Plan, reread::Singles<'a>) {
    let mut plan = Plan::default();
    let counts = blocks::counts(original);
    let pairs = blocks::exchanges(original, &counts);
    let previous = store.short_reads();
    let mut receipts = reread::Receipts::new();
    let mut reads = reread::Reads::default();
    let tail = original
        .iter()
        .rposition(|m| m.role != MessageRole::Tool)
        .map_or(0, |i| i + 1);
    let mut singles = reread::Singles::default();
    let mut groups = blocks.iter().peekable();
    let mut remaining = MAX_ARCHIVE_BYTES;
    for pair in &pairs {
        let result = pair.result;
        let bytes = result.output.len();
        if !result.content.is_empty() {
            continue;
        }
        let meta = &result.metadata;
        // A later poll can make the *block* removable, but cannot rewrite
        // the launch. A failed or timed-out command retains its diagnostics.
        if meta["timed_out"] == true || meta["exit_code"].as_i64().is_some_and(|n| n != 0) {
            continue;
        }
        let settled = meta["exited"] == true && meta["session_id"].is_null();
        let complete = match pair.call.name.as_str() {
            "exec_command" | "write_stdin" => settled,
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
        // Excluded rows (including indexed placeholders) never need an archive here.
        while groups.peek().is_some_and(|b| b.range.end <= pair.end) {
            groups.next();
        }
        let group = groups.peek().filter(|b| b.range.contains(&pair.end));
        if !blocks.is_empty()
            && let Some(read) = &read
        {
            singles.observe(read, pair, group.copied(), original);
        }
        if bytes > MAX_OUTPUT_BYTES {
            plan.unavailable += 1;
            continue;
        }
        let Some(side) = first_view(original, pair, read.is_some()) else {
            continue;
        };
        let id = archive_id(&result.output);
        let receipt = read.as_ref().and_then(|r| r.receipt(&result.call_id, &id));
        let published = receipt.as_ref().is_some_and(|key| previous.contains(key));
        // Once a reread was shown whole, do not cut it again merely because
        // the earlier excerpt was excluded or the read has aged.
        // A hint cannot restore hidden rows or opt a different payload in.
        let full = receipt.as_ref().map(|key| format!("full:{key}"));
        let retained =
            bytes <= reread::MAX_BYTES && full.as_ref().is_some_and(|key| previous.contains(key));
        if (recovered || retained) && !published {
            if let Some(key) = full {
                receipts.insert(key);
            }
            plan.recovered |= pair.end >= tail;
            continue;
        }
        if bytes > remaining || store.archive_output(&id, &result.output).is_err() {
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
        let excerpt = Excerpt::new(&result.output, &id, side);
        let saved = bytes - excerpt.len();
        if let Some(block) = group {
            *plan.savings.entry(block.range.start).or_default() += saved;
        }
        plan.bytes += saved;
        plan.count += 1;
        replace(row, result, excerpt);
    }
    plan.short_reads = (previous != receipts).then_some(receipts);
    plan.repeated = !plan.recovered && super::overlap::repeated(original, &pairs);
    (plan, singles)
}

// Bound recommendations, not the model input. Count tool results *after*
// exclusions and excerpts: 32 large outputs alone can exceed the target.
// Always keep a short tail and the entire block straddling its boundary.
fn protect_recent(
    plan: &mut Plan,
    original: &[CanonicalMessage],
    visible: &[CanonicalMessage],
    selection: &Selection<'_>,
    target: u32,
) {
    let mut remaining = target / 2;
    let mut oldest = None;
    for (n, tool) in visible
        .iter()
        .rev()
        .filter(|m| m.role == MessageRole::Tool)
        .take(RECENT)
        .enumerate()
    {
        let cost = crate::remote_history::estimate_messages(std::slice::from_ref(tool));
        if n >= MIN_RECENT && cost > remaining {
            break;
        }
        remaining = remaining.saturating_sub(cost);
        oldest = Some(tool.id);
    }
    let recent = oldest
        .and_then(|id| original.iter().rposition(|m| m.id == id))
        .unwrap_or(0);
    let mut answers = 0;
    for block in selection.included().rev() {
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
}
