//! Bounded output collection, completion and model-visible rendering.
use super::{
    CANCELLATION_POLL_INTERVAL, EXIT_DRAIN_GRACE, MIN_EMPTY_WRITE_YIELD_MS, SESSION_BUFFER_LIMIT,
    invocation_is_cancelled,
    session::{ExecSession, SessionOutput, lock},
};
use crate::omitted_marker;
use anyhow::Result;
use proteus_contracts::process_module::ToolModuleHostMut;
use serde_json::{Value, json};
use std::{
    borrow::Cow,
    time::{Duration, Instant},
};

const QUIET_POLL_MS: u64 = 15_000;
const REPEATED_POLL_MS: u64 = 30_000;

// Owned by one generation, under the same lock as its unread bytes. Track
// activity before UTF-8 buffering, truncation or rendering can hide it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum PollState {
    Fresh,
    Active,
    Quiet,
    Repeated,
}

#[derive(Clone, Copy)]
pub(super) enum Wait {
    Fixed(u64),
    DefaultPoll,
}

impl Wait {
    pub(super) fn yield_time_ms(self, state: PollState) -> u64 {
        match self {
            Self::Fixed(ms) => ms,
            Self::DefaultPoll => match state {
                PollState::Fresh | PollState::Active => MIN_EMPTY_WRITE_YIELD_MS,
                PollState::Quiet => QUIET_POLL_MS,
                PollState::Repeated => REPEATED_POLL_MS,
            },
        }
    }
}

pub(super) struct Collected {
    yield_time_ms: u64,
    suggest_long_poll: bool,
    pub(super) bytes: Vec<u8>,
    pub(super) dropped_bytes: usize,
    pub(super) exited: bool,
    pub(super) exit_code: Option<i32>,
}

pub(super) type BoundedOutput = crate::retained_output::RetainedOutput<SESSION_BUFFER_LIMIT>;

impl BoundedOutput {
    pub(super) fn take(&mut self, final_output: bool) -> (Vec<u8>, usize) {
        self.order();
        (
            take_ready_bytes(&mut self.bytes, final_output),
            std::mem::take(&mut self.dropped_bytes),
        )
    }
}

/// Ждёт до дедлайна (или до exit + drain) и забирает накопленный вывод.
pub(super) fn wait_and_collect(
    session: &ExecSession,
    policy: Wait,
    host: &mut ToolModuleHostMut<'_>,
) -> Result<Collected> {
    let started = Instant::now();
    let mut output = lock(&session.output);
    let yield_time_ms = policy.yield_time_ms(output.poll_state);
    let mut deadline = started + Duration::from_millis(yield_time_ms);
    let mut exit_seen_at: Option<Instant> = None;
    loop {
        // A process host round trip must not block the local output readers.
        drop(output);
        let cancelled = invocation_is_cancelled(host)?;
        output = lock(&session.output);
        if cancelled {
            drop(output);
            anyhow::bail!("tool invocation canceled");
        }
        if output.exited {
            let seen = *exit_seen_at.get_or_insert_with(Instant::now);
            if output.readers.is_closed() || seen.elapsed() >= EXIT_DRAIN_GRACE {
                break;
            }
        } else if matches!(policy, Wait::DefaultPoll) && output.poll_state == PollState::Active {
            // Do not hide a new interactive prompt behind an extended wait.
            // Restore the ordinary poll deadline, not another 5s from now.
            deadline = started + Duration::from_millis(MIN_EMPTY_WRITE_YIELD_MS);
        }
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let mut wait = deadline - now;
        if let Some(seen) = exit_seen_at {
            let grace_left = EXIT_DRAIN_GRACE.saturating_sub(seen.elapsed());
            wait = wait.min(grace_left.max(Duration::from_millis(1)));
        }
        wait = wait.min(CANCELLATION_POLL_INTERVAL);
        let (guard, _timeout) = session
            .output_cond
            .wait_timeout(output, wait)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        output = guard;
    }
    Ok(output.collect(yield_time_ms))
}

