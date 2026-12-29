use proteus_contracts::{
    contracts::WorkflowFailure,
    process_module::{
        WorkflowModule, WorkflowModuleHostMut, WorkflowModuleInput, WorkflowModuleOutput,
    },
};

use super::{
    CODEX_LOOP_MODULE_ID, MAX_TOOL_ROUNDS, project_check::run_project_check, run_codex_loop,
    run_plan_execute_review, run_single_loop,
};

pub struct CodingSingleLoopWorkflow {
    pub max_tool_rounds: usize,
}

impl Default for CodingSingleLoopWorkflow {
    fn default() -> Self {
        Self {
            max_tool_rounds: MAX_TOOL_ROUNDS,
        }
    }
}

pub struct CodingPlanExecuteReviewWorkflow;
pub struct CodingCodexLoopWorkflow;
pub struct CodingProjectCheckWorkflow;

impl WorkflowModule for CodingSingleLoopWorkflow {
    fn supports_history_refs(&self) -> bool {
        true
    }

    fn run(
        &self,
        input: WorkflowModuleInput,
        host: &mut WorkflowModuleHostMut<'_>,
    ) -> Result<WorkflowModuleOutput, WorkflowFailure> {
        run_single_loop(input, host, self.max_tool_rounds)
    }
}

impl WorkflowModule for CodingCodexLoopWorkflow {
    fn supports_history_refs(&self) -> bool {
        true
    }

    fn run(
        &self,
        input: WorkflowModuleInput,
        host: &mut WorkflowModuleHostMut<'_>,
    ) -> Result<WorkflowModuleOutput, WorkflowFailure> {
        run_codex_loop(input, host, CODEX_LOOP_MODULE_ID)
    }
}

impl WorkflowModule for CodingPlanExecuteReviewWorkflow {
    fn supports_history_refs(&self) -> bool {
        true
    }

    fn run(
        &self,
        input: WorkflowModuleInput,
        host: &mut WorkflowModuleHostMut<'_>,
    ) -> Result<WorkflowModuleOutput, WorkflowFailure> {
        run_plan_execute_review(input, host)
    }
}

impl WorkflowModule for CodingProjectCheckWorkflow {
    fn supports_history_refs(&self) -> bool {
        true
    }

    fn run(
        &self,
        input: WorkflowModuleInput,
        host: &mut WorkflowModuleHostMut<'_>,
    ) -> Result<WorkflowModuleOutput, WorkflowFailure> {
        run_project_check(input, host).map_err(WorkflowFailure::from)
    }
}
