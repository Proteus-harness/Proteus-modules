//! Stateless, one-page-at-a-time Resume. Only the first reply carries the
//! resume facts. Continuations use the ordinary Conversation messages slot so
//! history_chunks can still fragment an exceptional single row.
use anyhow::{Context, Result, bail, ensure};
use proteus_contracts::{
    contracts::{
        SESSION_STORAGE_MAX_PAGE_RECORDS, SESSION_STORAGE_MAX_RECORD_BYTES,
        SESSION_STORAGE_PAGE_BYTE_BUDGET, SessionStorageRequest as Request,
        SessionStorageResponse as Response, StorageConversation, StorageRevision,
        StorageWriterLease,
    },
    model_standard::CanonicalMessage,
};
use serde::Deserialize;
use serde_json::{Value, json};
use session_storage::StorageService;
use std::io::{self, Write};

// v1 bounds, matching the history transport's aggregate byte and row limits.
const MAX_BYTES: usize = 512 * 1024 * 1024;
const MAX_ROWS: usize = 262_144;

// Measure compact wire JSON without an encoded copy or a digest per message.
fn json_bytes(value: &Value, limit: usize) -> Result<usize> {
    struct Remaining(usize);
    impl Write for Remaining {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0 = self
                .0
                .checked_sub(buf.len())
                .ok_or_else(|| io::Error::other("resume byte limit"))?;
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut remaining = Remaining(limit);
    serde_json::to_writer(&mut remaining, value)?;
    Ok(limit - remaining.0)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Cursor {
    offset: usize,
    revision: Option<StorageRevision>,
    remaining_bytes: usize,
    #[cfg(unix)]
    prefix: Option<proteus_contracts::contracts::session_storage::resume_prefix::PrefixReceipt>,
}

pub(super) fn read(
    service: &StorageService,
    request: Request,
    cursor: Cursor,
    cancelled: &dyn Fn() -> bool,
) -> Result<Value> {
    let Request::Resume { lease } = &request else {
        bail!("resume page for another operation");
    };
    request.validate()?;
    ensure!(!cancelled(), "storage read canceled");
    ensure!(
        (1..=MAX_BYTES).contains(&cursor.remaining_bytes)
            && cursor.offset < MAX_ROWS
            && (cursor.offset == 0) == cursor.revision.is_none(),
        "invalid resume page cursor"
    );
    match cursor.revision {
        None => {
            service.with_cancellable_writer_history_reply(&request, cancelled, |response, rows| {
                cursor.encode(lease, response, rows, cancelled)
            })
        }
        Some(revision) => service.with_pinned_resume_history(lease, revision, cancelled, |rows| {
            let response = Response::Conversation {
                conversation: StorageConversation {
                    messages: vec![],
                    revision,
                    model_context: vec![],
                },
            };
            cursor.encode(lease, response, rows, cancelled)
        }),
    }
}

impl Cursor {
    fn encode(
        &self,
        lease: &StorageWriterLease,
        response: Response,
        rows: &[CanonicalMessage],
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Value> {
        ensure!(!cancelled(), "storage read canceled");
        ensure!(
            rows.len() <= MAX_ROWS && (self.offset == 0 || self.offset < rows.len()),
            "resume page outside writer history"
        );
        let path = match &response {
            Response::Resumed { .. } => "/state/conversation/messages",
            Response::Conversation { .. } => "/conversation/messages",
            _ => bail!("unexpected resume page response"),
        };
        let mut reply = serde_json::to_value(response)?;
        reply["resume_page"] = json!({
            "lease": lease, "offset": self.offset, "total": rows.len(), "done": false,
        });
        let mut start = self.offset;
        let mut budget = self.remaining_bytes;
        // A request alone cannot authorize skipping rows. Compare the receipt
        // to the very same immutable pin used to encode the tail below.
        #[cfg(unix)]
        if let Some(prefix) = self.prefix {
            ensure!(self.offset == 0, "prefix on a resume continuation");
            if prefix.bytes < budget && prefix.matches(rows)? {
                start = prefix.rows;
                budget -= prefix.bytes;
                reply["resume_page"]["prefix"] = json!(prefix);
            }
        }
        // Charge the complete compact reply, not the unescaped text length.
        // Count each wire row once, without reserializing the growing array.
        let mut bytes = json_bytes(&reply, SESSION_STORAGE_PAGE_BYTE_BUDGET)
            .context("resume facts exceed page budget")?;
        let messages = reply
            .pointer_mut(path)
            .and_then(Value::as_array_mut)
            .context("missing resume messages slot")?;
        ensure!(messages.is_empty(), "resume page already contains history");
        for row in rows[start..]
            .iter()
            .take(SESSION_STORAGE_MAX_PAGE_RECORDS as usize)
        {
            ensure!(!cancelled(), "storage read canceled");
            // A stored text/tool body is a lower bound even before escaping.
            // Avoid faulting the next large row just to reject it as lookahead.
            if let Some(size) = row.parts.stored_plain_body_bytes() {
                if !messages.is_empty() && size > SESSION_STORAGE_PAGE_BYTE_BUDGET - bytes {
                    break;
                }
                ensure!(
                    size <= SESSION_STORAGE_MAX_RECORD_BYTES.min(budget),
                    "resume message exceeds byte budget"
                );
            }
            let value = serde_json::to_value(row)?;
            let size = json_bytes(&value, SESSION_STORAGE_MAX_RECORD_BYTES)
                .context("resume message exceeds single-row budget")?;
            let next = bytes + usize::from(!messages.is_empty()) + size;
            // `true` is one byte shorter than the placeholder `false`.
            let actual = next - usize::from(start + messages.len() + 1 == rows.len());
            if !messages.is_empty() && actual > SESSION_STORAGE_PAGE_BYTE_BUDGET {
                break;
            }
            ensure!(
                actual <= SESSION_STORAGE_MAX_RECORD_BYTES,
                "resume message exceeds single-row budget"
            );
            ensure!(actual <= budget, "resume exceeded total byte budget");
            messages.push(value);
            bytes = next;
            if actual >= SESSION_STORAGE_PAGE_BYTE_BUDGET {
                break;
            }
        }
        let done = start + messages.len() == rows.len();
        ensure!(
            bytes - usize::from(done) <= budget,
            "resume exceeded total byte budget"
        );
        reply["resume_page"]["done"] = Value::Bool(done);
        ensure!(!cancelled(), "storage read canceled");
        Ok(reply)
    }
}
