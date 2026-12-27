//! Независимый от выдачи модели ограниченный журнал живого терминала.
mod archive;

use super::session::{ExecSession, ExecSessionOwner, lock};
use anyhow::{Result, bail};
use archive::Archive;
use base64::{Engine, engine::general_purpose::STANDARD, write::EncoderStringWriter};
use proteus_contracts::{
    contracts::{
        ToolTerminalAction, ToolTerminalDescriptor, ToolTerminalRequest, ToolTerminalResponse,
        ToolTerminalSnapshot,
    },
    domain::new_execution_id,
    process_module::ToolModuleInvocationContext,
};
use std::{
    collections::{HashMap, VecDeque},
    io::Write,
    sync::{Arc, Condvar, Mutex, OnceLock, Weak},
    time::{Duration, Instant},
};

const RECORD_LIMIT: usize = 32;
const BYTE_LIMIT: usize = 1024 * 1024;
const READ_LIMIT: usize = 64 * 1024;
const RETENTION: Duration = Duration::from_secs(30 * 60);

pub(super) struct TerminalRecord {
    handle: String,
    title: String,
    owner: ExecSessionOwner,
    tty: bool,
    created: Instant,
    state: Mutex<State>,
    changed: Condvar,
    session: Mutex<Weak<ExecSession>>,
}
struct State {
    bytes: Tail,
    end: u64,
    finished: bool,
    exit_code: Option<i32>,
    finished_at: Option<Instant>,
    columns: u16,
    rows: u16,
}

enum Tail {
    Ring(VecDeque<u8>),
    // Remains readable while packing, and permanently for incompressible data.
    Plain(Arc<Vec<u8>>),
    Packed(Archive),
}

impl Tail {
    fn len(&self) -> usize {
        match self {
            Self::Ring(bytes) => bytes.len(),
            Self::Plain(bytes) => bytes.len(),
            Self::Packed(archive) => archive.len,
        }
    }

    fn encode(&self, offset: usize, count: usize) -> Result<String> {
        match self {
            Self::Ring(bytes) => Ok(encode_terminal_range(bytes, offset, count)),
            Self::Plain(bytes) => Ok(STANDARD.encode(&bytes[offset..offset + count])),
            Self::Packed(archive) => archive.encode(offset, count),
        }
    }
}

impl TerminalRecord {
    pub(super) fn new(owner: ExecSessionOwner, tty: bool, title: &str) -> Self {
        Self {
            handle: new_execution_id().to_string(),
            title: bounded_title(title),
            owner,
            tty,
            created: Instant::now(),
            state: Mutex::new(State {
                bytes: Tail::Ring(VecDeque::new()),
                end: 0,
                finished: false,
                exit_code: None,
                finished_at: None,
                columns: 80,
                rows: 24,
            }),
            changed: Condvar::new(),
            session: Mutex::new(Weak::new()),
        }
    }
    pub(super) fn descriptor(&self) -> ToolTerminalDescriptor {
        let state = lock(&self.state);
        ToolTerminalDescriptor {
            handle: self.handle.clone(),
            title: self.title.clone(),
            tty: self.tty,
            columns: state.columns,
            rows: state.rows,
        }
    }
    // Called while SessionOutput is locked, preserving the model's merged stream order.
    pub(super) fn append(&self, chunk: &[u8]) {
        let mut state = lock(&self.state);
        state.end = state.end.saturating_add(chunk.len() as u64);
        let Tail::Ring(bytes) = &mut state.bytes else {
            unreachable!("terminal output can only be sealed after all readers have closed");
        };
        let chunk = if chunk.len() >= BYTE_LIMIT {
            bytes.clear();
            &chunk[chunk.len() - BYTE_LIMIT..]
        } else {
            let excess = (bytes.len() + chunk.len()).saturating_sub(BYTE_LIMIT);
            bytes.drain(..excess);
            chunk
        };
        // The retained tail cannot use space beyond its byte limit. Only
        // override geometric growth when another doubling would exceed it.
        if bytes.capacity() > BYTE_LIMIT / 2 && bytes.len() + chunk.len() > bytes.capacity() {
            bytes.reserve_exact(BYTE_LIMIT - bytes.len());
        }
        bytes.extend(chunk);
        drop(state);
        self.changed.notify_all();
    }
    pub(super) fn lifecycle(&self, finished: bool, exit_code: Option<i32>) {
        let mut state = lock(&self.state);
        state.exit_code = exit_code;
        if finished && !state.finished {
            state.finished = true;
            state.finished_at = Some(Instant::now());
        }
        drop(state);
        self.changed.notify_all();
    }