impl SessionOutput {
    // Only completed waits advance the streak. Cancellation leaves both the
    // bytes and the last known activity available to the next interaction.
    pub(super) fn collect(&mut self, yield_time_ms: u64) -> Collected {
        let (bytes, dropped_bytes) = self.buffer.take(self.exited || self.readers.is_closed());
        self.poll_state = match self.poll_state {
            // Reader EOF can flush a held scalar without a new push_output.
            _ if self.exited || !bytes.is_empty() || dropped_bytes != 0 => PollState::Fresh,
            PollState::Active => PollState::Fresh,
            PollState::Fresh => PollState::Quiet,
            PollState::Quiet | PollState::Repeated => PollState::Repeated,
        };
        Collected {
            yield_time_ms,
            suggest_long_poll: self.poll_state == PollState::Repeated
                && yield_time_ms < QUIET_POLL_MS,
            bytes,
            dropped_bytes,
            exited: self.exited,
            exit_code: self.exit_code,
        }
    }
}

/// Keep only an incomplete trailing UTF-8 scalar for the next live poll.
/// Invalid bytes and final output still use the existing lossy rendering.
fn take_ready_bytes(buffer: &mut Vec<u8>, final_output: bool) -> Vec<u8> {
    let mut bytes = std::mem::take(buffer);
    if final_output {
        return bytes;
    }
    // An incomplete scalar has at most three bytes. Starting inside an earlier
    // complete scalar is harmless: its continuation bytes are skipped below.
    let mut offset = bytes.len().saturating_sub(3);
    while offset < bytes.len() {
        match std::str::from_utf8(&bytes[offset..]) {
            Ok(_) => break,
            Err(error) => {
                offset += error.valid_up_to();
                match error.error_len() {
                    Some(len) => offset += len,
                    None => {
                        *buffer = bytes.split_off(offset);
                        break;
                    }
                }
            }
        }
    }
    bytes
}

pub(super) fn render_result(
    call_id: &str,
    session_id: i64,
    collected: Collected,
    wall_time: Duration,
    max_output_bytes: usize,
    mut metadata: Value,
) -> String {
    let mut sections = vec![format!("Wall time: {:.4} seconds", wall_time.as_secs_f64())];
    if collected.exited {
        match collected.exit_code {
            Some(code) => sections.push(format!("Process exited with code {code}")),
            None => sections.push("Process terminated without exit code".to_owned()),
        }
    } else {
        sections.push(format!("Process running with session ID {session_id}"));
        if collected.suggest_long_poll {
            sections.push("Still quiet. Same session: write_stdin with empty chars; omit yield_time_ms or use 15000–30000.".to_owned());
        }
    }
    if collected.dropped_bytes > 0 {
        sections.push(format!(
            "[{} bytes from the middle of output were dropped from the session buffer]",
            collected.dropped_bytes
        ));
    }
    if let Some(capture) = metadata.get("source_capture") {
        sections.push(format!("Source capture: {} (state={}, complete_stream={}); use read_exec_capture to inspect status or read a sealed retained prefix. This is independent of the command exit code.",
            capture["handle"].as_str().unwrap_or("unavailable"),
            capture["storage_state"].as_str().unwrap_or("unknown"),
            capture["complete_stream"].as_bool().unwrap_or(false)));
    }
    let mut output = sections.join("\n");
    output.push_str("\nOutput:\n");
    let output_bytes = collected.bytes.len();
    let truncated = append_preview(
        &mut output,
        &collected.bytes,
        collected.dropped_bytes,
        max_output_bytes,
    );
    // Only the clipped preview needs to coexist with the serialized reply.
    drop(collected.bytes);

    if let Some(map) = metadata.as_object_mut() {
        map.insert(
            "session_id".to_owned(),
            if collected.exited {
                Value::Null
            } else {
                json!(session_id)
            },
        );
        map.insert("yield_time_ms".to_owned(), json!(collected.yield_time_ms));
        map.insert("exited".to_owned(), json!(collected.exited));
        map.insert("exit_code".to_owned(), json!(collected.exit_code));
        map.insert(
            "wall_time_seconds".to_owned(),
            json!(wall_time.as_secs_f64()),
        );
        map.insert("output_bytes".to_owned(), json!(output_bytes));
        map.insert("dropped_bytes".to_owned(), json!(collected.dropped_bytes));
        map.insert(
            "truncated".to_owned(),
            json!(truncated || collected.dropped_bytes > 0),
        );
    }

    // Parity с upstream Codex (`ExecCommandToolOutput`): unified exec всегда
    // отдаёт success — exit code процесса это данные в тексте/metadata, а не
    // сбой tool-а. Иначе Ctrl-C или опрос умершей сессии выглядят для модели
    // как ошибка write_stdin (dogfood 2026-07-06: слепые повторы).
    Value::Object(
        [
            ("call_id".into(), call_id.into()),
            ("ok".into(), true.into()),
            ("output".into(), Value::String(output)),
            ("content".into(), Value::Array(Vec::new())),
            ("error".into(), Value::Null),
            ("metadata".into(), metadata),
        ]
        .into_iter()
        .collect(),
    )
    .to_string()
}

