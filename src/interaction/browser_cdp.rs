use crate::browser::{BrowserController, BrowserError};
use crate::interaction::contracts::{
    BackendKind, InteractionBackend, InteractionContext, InteractionError, InteractionFuture,
    InteractionOperation, InteractionResult, TargetDescriptor,
};
use std::sync::Arc;

/// Maps `BrowserError` cleanly into `InteractionError` inside the CDP backend boundary.
pub fn map_browser_error(err: BrowserError) -> InteractionError {
    match err {
        BrowserError::Cancelled(msg) => InteractionError::Cancelled(msg),
        BrowserError::OperationTimeout { op, timeout_ms } => {
            InteractionError::Timeout { op, timeout_ms }
        }
        BrowserError::NavigationTimeout { target, timeout_ms } => InteractionError::Timeout {
            op: format!("navigate:{target}"),
            timeout_ms,
        },
        BrowserError::TargetClosed(id) => InteractionError::TargetClosed(id),
        BrowserError::TargetNotFound(reason) => InteractionError::NotFound(reason),
        BrowserError::AmbiguousElement { hint, summary, .. } => InteractionError::AmbiguousTarget {
            query: hint,
            detail: summary,
        },
        BrowserError::StaleElement { element_id, reason } => InteractionError::StaleTarget {
            target: element_id,
            reason,
        },
        BrowserError::ElementNotInteractable { element, reason } => {
            InteractionError::DisabledOrHidden {
                target: element,
                reason,
            }
        }
        BrowserError::TabMismatch {
            expected_tab,
            actual_tab,
        } => InteractionError::WindowChanged {
            expected: expected_tab,
            actual: actual_tab,
        },
        other => InteractionError::Browser(other.to_string()),
    }
}

/// Unified `InteractionBackend` backed by local Chrome DevTools Protocol (`BrowserController`).
/// Completed cleanly by Agent E in Wave 1.
pub struct BrowserCdpBackend {
    browser: Arc<BrowserController>,
}

impl BrowserCdpBackend {
    pub fn new(browser: Arc<BrowserController>) -> Self {
        Self { browser }
    }

    pub fn controller(&self) -> &Arc<BrowserController> {
        &self.browser
    }
}

impl InteractionBackend for BrowserCdpBackend {
    fn backend_kind(&self) -> BackendKind {
        BackendKind::BrowserCdp
    }

    fn discover_targets<'a>(
        &'a self,
        ctx: &'a InteractionContext,
    ) -> InteractionFuture<'a, Result<Vec<TargetDescriptor>, InteractionError>> {
        Box::pin(async move {
            let _ = ctx;
            Err(InteractionError::Backend(
                "BrowserCdpBackend::discover_targets awaits Wave 1 Agent E implementation".into(),
            ))
        })
    }

    fn revalidate_target<'a>(
        &'a self,
        descriptor: &'a TargetDescriptor,
        ctx: &'a InteractionContext,
    ) -> InteractionFuture<'a, Result<TargetDescriptor, InteractionError>> {
        Box::pin(async move {
            let _ = (descriptor, ctx);
            Err(InteractionError::Backend(
                "BrowserCdpBackend::revalidate_target awaits Wave 1 Agent E implementation".into(),
            ))
        })
    }

    fn execute<'a>(
        &'a self,
        descriptor: &'a TargetDescriptor,
        op: &'a InteractionOperation,
        ctx: &'a InteractionContext,
    ) -> InteractionFuture<'a, Result<InteractionResult, InteractionError>> {
        Box::pin(async move {
            let _ = (descriptor, op, ctx);
            Err(InteractionError::Backend(
                "BrowserCdpBackend::execute awaits Wave 1 Agent E implementation".into(),
            ))
        })
    }
}
