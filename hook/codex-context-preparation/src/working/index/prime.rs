//! Cold-start scan. Carry only the unfinished exchange between pages. A
//! provisional archive stays private until the ordinary locked draft check;
//! dropping an aborted build unlinks the staged files.
use super::*;
use proteus_contracts::contracts::{HistoryIndexPage, HistoryRowIdentity};
use std::io::{self, Write};

const MAX_TAIL_ROWS: usize = 256;
const MAX_TAIL_BYTES: usize = 8 * 1024 * 1024;

pub(super) struct Builder {
    path: PathBuf,
    expected: Vec<HistoryRowIdentity>,
    next: usize,
    wanted: HashSet<String>,
    accepted: HashSet<String>,
    counts: HashMap<[u8; 32], u8>,
    occurrences: blocks::Occurrences,
    tail: Vec<CanonicalMessage>,
    expect_boundary: bool,
    index: Index,
}

impl Builder {
    pub(super) fn new(
        path: &Path,
        query: &HistorySelectionQuery,
        wanted: HashSet<String>,
        accepted: HashSet<String>,
    ) -> Self {
        Self {
            path: path.into(),
            expected: query.rows.clone(),
            next: 0,
            wanted,
            accepted,
            counts: HashMap::new(),
            occurrences: blocks::Occurrences::default(),
            tail: Vec::new(),
            expect_boundary: false,
            index: Index {
                primed: Some((query.attribution, query.revision)),
                ..Index::default()
            },
        }
    }

    fn accept(&mut self, path: &Path, page: &HistoryIndexPage) -> Option<()> {
        if self.path != path
            || self.index.primed != Some((page.attribution, page.revision))
            || page.total != self.expected.len()
            || page.start != self.next
            || !(1..=256).contains(&page.messages.len())
            || page.messages.len() > page.total - self.next
            || has_refs(&page.messages)
        {
            return None;
        }
        for message in &page.messages {
            if self.expect_boundary && message.role == MessageRole::Tool {
                // A sealed exchange turned out to have a trailing output.
                // Abort before any of the provisional entries can be used.
                return None;
            }
            self.expect_boundary = false;
            let identity = &self.expected[self.next];
            if identity.id != message.id
                || !matches_digest(&identity.sha256, &history_message_sha256(message).ok()?)
            {
                return None;
            }
            self.next += 1;
            // Count even protected and request-only parts. A late duplicate
            // could renumber the entire suffix, so abort the provisional scan.
            for part in &message.parts {
                let id = match &part.payload {
                    ContentPart::ToolCall { call } => &call.id,
                    ContentPart::ToolResult { result } => &result.call_id,
                    _ => continue,
                };
                let count = self.counts.entry(call_key(id)).or_default();
                *count += 1;
                if *count > 2 || self.counts.len() > MAX_CALLS {
                    return None;
                }
            }
            if self
                .tail
                .last()
                .is_some_and(|prev| !blocks::continues(prev, message))
            {
                self.flush()?;
            }
            if self.next == page.total {
                // New user participates in neither the pre-turn history nor
                // the set of removable groups in the direct model request.
                return (message.role == MessageRole::User && self.tail.is_empty()).then_some(());
            }
            if self.tail.is_empty() && message.role != MessageRole::Assistant {
                continue;
            }
            if self.tail.len() == MAX_TAIL_ROWS {
                return None;
            }
            // Parts are a shared COW page. A huge standalone body is consumed
            // immediately and can never be retained as an incomplete exchange.
            self.tail.push(message.clone());
            if blocks::standalone(message) {
                self.flush()?;
            }
        }
        // Do not allocate a JSON buffer to bound nested arguments, images,
        // private reasoning or other data absent from the archive estimate.
        if self
            .tail
            .last()
            .is_some_and(|m| m.role == MessageRole::Tool)
            && blocks::completed_tail(&self.tail)
        {
            // A single large result may exceed the page budget. Consume it
            // now and verify the right boundary on the very next page.
            self.flush()?;
            self.expect_boundary = true;
        } else if !self.tail.is_empty() {
            serde_json::to_writer(Budget(MAX_TAIL_BYTES), &self.tail).ok()?;
        }
        Some(())
    }

    fn flush(&mut self) -> Option<()> {
        // `continues` splits only at a group boundary, so there is at most
        // one independently prunable exchange. Retirement needs non-local
        // evidence: leave those bodies in the normal whole-history scan.
        let mut blocks = blocks::settled(&self.tail, &HashSet::new());
        if blocks.len() > 1 {
            return None;
        }
        if let Some(mut block) = blocks.pop() {
            block.id = self.occurrences.replay(&block);
            if self.wanted.contains(&block.id) {
                let group = &self.tail[block.range.clone()];
                if let Some(mut entry) = Entry::new(&block, group, MAX_CALLS) {
                    if !self.accepted.contains(&block.id) {
                        entry.staged =
                            Mutex::new(Some(Store::stage(&self.path, &block, &self.tail).ok()?));
                    }
                    self.index.entries.insert(group[0].id, Arc::new(entry));
                }
            }
        }
        self.tail.clear();
        Some(())
    }
}

struct Budget(usize);

impl Write for Budget {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 = self
            .0
            .checked_sub(bytes.len())
            .ok_or_else(|| io::Error::other("oversize index tail"))?;
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Cache {
    pub(in crate::working) fn prime(&self, path: &Path, page: &HistoryIndexPage) -> bool {
        let Ok(mut slot) = self.building.lock() else {
            return false;
        };
        let Some(mut builder) = slot.take() else {
            return false;
        };
        if builder.accept(path, page).is_none() {
            return false;
        }
        if builder.next != page.total {
            *slot = Some(builder);
        } else {
            let Ok(mut ready) = self.ready.lock() else {
                return false;
            };
            *ready = Some((builder.path, Arc::new(builder.index)));
        }
        true
    }
}
