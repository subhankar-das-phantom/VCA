use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio_util::sync::CancellationToken;

/// Coordinates generation-stamped task cancellation so stale actions never execute
/// after "Stop" or contextual corrections like "No, use Edge instead".
#[derive(Debug, Clone)]
pub struct CancellationController {
    generation: Arc<AtomicU64>,
    inner: Arc<std::sync::Mutex<ActiveTokenState>>,
}

#[derive(Debug)]
struct ActiveTokenState {
    active_token: CancellationToken,
    last_cancel_reason: Option<String>,
}

impl Default for CancellationController {
    fn default() -> Self {
        Self::new()
    }
}

impl CancellationController {
    pub fn new() -> Self {
        Self {
            generation: Arc::new(AtomicU64::new(1)),
            inner: Arc::new(std::sync::Mutex::new(ActiveTokenState {
                active_token: CancellationToken::new(),
                last_cancel_reason: None,
            })),
        }
    }

    /// Returns the current monotonic task generation epoch.
    pub fn current_generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// Begins a new task epoch, optionally superseding any previous active task.
    pub fn begin_task(&self, supersede_reason: Option<&str>) -> TaskToken {
        let mut guard = self
            .inner
            .lock()
            .expect("cancellation mutex poisoned unexpectedly");
        if let Some(reason) = supersede_reason {
            guard.last_cancel_reason = Some(reason.to_string());
        }
        guard.active_token.cancel();
        let next_gen = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
        let new_token = CancellationToken::new();
        guard.active_token = new_token.clone();

        TaskToken {
            generation: next_gen,
            current_generation: Arc::clone(&self.generation),
            token: new_token,
        }
    }

    /// Cancels the active task immediately and advances the generation epoch so
    /// any queued or delayed work from older tasks becomes permanently stale.
    pub fn cancel_active(&self, reason: impl Into<String>) -> u64 {
        let reason_str = reason.into();
        let mut guard = self
            .inner
            .lock()
            .expect("cancellation mutex poisoned unexpectedly");
        guard.last_cancel_reason = Some(reason_str);
        guard.active_token.cancel();
        let next_gen = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
        guard.active_token = CancellationToken::new();
        next_gen
    }

    pub fn last_cancel_reason(&self) -> Option<String> {
        self.inner
            .lock()
            .expect("cancellation mutex poisoned unexpectedly")
            .last_cancel_reason
            .clone()
    }
}

/// Handle bound to one task/action instance, checked before every dispatch and poll step.
#[derive(Debug, Clone)]
pub struct TaskToken {
    pub generation: u64,
    current_generation: Arc<AtomicU64>,
    pub token: CancellationToken,
}

impl TaskToken {
    /// Returns true if explicitly cancelled OR superseded by a newer generation.
    pub fn is_stale(&self) -> bool {
        self.token.is_cancelled()
            || self.current_generation.load(Ordering::Acquire) != self.generation
    }

    /// Awaits cancellation signal cleanly inside async waits.
    pub async fn cancelled(&self) {
        self.token.cancelled().await;
    }
}
