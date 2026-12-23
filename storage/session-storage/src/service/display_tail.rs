//! A bounded, display-only look at the end of a session journal.
use super::*;
use crate::backend::{FormatCheck, JSONL_JOURNAL_FILE};
use crate::{codec, io::compact_json_len};
use memchr::{memchr, memrchr, memrchr_iter};
use proteus_contracts::{
    contracts::session_storage::SESSION_STORAGE_MAX_DISPLAY_TAIL_RECORDS,
    storage::journal::JournalKind,
};
use std::fs::File;

const WINDOW_BYTES: u64 = 512 * 1024;
// Leave room for the response envelope, separators and process frame.
const RECORD_BYTES: usize = SESSION_STORAGE_PAGE_BYTE_BUDGET - 1024;

#[derive(Deserialize)]
struct RecordHeader {
    schema_version: u32,
    session_seq: u64,
    session_id: SessionId,
    kind: JournalKind,
    message_sequence_bytes: Option<u64>,
    payload: PayloadHeader,
}

#[derive(Deserialize)]
struct PayloadHeader {
    storage: PayloadStorage,
    bytes: Option<u64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum PayloadStorage {
    Inline,
    Blob,
}

struct Candidate<'a> {
    seq: u64,
    kind: JournalKind,
    payload_bytes: u64,
    line: &'a [u8],
}

