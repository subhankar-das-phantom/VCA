use crate::automation::application::ApplicationRegistry;
use crate::automation::platform::PlatformAutomation;
use crate::browser::BrowserController;
use crate::config::SafetyConfig;
use crate::interaction::browser_cdp::BrowserCdpBackend;
use crate::interaction::contracts::{
    InteractionBackend, InteractionError, InteractionRequest, InteractionResult, TargetDescriptor,
};
use crate::interaction::native_uia::NativeUiaBackend;
use crate::interaction::resolver::TargetResolver;
use crate::safety::{SafetyPolicy, SafetyVerdict};
use std::sync::Arc;

/// Coordinates unified target discovery, resolution, contextual `SafetyPolicy` authorization,
/// pre-execution revalidation, and backend dispatch across UIA and CDP backends.
pub struct InteractionCoordinator<P: PlatformAutomation> {
    platform: Arc<P>,
    browser: Option<Arc<BrowserController>>,
}

impl<P: PlatformAutomation + 'static> InteractionCoordinator<P> {
    pub fn new(platform: Arc<P>, browser: Option<Arc<BrowserController>>) -> Self {
        Self { platform, browser }
    }

    pub async fn execute_request(
        &self,
        request: &InteractionRequest,
        safety: &SafetyConfig,
        registry: &ApplicationRegistry,
    ) -> Result<InteractionResult, InteractionError> {
        if request.context.token.is_stale() {
            return Err(InteractionError::Cancelled(
                "stale task token before interaction discovery".to_string(),
            ));
        }

        let backend = self.select_backend(request).await;
        let candidates = backend.discover_targets(&request.context).await?;
        let target: TargetDescriptor = TargetResolver::into_result(
            TargetResolver::resolve(&candidates, &request.target_hint, &request.operation),
            &request.target_hint.query,
        )?;

        match SafetyPolicy::evaluate_interaction(request, &target, safety, registry) {
            SafetyVerdict::Allowed => {}
            SafetyVerdict::Blocked { reason } => {
                return Err(InteractionError::UnsafeOrUnauthorized(format!(
                    "BLOCKED: {reason}"
                )));
            }
            SafetyVerdict::RequiresConfirmation { reason, summary } => {
                return Err(InteractionError::UnsafeOrUnauthorized(format!(
                    "CONFIRM: {summary} ({reason})"
                )));
            }
        }

        if request.context.token.is_stale() {
            return Err(InteractionError::Cancelled(
                "task cancelled after policy evaluation".to_string(),
            ));
        }

        let live_target = backend.revalidate_target(&target, &request.context).await?;
        backend
            .execute(&live_target, &request.operation, &request.context)
            .await
        // Revalidation + pattern execution run atomically on the verified target.
    }

    async fn select_backend(&self, request: &InteractionRequest) -> Box<dyn InteractionBackend> {
        let prefer_browser = match (&self.browser, &request.context.expected_app_id) {
            (Some(bc), Some(app)) => bc.is_active_session_for(Some(app)).await,
            (Some(bc), None) => bc.is_active_session_for(None).await,
            (None, _) => false,
        };
        if prefer_browser && let Some(ref bc) = self.browser {
            Box::new(BrowserCdpBackend::new(Arc::clone(bc)))
        } else {
            Box::new(NativeUiaBackend::new(Arc::clone(&self.platform)))
        }
    }
}
