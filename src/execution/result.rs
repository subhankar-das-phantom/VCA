use crate::automation::platform::AutomationError;
use crate::browser::BrowserError;
use crate::diagnostics::ActionLatencyBreakdown;
use crate::execution::action::{ActionRecord, ExecutionLifecycle, TaskId, VerificationStatus};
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

    pub fn verification(&self) -> &VerificationStatus {
        &self.record.verification
    }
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