impl StorageService {
    pub(super) fn read_display_tail(
        &self,
        session: SessionLocator,
        source: Option<StorageSnapshot>,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<SessionStorageResponse> {
        check_cancelled(cancelled)?;
        // Neither this read nor its final identity check needs the writer lock.
        let input = locator::decode(&session)?;
        let dir = &input.checked()?.path;
        let publish = |tail, observed: Option<&catalog::SourceStamp>| {
            check_cancelled(cancelled)?;
            input.checked()?;
            let (records, source_matches) = match observed {
                Some(stamps) if !catalog::source_matches(dir, self.kind, stamps)? => {
                    (Vec::new(), false)
                }
                _ => tail,
            };
            Ok(SessionStorageResponse::DisplayTail {
                records,
                source_matches,
            })
        };
        #[cfg(all(unix, feature = "private-conversation"))]
        if let Some(owner) = conversation::owner(dir)? {
            if let Some(candidate) = source.as_ref()
                && candidate.session == session
                && cache::SourceFiles::display_matches(dir, &owner, candidate).is_some()
            {
                return publish((vec![], true), None);
            }
            // WAL checkpointing changes file stamps even when the stored rows
            // are identical. A signed projection can still prove this exact tip.
            if let Some(candidate) = source.as_ref()
                && candidate.session == session
                // A stale page cannot be confirmed by deserializing the entire
                // working state. Let the suffix reader open that state once.
                && conversation::open_tail(&owner)?.head().session_seq
                    == candidate.revision.session_seq
                && {
                    let state = lock_for_read(&self.state, cancelled)?;
                    !state.writers.contains_key(&session)
                }
                && let Some(files) = cache::SourceFiles::observe(&owner)
                && let Some((mut snapshot, mut saved)) = conversation::load_checkpoint(&owner)
                && snapshot.revision() == candidate.revision
                && crate::backend::RecordSnapshot::fingerprint(&snapshot)
                    == candidate.content_sha256
                // Renew the hint only if the files stayed stable throughout verification.
                && files.verified(candidate, &owner).is_some()
            {
                saved.page_history(&mut snapshot);
                lock_for_read(&self.state, cancelled)?.admission = Some(saved);
                return publish((vec![], true), None);
            }
            let records = conversation_tail(&owner, session.session_id, cancelled)?;
            return publish((records, false), None);
        }
        if matches!(self.kind, BackendKind::Sqlite) {
            let tail = Sqlite::indexed_tail(dir, &session, source.as_ref(), cancelled)?;
            return publish(tail, None);
        }
        BackendKind::Jsonl.require_selected(dir, FormatCheck::Probe)?;
        let stamps = catalog::source_stamp(dir, self.kind)?;
        let source_matches = source.is_some_and(|source| {
            source.session == session
                && descriptor::open(self.kind, dir)
                    .ok()
                    .is_some_and(|descriptor| {
                        descriptor.session == session
                            && catalog::durable::matches_display_snapshot(
                                self.kind, dir, &source, &stamps, cancelled,
                            )
                    })
        });
        check_cancelled(cancelled)?;
        let records = if source_matches {
            Vec::new()
        } else {
            let mut window = Vec::new();
            let bytes = read_window(&dir.join(JSONL_JOURNAL_FILE), &mut window, cancelled)?;
            project_tail(dir, session.session_id, bytes, cancelled)?
        };
        publish((records, source_matches), Some(&stamps))
    }
}

/// Read only the live journal. The sealed donor needs a full verification
/// before use, and the old journal may already be offline.
#[cfg(all(unix, feature = "private-conversation"))]
fn conversation_tail(
    owner: &control::ConversationOwner,
    id: SessionId,
    cancelled: &dyn Fn() -> bool,
) -> Result<Vec<JournalRecord>> {
    ensure!(
        owner.launch.binding.session_id == id,
        "Conversation owner session mismatch"
    );
    let base = owner.source_revision.session_seq;
    let tail = conversation::open_tail(owner)?;
    let mut records: Vec<JournalRecord> = Vec::new();
    let mut remaining = WINDOW_BYTES as usize;
    let mut wire = RECORD_BYTES;
    let mut revision = tail.head().history_revision;
    for previous in (base..tail.head().session_seq)
        .rev()
        .take(SESSION_STORAGE_MAX_DISPLAY_TAIL_RECORDS)
    {
        check_cancelled(cancelled)?;
        let seq = previous + 1;
        let decode = |row: record_store::sqlite_conversation::CanonicalRecord<'_>| {
            ensure!(
                row.receipt.current.history_revision == revision,
                "Conversation preview revision mismatch"
            );
            let record =
                conversation::decode(&owner.root, id, seq, row.receipt.record_id, row.body)?;
            Ok((
                record,
                row.body.len(),
                row.receipt.previous.history_revision,
            ))
        };
        // An oversized request or hook can sit between settlement and the
        // last visible batch. Only a history change may exceed the window,
        // once, and that row still goes through the authenticated reader.
        let (mut record, bytes, previous_revision) =
            match tail.read_bounded(seq, remaining, decode)? {
                Some(row) => row,
                None if !tail.preview_changes_history(seq, revision)? => continue,
                None => tail.read(seq, decode)?,
            };
        revision = previous_revision;
        if bytes > remaining {
            let JournalEntry::HistoryMutated(change) = &record.entry else {
                break;
            };
            // The boundary row has already been read and verified. A single
            // message cannot be trimmed like a batch, but can still supply
            // the first history entry if it fits the separate reply budget.
            let first_message = change.messages.len() == 1
                && bytes <= wire
                && !records
                    .iter()
                    .any(|r| matches!(r.entry, JournalEntry::HistoryMutated(_)));
            if change.messages.len() <= 1 && !first_message {
                break;
            }
        }
        remaining = remaining.saturating_sub(bytes);
        if !record.entry.kind().is_display_record() {
            continue;
        }
        let size = if bytes > wire {
            trimmed_preview_size(&mut record, wire)?
        } else {
            compact_json_len(&record)?
        };
        let Some(left) = wire.checked_sub(size) else {
            break;
        };
        wire = left;
        let baseline = crate::display::tail_history_is_baseline(&record.entry).unwrap_or(false);
        records.push(record);
        if baseline || remaining == 0 {
            break;
        }
    }
    records.reverse();
    Ok(records)
}

