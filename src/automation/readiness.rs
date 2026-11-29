use crate::automation::platform::{AutomationError, PlatformAutomation, WindowInfo, WindowQuery};
use crate::execution::cancellation::TaskToken;
use std::time::{Duration, Instant};

/// Result of waiting for a target window/process to become ready and optionally focused.
#[derive(Debug, Clone)]
pub struct ReadinessVerification {
    pub window: WindowInfo,
    pub focus_verified: bool,
    pub elapsed_ms: f64,
}

/// Asynchronous bounded readiness waiter and process-identity verifier.
/// Expanded by Phase 4 Agent B.
pub struct WindowReadinessTracker;

impl WindowReadinessTracker {
    /// Waits for a visible window matching `query` within `timeout_ms` while checking `token`.
    pub async fn wait_for_ready<P: PlatformAutomation>(
        platform: &P,
        query: &WindowQuery,
        timeout_ms: u64,
        poll_interval_ms: u64,
        token: &TaskToken,
    ) -> Result<ReadinessVerification, AutomationError> {
        let t0 = Instant::now();
        let deadline = t0 + Duration::from_millis(timeout_ms.max(1));
        let poll = Duration::from_millis(poll_interval_ms.max(10));

        loop {
            if token.is_stale() {
                return Err(AutomationError::UiaCancelled(
                    "window readiness wait cancelled".to_string(),
                ));
            }
            if let Some(win) = platform.find_window(query)? {
                return Ok(ReadinessVerification {
                    window: win,
                    focus_verified: false,
                    elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
                });
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(AutomationError::WaitTimeout {
                    target: query.app_id.clone(),
                    timeout_ms,
                });
            }
            let sleep_dur = (deadline - now).min(poll);
            tokio::select! {
                _ = token.cancelled() => {
                    return Err(AutomationError::UiaCancelled(
                        "window readiness wait interrupted".to_string(),
                    ));
                }
                _ = tokio::time::sleep(sleep_dur) => {}
            }
        }
    }
}
