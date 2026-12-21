//! Keep the SDK's full checkpoint contract inside the worker. Only the
//! negotiated process boundary can elide an unchanged invocation prefix.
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

macro_rules! reusable {
    ($($name:ident($arg:ident:$ty:ty) -> $out:ty;)+) => {
        $(fn $name(&self,$arg:$ty)->ProcessModuleResult<$out>{
            match &self.stream {
                Some(stream) => stream.$name(&self.bridge, &self.initial, $arg),
                None => self.bridge.$name($arg),
            }
        })+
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
    reusable! {
        start_model_stream(request:&CanonicalModelRequest)->WorkflowModelStreamCursor;
        complete_model(request:&CanonicalModelRequest)->CanonicalModelResponse;
        prepare_context(input:&ContextPreparationInput)->ContextPreparationResult;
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