#[cfg(all(test, unix, feature = "private-conversation"))]
thread_local! {
    static PREVIEW_BINDING_PROBES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

// Display only: keep whole messages. Return the final encoded size so the
// caller does not have to traverse the retained rows again to charge the frame.
#[cfg(all(unix, feature = "private-conversation"))]
fn trimmed_preview_size(record: &mut JournalRecord, budget: usize) -> Result<usize> {
    loop {
        let JournalEntry::HistoryMutated(change) = &mut record.entry else {
            break;
        };
        let count = change.messages.len();
        if count <= 1 || change.compaction.is_some() {
            break;
        }
        let keep = (count / 2).min(100);
        // A provisional result may keep 100 rows of a much larger mutation.
        // Move that suffix out instead of retaining the decoded row allocation.
        change.messages = change.messages.split_off(count - keep);
        // A tool-heavy checkpoint can have far more bindings than visible
        // rows. Share the same bounded suffix lookup rather than rescanning it.
        if keep >= 8 && change.tool_results.len() >= 8 {
            let visible: HashSet<_> = change.messages.iter().map(|message| message.id).collect();
            change.tool_results.retain(|binding| {
                #[cfg(test)]
                PREVIEW_BINDING_PROBES.update(|count| count + 1);
                visible.contains(&binding.message_id)
            });
        } else {
            change.tool_results.retain(|binding| {
                change.messages.iter().any(|m| {
                    #[cfg(test)]
                    PREVIEW_BINDING_PROBES.update(|count| count + 1);
                    m.id == binding.message_id
                })
            });
        }
        change.tool_results.shrink_to_fit();
        let size = compact_json_len(record)?;
        if size <= budget || keep == 1 {
            return Ok(size);
        }
    }
    compact_json_len(record)
}

fn check_cancelled(cancelled: &dyn Fn() -> bool) -> Result<()> {
    ensure!(!cancelled(), "display tail read canceled");
    Ok(())
}

fn read_window<'a>(
    path: &Path,
    data: &'a mut Vec<u8>,
    cancelled: &dyn Fn() -> bool,
) -> Result<&'a [u8]> {
    check_cancelled(cancelled)?;
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(&[]),
        Err(error) => return Err(error.into()),
    };
    let metadata = file.metadata()?;
    ensure!(metadata.is_file(), "journal is not a regular file");
    read_window_at_extent(&file, metadata.len(), data, cancelled)
}

fn read_window_at_extent<'a>(
    file: &File,
    end: u64,
    data: &'a mut Vec<u8>,
    cancelled: &dyn Fn() -> bool,
) -> Result<&'a [u8]> {
    let start = end.saturating_sub(WINDOW_BYTES);
    // Read one byte before the window to distinguish a complete first line
    // aligned to its boundary from a partial line crossing it.
    let offset = start.saturating_sub(1);
    data.resize((end - offset) as usize, 0);
    #[cfg(unix)]
    let read_chunk = |chunk: &mut [u8], position: u64| {
        use std::os::unix::fs::FileExt;
        file.read_exact_at(chunk, position)
    };
    #[cfg(not(unix))]
    let mut read_chunk = {
        use std::io::{Read, Seek, SeekFrom};
        let mut file = file;
        if offset != 0 {
            file.seek(SeekFrom::Start(offset))?;
        }
        move |chunk: &mut [u8], _: u64| file.read_exact(chunk)
    };
    // A stale preview can leave while a large window is being fetched.
    // Preserve the fixed extent, but check the token between physical reads.
    const READ_CHUNK_BYTES: usize = 128 * 1024;
    for (index, chunk) in data.chunks_mut(READ_CHUNK_BYTES).enumerate() {
        check_cancelled(cancelled)?;
        if let Err(error) = read_chunk(chunk, offset + (index * READ_CHUNK_BYTES) as u64) {
            // A writer can truncate the pinned window while repairing a torn append.
            if error.kind() == std::io::ErrorKind::UnexpectedEof && file.metadata()?.len() < end {
                return Ok(&[]);
            }
            return Err(error.into());
        }
    }
    check_cancelled(cancelled)?;
    let first = if offset == start {
        0
    } else if let Some(newline) = memchr(b'\n', data) {
        newline + 1
    } else {
        return Ok(&[]);
    };
    // A torn append outside the window is allowed to leave no useful rows.
    // Never scan an unbounded incomplete line for the previous commit.
    let Some(last) = memrchr(b'\n', data).filter(|&last| last >= first) else {
        return Ok(&[]);
    };
    // Keep the selected bytes in place; the caller only decodes this slice.
    Ok(&data[first..last])
}

