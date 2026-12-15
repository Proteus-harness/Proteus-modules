//! One set of typed attachment locations for verification, owner transfer and
//! retention. Opaque metadata is never interpreted as a path or a message.
use anyhow::{Result, ensure};
use proteus_contracts::contracts::SESSION_STORAGE_MAX_BLOB_BYTES;
#[cfg(all(unix, feature = "private-conversation"))]
use proteus_contracts::contracts::StorageBlobRef;
use proteus_contracts::{
    contracts::{AttachmentRoot as Root, HookEvent, HookResponse, HookStepOutcome},
    model_standard::CanonicalMessage,
    storage::journal::{JournalEntry, ModelResponseOutcome},
};
use std::path::{Path, PathBuf};

// Generate shared and exclusive borrows from the same exhaustive traversal.
// A journal replay cannot expose mutable references into deduplicated blocks,
// while owner transfer must rebind every occurrence without copying the record.
macro_rules! entry_messages {
    ($function:ident, $single:ident $(, $access:tt)?) => {
        pub(super) fn $function(
            entry: &$($access)? JournalEntry,
            mut visit: impl FnMut(Root, &$($access)? [CanonicalMessage]) -> Result<()>,
        ) -> Result<()> {
            match entry {
                JournalEntry::HistoryMutated(delta) => visit(Root::HistoryRecord, &$($access)? delta.messages),
                JournalEntry::ModelRequestRecorded(call) => visit(Root::ModelRequest, &$($access)? call.request.messages),
                JournalEntry::ModelMessageRecorded(item) => visit(Root::ModelMessage, std::slice::$single(&$($access)? item.message)),
                JournalEntry::ModelResponseRecorded(call) => visit(Root::ModelResponse, match &$($access)? call.outcome {
                    ModelResponseOutcome::Response { response } => &$($access)? response.messages,
                    ModelResponseOutcome::Error { failure } => &$($access)? failure.completed_messages,
                }),
                JournalEntry::HookInvoked(trace) => {
                    if let Some(snapshot) = &$($access)? trace.input.conversation {
                        visit(Root::HookTrace, &$($access)? snapshot.messages)?;
                    }
                    let mut event = |event: &$($access)? HookEvent| -> Result<()> {
                        match event {
                            HookEvent::TurnStarted { history, .. } |
                            HookEvent::BeforeStop { history, .. } => visit(Root::HookTrace, history),
                            HookEvent::BeforeModel { request, .. } => visit(Root::HookTrace, &$($access)? request.messages),
                            HookEvent::BeforeContext { input, output, .. } => {
                                if let Some(request) = &$($access)? input.request {
                                    visit(Root::HookTrace, &$($access)? request.messages)?;
                                }
                                visit(Root::HookTrace, &$($access)? input.messages)?;
                                visit(Root::HookTrace, &$($access)? output.messages)
                            }
                            HookEvent::BeforeToolSelection { .. } | HookEvent::BeforeTool { .. }
                            | HookEvent::AfterTool { .. } | HookEvent::TurnSettled { .. } => Ok(()),
                        }
                    };
                    event(&$($access)? trace.input.event)?;
                    if let Some(output) = &$($access)? trace.output {
                        event(output)?;
                    }
                    for step in &$($access)? trace.steps {
                        match &$($access)? step.outcome {
                            HookStepOutcome::Failed { model_failure: Some(failure), .. } => {
                                visit(Root::HookTrace, &$($access)? failure.completed_messages)?;
                            }
                            HookStepOutcome::Failed { model_failure: None, .. } => {}
                            HookStepOutcome::Accepted { response } => match response {
                                HookResponse::ModelContext { messages, .. } => visit(Root::HookTrace, messages)?,
                                HookResponse::ContextPreparation { output } => visit(Root::HookTrace, &$($access)? output.messages)?,
                                HookResponse::Continue | HookResponse::ToolSelection { .. }
                                | HookResponse::ContextPreparationDiagnostics { .. }
                                | HookResponse::ModelInstructions { .. } | HookResponse::ToolArguments { .. }
                                | HookResponse::ContinueTurn { .. } | HookResponse::BlockTool { .. }
                                | HookResponse::ToolOutput { .. } => {}
                            }
                        }
                    }
                    Ok(())
                }
                JournalEntry::TurnOpened(_) | JournalEntry::ContextRequestRecorded(_)
                | JournalEntry::ContextResponseRecorded(_) | JournalEntry::ToolCallRecorded(_)
                | JournalEntry::ToolResultRecorded(_) | JournalEntry::ToolEffectRecorded(_)
                | JournalEntry::SubagentSessionBoundRecorded(_) | JournalEntry::TurnSettled(_) => Ok(()),
            }
        }
    };
}

entry_messages!(visit_messages, from_ref);
#[cfg(all(unix, feature = "private-conversation"))]
entry_messages!(visit_messages_mut, from_mut, mut);

// Image IDs are lowercase, unlike historical mixed-case journal blob names.
pub(super) fn valid_image_id(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

pub(super) fn object_path(dir: &Path, sha256: &str, bytes: u64) -> Result<PathBuf> {
    ensure!(valid_image_id(sha256), "invalid blob hash");
    ensure!(
        bytes <= SESSION_STORAGE_MAX_BLOB_BYTES,
        "blob exceeds maximum"
    );
    const IMAGES: &str = "images";
    let mut path = PathBuf::with_capacity(dir.as_os_str().len() + IMAGES.len() + sha256.len() + 2);
    path.as_mut_os_string().push(dir.as_os_str());
    path.push(IMAGES);
    path.push(sha256);
    Ok(path)
}

/// The storage path is local to the current owner. Rebind typed image parts
/// before validating a sequence: the same part ID may occur again in a model
/// request, a response, or a full checkpoint. Opaque payloads are untouched.
#[cfg(all(unix, feature = "private-conversation"))]
pub(super) fn bind_image_paths(root: &Path, entry: &mut JournalEntry) -> Result<()> {
    visit_image_paths(entry, |id, path| {
        *path = object_path(root, id, 0)?;
        Ok(())
    })
}

// A lost acknowledgement can be reconciled after another offline handback.
// Only the prior managed path for this exact object is equivalent.
#[cfg(all(unix, feature = "private-conversation"))]
pub(super) fn legacy_retry_paths(dir: &Path, entry: &mut JournalEntry) -> Result<()> {
    visit_image_paths(entry, |id, path| {
        if *path == object_path(&super::prepared::managed_root(dir), id, 0)? {
            *path = object_path(dir, id, 0)?;
        }
        Ok(())
    })
}

// Validation uses the same typed locations as rebinding, without changing the entry.
#[cfg(all(unix, feature = "private-conversation"))]
pub(super) fn check_images(images: &[StorageBlobRef], entry: &mut JournalEntry) -> Result<()> {
    visit_image_paths(entry, |id, _| {
        ensure!(
            images
                .binary_search_by(|blob| blob.sha256.as_str().cmp(id))
                .is_ok(),
            "legacy attachment is missing from its session object store"
        );
        Ok(())
    })
}

#[cfg(all(unix, feature = "private-conversation"))]
fn visit_image_paths(
    entry: &mut JournalEntry,
    mut visit: impl FnMut(&str, &mut PathBuf) -> Result<()>,
) -> Result<()> {
    use proteus_contracts::model_standard::ContentPart;
    visit_messages_mut(entry, |_, messages| {
        for part in messages.iter_mut().flat_map(|message| &mut message.parts) {
            if let ContentPart::Image { image } = &mut part.payload {
                visit(&image.id, &mut image.path)?;
            }
        }
        Ok(())
    })
}