    /// Called after both the process and its output readers have finished.
    /// Keep the original tail available to clients without holding a lock
    /// during compression. No history is written to a temporary file.
    pub(super) fn compact(&self) {
        let source = {
            let mut state = lock(&self.state);
            if !state.finished {
                return;
            }
            let Tail::Ring(bytes) = &mut state.bytes else {
                return;
            };
            if bytes.len() < READ_LIMIT {
                return;
            }
            let mut source = Vec::from(std::mem::take(bytes));
            source.shrink_to_fit();
            let source = Arc::new(source);
            state.bytes = Tail::Plain(source.clone());
            source
        };
        if let Some(archive) = Archive::pack(&source) {
            lock(&self.state).bytes = Tail::Packed(archive);
        }
    }

    fn read(
        &self,
        cursor: Option<u64>,
        max_bytes: u32,
        wait_ms: u32,
    ) -> Result<ToolTerminalSnapshot> {
        let mut state = lock(&self.state);
        if cursor.is_some_and(|cursor| cursor > state.end) {
            bail!("terminal cursor exceeds stream end");
        }
        let available_start = state.end - state.bytes.len() as u64;
        let requested = cursor.unwrap_or(available_start);
        if requested == state.end && !state.finished && wait_ms > 0 {
            let deadline = Instant::now() + Duration::from_millis(u64::from(wait_ms.min(1000)));
            while requested == state.end && !state.finished {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                state = self
                    .changed
                    .wait_timeout(state, remaining)
                    .unwrap_or_else(|p| p.into_inner())
                    .0;
            }
        }
        let available_start = state.end - state.bytes.len() as u64;
        let start = requested.max(available_start);
        let count = ((state.end - start) as usize).min((max_bytes as usize).clamp(1, READ_LIMIT));
        Ok(ToolTerminalSnapshot {
            start_cursor: start,
            next_cursor: start + count as u64,
            end_cursor: state.end,
            data_base64: state
                .bytes
                .encode((start - available_start) as usize, count)?,
            gap: requested < available_start || (cursor.is_none() && available_start > 0),
            finished: state.finished,
            exit_code: state.exit_code,
            tty: self.tty,
            columns: state.columns,
            rows: state.rows,
        })
    }
    fn evictable(&self) -> bool {
        lock(&self.state).finished
    }
    fn expired(&self, now: Instant) -> bool {
        lock(&self.state)
            .finished_at
            .is_some_and(|at| now.saturating_duration_since(at) >= RETENTION)
    }
}

// A terminal window consists of up to two physical slices of the ring.
fn encode_terminal_range(bytes: &VecDeque<u8>, offset: usize, count: usize) -> String {
    let (front, back) = bytes.as_slices();
    let back_offset = offset.saturating_sub(front.len());
    let tail = front.get(offset..).unwrap_or_default();
    let first = &tail[..tail.len().min(count)];
    let second = &back[back_offset..][..count - first.len()];
    encode_parts(first, second)
}

fn encode_parts(first: &[u8], second: &[u8]) -> String {
    if first.is_empty() {
        return STANDARD.encode(second);
    }
    if second.is_empty() {
        return STANDARD.encode(first);
    }
    let capacity =
        base64::encoded_len(first.len() + second.len(), true).expect("bounded terminal read");
    let mut encoder =
        EncoderStringWriter::from_consumer(String::with_capacity(capacity), &STANDARD);
    // Keep incomplete triples in the same encoder so crossing the seam
    // cannot introduce padding in the middle of the reply.
    encoder
        .write_all(first)
        .expect("writing to a String cannot fail");
    encoder
        .write_all(second)
        .expect("writing to a String cannot fail");
    encoder.into_inner()
}

// Core ограничивает title байтами; не разрезаем UTF-8 и сохраняем краткий preview.
fn bounded_title(title: &str) -> String {
    let end = title
        .char_indices()
        .take(160)
        .map(|(offset, character)| offset + character.len_utf8())
        .take_while(|end| *end <= 512)
        .last()
        .unwrap_or(0);
    title[..end].to_owned()
}

