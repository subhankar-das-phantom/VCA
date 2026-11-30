use crate::automation::platform::{PlatformAutomation, UiAutomationBackend};
use crate::interaction::contracts::{
    BackendKind, InteractionBackend, InteractionContext, InteractionError, InteractionFuture,
    InteractionOperation, InteractionResult, TargetDescriptor,
};
use std::sync::Arc;

/// Unified `InteractionBackend` backed by Windows UI Automation (`UiAutomationBackend`) and `PlatformAutomation`.
/// Keeps Windows COM/UIA execution isolated inside `crate::automation::windows::uia` (completed in Waves 1 & 2).
pub struct NativeUiaBackend<P: PlatformAutomation> {
    platform: Arc<P>,
}

impl<P: PlatformAutomation> NativeUiaBackend<P> {
    pub fn new(platform: Arc<P>) -> Self {
        Self { platform }
    }

    pub fn platform(&self) -> &Arc<P> {
        &self.platform
    }

    fn require_uia(&self) -> Result<&dyn UiAutomationBackend, InteractionError> {
        self.platform.uia_backend().ok_or_else(|| {
            InteractionError::Backend("UI Automation backend unavailable on this platform".into())
        })
    }
}

impl<P: PlatformAutomation + 'static> InteractionBackend for NativeUiaBackend<P> {
    fn backend_kind(&self) -> BackendKind {
        BackendKind::NativeUia
    }

    fn discover_targets<'a>(
        &'a self,
        ctx: &'a InteractionContext,
    ) -> InteractionFuture<'a, Result<Vec<TargetDescriptor>, InteractionError>> {
        Box::pin(async move {
            let _uia = self.require_uia()?;
            let _ = ctx;
            Err(InteractionError::Backend(
                "NativeUiaBackend::discover_targets awaits Wave 1 UIA discovery".into(),
            ))
        })
    }

    fn revalidate_target<'a>(
        &'a self,
        descriptor: &'a TargetDescriptor,
        ctx: &'a InteractionContext,
    ) -> InteractionFuture<'a, Result<TargetDescriptor, InteractionError>> {
        Box::pin(async move {
            let _uia = self.require_uia()?;
            let _ = (descriptor, ctx);
            Err(InteractionError::Backend(
                "NativeUiaBackend::revalidate_target awaits Wave 1 UIA discovery".into(),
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
            let _uia = self.require_uia()?;
            let _ = (descriptor, op, ctx);
            Err(InteractionError::Backend(
                "NativeUiaBackend::execute awaits Wave 2 pattern implementation".into(),
            ))
        })
    }
}
