use crate::automation::application::ApplicationRegistry;
use crate::automation::platform::PlatformAutomation;
use crate::execution::action::{ActionKind, ExecutionLifecycle, TaskId};
use crate::execution::cancellation::{CancellationController, TaskToken};
use crate::execution::engine::ExecutionEngine;
use crate::execution::result::TaskReport;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU64, Ordering};

/// Monotonic identifier for a planned multi-step workflow.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct WorkflowId(pub u64);

/// Top-level lifecycle state of a planned workflow.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorkflowState {
    Pending,
    Running,
    Completed,
    Failed,
    Cancelled,
}

/// Lifecycle state of an individual workflow step, distinguishing resumable steps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorkflowStepState {
    Pending,
    Running,
    Completed,
    Failed,
    Cancelled,
    Resumable,
}

/// One ordered step inside a `WorkflowPlan`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowStep {
    pub index: usize,
    pub action: ActionKind,
    pub state: WorkflowStepState,
    pub message: Option<String>,
}

/// Ordered sequence of deterministic actions tracked across generation boundaries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowPlan {
    pub id: WorkflowId,
    pub generation: u64,
    pub utterance: String,
    pub steps: Vec<WorkflowStep>,
    pub state: WorkflowState,
    pub supersedes_active: bool,
}

impl WorkflowPlan {
    pub fn from_actions(
        id: WorkflowId,
        generation: u64,
        utterance: impl Into<String>,
        actions: Vec<ActionKind>,
        supersedes_active: bool,
    ) -> Self {
        let steps = actions
            .into_iter()
            .enumerate()
            .map(|(index, action)| WorkflowStep {
                index,
                action,
                state: WorkflowStepState::Pending,
                message: None,
            })
            .collect();
        Self {
            id,
            generation,
            utterance: utterance.into(),
            steps,
            state: WorkflowState::Pending,
            supersedes_active,
        }
    }
}

/// Final report returned after executing or cancelling a workflow.
#[derive(Debug, Clone)]
pub struct WorkflowReport {
    pub workflow_id: WorkflowId,
    pub plan: WorkflowPlan,
    pub task_report: TaskReport,
    pub resumable_from_step: Option<usize>,
}

/// Manages monotonic workflow IDs, active/resumable workflow state, cancellation, and sequential dispatch.
#[derive(Debug, Default)]
pub struct WorkflowCoordinator {
    next_workflow_id: AtomicU64,
    resumable_plan: Option<WorkflowPlan>,
}

impl WorkflowCoordinator {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn allocate_id(&self) -> WorkflowId {
        WorkflowId(self.next_workflow_id.fetch_add(1, Ordering::Relaxed) + 1)
    }

    pub fn resumable_plan(&self) -> Option<&WorkflowPlan> {
        self.resumable_plan.as_ref()
    }

    pub fn clear_resumable(&mut self) {
        self.resumable_plan = None;
    }

    /// Creates a `WorkflowPlan` bound to `token.generation`.
    pub fn plan_workflow(
        &self,
        utterance: impl Into<String>,
        actions: Vec<ActionKind>,
        supersedes_active: bool,
        token: &TaskToken,
    ) -> WorkflowPlan {
        WorkflowPlan::from_actions(
            self.allocate_id(),
            token.generation,
            utterance,
            actions,
            supersedes_active,
        )
    }

    /// Executes workflow steps sequentially while enforcing cancellation before every step.
    pub async fn execute_plan<P: PlatformAutomation>(
        &mut self,
        engine: &ExecutionEngine<P>,
        task_id: TaskId,
        mut plan: WorkflowPlan,
        registry: &ApplicationRegistry,
        cancellation: &CancellationController,
        token: &TaskToken,
    ) -> WorkflowReport {
        plan.state = WorkflowState::Running;
        let actions: Vec<ActionKind> = plan.steps.iter().map(|s| s.action.clone()).collect();
        let task_report = engine
            .execute_plan(task_id, actions, registry, cancellation, token)
            .await;

        let executed_count = task_report.outcomes.len();
        for (idx, outcome) in task_report.outcomes.iter().enumerate() {
            if let Some(step) = plan.steps.get_mut(idx) {
                step.message = Some(outcome.message.clone());
                step.state = match &outcome.record.lifecycle {
                    ExecutionLifecycle::Completed => WorkflowStepState::Completed,
                    ExecutionLifecycle::Cancelled { .. } => WorkflowStepState::Cancelled,
                    ExecutionLifecycle::Failed { .. } => WorkflowStepState::Failed,
                    _ => WorkflowStepState::Pending,
                };
            }
        }

        let mut resumable_from_step = None;
        if task_report.cancelled {
            plan.state = WorkflowState::Cancelled;
            for step in plan.steps.iter_mut().skip(executed_count) {
                step.state = WorkflowStepState::Resumable;
            }
            if executed_count < plan.steps.len() {
                resumable_from_step = Some(executed_count);
                self.resumable_plan = Some(plan.clone());
            }
        } else if task_report.blocked_reason.is_some()
            || task_report.confirmation_prompt.is_some()
            || plan
                .steps
                .iter()
                .any(|s| s.state == WorkflowStepState::Failed)
        {
            plan.state = WorkflowState::Failed;
        } else {
            plan.state = WorkflowState::Completed;
            self.resumable_plan = None;
        }

        WorkflowReport {
            workflow_id: plan.id,
            plan,
            task_report,
            resumable_from_step,
        }
    }
}