fn project_tail(
    dir: &Path,
    session: SessionId,
    window: &[u8],
    cancelled: &dyn Fn() -> bool,
) -> Result<Vec<JournalRecord>> {
    if window.is_empty() {
        return Ok(Vec::new());
    }
    let mut history = Vec::new();
    let mut other = Vec::new();
    let mut next_seq = None;
    // Walk delimiters once, newest first. The final zero includes the first
    // line (including an empty one, so malformed leading lines still fail).
    let mut end = window.len();
    for start in memrchr_iter(b'\n', window).map(|i| i + 1).chain([0]) {
        let line = &window[start..end];
        end = start.saturating_sub(1);
        check_cancelled(cancelled)?;
        // Serde skips unknown payload fields without materializing them. Blob
        // payloads are opened only once the corresponding row is selected.
        let header: RecordHeader =
            serde_json::from_slice(line).context("invalid display tail record")?;
        ensure!(
            header.schema_version == JOURNAL_SCHEMA_VERSION && header.session_id == session,
            "display tail record belongs to a different session or schema"
        );
        ensure!(
            header.session_seq > 0 && next_seq.is_none_or(|next| header.session_seq == next),
            "display tail is not a contiguous journal suffix"
        );
        next_seq = Some(header.session_seq - 1);
        if header.kind.is_display_record() {
            let payload_bytes = match header.payload.storage {
                PayloadStorage::Inline => line.len() as u64,
                PayloadStorage::Blob => header
                    .payload
                    .bytes
                    .context("missing display tail blob size")?,
            };
            let payload_bytes = payload_bytes.max(header.message_sequence_bytes.unwrap_or(0));
            let selected = if header.kind == JournalKind::HistoryMutated {
                // Selection stops at its first unusable history row or the
                // record cap. Still check every discarded row's header above.
                if history.len() == SESSION_STORAGE_MAX_DISPLAY_TAIL_RECORDS {
                    continue;
                }
                &mut history
            } else {
                &mut other
            };
            selected.push(Candidate {
                seq: header.session_seq,
                kind: header.kind,
                payload_bytes,
                line,
            });
        }
    }

    let mut records = Vec::new();
    let mut remaining = RECORD_BYTES;
    let mut checkpoint = None;
    // Prioritize the latest full history, plus newer appends. A skipped history
    // mutation could be a reset, so do not backtrack through it to an older base.
    for candidate in history {
        check_cancelled(cancelled)?;
        let Some(record) = hydrate(dir, session, &candidate, &mut remaining)? else {
            checkpoint = Some(candidate.seq);
            break;
        };
        let baseline = crate::display::tail_history_is_baseline(&record.entry)
            .unwrap_or_else(|| unreachable!("candidate kind was history_mutated"));
        records.push(record);
        if baseline || records.len() == SESSION_STORAGE_MAX_DISPLAY_TAIL_RECORDS {
            checkpoint = Some(candidate.seq);
            break;
        }
    }
    for candidate in other {
        check_cancelled(cancelled)?;
        if records.len() == SESSION_STORAGE_MAX_DISPLAY_TAIL_RECORDS {
            break;
        }
        if checkpoint.is_some_and(|baseline| candidate.seq < baseline)
            && !matches!(
                candidate.kind,
                JournalKind::TurnOpened | JournalKind::TurnSettled
            )
        {
            continue;
        }
        if let Some(record) = hydrate(dir, session, &candidate, &mut remaining)? {
            records.push(record);
        }
    }
    records.sort_unstable_by_key(|record| record.session_seq);
    Ok(records)
}

