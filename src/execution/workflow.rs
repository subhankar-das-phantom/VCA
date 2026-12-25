use crate::automation::application::ApplicationRegistry;
use crate::automation::platform::PlatformAutomation;
use crate::execution::action::{
    ActionId, ActionKind, ActionOutcomeClass, ActionRecord, ExecutionLifecycle, TaskId,
    VerificationStatus,
};
use crate::execution::cancellation::{CancellationController, TaskToken};
use crate::execution::engine::{ExecutionEngine, PinnedWindowTarget, WorkflowExecutionAuth};
use crate::execution::result::{ActionOutcome, TaskReport};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Maximum number of recent workflow lifecycle records retained in memory.
pub const MAX_WORKFLOW_HISTORY: usize = 8;

const MAX_SUPERSEDED_TRACKING: usize = 32;
const MAX_COMMITTED_IDEMPOTENCY_KEYS: usize = 64;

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

/// Lifecycle state of an individual workflow step, distinguishing failures,
/// policy blocks, timeouts, skips, cancellations, and resumable steps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorkflowStepState {
    Pending,
    Running,
    Completed,
    Failed,
    Blocked,
    TimedOut,
    Skipped,
    Cancelled,
    Resumable,
}

impl WorkflowStepState {
    /// Returns true if this step halted workflow execution with an error, block, or timeout.
    pub fn is_failure_or_blocked(self) -> bool {
        matches!(self, Self::Failed | Self::Blocked | Self::TimedOut)
    }
}

/// One ordered step inside a `WorkflowPlan`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowStep {
    pub index: usize,
    pub action: ActionKind,
    pub state: WorkflowStepState,
    pub message: Option<String>,
    #[serde(default)]
    pub depends_on: Option<usize>,
    #[serde(default)]
    pub max_retries: u8,
    #[serde(default)]
    pub attempts: u8,
    #[serde(default)]
    pub dispatch_attempted: bool,
    #[serde(default)]
    pub side_effect_committed: bool,
    #[serde(default)]
    pub idempotency_key: Option<String>,
    #[serde(default)]
    pub outcome_class: Option<ActionOutcomeClass>,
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
                depends_on: None,
                max_retries: 0,
                attempts: 0,
                dispatch_attempted: false,
                side_effect_committed: false,
                idempotency_key: None,
                outcome_class: None,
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

    /// Marks each step after index 0 as explicitly dependent on the immediately preceding step.
    pub fn with_sequential_dependencies(mut self) -> Self {
        for idx in 1..self.steps.len() {
            self.steps[idx].depends_on = Some(idx - 1);
        }
        self
    }

    /// Returns remaining uncompleted (`Pending` or `Resumable`) actions in order.
    pub fn remaining_actions(&self) -> Vec<ActionKind> {
        self.steps
            .iter()
            .filter(|s| {
                matches!(
                    s.state,
                    WorkflowStepState::Pending | WorkflowStepState::Resumable
                )
            })
            .map(|s| s.action.clone())
            .collect()
    }

    /// Counts how many steps finished with `WorkflowStepState::Completed`.
    pub fn completed_steps(&self) -> usize {
        self.steps
            .iter()
            .filter(|s| s.state == WorkflowStepState::Completed)
            .count()
    }

    /// Returns true if any step is currently marked `WorkflowStepState::Resumable`.
    pub fn has_resumable_steps(&self) -> bool {
        self.steps
            .iter()
            .any(|s| s.state == WorkflowStepState::Resumable)
    }

    /// Assigns an explicit idempotency key to one step index for duplicate-execution protection.
    pub fn with_step_idempotency_key(mut self, step_idx: usize, key: impl Into<String>) -> Self {
        if let Some(step) = self.steps.get_mut(step_idx) {
            step.idempotency_key = Some(key.into());
        }
        self
    }

    pub fn skipped_steps(&self) -> usize {
        self.steps
            .iter()
            .filter(|s| s.state == WorkflowStepState::Skipped)
            .count()
    }

    pub fn blocked_steps(&self) -> usize {
        self.steps
            .iter()
            .filter(|s| s.state == WorkflowStepState::Blocked)
            .count()
    }

    pub fn timed_out_steps(&self) -> usize {
        self.steps
            .iter()
            .filter(|s| s.state == WorkflowStepState::TimedOut)
            .count()
    }

    pub fn failed_steps(&self) -> usize {
        self.steps
            .iter()
            .filter(|s| s.state == WorkflowStepState::Failed)
            .count()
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

impl WorkflowReport {
    pub fn is_completed(&self) -> bool {
        self.plan.state == WorkflowState::Completed
    }

    pub fn is_cancelled(&self) -> bool {
        self.plan.state == WorkflowState::Cancelled
    }

    pub fn is_failed(&self) -> bool {
        self.plan.state == WorkflowState::Failed
    }

    pub fn is_timed_out(&self) -> bool {
        self.plan
            .steps
            .iter()
            .any(|s| s.state == WorkflowStepState::TimedOut)
            || self.task_report.is_timed_out()
    }

    pub fn is_blocked(&self) -> bool {
        self.plan
            .steps
            .iter()
            .any(|s| s.state == WorkflowStepState::Blocked)
            || self.task_report.is_blocked()
    }

    pub fn has_skipped(&self) -> bool {
        self.plan.skipped_steps() > 0 || self.task_report.has_skipped()
    }

    pub fn is_resumable(&self) -> bool {
        self.resumable_from_step.is_some()
    }
}

/// Bounded summary record of a recently planned, running, completed, failed, or cancelled workflow.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowHistoryEntry {
    pub workflow_id: WorkflowId,
    pub generation: u64,
    pub utterance: String,
    pub state: WorkflowState,
    pub superseded: bool,
    pub total_steps: usize,
    pub completed_steps: usize,
    pub resumable_from_step: Option<usize>,
    pub cancel_reason: Option<String>,
}

/// Optional bounded timeout settings applied during sequential workflow execution.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowExecutionOptions {
    /// Maximum duration allowed for any single step.
    pub step_timeout: Option<Duration>,
    /// Maximum cumulative duration allowed for the entire workflow.
    pub workflow_timeout: Option<Duration>,
    /// Optional bounded retry attempts strictly for idempotent readiness/inspection steps.
    #[serde(default)]
    pub retry_readiness_attempts: u8,
}

impl WorkflowExecutionOptions {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_step_timeout(mut self, timeout: Duration) -> Self {
        self.step_timeout = Some(timeout);
        self
    }

    pub fn with_workflow_timeout(mut self, timeout: Duration) -> Self {
        self.workflow_timeout = Some(timeout);
        self
    }

    pub fn with_readiness_retries(mut self, retries: u8) -> Self {
        self.retry_readiness_attempts = retries.min(3);
        self
    }
}

/// Borrowed runtime dependencies required to dispatch a workflow's steps.
pub struct WorkflowDispatchEnv<'a, P: PlatformAutomation> {
    pub engine: &'a ExecutionEngine<P>,
    pub registry: &'a ApplicationRegistry,
    pub cancellation: &'a CancellationController,
    pub workflow_id: Option<WorkflowId>,
    pub authorization: Option<WorkflowExecutionAuth>,
}

impl<'a, P: PlatformAutomation> WorkflowDispatchEnv<'a, P> {
    pub fn new(
        engine: &'a ExecutionEngine<P>,
        registry: &'a ApplicationRegistry,
        cancellation: &'a CancellationController,
    ) -> Self {
        Self {
            engine,
            registry,
            cancellation,
            workflow_id: None,
            authorization: None,
        }
    }

    pub fn with_authorization(
        mut self,
        workflow_id: WorkflowId,
        authorization: WorkflowExecutionAuth,
    ) -> Self {
        self.workflow_id = Some(workflow_id);
        self.authorization = Some(authorization);
        self
    }
}

/// Manages monotonic workflow IDs, active/resumable workflow state, cancellation, and sequential dispatch.
#[derive(Debug, Default)]
pub struct WorkflowCoordinator {
    next_workflow_id: AtomicU64,
    active_workflow_id: Option<WorkflowId>,
    active_generation: Option<u64>,
    active_plan: Option<WorkflowPlan>,
    resumable_plan: Option<WorkflowPlan>,
    last_failed_plan: Option<WorkflowPlan>,
    last_failed_pinned_target: Option<PinnedWindowTarget>,
    last_completed_pinned_target: Option<PinnedWindowTarget>,
    history: VecDeque<WorkflowHistoryEntry>,
    superseded_before_generation: u64,
    superseded_workflows: VecDeque<WorkflowId>,
    default_options: WorkflowExecutionOptions,
    committed_idempotency_keys: VecDeque<String>,
}

