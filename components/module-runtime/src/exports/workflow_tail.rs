//! Keep the SDK's full checkpoint contract inside the worker. Only the
//! negotiated process boundary can elide an unchanged invocation prefix.
use super::history_runs;
use proteus_contracts::{
    contracts::{
        ContextPreparationInput, ContextPreparationResult, ToolSelectionRequest,
        ToolSelectionSnapshot, WorkflowCheckpointAck, WorkflowHistoryCheckpoint,
        WorkflowModelStreamCursor, WorkflowModelStreamItem,
    },
    domain::{AgentTask, ContextBundle, Event, ToolCall, ToolResult, ToolSpec},
    model_standard::{CanonicalMessage, CanonicalModelRequest, CanonicalModelResponse},
    process_module::{ModuleInvocation, ProcessModuleResult, WorkflowModuleHost},
};
use proteus_module_sdk::hosts::{WorkflowCheckpointStream, WorkflowHostBridge};
use std::path::Path;

pub(super) use proteus_contracts::standard_process_authority::{
    WORKFLOW_CHECKPOINT_APPEND as APPEND, WORKFLOW_CHECKPOINT_TAIL as FEATURE,
};

// The short receipt also requires the stock wrapper that restores the
// opening history. Never advertise append on its own to a partial peer.
pub(super) fn append(features: &[String]) -> bool {
    features.iter().any(|f| f == FEATURE) && features.iter().any(|f| f == APPEND)
}

pub(super) struct TailHost {
    pub bridge: WorkflowHostBridge,
    pub initial: Vec<CanonicalMessage>,
    pub packed_initial: Option<Vec<CanonicalMessage>>,
    pub stream: Option<WorkflowCheckpointStream>,
}

fn expand(ack: &mut WorkflowCheckpointAck, initial: &[CanonicalMessage]) {
    if ack.revision.is_some()
        && ack.messages.is_empty()
        && ack.history.history_replacement.is_none()
    {
        ack.messages
            .reserve_exact(initial.len() + ack.history.new_messages.len());
        ack.messages.extend_from_slice(initial);
        ack.messages.extend_from_slice(&ack.history.new_messages);
    }
}

macro_rules! forward {
    ($($name:ident($($arg:ident:$ty:ty),*) -> $out:ty;)+) => {
        $(fn $name(&self,$($arg:$ty),*)->ProcessModuleResult<$out>{self.bridge.$name($($arg),*)})+
    };
}

impl TailHost {
    // The workflow keeps ordinary one-row references for estimates, repairs
    // and compaction validation. Only the copy crossing the pipe is packed.
    fn pack(
        &self,
        rows: &[CanonicalMessage],
    ) -> Option<(&[CanonicalMessage], Vec<CanonicalMessage>)> {
        let opening = self.packed_initial.as_deref()?;
        let short = history_runs::packed(rows)?;
        // Even a single edited interior reference must reach Core verbatim
        // for rejection. IDs alone are not sufficient.
        let refs = |m: &&CanonicalMessage| m.metadata.is_history_ref();
        rows.iter()
            .filter(refs)
            .eq(self.initial.iter().filter(refs))
            .then_some((opening, short))
    }
}

macro_rules! sample {
    ($name:ident -> $out:ty) => {
        fn $name(&self, request: &CanonicalModelRequest) -> ProcessModuleResult<$out> {
            let mut compact;
            let (opening, request) = if let Some((opening, rows)) = self.pack(&request.messages) {
                compact = request.with_message_slice(&[]);
                compact.messages = rows;
                // Keep checkpoint reuse for visible messages too. The SDK
                // verifies the exact packed opening and the accepted suffix.
                (opening, &compact)
            } else {
                (self.initial.as_slice(), request)
            };
            match &self.stream {
                Some(stream) => stream.$name(&self.bridge, opening, request),
                None => self.bridge.$name(request),
            }
        }
    };
}

impl WorkflowModuleHost for TailHost {
    fn invocation(&self) -> Option<&dyn ModuleInvocation> {
        self.bridge.invocation()
    }
    fn checkpoint_history(
        &self,
        checkpoint: &WorkflowHistoryCheckpoint,
    ) -> ProcessModuleResult<WorkflowCheckpointAck> {
        let mut ack = match &self.stream {
            Some(stream) => stream.checkpoint(&self.bridge, checkpoint)?,
            None => self.bridge.checkpoint_history(checkpoint)?,
        };
        expand(&mut ack, &self.initial);
        Ok(ack)
    }
    sample!(start_model_stream -> WorkflowModelStreamCursor);
    sample!(complete_model -> CanonicalModelResponse);

    fn prepare_context(
        &self,
        input: &ContextPreparationInput,
    ) -> ProcessModuleResult<ContextPreparationResult> {
        let call =
            |opening: &[CanonicalMessage], input: &ContextPreparationInput| match &self.stream {
                Some(stream) => stream.prepare_context(&self.bridge, opening, input),
                None => self.bridge.prepare_context(input),
            };
        let Some((opening, rows)) = self.pack(&input.messages) else {
            return call(&self.initial, input);
        };
        let mut compact = ContextPreparationInput::new(rows, input.request.clone())
            .with_token_estimate(input.token_estimate)
            .with_window_tokens(input.window_tokens);
        compact.reason.clone_from(&input.reason);
        let mut result = call(opening, &compact)?;
        if !result.output.changed {
            if result.output.messages != compact.messages {
                return Err(proteus_contracts::process_module::ProcessModuleError::new(
                    "unchanged preparation edited a history run",
                ));
            }
            result.output.messages.clone_from(&input.messages);
        }
        Ok(result)
    }
    forward! {
        is_cancelled()->bool;
        queued_user_messages()->u32;
        build_context(task:&AgentTask)->ContextBundle;
        next_model_stream(cursor:&WorkflowModelStreamCursor)->WorkflowModelStreamItem;
        visible_tools(cwd:&Path)->Vec<ToolSpec>;
        select_tools(request:&ToolSelectionRequest)->ToolSelectionSnapshot;
        execute_tool(task:&AgentTask,call:&ToolCall)->ToolResult;
        emit_event(event:&Event)->();
        execute_tools(task:&AgentTask,calls:&[ToolCall])->Vec<ToolResult>;
    }
}

#[cfg(test)]
#[test]
fn only_a_compact_canonical_ack_expands() {
    use proteus_contracts::{contracts::WorkflowHistoryUpdate, model_standard::MessageRole};
    let user = CanonicalMessage::text(MessageRole::User, "question");
    let reply = CanonicalMessage::text(MessageRole::Assistant, "reply");
    let mut ack = WorkflowCheckpointAck {
        history: WorkflowHistoryUpdate::new(vec![reply.clone()]),
        messages: vec![],
        revision: None,
    };
    let prefix = std::slice::from_ref(&user);
    expand(&mut ack, prefix);
    assert!(ack.messages.is_empty());
    ack.revision = Some(1);
    expand(&mut ack, prefix);
    assert_eq!(ack.messages, [user.clone(), reply]);
    let tool = CanonicalMessage::text(MessageRole::Tool, "extra");
    ack.messages.push(tool.clone());
    expand(&mut ack, prefix);
    assert_eq!(ack.messages.last(), Some(&tool));
}
