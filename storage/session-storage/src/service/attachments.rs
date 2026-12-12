//! One set of typed attachment locations for verification, owner transfer and
//! retention. Opaque metadata is never interpreted as a path or a message.
use anyhow::Result;
use proteus_contracts::{
    contracts::{AttachmentRoot as Root, HookEvent, HookResponse, HookStepOutcome},
    model_standard::CanonicalMessage,
    storage::journal::{JournalEntry, ModelResponseOutcome},
};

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