impl WorkflowCoordinator {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_execution_options(mut self, options: WorkflowExecutionOptions) -> Self {
        self.default_options = options;
        self
    }

    pub fn set_execution_options(&mut self, options: WorkflowExecutionOptions) {
        self.default_options = options;
    }

    pub fn execution_options(&self) -> WorkflowExecutionOptions {
        self.default_options
    }

    pub fn allocate_id(&self) -> WorkflowId {
        WorkflowId(self.next_workflow_id.fetch_add(1, Ordering::Relaxed) + 1)
    }

    pub fn active_workflow_id(&self) -> Option<WorkflowId> {
        self.active_workflow_id
    }

    pub fn active_generation(&self) -> Option<u64> {
        self.active_generation
    }

    pub fn resumable_plan(&self) -> Option<&WorkflowPlan> {
        self.resumable_plan.as_ref()
    }

    pub fn last_failed_plan(&self) -> Option<&WorkflowPlan> {
        self.last_failed_plan.as_ref()
    }

    pub fn last_failed_pinned_target(&self) -> Option<&PinnedWindowTarget> {
        self.last_failed_pinned_target.as_ref()
    }

    pub fn last_completed_pinned_target(&self) -> Option<&PinnedWindowTarget> {
        self.last_completed_pinned_target.as_ref()
    }

    pub fn history(&self) -> &VecDeque<WorkflowHistoryEntry> {
        &self.history
    }

    /// Returns true if `workflow_id` or `generation` has been superseded by a replacement workflow.
    pub fn is_superseded(&self, workflow_id: WorkflowId, generation: u64) -> bool {
        generation < self.superseded_before_generation
            || self.superseded_workflows.contains(&workflow_id)
    }

    pub fn clear_resumable(&mut self) {
        self.resumable_plan = None;
    }

    pub fn clear_task_state(&mut self) {
        self.resumable_plan = None;
        self.last_failed_plan = None;
        self.last_failed_pinned_target = None;
        self.last_completed_pinned_target = None;
        self.committed_idempotency_keys.clear();
    }

    pub fn committed_idempotency_key_count(&self) -> usize {
        self.committed_idempotency_keys.len()
    }