fn hydrate(
    dir: &Path,
    session: SessionId,
    candidate: &Candidate<'_>,
    remaining: &mut usize,
) -> Result<Option<JournalRecord>> {
    if candidate.payload_bytes > *remaining as u64 {
        return Ok(None);
    }
    let (record, _) = codec::decode(dir, session, candidate.line, None)?;
    let bytes = compact_json_len(&record)?;
    let Some(left) = remaining.checked_sub(bytes) else {
        return Ok(None);
    };
    *remaining = left;
    Ok(Some(record))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repaired_torn_tail_retires_the_old_window_without_error() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let committed = b"committed row\n";
        let mut original = committed.to_vec();
        original.extend_from_slice(b"torn append");
        std::fs::write(file.path(), original).unwrap();
        let expected_end = file.as_file().metadata().unwrap().len();
        file.as_file().set_len(committed.len() as u64).unwrap();

        let mut output = Vec::new();
        assert!(
            read_window_at_extent(file.as_file(), expected_end, &mut output, &|| false)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            read_window(file.path(), &mut output, &|| false).unwrap(),
            b"committed row"
        );
    }

    #[test]
    fn canceled_window_does_not_finish_reading_a_large_tail() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let bytes = vec![b'v'; WINDOW_BYTES as usize];
        std::fs::write(file.path(), &bytes).unwrap();
        let polls = std::cell::Cell::new(0);
        let mut window = Vec::new();
        let error = read_window(file.path(), &mut window, &|| {
            polls.set(polls.get() + 1);
            polls.get() >= 3
        })
        .unwrap_err();
        assert_eq!(error.to_string(), "display tail read canceled");
        let extent = window.iter().take_while(|&&byte| byte == b'v').count();
        assert!(
            (1..bytes.len()).contains(&extent),
            "read {extent} bytes before cancel"
        );
        assert!(
            read_window(file.path(), &mut window, &|| false)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            window, bytes,
            "uncanceled retry reads the same pinned window"
        );
    }

    #[test]
    fn window_discards_only_partial_edges_and_never_searches_beyond_its_bound() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let mut window = Vec::new();
        let mut bytes = vec![b'x'; WINDOW_BYTES as usize];
        bytes.extend_from_slice(b"\nfirst\nsecond\ntorn");
        std::fs::write(file.path(), &bytes).unwrap();
        assert_eq!(
            read_window(file.path(), &mut window, &|| false).unwrap(),
            b"first\nsecond"
        );

        bytes.resize(bytes.len() + WINDOW_BYTES as usize, b'x');
        std::fs::write(file.path(), &bytes).unwrap();
        assert!(
            read_window(file.path(), &mut window, &|| false)
                .unwrap()
                .is_empty()
        );
    }
    #[cfg(all(unix, feature = "private-conversation"))]
    #[test]
    fn preview_trim_reuses_the_identity_lookup_for_each_retained_suffix() {
        use proteus_contracts::{
            contracts::WorkflowToolResultBinding,
            domain::{ToolCall, ToolResult, new_record_id, new_session_id},
            storage::journal::{HistoryMutated, HistoryMutationKind},
        };

        let (messages, mut bindings): (Vec<_>, Vec<_>) = (0..240)
            .map(|i| {
                let binding = WorkflowToolResultBinding::new(ToolCall::new(
                    format!("read-{i}"),
                    "read",
                    serde_json::json!({ "path": format!("source-{i}.txt") }),
                ));
                let message =
                    binding.message(ToolResult::ok(binding.call_id.clone(), "saved output"));
                (message, binding)
            })
            .unzip();
        // The stored binding order need not be the visible row order.
        bindings.reverse();
        let mut record = JournalRecord {
            schema_version: JOURNAL_SCHEMA_VERSION,
            record_id: new_record_id(),
            session_seq: 25,
            timestamp_ms: 123,
            session_id: new_session_id(),
            execution_id: None,
            thread_id: None,
            turn_id: None,
            entry: JournalEntry::HistoryMutated(HistoryMutated {
                previous_revision: 6,
                new_revision: 7,
                mutation: HistoryMutationKind::Checkpoint,
                messages,
                compaction: None,
                tool_results: bindings,
            }),
        };
        let mut expected = record.clone();
        let JournalEntry::HistoryMutated(change) = &mut expected.entry else {
            unreachable!();
        };
        change.messages.drain(..190);
        change.tool_results.truncate(50);
        let expected_bytes = serde_json::to_vec(&expected).unwrap();
        let budget = expected_bytes.len();
        PREVIEW_BINDING_PROBES.set(0);
        let size = trimmed_preview_size(&mut record, budget).unwrap();
        let probes = PREVIEW_BINDING_PROBES.get();
        assert_eq!(size, budget);
        assert_eq!(serde_json::to_vec(&record).unwrap(), expected_bytes);
        eprintln!("binding probes: {probes}; retained 50 rows under the same exact byte budget");
        assert_eq!(
            probes,
            240 + 100,
            "one membership lookup for each binding in either pass"
        );
    }
}
