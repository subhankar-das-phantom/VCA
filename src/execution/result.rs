use crate::automation::platform::AutomationError;
use crate::browser::BrowserError;
use crate::diagnostics::ActionLatencyBreakdown;
use crate::execution::action::{
    ActionOutcomeClass, ActionRecord, ExecutionLifecycle, TaskId, VerificationStatus,
};
use crate::interaction::InteractionError;
use thiserror::Error;

/// Errors returned by the VCA execution engine.
#[derive(Debug, Error)]
pub enum ExecutionError {
    #[error("action cancelled: {0}")]
    Cancelled(String),

    #[error("action blocked by safety policy: {0}")]
    BlockedByPolicy(String),

    #[error("action requires explicit user confirmation: {0}")]
    ConfirmationRequired(String),

    #[error("validation error: {0}")]
    Validation(String),

    #[error(transparent)]
    Automation(#[from] AutomationError),

    #[error(transparent)]
    Browser(#[from] BrowserError),

    #[error(transparent)]
    Interaction(#[from] InteractionError),
}

/// Result summary for one executed action.
#[derive(Debug, Clone)]
pub struct ActionOutcome {
    pub record: ActionRecord,
    pub message: String,
    pub latencies: ActionLatencyBreakdown,
}

impl ActionOutcome {
    pub fn is_completed(&self) -> bool {
        matches!(self.record.lifecycle, ExecutionLifecycle::Completed)
    }

    pub fn is_cancelled(&self) -> bool {
        matches!(self.record.lifecycle, ExecutionLifecycle::Cancelled { .. })
    }

    pub fn classification(&self) -> ActionOutcomeClass {
        match &self.record.lifecycle {
            ExecutionLifecycle::Completed => ActionOutcomeClass::Completed,
            ExecutionLifecycle::Cancelled { .. } => ActionOutcomeClass::Cancelled,
            ExecutionLifecycle::Failed { error } => {
                if let VerificationStatus::Failed { ref reason } = self.record.verification {
                    if reason.starts_with("CONFIRM:") {
                        return ActionOutcomeClass::ConfirmationRequired;
                    }
                    if reason.starts_with("BLOCKED:")
                        || reason.starts_with("action blocked by safety policy:")
                    {
                        return ActionOutcomeClass::Blocked;
                    }
                }
                let lower = error.to_ascii_lowercase();
                if lower.contains("timed out") || lower.contains("timeout expired") {
                    ActionOutcomeClass::TimedOut
                } else {
                    ActionOutcomeClass::Failed
                }
            }
            _ if matches!(self.record.verification, VerificationStatus::Skipped { .. }) => {
                ActionOutcomeClass::Skipped
            }
            _ => ActionOutcomeClass::Failed,
        }
    }

    pub fn is_blocked(&self) -> bool {
        self.classification() == ActionOutcomeClass::Blocked
    }

    pub fn is_timed_out(&self) -> bool {
        self.classification() == ActionOutcomeClass::TimedOut
    }

    pub fn is_skipped(&self) -> bool {
        self.classification() == ActionOutcomeClass::Skipped
    }

    pub fn is_confirmation_required(&self) -> bool {
        self.classification() == ActionOutcomeClass::ConfirmationRequired
    }

    pub fn is_failed(&self) -> bool {
        matches!(
            self.classification(),
            ActionOutcomeClass::Failed
                | ActionOutcomeClass::Blocked
                | ActionOutcomeClass::TimedOut
                | ActionOutcomeClass::ConfirmationRequired
        )
    }

    pub fn verification(&self) -> &VerificationStatus {
        &self.record.verification
    }
}

/// Counts of outcomes by structured classification for a `TaskReport`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TaskReportOutcomeCounts {
    pub completed: usize,
    pub failed: usize,
    pub blocked: usize,
    pub timed_out: usize,
    pub cancelled: usize,
    pub skipped: usize,
    pub confirmation_required: usize,
}

/// Aggregated result of executing a planned task.
#[derive(Debug, Clone)]
pub struct TaskReport {
    pub task_id: TaskId,
    pub generation: u64,
    pub outcomes: Vec<ActionOutcome>,
    pub cancelled: bool,
    pub blocked_reason: Option<String>,
    pub confirmation_prompt: Option<String>,
}

impl TaskReport {
    pub fn is_timed_out(&self) -> bool {
        self.outcomes.iter().any(ActionOutcome::is_timed_out)
    }

    pub fn is_blocked(&self) -> bool {
        self.blocked_reason.is_some() || self.outcomes.iter().any(ActionOutcome::is_blocked)
    }

    pub fn has_skipped(&self) -> bool {
        self.outcomes.iter().any(ActionOutcome::is_skipped)
    }

    pub fn outcome_counts(&self) -> TaskReportOutcomeCounts {
        let mut counts = TaskReportOutcomeCounts::default();
        for o in &self.outcomes {
            match o.classification() {
                ActionOutcomeClass::Completed => counts.completed += 1,
                ActionOutcomeClass::Failed => counts.failed += 1,
                ActionOutcomeClass::Blocked => counts.blocked += 1,
                ActionOutcomeClass::TimedOut => counts.timed_out += 1,
                ActionOutcomeClass::Cancelled => counts.cancelled += 1,
                ActionOutcomeClass::Skipped => counts.skipped += 1,
                ActionOutcomeClass::ConfirmationRequired => counts.confirmation_required += 1,
            }
        }
        counts
    }
}