enum PreviewPiece<'a> {
    Text(Cow<'a, str>),
    ClippedLossy {
        raw: &'a [u8],
        decoded_bytes: usize,
        suffix: usize,
        before_suffix: usize,
    },
}

impl<'a> PreviewPiece<'a> {
    fn decode(raw: &'a [u8], budget: usize) -> Self {
        // Only plan around large clipped pieces. A small or fully visible
        // piece keeps the single standard conversion.
        if raw.len() < 128 * 1024 || budget > 64 * 1024 || raw.len() <= budget * 4 {
            return Self::Text(String::from_utf8_lossy(raw));
        }
        // Keep the vectorized ASCII case separate, but never validate a
        // long mixed/Unicode prefix twice before planning the lossy edges.
        if raw.is_ascii() {
            let text = std::str::from_utf8(raw).expect("ASCII is UTF-8");
            return Self::Text(Cow::Borrowed(text));
        }
        let tail_bytes = budget - budget / 2;
        let target = raw.len() - tail_bytes;
        // Continuations, overlong leads, and leads above U+10FFFF each
        // become one replacement when no byte can start a valid scalar.
        let always_invalid = |&byte: &u8| matches!(byte, 0x80..=0xc1 | 0xf5..=0xff);
        if raw.iter().all(always_invalid) {
            return Self::ClippedLossy {
                raw,
                decoded_bytes: raw.len() * 3,
                suffix: target,
                before_suffix: target * 3,
            };
        }
        let mut chunks = raw.utf8_chunks();
        let mut chunk = chunks.next().expect("nonempty retained edge");
        if chunk.invalid().is_empty() {
            return Self::Text(Cow::Borrowed(chunk.valid()));
        }

        // A replacement is three bytes and consumes at most three raw
        // bytes. A decoder boundary before the last tail_bytes raw bytes
        // therefore precedes the entire final tail in decoded positions.
        let mut raw_at = 0;
        let mut decoded_bytes = 0;
        let (suffix, before_suffix) = loop {
            let valid = chunk.valid();
            let invalid = chunk.invalid();
            let next = raw_at + valid.len() + invalid.len();
            let decoded = valid.len() + 3 * usize::from(!invalid.is_empty());
            if target <= next {
                let boundary = valid.floor_char_boundary((target - raw_at).min(valid.len()));
                let result = (raw_at + boundary, decoded_bytes + boundary);
                decoded_bytes += decoded;
                break result;
            }
            raw_at = next;
            decoded_bytes += decoded;
            chunk = chunks
                .next()
                .expect("decoder covered the retained raw edge");
        };
        decoded_bytes += chunks
            .map(|chunk| chunk.valid().len() + 3 * usize::from(!chunk.invalid().is_empty()))
            .sum::<usize>();
        Self::ClippedLossy {
            raw,
            decoded_bytes,
            suffix,
            before_suffix,
        }
    }

