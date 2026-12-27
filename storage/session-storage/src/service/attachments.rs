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
                                HookResponse::Continue | HookResponse::RequireHistory | HookResponse::ToolSelection { .. }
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
                | JournalEntry::ModelRequestSummaryRecorded(_)
                | JournalEntry::ContextResponseRecorded(_) | JournalEntry::ToolCallRecorded(_)
                | JournalEntry::ToolResultRecorded(_) | JournalEntry::ToolEffectRecorded(_)
                | JournalEntry::SubagentSessionBoundRecorded(_) | JournalEntry::TurnSettled(_) => Ok(()),
            }
        }
    };
}

entry_messages!(visit_messages, from_ref);
entry_messages!(visit_messages_mut, from_mut, mut);

pub(super) fn object_path(dir: &Path, sha256: &str, bytes: u64) -> Result<PathBuf> {
    ensure!(crate::io::is_lower_sha256(sha256), "invalid blob hash");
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
pub(super) fn bind_image_paths(root: &Path, entry: &mut JournalEntry) -> Result<bool> {
    rewrite_image_paths(entry, |id, path| {
        let bound = object_path(root, id, 0)?;
        Ok((path.as_os_str() != bound.as_os_str()).then_some(bound))
    })
}

// A lost acknowledgement can be reconciled after another offline handback.
// Only the prior managed path for this exact object is equivalent.
#[cfg(all(unix, feature = "private-conversation"))]
pub(super) fn legacy_retry_paths(dir: &Path, entry: &mut JournalEntry) -> Result<()> {
    rewrite_image_paths(entry, |id, path| {
        if path == object_path(&super::prepared::managed_root(dir), id, 0)? {
            Ok(Some(object_path(dir, id, 0)?))
        } else {
            Ok(None)
        }
    })?;
    Ok(())
}

// Verify the same typed locations without detaching any copy-on-write row.
#[cfg(all(unix, feature = "private-conversation"))]
pub(super) fn check_images(images: &[StorageBlobRef], entry: &JournalEntry) -> Result<()> {
    use proteus_contracts::model_standard::ContentPart;
    visit_messages(entry, |_, messages| {
        for message in messages {
            if message.parts.stored_plain_body_bytes().is_some() {
                continue;
            }
            message.parts.with_parts(|parts| -> Result<()> {
                for part in parts {
                    if let ContentPart::Image { image } = &part.payload {
                        ensure!(
                            images
                                .binary_search_by(|blob| blob.sha256.cmp(&image.id))
                                .is_ok(),
                            "legacy attachment is missing from its session object store"
                        );
                    }
                }
                Ok(())
            })?;
        }
        Ok(())
    })
}

#[cfg(all(unix, feature = "private-conversation"))]
fn rewrite_image_paths(
    entry: &mut JournalEntry,
    mut replacement: impl FnMut(&str, &Path) -> Result<Option<PathBuf>>,
) -> Result<bool> {
    use proteus_contracts::model_standard::ContentPart;
    let mut changed = false;
    visit_messages_mut(entry, |_, messages| {
        for message in messages {
            // Stored singleton text and plain tool results never carry image parts.
            if message.parts.stored_plain_body_bytes().is_some() {
                continue;
            }
            // A non-plain cold page has no image index. Keep its tiny descriptor
            // while decoding exactly once, then restore it unless a path changed.
            let cold = message.parts.is_cold().then(|| message.parts.clone());
            let (index, mut first_path) = if cold.is_some() {
                (0, None)
            } else {
                let first = message.parts.with_parts(|parts| -> Result<_> {
                    for (i, part) in parts.iter().enumerate() {
                        if let ContentPart::Image { image } = &part.payload
                            && let Some(path) = replacement(&image.id, &image.path)?
                        {
                            return Ok(Some((i, path)));
                        }
                    }
                    Ok(None)
                })?;
                let Some((index, path)) = first else { continue };
                (index, Some(path))
            };
            // Resident shared rows detach only on the first real edit. Do not
            // build a row-sized edits list or revisit the unchanged prefix.
            let mut row_changed = false;
            let scanned = message.parts[index..]
                .iter_mut()
                .try_for_each(|part| -> Result<()> {
                    if let ContentPart::Image { image } = &mut part.payload {
                        let next = match first_path.take() {
                            Some(path) => Some(path),
                            None => replacement(&image.id, &image.path)?,
                        };
                        if let Some(path) = next {
                            image.path = path;
                            row_changed = true;
                        }
                    }
                    Ok(())
                });
            if !row_changed && let Some(cold) = cold {
                message.parts = cold;
            }
            changed |= row_changed;
            scanned?;
        }
        Ok(())
    })?;
    Ok(changed)
}

#[cfg(all(test, unix, feature = "private-conversation"))]
#[test]
fn binding_paths_keeps_unchanged_pages_and_rewrites_all_changed_images() {
    use proteus_contracts::{
        domain::ImageRef,
        model_standard::{ContentPart, HistoryPages, MessageRole},
        storage::journal::{HistoryMutated, HistoryMutationKind},
    };

    let dir = Path::new("/fixture");
    let root = super::prepared::managed_root(dir);
    let id = "b".repeat(64);
    let bound = object_path(&root, &id, 0).unwrap();
    let img = |path: &Path| ContentPart::Image {
        image: ImageRef {
            id: id.clone(),
            path: path.to_owned(),
            name: "fixture.png".into(),
            mime_type: "image/png".into(),
        },
    };
    let text = CanonicalMessage::text(MessageRole::Assistant, "x".repeat(256 * 1024));
    let mut cold = [CanonicalMessage::text(
        MessageRole::User,
        "x".repeat(2 * 1024 * 1024 + 1),
    )];
    assert!(HistoryPages::default().evict(&mut cold).unwrap() > 0);
    let already = CanonicalMessage::new(MessageRole::User, vec![img(&bound)]);
    let previous = Path::new("/other/fixture");
    let mixed = CanonicalMessage::new(
        MessageRole::User,
        vec![img(&bound), img(previous), img(&bound), img(previous)],
    );
    let large_text = || ContentPart::Text {
        text: "m".repeat(2 * 1024 * 1024 + 1),
    };
    let mut cold_images = [
        CanonicalMessage::new(MessageRole::User, vec![large_text(), img(&bound)]),
        CanonicalMessage::new(MessageRole::User, vec![large_text(), img(previous)]),
    ];
    HistoryPages::default().evict(&mut cold_images).unwrap();
    assert!(cold_images.iter().all(|row| row.parts.is_cold()));
    let mut entry = JournalEntry::HistoryMutated(HistoryMutated {
        previous_revision: 0,
        new_revision: 1,
        mutation: HistoryMutationKind::Append,
        messages: vec![
            text.clone(),
            cold[0].clone(),
            already.clone(),
            mixed.clone(),
            cold_images[0].clone(),
            cold_images[1].clone(),
        ],
        compaction: None,
        tool_results: vec![],
    });
    assert!(bind_image_paths(&root, &mut entry).unwrap());
    assert!(!bind_image_paths(&root, &mut entry).unwrap());
    let JournalEntry::HistoryMutated(delta) = &entry else {
        unreachable!()
    };
    assert_eq!(delta.messages[0].parts.as_ptr(), text.parts.as_ptr());
    assert!(delta.messages[1].parts.is_cold());
    assert_eq!(delta.messages[2].parts.as_ptr(), already.parts.as_ptr());
    let all_at = |row: &CanonicalMessage, path: &Path| {
        row.parts
            .iter()
            .all(|part| matches!(&part.payload, ContentPart::Image { image } if image.path == path))
    };
    assert!(all_at(&delta.messages[3], &bound));
    assert!(!all_at(&mixed, &bound));
    assert!(delta.messages[4].parts.is_cold());
    assert!(matches!(
        &delta.messages[5].parts[1].payload,
        ContentPart::Image { image } if image.path == bound
    ));
    assert!(cold_images.iter().all(|row| row.parts.is_cold()));
    legacy_retry_paths(dir, &mut entry).unwrap();
    let JournalEntry::HistoryMutated(delta) = &entry else {
        unreachable!()
    };
    assert!(all_at(
        &delta.messages[3],
        &object_path(dir, &id, 0).unwrap()
    ));
    assert_eq!(delta.messages[0].parts.as_ptr(), text.parts.as_ptr());
    assert!(delta.messages[1].parts.is_cold());
}