type Records = HashMap<String, Arc<TerminalRecord>>;
fn records() -> &'static Mutex<Records> {
    static RECORDS: OnceLock<Mutex<Records>> = OnceLock::new();
    RECORDS.get_or_init(|| Mutex::new(HashMap::new()))
}
/// Reserves capacity before OS spawn; failure must never execute the command.
pub(super) struct Admission {
    record: Arc<TerminalRecord>,
    committed: bool,
}
impl Admission {
    pub(super) fn prepare(owner: ExecSessionOwner, tty: bool, title: &str) -> Result<Self> {
        let record = Arc::new(TerminalRecord::new(owner, tty, title));
        let mut records = lock(records());
        admit_record(&mut records, &record)?;
        Ok(Self {
            record,
            committed: false,
        })
    }
    pub(super) fn record(&self) -> Arc<TerminalRecord> {
        self.record.clone()
    }
    pub(super) fn commit(mut self, session: &Arc<ExecSession>) {
        *lock(&self.record.session) = Arc::downgrade(session);
        self.committed = true;
    }
}
impl Drop for Admission {
    fn drop(&mut self) {
        if !self.committed {
            lock(records()).remove(&self.record.handle);
        }
    }
}
fn admit_record(records: &mut Records, record: &Arc<TerminalRecord>) -> Result<()> {
    prune(records, Instant::now());
    while records.len() >= RECORD_LIMIT {
        let victim = records
            .iter()
            .filter(|(_, record)| record.evictable())
            .min_by_key(|(_, record)| record.created)
            .map(|(key, _)| key.clone());
        let Some(victim) = victim else {
            bail!("terminal record limit ({RECORD_LIMIT}) reached; all terminals are active");
        };
        records.remove(&victim);
    }
    records.insert(record.handle.clone(), record.clone());
    Ok(())
}
fn prune(records: &mut Records, now: Instant) {
    records.retain(|_, record| !record.expired(now));
}
pub(super) fn prune_expired() {
    prune(&mut lock(records()), Instant::now());
}

pub(super) fn control(
    request: ToolTerminalRequest,
    context: ToolModuleInvocationContext,
) -> Result<ToolTerminalResponse> {
    let record = {
        let mut records = lock(records());
        prune(&mut records, Instant::now());
        let Some(record) = records.get(&request.handle).cloned() else {
            return Ok(ToolTerminalResponse::Unavailable);
        };
        record
    };
    if !record.owner.matches(&context) {
        bail!("terminal is not owned by the current execution context/workspace");
    }
    if let ToolTerminalAction::Read {
        cursor,
        max_bytes,
        wait_ms,
    } = request.action
    {
        return Ok(ToolTerminalResponse::Read(
            record.read(cursor, max_bytes, wait_ms)?,
        ));
    }
    let session = lock(&record.session)
        .upgrade()
        .ok_or_else(|| anyhow::anyhow!("terminal process is no longer available"))?;
    if lock(&record.state).finished {
        bail!("terminal process has finished");
    }
    match request.action {
        ToolTerminalAction::Input { data_base64 } => {
            if !record.tty {
                bail!("terminal input requires tty: true");
            }
            if data_base64.len() > READ_LIMIT * 2 {
                bail!("terminal input exceeds byte limit");
            }
            let bytes = STANDARD.decode(data_base64)?;
            if bytes.len() > READ_LIMIT {
                bail!("terminal input exceeds byte limit");
            }
            // The PTY writer serializes a complete write; never take interaction.
            session.control.write(&bytes)?;
            if !bytes.is_empty() {
                session.note_input();
                session.touch();
            }
        }
        ToolTerminalAction::Resize { columns, rows } => {
            if !record.tty {
                bail!("terminal resize requires tty: true");
            }
            if !(2..=1000).contains(&columns) || !(1..=500).contains(&rows) {
                bail!("invalid terminal dimensions");
            }
            session.control.resize(columns, rows)?;
            let mut state = lock(&record.state);
            state.columns = columns;
            state.rows = rows;
        }
        ToolTerminalAction::Stop => session.control.kill(),
        ToolTerminalAction::Read { .. } => unreachable!(),
    }
    Ok(ToolTerminalResponse::Accepted)
}

#[cfg(test)]
mod tests;