    fn len(&self) -> usize {
        match self {
            Self::Text(text) => text.len(),
            Self::ClippedLossy { decoded_bytes, .. } => *decoded_bytes,
        }
    }

    fn prefix(&self, budget: usize) -> Cow<'_, str> {
        match self {
            Self::Text(text) => Cow::Borrowed(text),
            // Up to three additional raw bytes suffice to finish any
            // scalar starting before the decoded head boundary.
            Self::ClippedLossy { raw, .. } => {
                String::from_utf8_lossy(&raw[..raw.len().min(budget.saturating_add(3))])
            }
        }
    }

    fn suffix(&self, start: usize) -> (usize, Cow<'_, str>) {
        match self {
            Self::Text(text) => (0, Cow::Borrowed(text)),
            Self::ClippedLossy {
                raw,
                suffix,
                before_suffix,
                ..
            } if start >= *before_suffix => {
                (*before_suffix, String::from_utf8_lossy(&raw[*suffix..]))
            }
            Self::ClippedLossy { raw, .. } => (0, String::from_utf8_lossy(raw)),
        }
    }
}

/// Render only the visible head and tail of the logical lossy UTF-8 stream.
fn append_preview(out: &mut String, bytes: &[u8], dropped_bytes: usize, max_bytes: usize) -> bool {
    let gap;
    let pieces = if dropped_bytes == 0 {
        [
            PreviewPiece::decode(bytes, max_bytes),
            PreviewPiece::Text(Cow::Borrowed("")),
            PreviewPiece::Text(Cow::Borrowed("")),
        ]
    } else {
        let (head, tail) = bytes.split_at(SESSION_BUFFER_LIMIT / 2);
        gap = format!(
            "\n{}\n",
            omitted_marker(dropped_bytes, bytes.len().saturating_add(dropped_bytes))
        );
        // Decode each retained edge independently, as they were separated by
        // raw dropped bytes. One incomplete scalar cannot consume another edge.
        [
            PreviewPiece::decode(head, max_bytes),
            PreviewPiece::Text(Cow::Borrowed(&gap)),
            PreviewPiece::decode(tail, max_bytes),
        ]
    };

    let len: usize = pieces.iter().map(PreviewPiece::len).sum();
    if len <= max_bytes {
        out.reserve(len);
        for part in pieces {
            out.push_str(&part.prefix(part.len()));
        }
        return false;
    }

    let head = max_bytes / 2;
    let tail = len - (max_bytes - head);
    // Reserve for the ASCII omission line up front so the last push cannot
    // double the allocation for an almost full preview.
    out.reserve(max_bytes + 64);
    let start = out.len();
    let mut position = 0;
    let mut needs_marker = true;
    for part in pieces {
        let end = position + part.len();
        if position < head {
            let budget = (head - position).min(part.len());
            let text = part.prefix(budget);
            let boundary = text.floor_char_boundary(budget.min(text.len()));
            out.push_str(&text[..boundary]);
        }
        if end > tail {
            let start_in_piece = tail.saturating_sub(position);
            let (offset, text) = part.suffix(start_in_piece);
            let boundary = text.ceil_char_boundary(start_in_piece - offset);
            if needs_marker {
                append_omission(out, position + offset + boundary - (out.len() - start), len);
                needs_marker = false;
            }
            out.push_str(&text[boundary..]);
        }
        position = end;
    }
    if needs_marker {
        append_omission(out, len - (out.len() - start), len);
    }
    true
}

fn append_omission(out: &mut String, omitted: usize, len: usize) {
    out.push('\n');
    out.push_str(&omitted_marker(omitted, len));
    out.push('\n');
}

#[cfg(test)]
mod tests;
