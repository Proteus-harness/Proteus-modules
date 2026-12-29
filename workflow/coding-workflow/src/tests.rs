use super::*;
use std::{
    collections::VecDeque,
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

mod cache;
mod codex_loop;
mod codex_stream_recovery;
mod codex_tool_dispatch;
mod dynamic_tool_surface;
mod failure_history;
mod final_result;
mod history_refs;
mod instruction_propagation;
mod intents;
mod manual_compact;
mod output_helpers;
mod plan_execute_review;
mod preparation;
mod private_projection;
mod project_check_workflow;
mod request_accounting;
mod resumed_history;
mod selection_snapshot;
mod single_loop;

use serde_json::Value;

use proteus_contracts::contracts::ProcessWorkflowRuntimeInfo;
use proteus_contracts::{
    domain::{
        AgentTask, ContextChunk, HostedToolConfig, ModelRef, ReasoningConfig, ToolSurface,
        WebSearchHostedToolConfig, new_call_id, new_session_id, new_thread_id, new_turn_id,
    },
    process_module::{ProcessModuleError, WorkflowModuleHost},
};

#[derive(Default)]
pub(super) struct FakeHost {
    stream_items: Mutex<VecDeque<proteus_contracts::contracts::WorkflowModelStreamItem>>,
    checkpoints: Mutex<Vec<proteus_contracts::contracts::WorkflowHistoryCheckpoint>>,
    checkpoint_prefix: Option<Vec<CanonicalMessage>>,
    checkpoints_at_finish: Mutex<Vec<usize>>,
    events: Mutex<Vec<Event>>,
    requests: Mutex<Vec<CanonicalModelRequest>>,
    // Observe the actual host borrow, before the test recorder clones DTOs.
    observe_rows: Option<Box<dyn Fn(&str, &[CanonicalMessage]) + Send + Sync>>,
    observe_event: Option<Box<dyn Fn(&Event) -> Result<(), ProcessModuleError> + Send + Sync>>,
    responses: Mutex<VecDeque<CanonicalModelResponse>>,
    model_failures: Mutex<VecDeque<(usize, ProcessModuleError)>>,
    cancelled: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    cancel_on_stream_terminal: bool,
    fail_before_cursor: bool,
    context_text: Mutex<Option<String>>,
    context_builds: Mutex<Vec<AgentTask>>,
    visible_tools: Mutex<Vec<ToolSpec>>,
    visible_tool_requests: AtomicUsize,
    selected_tools: Mutex<Vec<ToolSpec>>,
    selection_metadata: Value,
    tool_selections: Mutex<Vec<proteus_contracts::contracts::ToolSelectionRequest>>,
    executed_calls: Mutex<Vec<ToolCall>>,
    tool_results: Mutex<VecDeque<ToolResult>>,
    compactions: Mutex<Vec<ContextPreparationInput>>,
    compaction_outputs: Mutex<VecDeque<proteus_contracts::contracts::ContextPreparationOutput>>,
    compaction_failure: Option<ProcessModuleError>,
    checkpoint_failure: Option<ProcessModuleError>,
    preparation_target: Option<proteus_contracts::contracts::ContextPreparationTarget>,
    checkpoint_ack: Mutex<Option<proteus_contracts::contracts::WorkflowCheckpointAck>>,
}

impl FakeHost {
    fn with_responses(responses: Vec<CanonicalModelResponse>) -> Self {
        Self {
            responses: Mutex::new(VecDeque::from(responses)),
            ..Self::default()
        }
    }

    fn with_model_failure(mut self, call_number: usize, error: ProcessModuleError) -> Self {
        self.model_failures = Mutex::new(VecDeque::from([(call_number, error)]));
        self
    }

    fn with_tools(mut self, visible_tools: Vec<ToolSpec>, selected_tools: Vec<ToolSpec>) -> Self {
        self.visible_tools = Mutex::new(visible_tools);
        self.selected_tools = Mutex::new(selected_tools);
        self
    }

    fn with_context_text(mut self, context: impl Into<String>) -> Self {
        self.context_text = Mutex::new(Some(context.into()));
        self
    }

    fn with_tool_results(mut self, results: Vec<ToolResult>) -> Self {
        self.tool_results = Mutex::new(VecDeque::from(results));
        self
    }

    fn with_compaction_outputs(
        mut self,
        outputs: Vec<proteus_contracts::contracts::ContextPreparationOutput>,
    ) -> Self {
        self.compaction_outputs = Mutex::new(VecDeque::from(outputs));
        self
    }
}

impl WorkflowModuleHost for FakeHost {
    fn checkpoint_history(
        &self,
        checkpoint: &proteus_contracts::contracts::WorkflowHistoryCheckpoint,
    ) -> Result<proteus_contracts::contracts::WorkflowCheckpointAck, ProcessModuleError> {
        if let Some(observe) = &self.observe_rows {
            if let Some(prefix) = &checkpoint.history.history_replacement {
                observe("replacement", prefix);
            }
            observe("checkpoint", &checkpoint.history.new_messages);
        }
        let checkpoint_count = {
            let mut observed = self.checkpoints.lock().unwrap();
            observed.push(checkpoint.clone());
            observed.len()
        };
        if let Some(error) = &self.checkpoint_failure {
            return Err(error.clone());
        }
        let ack = self
            .checkpoint_ack
            .lock()
            .unwrap()
            .take()
            .unwrap_or_else(|| {
                let mut messages = checkpoint
                    .history
                    .history_replacement
                    .clone()
                    .or_else(|| self.checkpoint_prefix.clone())
                    .unwrap_or_default();
                messages.extend(checkpoint.history.new_messages.clone());
                proteus_contracts::contracts::WorkflowCheckpointAck {
                    history: checkpoint.history.clone(),
                    messages,
                    revision: self
                        .checkpoint_prefix
                        .as_ref()
                        .map(|_| checkpoint_count as u64),
                }
            });
        Ok(ack)
    }
    fn is_cancelled(&self) -> Result<bool, ProcessModuleError> {
        Ok(self
            .cancelled
            .as_ref()
            .is_some_and(|value| value.load(Ordering::SeqCst)))
    }

    fn queued_user_messages(&self) -> Result<u32, ProcessModuleError> {
        Ok(0)
    }

    fn build_context(&self, task: &AgentTask) -> Result<ContextBundle, ProcessModuleError> {
        self.context_builds
            .lock()
            .expect("context builds")
            .push(task.clone());
        let context = self
            .context_text
            .lock()
            .expect("context text")
            .clone()
            .unwrap_or_else(|| format!("context for {}", task.text));
        let bundle =
            ContextBundle::new(vec![ContextChunk::new("test", context)]).with_token_estimate(7);
        Ok(bundle)
    }

    fn start_model_stream(
        &self,
        request: &CanonicalModelRequest,
    ) -> Result<proteus_contracts::contracts::WorkflowModelStreamCursor, ProcessModuleError> {
        use proteus_contracts::contracts::WorkflowModelStreamItem;
        let item = match self.complete_model(request) {
            Ok(response) => WorkflowModelStreamItem::Response { response },
            Err(error) if self.fail_before_cursor => return Err(error),
            Err(error) => match error.model_failure {
                Some(failure) => WorkflowModelStreamItem::Error { failure },
                None => return Err(error),
            },
        };
        self.stream_items.lock().unwrap().push_back(item);
        Ok(proteus_contracts::contracts::WorkflowModelStreamCursor {
            stream_id: proteus_contracts::domain::new_message_id(),
        })
    }

    fn next_model_stream(
        &self,
        _cursor: &proteus_contracts::contracts::WorkflowModelStreamCursor,
    ) -> Result<proteus_contracts::contracts::WorkflowModelStreamItem, ProcessModuleError> {
        let item = self.stream_items.lock().unwrap().pop_front().unwrap();
        if self.cancel_on_stream_terminal
            && matches!(
                item,
                proteus_contracts::contracts::WorkflowModelStreamItem::Response { .. }
            )
            && let Some(cancelled) = &self.cancelled
        {
            cancelled.store(true, Ordering::SeqCst);
        }
        Ok(item)
    }

    fn complete_model(
        &self,
        request: &CanonicalModelRequest,
    ) -> Result<CanonicalModelResponse, ProcessModuleError> {
        if let Some(observe) = &self.observe_rows {
            observe("model", &request.messages);
        }
        let call_number = {
            let mut requests = self.requests.lock().expect("requests");
            requests.push(request.clone());
            requests.len()
        };
        let mut failures = self.model_failures.lock().expect("model failures");
        if failures
            .front()
            .is_some_and(|(failure_call, _)| *failure_call == call_number)
        {
            let (_, error) = failures.pop_front().expect("scripted model failure");
            return Err(error);
        }
        drop(failures);
        let response = self
            .responses
            .lock()
            .expect("responses")
            .pop_front()
            .unwrap_or_else(|| {
                CanonicalModelResponse::new(
                    CanonicalMessage::text(MessageRole::Assistant, "done"),
                    Vec::new(),
                    FinishReason::Stop,
                )
            });
        Ok(response)
    }

    fn prepare_context(
        &self,
        input: &ContextPreparationInput,
    ) -> Result<proteus_contracts::contracts::ContextPreparationResult, ProcessModuleError> {
        if let Some(observe) = &self.observe_rows {
            observe("prepare", &input.messages);
        }
        if let Some(error) = &self.compaction_failure {
            return Err(error.clone());
        }
        self.compactions
            .lock()
            .expect("compactions")
            .push(input.clone());
        let output = self
            .compaction_outputs
            .lock()
            .expect("compaction outputs")
            .pop_front()
            .unwrap_or_else(|| {
                proteus_contracts::contracts::ContextPreparationOutput::unchanged(
                    input.messages.clone(),
                )
            });
        Ok(proteus_contracts::contracts::ContextPreparationResult {
            output,
            target: self.preparation_target.clone(),
        })
    }

    fn visible_tools(&self, _cwd: &std::path::Path) -> Result<Vec<ToolSpec>, ProcessModuleError> {
        self.visible_tool_requests.fetch_add(1, Ordering::SeqCst);
        Ok(self.visible_tools.lock().expect("visible tools").clone())
    }

    fn select_tools(
        &self,
        request: &proteus_contracts::contracts::ToolSelectionRequest,
    ) -> Result<proteus_contracts::contracts::ToolSelectionSnapshot, ProcessModuleError> {
        self.tool_selections.lock().unwrap().push(request.clone());
        let mut output = proteus_contracts::contracts::ToolSelectionOutput::new(
            self.selected_tools.lock().expect("selected tools").clone(),
        );
        output.metadata = self.selection_metadata.clone();
        let candidates = self
            .visible_tools
            .lock()
            .expect("visible tools")
            .iter()
            .map(|tool| {
                proteus_contracts::contracts::ToolSelectionCandidate::new(
                    tool.name.clone(),
                    tool.safety.clone(),
                )
            })
            .collect();
        Ok(proteus_contracts::contracts::ToolSelectionSnapshot::new(
            output, candidates,
        ))
    }

    fn execute_tools(
        &self,
        task: &AgentTask,
        calls: &[ToolCall],
    ) -> Result<Vec<ToolResult>, ProcessModuleError> {
        calls
            .iter()
            .map(|call| self.execute_tool(task, call))
            .collect()
    }

    fn execute_tool(
        &self,
        _task: &AgentTask,
        call: &ToolCall,
    ) -> Result<ToolResult, ProcessModuleError> {
        self.executed_calls
            .lock()
            .expect("executed calls")
            .push(call.clone());
        let result = self
            .tool_results
            .lock()
            .expect("tool results")
            .pop_front()
            .map(|mut result| {
                result.call_id = call.id.clone();
                result
            })
            .unwrap_or_else(|| {
                ToolResult::ok(call.id.clone(), format!("{} ok", call.name))
                    .with_metadata(json!({ "inner": true }))
            });
        Ok(result)
    }

    fn emit_event(&self, event: &Event) -> Result<(), ProcessModuleError> {
        if let Some(observe) = &self.observe_event {
            observe(event)?;
        }
        if matches!(event, Event::TurnFinished { .. }) {
            let count = self.checkpoints.lock().unwrap().len();
            self.checkpoints_at_finish.lock().unwrap().push(count);
        }
        self.events.lock().expect("events").push(event.clone());
        Ok(())
    }
}

pub(crate) fn workflow_input(text: &str) -> WorkflowModuleInput {
    let task = AgentTask::new(text, std::env::current_dir().expect("cwd"));
    let history = vec![CanonicalMessage::text(MessageRole::User, task.text.clone())];
    WorkflowModuleInput {
        task,
        history,
        config: json!({}),
        runtime: ProcessWorkflowRuntimeInfo {
            intent: None,
            continuation: None,
            permission_mode: proteus_contracts::domain::PermissionMode::Normal,
            execution_id: proteus_contracts::domain::new_execution_id(),
            conversation: Some(proteus_contracts::contracts::WorkflowConversationIdentity {
                session_id: new_session_id(),
                thread_id: new_thread_id(),
                turn_id: new_turn_id(),
            }),
            model_ref: Some(ModelRef::new("fake", "model")),
            model_context: Vec::new(),
            interrupted_turns: Vec::new(),
            instructions: Vec::new(),
            reasoning: ReasoningConfig::default(),
            max_input_tokens: Some(16_000),
            model_timeout_ms: 120_000,
            context_timeout_ms: 30_000,
            workflow_timeout_ms: 300_000,
        },
    }
}

fn test_tool(name: &str, description: &str, safety: ToolSafety) -> ToolSpec {
    ToolSpec::new(
        name,
        description,
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Workspace path" }
            },
            "required": ["path"]
        }),
        safety,
    )
}

fn tool_call_response(call: ToolCall) -> CanonicalModelResponse {
    CanonicalModelResponse::new(
        CanonicalMessage::new(
            MessageRole::Assistant,
            vec![ContentPart::ToolCall { call: call.clone() }],
        ),
        vec![call],
        FinishReason::ToolCalls,
    )
}

fn assert_no_executed_calls(host: &FakeHost) {
    assert!(
        host.executed_calls
            .lock()
            .expect("executed calls")
            .is_empty()
    );
}