    /// Marks `workflow_id` as superseded so its stale steps can never be resumed via `Continue`.
    pub fn mark_superseded(&mut self, workflow_id: WorkflowId) {
        self.record_superseded_id(workflow_id);
        if self
            .resumable_plan
            .as_ref()
            .is_some_and(|p| p.id == workflow_id)
        {
            self.resumable_plan = None;
        }
        if self.active_workflow_id == Some(workflow_id) {
            self.active_workflow_id = None;
            self.active_generation = None;
            self.active_plan = None;
        }
        if let Some(entry) = self
            .history
            .iter_mut()
            .rev()
            .find(|e| e.workflow_id == workflow_id)
        {
            entry.superseded = true;
            entry.state = WorkflowState::Cancelled;
            entry.resumable_from_step = None;
            if entry.cancel_reason.is_none() {
                entry.cancel_reason = Some("superseded by replacement workflow".to_string());
            }
        }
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

    /// Begins a new tracked workflow epoch, atomically invalidating older tokens when `supersedes_active` is true.
    pub fn begin_workflow(
        &mut self,
        utterance: impl Into<String>,
        actions: Vec<ActionKind>,
        supersedes_active: bool,
        cancellation: &CancellationController,
    ) -> (WorkflowPlan, TaskToken) {
        if supersedes_active {
            if let Some(prev_id) = self.active_workflow_id {
                self.mark_superseded(prev_id);
            }
            if let Some(resumable_id) = self.resumable_plan.as_ref().map(|p| p.id) {
                self.mark_superseded(resumable_id);
            }
            self.resumable_plan = None;
        }

        let token = cancellation
            .begin_task(supersedes_active.then_some("superseded by replacement workflow"));

        if supersedes_active {
            self.superseded_before_generation =
                self.superseded_before_generation.max(token.generation);
        }

        let plan = self.plan_workflow(utterance, actions, supersedes_active, &token);
        self.active_workflow_id = Some(plan.id);
        self.active_generation = Some(token.generation);
        self.active_plan = Some(plan.clone());
        self.upsert_history(WorkflowHistoryEntry {
            workflow_id: plan.id,
            generation: token.generation,
            utterance: plan.utterance.clone(),
            state: WorkflowState::Pending,
            superseded: false,
            total_steps: plan.steps.len(),
            completed_steps: 0,
            resumable_from_step: None,
            cancel_reason: None,
        });

        (plan, token)
    }

    /// Explicitly cancels any active workflow via `CancellationController` and records cancellation metadata.
    pub fn cancel_active(&mut self, cancellation: &CancellationController, reason: &str) -> u64 {
        let new_gen = cancellation.cancel_active(reason);

        if let Some(active_id) = self.active_workflow_id.take() {
            self.active_generation = None;
            let mut resumable_from_step = None;

            if let Some(mut paused_plan) = self.active_plan.take()
                && !self.is_superseded(paused_plan.id, paused_plan.generation)
            {
                paused_plan.state = WorkflowState::Cancelled;
                for step in &mut paused_plan.steps {
                    if matches!(
                        step.state,
                        WorkflowStepState::Pending | WorkflowStepState::Running
                    ) {
                        step.state = WorkflowStepState::Resumable;
                    }
                }
                resumable_from_step = paused_plan
                    .steps
                    .iter()
                    .position(|s| s.state == WorkflowStepState::Resumable);
                if resumable_from_step.is_some() {
                    self.resumable_plan = Some(paused_plan);
                }
            }

            if let Some(entry) = self
                .history
                .iter_mut()
                .rev()
                .find(|e| e.workflow_id == active_id)
            {
                entry.state = WorkflowState::Cancelled;
                entry.cancel_reason = Some(reason.to_string());
                entry.resumable_from_step = resumable_from_step;
            }
        } else {
            self.active_generation = None;
            self.active_plan = None;
        }

        new_gen
    }

    /// Executes workflow steps sequentially while enforcing cancellation before every step.
    pub async fn execute_plan<P: PlatformAutomation>(
        &mut self,
        engine: &ExecutionEngine<P>,
        task_id: TaskId,
        plan: WorkflowPlan,
        registry: &ApplicationRegistry,
        cancellation: &CancellationController,
        token: &TaskToken,
    ) -> WorkflowReport {
        self.execute_plan_with_options(
            WorkflowDispatchEnv::new(engine, registry, cancellation),
            task_id,
            plan,
            token,
            self.default_options,
        )
        .await
    }

    /// Executes workflow steps sequentially with explicit per-step and per-workflow timeout bounds.
    pub async fn execute_plan_with_options<P: PlatformAutomation>(
        &mut self,
        env: WorkflowDispatchEnv<'_, P>,
        task_id: TaskId,
        plan: WorkflowPlan,
        token: &TaskToken,
        options: WorkflowExecutionOptions,
    ) -> WorkflowReport {
        self.execute_plan_with_pinned_options(env, task_id, plan, token, options, None)
            .await
    }

    /// Executes workflow steps sequentially with an optional pre-verified `PinnedWindowTarget`.
    pub async fn execute_plan_with_pinned_options<P: PlatformAutomation>(
        &mut self,
        env: WorkflowDispatchEnv<'_, P>,
        task_id: TaskId,
        mut plan: WorkflowPlan,
        token: &TaskToken,
        options: WorkflowExecutionOptions,
        initial_pinned: Option<PinnedWindowTarget>,
    ) -> WorkflowReport {
        let engine = env.engine;
        let registry = env.registry;
        let cancellation = env.cancellation;
        if plan.supersedes_active {
            if let Some(prev_id) = self.active_workflow_id
                && prev_id != plan.id
            {
                self.mark_superseded(prev_id);
            }
            if let Some(res_id) = self.resumable_plan.as_ref().map(|p| p.id)
                && res_id != plan.id
            {
                self.mark_superseded(res_id);
            }
            self.resumable_plan = None;
            self.superseded_before_generation =
                self.superseded_before_generation.max(token.generation);
        }

        let already_superseded = self.is_superseded(plan.id, token.generation);
        if !already_superseded {
            self.active_workflow_id = Some(plan.id);
            self.active_generation = Some(token.generation);
            self.active_plan = Some(plan.clone());
            self.upsert_history(WorkflowHistoryEntry {
                workflow_id: plan.id,
                generation: token.generation,
                utterance: plan.utterance.clone(),
                state: WorkflowState::Running,
                superseded: false,
                total_steps: plan.steps.len(),
                completed_steps: plan.completed_steps(),
                resumable_from_step: None,
                cancel_reason: None,
            });
        }

        plan.state = WorkflowState::Running;
        let started_at = Instant::now();
        let mut outcomes = Vec::with_capacity(plan.steps.len());
        let mut cancelled = already_superseded || token.is_stale();
        let mut blocked_reason = None;
        let mut confirmation_prompt = None;
        let mut timed_out = false;
        let mut pinned_target = initial_pinned;
        let mut active_incognito: Option<(String, String)> = None;

        if !cancelled {
            let allow_external_cdp_attach =
                ActionKind::plan_requires_browser_cdp(plan.steps.iter().map(|s| &s.action));
            let total_steps = plan.steps.len();
            for step_idx in 0..total_steps {
                if token.is_stale() {
                    cancelled = true;
                    break;
                }
                if matches!(plan.steps[step_idx].state, WorkflowStepState::Completed)
                    || plan.steps[step_idx].side_effect_committed
                {
                    if matches!(plan.steps[step_idx].state, WorkflowStepState::Completed) {
                        if plan.steps[step_idx].outcome_class.is_none() {
                            plan.steps[step_idx].outcome_class =
                                Some(ActionOutcomeClass::Completed);
                        }
                        if let Some(pair) = ExecutionEngine::<P>::incognito_flag_for_open(
                            &plan.steps[step_idx].action,
                        ) {
                            active_incognito = Some(pair);
                        }
                    }
                    continue;
                }

                if let Some(ref idem_key) = plan.steps[step_idx].idempotency_key
                    && self
                        .committed_idempotency_keys
                        .iter()
                        .any(|k| k == idem_key)
                {
                    let msg = format!(
                        "step {} skipped: idempotency key '{}' already committed",
                        step_idx, idem_key
                    );
                    let action = plan.steps[step_idx].action.clone();
                    let outcome =
                        synthetic_skipped_outcome(task_id, token.generation, action, &msg);
                    plan.steps[step_idx].state = WorkflowStepState::Skipped;
                    plan.steps[step_idx].outcome_class = Some(ActionOutcomeClass::Skipped);
                    plan.steps[step_idx].message = Some(msg);
                    outcomes.push(outcome);
                    continue;
                }

                if let Some(dep_idx) = plan.steps[step_idx].depends_on
                    && !matches!(
                        plan.steps.get(dep_idx).map(|s| s.state),
                        Some(WorkflowStepState::Completed)
                    )
                {
                    let msg = format!(
                        "step {} skipped because prerequisite step {} did not complete",
                        step_idx, dep_idx
                    );
                    let action = plan.steps[step_idx].action.clone();
                    if dep_idx >= total_steps {
                        let outcome =
                            synthetic_failed_outcome(task_id, token.generation, action, &msg);
                        plan.steps[step_idx].state = WorkflowStepState::Failed;
                        plan.steps[step_idx].outcome_class = Some(ActionOutcomeClass::Failed);
                        plan.steps[step_idx].message = Some(msg);
                        outcomes.push(outcome);
                    } else {
                        let outcome =
                            synthetic_skipped_outcome(task_id, token.generation, action, &msg);
                        plan.steps[step_idx].state = WorkflowStepState::Skipped;
                        plan.steps[step_idx].outcome_class = Some(ActionOutcomeClass::Skipped);
                        plan.steps[step_idx].message = Some(msg);
                        outcomes.push(outcome);
                    }
                    mark_trailing_steps_skipped(
                        &mut plan.steps,
                        step_idx + 1,
                        "skipped because prerequisite step failed or halted",
                    );
                    break;
                }

                let remaining_wf = options
                    .workflow_timeout
                    .map(|limit| limit.saturating_sub(started_at.elapsed()));
                if let Some(rem) = remaining_wf
                    && rem.is_zero()
                {
                    let msg = format!(
                        "workflow timed out after {} ms before step {}",
                        options.workflow_timeout.expect("checked Some").as_millis(),
                        step_idx
                    );
                    let action = plan.steps[step_idx].action.clone();
                    let outcome =
                        synthetic_timed_out_outcome(task_id, token.generation, action, &msg);
                    plan.steps[step_idx].state = WorkflowStepState::TimedOut;
                    plan.steps[step_idx].outcome_class = Some(ActionOutcomeClass::TimedOut);
                    plan.steps[step_idx].message = Some(msg);
                    outcomes.push(outcome);
                    timed_out = true;
                    mark_trailing_steps_skipped(
                        &mut plan.steps,
                        step_idx + 1,
                        "skipped because workflow timed out",
                    );
                    break;
                }

                plan.steps[step_idx].state = WorkflowStepState::Running;
                if !already_superseded {
                    self.active_plan = Some(plan.clone());
                }

                let effective_timeout = match (options.step_timeout, remaining_wf) {
                    (Some(step_limit), Some(wf_rem)) => Some(step_limit.min(wf_rem)),
                    (Some(step_limit), None) => Some(step_limit),
                    (None, Some(wf_rem)) => Some(wf_rem),
                    (None, None) => None,
                };

                let action = plan.steps[step_idx].action.clone();
                let step_incognito =
                    ExecutionEngine::<P>::step_incognito_flag(&action, active_incognito.as_ref());
                let launched_incognito = ExecutionEngine::<P>::incognito_flag_for_open(&action);
                let eff_wf_id = env.workflow_id.unwrap_or(plan.id);
                let wf_auth = env.authorization.as_ref();
                let configured_retries =
                    if is_retryable_readiness_action(&action) && action.is_idempotent_for_retry() {
                        plan.steps[step_idx]
                            .max_retries
                            .max(options.retry_readiness_attempts)
                            .min(3)
                    } else {
                        0
                    };

                let mut attempt_idx = 0u8;
                let mut step_timed_out = false;
                let outcome = loop {
                    plan.steps[step_idx].attempts = attempt_idx.saturating_add(1);
                    let run_res = match effective_timeout {
                        Some(limit) => {
                            match tokio::time::timeout(
                                limit,
                                engine.execute_single_with_cdp_policy_and_incognito(
                                    task_id,
                                    action.clone(),
                                    registry,
                                    cancellation,
                                    token,
                                    Some(&mut pinned_target),
                                    Some(eff_wf_id),
                                    wf_auth,
                                    allow_external_cdp_attach,
                                    step_incognito.as_deref(),
                                ),
                            )
                            .await
                            {
                                Ok(outcome) => outcome,
                                Err(_elapsed) => {
                                    if token.is_stale() {
                                        let reason = cancellation
                                            .last_cancel_reason()
                                            .unwrap_or_else(|| "cancelled during step".to_string());
                                        synthetic_cancelled_outcome(
                                            task_id,
                                            token.generation,
                                            action.clone(),
                                            &reason,
                                        )
                                    } else {
                                        let msg = format!(
                                            "step {} timed out after {} ms",
                                            step_idx,
                                            limit.as_millis()
                                        );
                                        timed_out = true;
                                        step_timed_out = true;
                                        synthetic_timed_out_outcome(
                                            task_id,
                                            token.generation,
                                            action.clone(),
                                            &msg,
                                        )
                                    }
                                }
                            }
                        }
                        None => {
                            engine
                                .execute_single_with_cdp_policy_and_incognito(
                                    task_id,
                                    action.clone(),
                                    registry,
                                    cancellation,
                                    token,
                                    Some(&mut pinned_target),
                                    Some(eff_wf_id),
                                    wf_auth,
                                    allow_external_cdp_attach,
                                    step_incognito.as_deref(),
                                )
                                .await
                        }
                    };

                    if run_res.record.timestamps.tool_dispatched_at.is_some() {
                        plan.steps[step_idx].dispatch_attempted = true;
                    }

                    let should_retry = attempt_idx < configured_retries
                        && !token.is_stale()
                        && !step_timed_out
                        && action.is_idempotent_for_retry()
                        && matches!(run_res.record.lifecycle, ExecutionLifecycle::Failed { .. })
                        && !is_non_retryable_failure(&run_res);
                    if should_retry {
                        attempt_idx += 1;
                        tokio::time::sleep(Duration::from_millis(35)).await;
                        continue;
                    }
                    break run_res;
                };

                let step_idem_key = plan.steps[step_idx].idempotency_key.clone();
                let step = &mut plan.steps[step_idx];
                step.message = Some(outcome.message.clone());
                let outcome_class = outcome.classification();
                step.outcome_class = Some(outcome_class);
                match &outcome.record.lifecycle {
                    ExecutionLifecycle::Completed => {
                        if let Some(pair) = launched_incognito {
                            active_incognito = Some(pair);
                        }
                        step.state = WorkflowStepState::Completed;
                        if step.action.may_duplicate_side_effect_on_retry() {
                            step.side_effect_committed = true;
                        }
                        outcomes.push(outcome);
                        if let Some(key) = step_idem_key {
                            self.record_committed_idempotency_key(key);
                        }
                        // Yield cooperatively if more steps remain so concurrent cancellation can preempt before next step.
                        if step_idx + 1 < total_steps && !token.is_stale() {
                            tokio::task::yield_now().await;
                        }
                        if token.is_stale() {
                            cancelled = true;
                            break;
                        }
                    }
                    ExecutionLifecycle::Cancelled { .. } => {
                        step.state = WorkflowStepState::Cancelled;
                        outcomes.push(outcome);
                        cancelled = true;
                        break;
                    }
                    ExecutionLifecycle::Failed { .. } => {
                        match outcome_class {
                            ActionOutcomeClass::Blocked => {
                                step.state = WorkflowStepState::Blocked;
                                blocked_reason = Some(outcome.message.clone());
                            }
                            ActionOutcomeClass::TimedOut => {
                                step.state = WorkflowStepState::TimedOut;
                                timed_out = true;
                            }
                            ActionOutcomeClass::ConfirmationRequired => {
                                step.state = WorkflowStepState::Failed;
                                confirmation_prompt = Some(outcome.message.clone());
                            }
                            _ => {
                                step.state = WorkflowStepState::Failed;
                                if let VerificationStatus::Failed { ref reason } =
                                    outcome.record.verification
                                {
                                    if reason.starts_with("BLOCKED:") {
                                        step.state = WorkflowStepState::Blocked;
                                        blocked_reason = Some(outcome.message.clone());
                                    } else if reason.starts_with("CONFIRM:") {
                                        confirmation_prompt = Some(outcome.message.clone());
                                    }
                                }
                            }
                        }
                        let skip_reason = match step.state {
                            WorkflowStepState::Blocked => {
                                "skipped because prior step was blocked by policy"
                            }
                            WorkflowStepState::TimedOut => "skipped because prior step timed out",
                            _ => "skipped because prior step failed",
                        };
                        outcomes.push(outcome);
                        mark_trailing_steps_skipped(&mut plan.steps, step_idx + 1, skip_reason);
                        break;
                    }
                    _ => {
                        step.state = WorkflowStepState::Pending;
                        outcomes.push(outcome);
                    }
                }
            }
        }

        let superseded_now = self.is_superseded(plan.id, token.generation);
        let mut resumable_from_step = None;

        if cancelled {
            plan.state = WorkflowState::Cancelled;
            if superseded_now {
                for step in &mut plan.steps {
                    if matches!(
                        step.state,
                        WorkflowStepState::Pending
                            | WorkflowStepState::Running
                            | WorkflowStepState::Resumable
                    ) {
                        step.state = WorkflowStepState::Cancelled;
                        if step.message.is_none() {
                            step.message = Some("superseded by replacement workflow".to_string());
                        }
                    }
                }
                if self
                    .resumable_plan
                    .as_ref()
                    .is_some_and(|p| p.id == plan.id)
                {
                    self.resumable_plan = None;
                }
            } else {
                for step in &mut plan.steps {
                    if matches!(
                        step.state,
                        WorkflowStepState::Pending | WorkflowStepState::Running
                    ) {
                        step.state = WorkflowStepState::Resumable;
                    }
                }
                resumable_from_step = plan
                    .steps
                    .iter()
                    .position(|s| s.state == WorkflowStepState::Resumable);
                if resumable_from_step.is_some() {
                    self.resumable_plan = Some(plan.clone());
                }
            }
        } else if timed_out
            || blocked_reason.is_some()
            || confirmation_prompt.is_some()
            || plan.steps.iter().any(|s| s.state.is_failure_or_blocked())
        {
            plan.state = WorkflowState::Failed;
            if !superseded_now {
                self.last_failed_plan = Some(plan.clone());
                self.last_failed_pinned_target = pinned_target;
            }
        } else {
            plan.state = WorkflowState::Completed;
            self.last_completed_pinned_target = pinned_target;
            if !superseded_now {
                self.resumable_plan = None;
            }
        }

        if self.active_workflow_id == Some(plan.id) {
            self.active_workflow_id = None;
            self.active_generation = None;
            self.active_plan = None;
        }

        let cancel_reason = if cancelled {
            if superseded_now {
                Some("superseded by replacement workflow".to_string())
            } else {
                cancellation.last_cancel_reason()
            }
        } else {
            None
        };

        self.upsert_history(WorkflowHistoryEntry {
            workflow_id: plan.id,
            generation: token.generation,
            utterance: plan.utterance.clone(),
            state: plan.state,
            superseded: superseded_now,
            total_steps: plan.steps.len(),
            completed_steps: plan.completed_steps(),
            resumable_from_step,
            cancel_reason,
        });

        let task_report = TaskReport {
            task_id,
            generation: token.generation,
            outcomes,
            cancelled,
            blocked_reason,
            confirmation_prompt,
        };

        WorkflowReport {
            workflow_id: plan.id,
            plan,
            task_report,
            resumable_from_step,
        }
    }

    /// Resumes any uncompleted (`Pending` / `Resumable`) steps from `resumable_plan` under a fresh `WorkflowId` and `TaskToken`.
    pub async fn continue_resumable<P: PlatformAutomation>(
        &mut self,
        engine: &ExecutionEngine<P>,
        task_id: TaskId,
        registry: &ApplicationRegistry,
        cancellation: &CancellationController,
    ) -> Option<WorkflowReport> {
        self.continue_resumable_with_options(
            engine,
            task_id,
            registry,
            cancellation,
            self.default_options,
        )
        .await
    }

    /// Resumes any uncompleted (`Pending` / `Resumable`) steps from `resumable_plan` with optional timeout bounds.
    pub async fn continue_resumable_with_options<P: PlatformAutomation>(
        &mut self,
        engine: &ExecutionEngine<P>,
        task_id: TaskId,
        registry: &ApplicationRegistry,
        cancellation: &CancellationController,
        options: WorkflowExecutionOptions,
    ) -> Option<WorkflowReport> {
        let paused = self.resumable_plan.take()?;
        let remaining_actions = paused.remaining_actions();
        if remaining_actions.is_empty() {
            return None;
        }

        let (resume_plan, fresh_token) =
            self.begin_workflow(paused.utterance, remaining_actions, false, cancellation);

        let report = self
            .execute_plan_with_options(
                WorkflowDispatchEnv::new(engine, registry, cancellation),
                task_id,
                resume_plan,
                &fresh_token,
                options,
            )
            .await;

        Some(report)
    }

    /// Retries a recoverable failed/timed-out workflow without repeating already-completed
    /// mutating or irreversible steps, and refuses retries when a policy block or ambiguous
    /// mutating dispatch already occurred.
    pub async fn retry_last_failed_with_options<P: PlatformAutomation>(
        &mut self,
        env: WorkflowDispatchEnv<'_, P>,
        task_id: TaskId,
        options: WorkflowExecutionOptions,
    ) -> Result<WorkflowReport, String> {
        let mut failed_plan = self
            .last_failed_plan
            .take()
            .ok_or_else(|| "no failed workflow is available to retry".to_string())?;
        let prior_pin = self.last_failed_pinned_target.take();

        if self.is_superseded(failed_plan.id, failed_plan.generation) {
            return Err("cannot retry superseded workflow".to_string());
        }
        if failed_plan
            .steps
            .iter()
            .any(|s| s.state == WorkflowStepState::Blocked)
        {
            return Err("cannot automatically retry a workflow halted by SafetyPolicy".to_string());
        }

        let Some(failed_idx) = failed_plan
            .steps
            .iter()
            .position(|s| s.state.is_failure_or_blocked())
        else {
            return Err("failed workflow has no recoverable failed or timed-out step".to_string());
        };

        let failed_step = &failed_plan.steps[failed_idx];
        if failed_step.outcome_class == Some(ActionOutcomeClass::ConfirmationRequired) {
            self.last_failed_plan = Some(failed_plan);
            self.last_failed_pinned_target = prior_pin;
            return Err(
                "cannot automatically retry a step awaiting explicit user confirmation".to_string(),
            );
        }
        if failed_step.dispatch_attempted && failed_step.action.may_duplicate_side_effect_on_retry()
        {
            return Err(format!(
                "refusing automatic retry of step {}: non-idempotent action was already dispatched and may have taken effect",
                failed_idx
            ));
        }

        // Revalidate any previously pinned window target before re-dispatching remaining steps.
        let validated_pin = if let Some(pin) = prior_pin {
            if let Some(ref app_id) = pin.app_id
                && let Some(app) = env.registry.resolve_app(app_id)
            {
                let query = app.to_window_query(None);
                match env.engine.platform().find_window(&query) {
                    Ok(Some(live)) => {
                        let mut updated = PinnedWindowTarget::new(Some(app_id.clone()), live);
                        if pin.window.hwnd == updated.window.hwnd {
                            updated.strict_hwnd = pin.strict_hwnd;
                        }
                        Some(updated)
                    }
                    Ok(None) => None,
                    Err(e) => return Err(format!("failed to revalidate target before retry: {e}")),
                }
            } else {
                Some(pin)
            }
        } else {
            None
        };

        // Mark completed steps so execute_plan skips re-running them, and reset the failed
        // step plus any trailing Skipped steps back to Pending.
        let retry_token = env.cancellation.begin_task(None);
        let retry_id = self.allocate_id();
        failed_plan.id = retry_id;
        failed_plan.generation = retry_token.generation;
        failed_plan.state = WorkflowState::Pending;
        for step in &mut failed_plan.steps {
            match step.state {
                WorkflowStepState::Completed => {
                    if step.action.may_duplicate_side_effect_on_retry() {
                        step.side_effect_committed = true;
                    }
                }
                _ if step.index >= failed_idx => {
                    step.state = WorkflowStepState::Pending;
                    step.message = None;
                    step.outcome_class = None;
                    step.dispatch_attempted = false;
                }
                _ => {}
            }
        }

        self.active_workflow_id = Some(retry_id);
        self.active_generation = Some(retry_token.generation);
        self.active_plan = Some(failed_plan.clone());

        Ok(self
            .execute_plan_with_pinned_options(
                env,
                task_id,
                failed_plan,
                &retry_token,
                options,
                validated_pin,
            )
            .await)
    }

    fn record_committed_idempotency_key(&mut self, key: String) {
        if !self.committed_idempotency_keys.iter().any(|k| k == &key) {
            if self.committed_idempotency_keys.len() >= MAX_COMMITTED_IDEMPOTENCY_KEYS {
                self.committed_idempotency_keys.pop_front();
            }
            self.committed_idempotency_keys.push_back(key);
        }
    }

    fn record_superseded_id(&mut self, workflow_id: WorkflowId) {
        if !self.superseded_workflows.contains(&workflow_id) {
            if self.superseded_workflows.len() >= MAX_SUPERSEDED_TRACKING {
                self.superseded_workflows.pop_front();
            }
            self.superseded_workflows.push_back(workflow_id);
        }
    }

    fn upsert_history(&mut self, entry: WorkflowHistoryEntry) {
        if let Some(existing) = self
            .history
            .iter_mut()
            .find(|h| h.workflow_id == entry.workflow_id)
        {
            *existing = entry;
            return;
        }
        if self.history.len() >= MAX_WORKFLOW_HISTORY {
            self.history.pop_front();
        }
        self.history.push_back(entry);
    }
}

fn is_retryable_readiness_action(action: &ActionKind) -> bool {
    matches!(
        action,
        ActionKind::WaitForWindow { .. }
            | ActionKind::WaitForElement { .. }
            | ActionKind::FocusApplication { .. }
            | ActionKind::ReadPage { .. }
            | ActionKind::ReadActiveWindow { .. }
            | ActionKind::ReadAloud { .. }
            | ActionKind::InspectOpenContext
            | ActionKind::ReadSelectedText { .. }
            | ActionKind::VerifyFileSaved { .. }
            | ActionKind::QueryHistory
            | ActionKind::BrowserListTabs { .. }
            | ActionKind::ShowHelp { .. }
            | ActionKind::ListRoutines
            | ActionKind::ShowRoutineSteps { .. }
            | ActionKind::ReadNextSection
    )
}

fn is_non_retryable_failure(outcome: &ActionOutcome) -> bool {
    if let VerificationStatus::Failed { ref reason } = outcome.record.verification
        && (reason.starts_with("BLOCKED:")
            || reason.starts_with("CONFIRM:")
            || reason.contains("elevated (Administrator)"))
    {
        return true;
    }
    false
}

fn mark_trailing_steps_skipped(steps: &mut [WorkflowStep], start_idx: usize, reason: &str) {
    for step in steps.iter_mut().skip(start_idx) {
        if matches!(
            step.state,
            WorkflowStepState::Pending | WorkflowStepState::Resumable
        ) {
            step.state = WorkflowStepState::Skipped;
            step.outcome_class = Some(ActionOutcomeClass::Skipped);
            if step.message.is_none() {
                step.message = Some(reason.to_string());
            }
        }
    }
}

fn synthetic_timed_out_outcome(
    task_id: TaskId,
    generation: u64,
    kind: ActionKind,
    reason: &str,
) -> ActionOutcome {
    let mut record = ActionRecord::new(ActionId(0), task_id, generation, kind);
    record.transition(ExecutionLifecycle::Failed {
        error: reason.to_string(),
    });
    record.verification = VerificationStatus::Failed {
        reason: reason.to_string(),
    };
    record.timestamps.completed_at = Some(Instant::now());
    let latencies = record.timestamps.breakdown();
    ActionOutcome {
        record,
        message: reason.to_string(),
        latencies,
    }
}

fn synthetic_skipped_outcome(
    task_id: TaskId,
    generation: u64,
    kind: ActionKind,
    reason: &str,
) -> ActionOutcome {
    let mut record = ActionRecord::new(ActionId(0), task_id, generation, kind);
    record.transition(ExecutionLifecycle::Planned);
    record.verification = VerificationStatus::Skipped {
        reason: reason.to_string(),
    };
    record.timestamps.completed_at = Some(Instant::now());
    let latencies = record.timestamps.breakdown();
    ActionOutcome {
        record,
        message: reason.to_string(),
        latencies,
    }
}

fn synthetic_failed_outcome(
    task_id: TaskId,
    generation: u64,
    kind: ActionKind,
    reason: &str,
) -> ActionOutcome {
    let mut record = ActionRecord::new(ActionId(0), task_id, generation, kind);
    record.transition(ExecutionLifecycle::Failed {
        error: reason.to_string(),
    });
    record.verification = VerificationStatus::Failed {
        reason: reason.to_string(),
    };
    record.timestamps.completed_at = Some(Instant::now());
    let latencies = record.timestamps.breakdown();
    ActionOutcome {
        record,
        message: reason.to_string(),
        latencies,
    }
}

fn synthetic_cancelled_outcome(
    task_id: TaskId,
    generation: u64,
    kind: ActionKind,
    reason: &str,
) -> ActionOutcome {
    let mut record = ActionRecord::new(ActionId(0), task_id, generation, kind);
    record.transition(ExecutionLifecycle::Cancelled {
        reason: reason.to_string(),
    });
    record.verification = VerificationStatus::Skipped {
        reason: reason.to_string(),
    };
    record.timestamps.completed_at = Some(Instant::now());
    let latencies = record.timestamps.breakdown();
    ActionOutcome {
        record,
        message: format!("Cancelled: {reason}"),
        latencies,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::automation::platform::{
        AutomationError, LaunchResult, PlatformCapabilities, WindowInfo, WindowQuery,
    };
    use crate::config::{ApplicationsConfig, GeneralConfig, SafetyConfig, built_in_app_defaults};
    use crate::execution::action::KeyChord;
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};
    use tokio::sync::Notify;

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum RecordedCall {
        Launch { exe: PathBuf, args: Vec<String> },
        OpenFolder(PathBuf),
        OpenFile(PathBuf),
        FocusWindow(isize),
        CloseWindow(isize),
        TypeText(String),
        PressKey(String),
    }

    #[derive(Default)]
    struct MockPlatform {
        calls: Mutex<Vec<RecordedCall>>,
        windows: Mutex<Vec<WindowInfo>>,
        foreground: Mutex<Option<WindowInfo>>,
        find_window_notify: Mutex<Option<Arc<Notify>>>,
    }

    impl MockPlatform {
        fn new() -> Arc<Self> {
            Arc::new(Self::default())
        }

        fn set_find_window_notify(&self, notify: Arc<Notify>) {
            *self.find_window_notify.lock().unwrap() = Some(notify);
        }

        fn calls_snapshot(&self) -> Vec<RecordedCall> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl PlatformAutomation for MockPlatform {
        fn capabilities(&self) -> PlatformCapabilities {
            PlatformCapabilities {
                platform_name: "mock-workflow-test",
                can_launch_apps: true,
                can_enumerate_windows: true,
                can_focus_windows: true,
                can_inject_input: true,
                can_read_accessibility_tree: true,
                can_capture_global_ptt: true,
                notes: "In-memory unit test mock",
            }
        }

        fn launch_application(
            &self,
            executable: &Path,
            args: &[String],
        ) -> Result<LaunchResult, AutomationError> {
            self.calls.lock().unwrap().push(RecordedCall::Launch {
                exe: executable.to_path_buf(),
                args: args.to_vec(),
            });

            let proc_name = executable
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("mock.exe")
                .to_string();
            let win = WindowInfo {
                hwnd: 1000 + self.windows.lock().unwrap().len() as isize,
                pid: 4200,
                process_name: proc_name.clone(),
                exe_path: Some(executable.to_path_buf()),
                title: proc_name,
                class_name: "MockWindow".to_string(),
                is_visible: true,
                is_minimized: false,
                is_elevated: false,
            };
            self.windows.lock().unwrap().push(win.clone());
            *self.foreground.lock().unwrap() = Some(win);

            Ok(LaunchResult {
                pid: Some(4200),
                launched_target: executable.to_path_buf(),
            })
        }

        fn open_folder(&self, path: &Path) -> Result<(), AutomationError> {
            self.calls
                .lock()
                .unwrap()
                .push(RecordedCall::OpenFolder(path.to_path_buf()));
            Ok(())
        }

        fn open_file(&self, path: &Path) -> Result<(), AutomationError> {
            self.calls
                .lock()
                .unwrap()
                .push(RecordedCall::OpenFile(path.to_path_buf()));
            Ok(())
        }

        fn enumerate_windows(&self) -> Result<Vec<WindowInfo>, AutomationError> {
            if let Some(notify) = self.find_window_notify.lock().unwrap().as_ref() {
                notify.notify_one();
            }
            Ok(self.windows.lock().unwrap().clone())
        }

        fn foreground_window(&self) -> Result<Option<WindowInfo>, AutomationError> {
            Ok(self.foreground.lock().unwrap().clone())
        }

        fn focus_window(&self, hwnd: isize) -> Result<WindowInfo, AutomationError> {
            self.calls
                .lock()
                .unwrap()
                .push(RecordedCall::FocusWindow(hwnd));
            let wins = self.windows.lock().unwrap();
            let found = wins
                .iter()
                .find(|w| w.hwnd == hwnd)
                .cloned()
                .ok_or_else(|| AutomationError::WindowNotFound(hwnd.to_string()))?;
            *self.foreground.lock().unwrap() = Some(found.clone());
            Ok(found)
        }

        fn close_window(&self, hwnd: isize) -> Result<(), AutomationError> {
            self.calls
                .lock()
                .unwrap()
                .push(RecordedCall::CloseWindow(hwnd));
            Ok(())
        }

        fn type_text(
            &self,
            text: &str,
            _expected_target: Option<&WindowQuery>,
        ) -> Result<(), AutomationError> {
            self.calls
                .lock()
                .unwrap()
                .push(RecordedCall::TypeText(text.to_string()));
            Ok(())
        }

        fn press_key(
            &self,
            chord: &KeyChord,
            _expected_target: Option<&WindowQuery>,
        ) -> Result<(), AutomationError> {
            self.calls
                .lock()
                .unwrap()
                .push(RecordedCall::PressKey(chord.to_string()));
            Ok(())
        }
    }

    fn test_registry() -> ApplicationRegistry {
        let cfg = ApplicationsConfig {
            applications: built_in_app_defaults(),
            folders: BTreeMap::new(),
        };
        let mut discovered = BTreeMap::new();
        discovered.insert(
            "chrome".to_string(),
            (PathBuf::from(r"C:\MockApps\chrome.exe"), "mock".to_string()),
        );
        discovered.insert(
            "edge".to_string(),
            (PathBuf::from(r"C:\MockApps\msedge.exe"), "mock".to_string()),
        );
        discovered.insert(
            "notepad".to_string(),
            (
                PathBuf::from(r"C:\MockApps\notepad.exe"),
                "mock".to_string(),
            ),
        );
        ApplicationRegistry::from_config(&cfg, &discovered)
    }

    fn test_engine(platform: Arc<MockPlatform>) -> ExecutionEngine<MockPlatform> {
        ExecutionEngine::new(platform, GeneralConfig::default(), SafetyConfig::default())
    }

    #[tokio::test]
    async fn sequential_execution_open_then_search_completes_in_order() {
        let platform = MockPlatform::new();
        let engine = test_engine(platform.clone());
        let registry = test_registry();
        let cancellation = CancellationController::new();
        let mut coordinator = WorkflowCoordinator::new();

        let (plan, token) = coordinator.begin_workflow(
            "Open Chrome and search React",
            vec![
                ActionKind::OpenApplication {
                    app_id: "chrome".to_string(),
                    args: Vec::new(),
                },
                ActionKind::SearchWeb {
                    query: "React".to_string(),
                    browser_id: "chrome".to_string(),
                },
            ],
            false,
            &cancellation,
        );

        let report = coordinator
            .execute_plan(&engine, TaskId(1), plan, &registry, &cancellation, &token)
            .await;

        assert!(report.is_completed());
        assert!(!report.is_cancelled());
        assert!(!report.is_resumable());
        assert_eq!(report.plan.state, WorkflowState::Completed);
        assert_eq!(report.plan.steps.len(), 2);
        assert_eq!(report.plan.steps[0].state, WorkflowStepState::Completed);
        assert_eq!(report.plan.steps[1].state, WorkflowStepState::Completed);
        assert!(coordinator.resumable_plan().is_none());
        assert!(coordinator.active_workflow_id().is_none());

        let calls = platform.calls_snapshot();
        assert_eq!(calls.len(), 2);
        assert_eq!(
            calls[0],
            RecordedCall::Launch {
                exe: PathBuf::from(r"C:\MockApps\chrome.exe"),
                args: Vec::new(),
            }
        );
        match &calls[1] {
            RecordedCall::Launch { exe, args } => {
                assert_eq!(exe, &PathBuf::from(r"C:\MockApps\chrome.exe"));
                assert_eq!(args.len(), 1);
                assert!(args[0].contains("React"));
            }
            other => panic!("expected SearchWeb launch, got {other:?}"),
        }

        assert_eq!(coordinator.history().len(), 1);
        assert_eq!(coordinator.history()[0].state, WorkflowState::Completed);
        assert_eq!(coordinator.history()[0].completed_steps, 2);
    }

    #[tokio::test]
    async fn mid_workflow_concurrent_stop_sets_resumable_and_continue_finishes_only_remaining_step()
    {
        let platform = MockPlatform::new();
        let entered_wait = Arc::new(Notify::new());
        platform.set_find_window_notify(Arc::clone(&entered_wait));

        let engine = test_engine(platform.clone());
        let registry = test_registry();
        let cancellation = CancellationController::new();
        let mut coordinator = WorkflowCoordinator::new();

        let (plan, token) = coordinator.begin_workflow(
            "Open Chrome, wait for Notepad, and search React",
            vec![
                ActionKind::OpenApplication {
                    app_id: "chrome".to_string(),
                    args: Vec::new(),
                },
                ActionKind::WaitForWindow {
                    app_id: "notepad".to_string(),
                    timeout_ms: 2000,
                },
                ActionKind::SearchWeb {
                    query: "React".to_string(),
                    browser_id: "chrome".to_string(),
                },
            ],
            false,
            &cancellation,
        );
        let original_id = plan.id;

        let cancel_handle = cancellation.clone();
        let stopper = tokio::spawn(async move {
            entered_wait.notified().await;
            cancel_handle.cancel_active("user stop")
        });

        let report = coordinator
            .execute_plan(&engine, TaskId(1), plan, &registry, &cancellation, &token)
            .await;
        let stop_gen = stopper.await.unwrap();
        assert!(stop_gen > token.generation);

        assert!(report.is_cancelled());
        assert_eq!(report.plan.state, WorkflowState::Cancelled);
        assert_eq!(report.plan.steps[0].state, WorkflowStepState::Completed);
        assert_eq!(report.plan.steps[1].state, WorkflowStepState::Cancelled);
        assert_eq!(report.plan.steps[2].state, WorkflowStepState::Resumable);
        assert_eq!(report.resumable_from_step, Some(2));
        assert!(coordinator.resumable_plan().is_some());

        // Only step 0 launched before Stop.
        assert_eq!(platform.calls_snapshot().len(), 1);

        // Now "Continue" resumes ONLY step 2 without re-running step 0!
        let resumed = coordinator
            .continue_resumable(&engine, TaskId(2), &registry, &cancellation)
            .await
            .expect("resumable workflow should exist");

        assert_ne!(resumed.workflow_id, original_id);
        assert!(resumed.is_completed());
        assert_eq!(resumed.plan.steps.len(), 1);
        assert_eq!(resumed.plan.steps[0].state, WorkflowStepState::Completed);
        assert!(matches!(
            resumed.plan.steps[0].action,
            ActionKind::SearchWeb { .. }
        ));
        assert!(coordinator.resumable_plan().is_none());

        // Total launches: step 0 once + step 2 once = 2 (step 0 was NOT re-run).
        let calls = platform.calls_snapshot();
        assert_eq!(calls.len(), 2);
        assert_eq!(
            calls[0],
            RecordedCall::Launch {
                exe: PathBuf::from(r"C:\MockApps\chrome.exe"),
                args: Vec::new(),
            }
        );
        match &calls[1] {
            RecordedCall::Launch { args, .. } => {
                assert!(args[0].contains("React"));
            }
            other => panic!("expected SearchWeb launch, got {other:?}"),
        }

        // Subsequent "Continue" returns None cleanly.
        assert!(
            coordinator
                .continue_resumable(&engine, TaskId(3), &registry, &cancellation)
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn cancel_active_before_step_2_preserves_resumable_and_continues_remaining_step() {
        let platform = MockPlatform::new();
        let engine = test_engine(platform.clone());
        let registry = test_registry();
        let cancellation = CancellationController::new();
        let mut coordinator = WorkflowCoordinator::new();

        // First pause an active 2-step workflow via cancel_active.
        let (paused_plan, paused_token) = coordinator.begin_workflow(
            "Open Chrome and search React",
            vec![
                ActionKind::OpenApplication {
                    app_id: "chrome".to_string(),
                    args: Vec::new(),
                },
                ActionKind::SearchWeb {
                    query: "React".to_string(),
                    browser_id: "chrome".to_string(),
                },
            ],
            false,
            &cancellation,
        );

        let new_gen = coordinator.cancel_active(&cancellation, "Stop");
        assert!(new_gen > paused_token.generation);
        assert!(paused_token.is_stale());
        assert!(coordinator.resumable_plan().is_some());

        // Even if the stale pre-stop plan arrives at execute_plan, no actions execute.
        let stale_report = coordinator
            .execute_plan(
                &engine,
                TaskId(1),
                paused_plan,
                &registry,
                &cancellation,
                &paused_token,
            )
            .await;
        assert!(stale_report.is_cancelled());
        assert_eq!(
            stale_report.plan.steps[0].state,
            WorkflowStepState::Resumable
        );
        assert_eq!(
            stale_report.plan.steps[1].state,
            WorkflowStepState::Resumable
        );
        assert_eq!(platform.calls_snapshot().len(), 0);

        let resumed = coordinator
            .continue_resumable(&engine, TaskId(2), &registry, &cancellation)
            .await
            .expect("paused steps should resume");
        assert!(resumed.is_completed());
        assert_eq!(platform.calls_snapshot().len(), 2);
        assert!(coordinator.resumable_plan().is_none());
    }

    #[tokio::test]
    async fn superseding_replacement_invalidates_obsolete_token_and_clears_resumable() {
        let platform = MockPlatform::new();
        let engine = test_engine(platform.clone());
        let registry = test_registry();
        let cancellation = CancellationController::new();
        let mut coordinator = WorkflowCoordinator::new();

        // Start Chrome workflow and stop it so it has resumable state.
        let (chrome_plan, chrome_token) = coordinator.begin_workflow(
            "Open Chrome and search React",
            vec![
                ActionKind::OpenApplication {
                    app_id: "chrome".to_string(),
                    args: Vec::new(),
                },
                ActionKind::SearchWeb {
                    query: "React".to_string(),
                    browser_id: "chrome".to_string(),
                },
            ],
            false,
            &cancellation,
        );
        coordinator.cancel_active(&cancellation, "Stop");
        assert!(coordinator.resumable_plan().is_some());

        // User corrects: "Actually, use Edge instead" (supersedes_active = true).
        let (edge_plan, edge_token) = coordinator.begin_workflow(
            "Actually, use Edge instead",
            vec![ActionKind::SearchWeb {
                query: "React".to_string(),
                browser_id: "edge".to_string(),
            }],
            true,
            &cancellation,
        );

        assert!(chrome_token.is_stale());
        assert!(!edge_token.is_stale());
        assert!(coordinator.is_superseded(chrome_plan.id, chrome_plan.generation));
        assert!(coordinator.resumable_plan().is_none());
        assert_eq!(coordinator.active_workflow_id(), Some(edge_plan.id));
        assert_eq!(coordinator.active_generation(), Some(edge_token.generation));

        // Late execution of the obsolete Chrome workflow must NOT run and must NOT become resumable.
        let stale_report = coordinator
            .execute_plan(
                &engine,
                TaskId(1),
                chrome_plan,
                &registry,
                &cancellation,
                &chrome_token,
            )
            .await;
        assert!(stale_report.is_cancelled());
        assert!(!stale_report.is_resumable());
        assert_eq!(
            stale_report.plan.steps[0].state,
            WorkflowStepState::Cancelled
        );
        assert_eq!(
            stale_report.plan.steps[1].state,
            WorkflowStepState::Cancelled
        );
        assert!(coordinator.resumable_plan().is_none());
        assert_eq!(coordinator.active_workflow_id(), Some(edge_plan.id));
        assert!(platform.calls_snapshot().is_empty());

        // Replacement Edge workflow executes cleanly.
        let edge_report = coordinator
            .execute_plan(
                &engine,
                TaskId(2),
                edge_plan,
                &registry,
                &cancellation,
                &edge_token,
            )
            .await;
        assert!(edge_report.is_completed());
        let calls = platform.calls_snapshot();
        assert_eq!(calls.len(), 1);
        match &calls[0] {
            RecordedCall::Launch { exe, args } => {
                assert_eq!(exe, &PathBuf::from(r"C:\MockApps\msedge.exe"));
                assert!(args[0].contains("React"));
            }
            other => panic!("expected Edge launch, got {other:?}"),
        }

        // "Continue" must NOT resurrect the superseded Chrome workflow.
        assert!(
            coordinator
                .continue_resumable(&engine, TaskId(3), &registry, &cancellation)
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn blocked_step_halts_with_failed_state_and_preserves_recoverable_state() {
        let platform = MockPlatform::new();
        let engine = test_engine(platform.clone());
        let registry = test_registry();
        let cancellation = CancellationController::new();
        let mut coordinator = WorkflowCoordinator::new();

        // Establish an earlier resumable workflow first.
        let (_paused, _paused_tok) = coordinator.begin_workflow(
            "Open Notepad",
            vec![ActionKind::OpenApplication {
                app_id: "notepad".to_string(),
                args: Vec::new(),
            }],
            false,
            &cancellation,
        );
        coordinator.cancel_active(&cancellation, "Stop");
        let saved_resumable_id = coordinator.resumable_plan().unwrap().id;

        // Now run a workflow whose second step is blocked by SafetyPolicy and has a third trailing step.
        let (plan, token) = coordinator.begin_workflow(
            "Open Chrome, run shell, then search",
            vec![
                ActionKind::OpenApplication {
                    app_id: "chrome".to_string(),
                    args: Vec::new(),
                },
                ActionKind::RunShellCommand {
                    command: "rm -rf /".to_string(),
                },
                ActionKind::SearchWeb {
                    query: "React".to_string(),
                    browser_id: "chrome".to_string(),
                },
            ],
            false,
            &cancellation,
        );

        let report = coordinator
            .execute_plan(&engine, TaskId(10), plan, &registry, &cancellation, &token)
            .await;

        assert!(report.is_failed());
        assert!(report.is_blocked());
        assert!(report.has_skipped());
        assert!(!report.is_cancelled());
        assert_eq!(report.plan.state, WorkflowState::Failed);
        assert!(report.task_report.blocked_reason.is_some());
        assert_eq!(report.plan.steps[0].state, WorkflowStepState::Completed);
        assert_eq!(report.plan.steps[1].state, WorkflowStepState::Blocked);
        assert_eq!(report.plan.steps[2].state, WorkflowStepState::Skipped);

        // Trailing step 2 never executed.
        assert_eq!(platform.calls_snapshot().len(), 1);

        // Recoverable state preserved: last_failed_plan recorded AND prior resumable_plan intact.
        assert_eq!(
            coordinator.last_failed_plan().map(|p| p.id),
            Some(report.workflow_id)
        );
        assert_eq!(
            coordinator.resumable_plan().map(|p| p.id),
            Some(saved_resumable_id)
        );
    }

    #[tokio::test]
    async fn step_timeout_halts_cleanly_without_waiting_full_window_timeout() {
        let platform = MockPlatform::new();
        let engine = test_engine(platform);
        let registry = test_registry();
        let cancellation = CancellationController::new();
        let mut coordinator = WorkflowCoordinator::new();

        let (plan, token) = coordinator.begin_workflow(
            "Wait for Notepad with tight timeout",
            vec![ActionKind::WaitForWindow {
                app_id: "notepad".to_string(),
                timeout_ms: 5000,
            }],
            false,
            &cancellation,
        );

        let report = coordinator
            .execute_plan_with_options(
                WorkflowDispatchEnv::new(&engine, &registry, &cancellation),
                TaskId(20),
                plan,
                &token,
                WorkflowExecutionOptions::new().with_step_timeout(Duration::from_millis(35)),
            )
            .await;

        assert!(report.is_failed());
        assert!(report.is_timed_out());
        assert_eq!(report.plan.steps[0].state, WorkflowStepState::TimedOut);
        assert!(
            report.plan.steps[0]
                .message
                .as_deref()
                .is_some_and(|m| m.contains("timed out"))
        );
    }

    #[tokio::test]
    async fn history_is_bounded_to_max_workflow_history() {
        let platform = MockPlatform::new();
        let engine = test_engine(platform);
        let registry = test_registry();
        let cancellation = CancellationController::new();
        let mut coordinator = WorkflowCoordinator::new();

        for idx in 1..=10u64 {
            let (plan, token) = coordinator.begin_workflow(
                format!("Open notepad #{idx}"),
                vec![ActionKind::OpenApplication {
                    app_id: "notepad".to_string(),
                    args: Vec::new(),
                }],
                false,
                &cancellation,
            );
            let report = coordinator
                .execute_plan(&engine, TaskId(idx), plan, &registry, &cancellation, &token)
                .await;
            assert!(report.is_completed());
        }

        assert_eq!(coordinator.history().len(), MAX_WORKFLOW_HISTORY);
        assert_eq!(
            coordinator.history().front().unwrap().utterance,
            "Open notepad #3"
        );
        assert_eq!(
            coordinator.history().back().unwrap().utterance,
            "Open notepad #10"
        );
    }

    #[tokio::test]
    async fn plain_open_chrome_skips_cdp_attach_and_uses_native_launch() {
        let platform = MockPlatform::new();
        let bc = Arc::new(crate::browser::BrowserController::new(200, 200));
        let engine = ExecutionEngine::with_browser_controller(
            Arc::clone(&platform),
            GeneralConfig::default(),
            SafetyConfig::default(),
            Arc::clone(&bc),
        );
        let registry = test_registry();
        let cancellation = CancellationController::new();
        let mut coordinator = WorkflowCoordinator::new();

        let (plan, token) = coordinator.begin_workflow(
            "Open Chrome".to_string(),
            vec![ActionKind::OpenApplication {
                app_id: "chrome".to_string(),
                args: Vec::new(),
            }],
            false,
            &cancellation,
        );
        let report = coordinator
            .execute_plan(&engine, TaskId(42), plan, &registry, &cancellation, &token)
            .await;

        assert!(
            report.is_completed(),
            "expected Open Chrome to complete: {report:?}"
        );
        assert!(
            !bc.is_active_session_for(Some("chrome")).await,
            "plain Open Chrome must not attach external CDP session prematurely"
        );
        assert!(
            platform
                .calls_snapshot()
                .iter()
                .any(|c| matches!(c, RecordedCall::Launch { exe, args: _ } if exe.to_string_lossy().contains("chrome.exe"))),
            "plain Open Chrome must fall back to native app focus/launch cleanly"
        );
    }

    #[tokio::test]
    async fn workflow_dependency_gate_and_bounded_readiness_retry_work_safely() {
        use std::sync::atomic::AtomicUsize;

        struct FlakyWindowPlatform {
            calls: AtomicUsize,
        }

        impl PlatformAutomation for FlakyWindowPlatform {
            fn capabilities(&self) -> PlatformCapabilities {
                PlatformCapabilities {
                    platform_name: "windows-flaky-mock",
                    can_launch_apps: false,
                    can_enumerate_windows: true,
                    can_focus_windows: true,
                    can_inject_input: false,
                    can_read_accessibility_tree: false,
                    can_capture_global_ptt: false,
                    notes: "retry-test",
                }
            }

            fn launch_application(
                &self,
                _exe: &std::path::Path,
                _args: &[String],
            ) -> Result<LaunchResult, AutomationError> {
                unreachable!()
            }

            fn open_folder(&self, _path: &std::path::Path) -> Result<(), AutomationError> {
                Ok(())
            }

            fn open_file(&self, _path: &std::path::Path) -> Result<(), AutomationError> {
                Ok(())
            }

            fn enumerate_windows(&self) -> Result<Vec<WindowInfo>, AutomationError> {
                let n = self.calls.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    return Ok(Vec::new());
                }
                Ok(vec![WindowInfo {
                    hwnd: 501,
                    pid: 888,
                    process_name: "notepad.exe".to_string(),
                    exe_path: None,
                    title: "Untitled - Notepad".to_string(),
                    class_name: "Notepad".to_string(),
                    is_visible: true,
                    is_minimized: false,
                    is_elevated: false,
                }])
            }

            fn foreground_window(&self) -> Result<Option<WindowInfo>, AutomationError> {
                Ok(Some(WindowInfo {
                    hwnd: 501,
                    pid: 888,
                    process_name: "notepad.exe".to_string(),
                    exe_path: None,
                    title: "Untitled - Notepad".to_string(),
                    class_name: "Notepad".to_string(),
                    is_visible: true,
                    is_minimized: false,
                    is_elevated: false,
                }))
            }

            fn focus_window(&self, _hwnd: isize) -> Result<WindowInfo, AutomationError> {
                Ok(self.foreground_window()?.unwrap())
            }

            fn close_window(&self, _hwnd: isize) -> Result<(), AutomationError> {
                Ok(())
            }

            fn type_text(
                &self,
                _text: &str,
                _expected: Option<&WindowQuery>,
            ) -> Result<(), AutomationError> {
                Ok(())
            }

            fn press_key(
                &self,
                _chord: &KeyChord,
                _expected: Option<&WindowQuery>,
            ) -> Result<(), AutomationError> {
                Ok(())
            }
        }

        let platform = Arc::new(FlakyWindowPlatform {
            calls: AtomicUsize::new(0),
        });
        let engine =
            ExecutionEngine::new(platform, GeneralConfig::default(), SafetyConfig::default());
        let reg = ApplicationRegistry::from_config(
            &ApplicationsConfig {
                applications: built_in_app_defaults(),
                folders: BTreeMap::new(),
            },
            &BTreeMap::new(),
        );
        let cancel = CancellationController::new();
        let mut coordinator = WorkflowCoordinator::new()
            .with_execution_options(WorkflowExecutionOptions::new().with_readiness_retries(2));

        let (plan, token) = coordinator.begin_workflow(
            "Focus notepad with retry",
            vec![ActionKind::FocusApplication {
                app_id: "notepad".to_string(),
            }],
            false,
            &cancel,
        );
        let report = coordinator
            .execute_plan(
                &engine,
                TaskId(55),
                plan.with_sequential_dependencies(),
                &reg,
                &cancel,
                &token,
            )
            .await;
        assert!(report.is_completed());
        assert_eq!(report.plan.steps[0].attempts, 2);

        // Explicit unmet dependency fails step cleanly without executing it.
        let (mut dep_plan, dep_tok) = coordinator.begin_workflow(
            "Dependent step guard",
            vec![ActionKind::ReadClipboard { max_chars: 100 }],
            false,
            &cancel,
        );
        dep_plan.steps[0].depends_on = Some(99);
        let dep_rep = coordinator
            .execute_plan(&engine, TaskId(56), dep_plan, &reg, &cancel, &dep_tok)
            .await;
        assert!(dep_rep.is_failed());
        assert!(
            dep_rep.task_report.outcomes[0]
                .message
                .contains("prerequisite step 99")
        );
    }
}
