use crate::automation::application::ApplicationRegistry;
use crate::automation::platform::PlatformAutomation;
use crate::browser::{BrowserController, BrowserKind};
use crate::config::SafetyConfig;
use crate::interaction::browser_cdp::BrowserCdpBackend;
use crate::interaction::contracts::{
    BackendKind, InteractionAuthorization, InteractionBackend, InteractionContext,
    InteractionError, InteractionOperation, InteractionRequest, InteractionResult,
    TargetDescriptor, TargetHint, TargetKind,
};
use crate::interaction::native_uia::NativeUiaBackend;
use crate::interaction::resolver::{
    TargetResolver, matches_descriptor_tokens, strip_kind_suffix_words,
};
use crate::safety::{SafetyPolicy, SafetyVerdict};
use std::sync::Arc;

/// Coordinates unified target discovery, resolution, contextual `SafetyPolicy` authorization,
/// pre-execution revalidation, and backend dispatch across UIA and CDP backends.
pub struct InteractionCoordinator<P: PlatformAutomation> {
    platform: Arc<P>,
    browser: Option<Arc<BrowserController>>,
}

impl<P: PlatformAutomation> InteractionCoordinator<P> {
    pub fn new(platform: Arc<P>, browser: Option<Arc<BrowserController>>) -> Self {
        Self { platform, browser }
    }

    pub async fn execute_request(
        &self,
        request: &InteractionRequest,
        safety: &SafetyConfig,
        registry: &ApplicationRegistry,
    ) -> Result<InteractionResult, InteractionError> {
        self.execute_request_with_auth_upgrade(request, safety, registry, |_| None)
            .await
    }

    /// Executes an `InteractionRequest`, allowing a caller with a verified workflow-bound confirmation
    /// to upgrade `context.authorization` specifically for the resolved target descriptor.
    pub async fn execute_request_with_auth_upgrade<F>(
        &self,
        request: &InteractionRequest,
        safety: &SafetyConfig,
        registry: &ApplicationRegistry,
        upgrade_auth: F,
    ) -> Result<InteractionResult, InteractionError>
    where
        F: FnOnce(&TargetDescriptor) -> Option<InteractionAuthorization>,
    {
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
        )
        .map_err(|err| match err {
            InteractionError::NotFound(reason)
                if backend.backend_kind() == crate::interaction::contracts::BackendKind::NativeUia =>
            {
                if let Ok(Some(fg)) = self.platform.foreground_window() {
                    if is_browser_process(&fg.process_name) {
                        return InteractionError::NotFound(format!(
                            "{reason} (webpage elements inside Chrome/Edge are hidden from Windows UIA without local CDP—open chrome://inspect/#remote-debugging once in Chrome to enable live page interaction inside your logged-in tabs)"
                        ));
                    }
                    let browser_open = self
                        .platform
                        .enumerate_windows()
                        .ok()
                        .is_some_and(|wins| wins.iter().any(|w| w.is_visible && is_browser_process(&w.process_name)));
                    if browser_open {
                        return InteractionError::NotFound(format!(
                            "{reason} (active window is '{}'; focus Chrome/Edge or say 'open chrome then ...' to target the browser)",
                            fg.process_name
                        ));
                    }
                }
                InteractionError::NotFound(reason)
            }
            other => other,
        })?;

        let mut evaluated_request = request.clone();
        if let Some(auth) = upgrade_auth(&target) {
            evaluated_request.context.authorization = auth;
        }

        match SafetyPolicy::evaluate_interaction(&evaluated_request, &target, safety, registry) {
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

        if evaluated_request.context.token.is_stale() {
            return Err(InteractionError::Cancelled(
                "task cancelled after policy evaluation".to_string(),
            ));
        }

        let live_target = backend
            .revalidate_target(&target, &evaluated_request.context)
            .await?;
        backend
            .execute(
                &live_target,
                &evaluated_request.operation,
                &evaluated_request.context,
            )
            .await
    }

    /// Read-only inspection of visible UI controls across UIA desktop windows and live CDP browser tabs.
    pub async fn inspect_targets(
        &self,
        ctx: &InteractionContext,
        filter_kind: Option<TargetKind>,
        query: Option<&str>,
    ) -> Result<(BackendKind, Vec<TargetDescriptor>), InteractionError> {
        if ctx.token.is_stale() {
            return Err(InteractionError::Cancelled(
                "stale task token before inspect_targets".to_string(),
            ));
        }

        let probe_req = InteractionRequest {
            operation: InteractionOperation::Focus,
            target_hint: TargetHint::default(),
            context: ctx.clone(),
        };
        let backend = self.select_backend(&probe_req).await;
        let kind = backend.backend_kind();

        let candidates = if kind == BackendKind::NativeUia
            && let Some(hwnd) = ctx.expected_window_hwnd
        {
            let windows = self
                .platform
                .enumerate_windows()
                .map_err(InteractionError::Automation)?;
            if let Some(win) = windows.into_iter().find(|w| w.hwnd == hwnd && w.is_visible) {
                NativeUiaBackend::new(Arc::clone(&self.platform))
                    .discover_targets_readonly_window(&win, ctx)?
            } else {
                backend.discover_targets(ctx).await?
            }
        } else {
            backend.discover_targets(ctx).await?
        };

        let query_trimmed = query.map(str::trim).filter(|q| !q.is_empty());
        let query_clean = query_trimmed.map(strip_kind_suffix_words);
        let filtered = candidates
            .into_iter()
            .filter(|c| c.is_visible)
            .filter(|c| filter_kind.is_none_or(|k| c.kind == k))
            .filter(|c| match query_trimmed {
                None => true,
                Some(q) => {
                    matches_descriptor_tokens(c, q)
                        || query_clean
                            .as_deref()
                            .is_some_and(|cq| !cq.is_empty() && matches_descriptor_tokens(c, cq))
                }
            })
            .collect();

        Ok((kind, filtered))
    }

    async fn select_backend<'a>(
        &'a self,
        request: &InteractionRequest,
    ) -> Box<dyn InteractionBackend + 'a> {
        let Some(ref bc) = self.browser else {
            return Box::new(NativeUiaBackend::new(Arc::clone(&self.platform)));
        };

        if let Some(ref app) = request.context.expected_app_id {
            if is_browser_app_id(app) {
                if bc.is_active_session_for(Some(app)).await {
                    return Box::new(BrowserCdpBackend::new(Arc::clone(bc)));
                }
                if let Some(kind) = BrowserKind::from_app_id(app)
                    && matches!(
                        bc.try_connect_existing(kind, &request.context.token).await,
                        Ok(Some(_))
                    )
                {
                    return Box::new(BrowserCdpBackend::new(Arc::clone(bc)));
                }
            }
            return Box::new(NativeUiaBackend::new(Arc::clone(&self.platform)));
        }

        // With no explicit expected_app_id, inspect the active OS foreground window:
        // if a non-browser desktop app or modal dialog (e.g. Notepad Save dialog) is focused,
        // never route desktop interactions to CDP (except VCA's own overlay UI when Chrome is live).
        if let Ok(Some(fg)) = self.platform.foreground_window() {
            if !is_browser_process(&fg.process_name) {
                if is_vca_process(&fg.process_name) {
                    let chrome_open = bc.is_active_session_for(None).await
                        || self.platform.enumerate_windows().ok().is_some_and(|wins| {
                            wins.iter()
                                .any(|w| w.is_visible && is_browser_process(&w.process_name))
                        });
                    if chrome_open
                        && (matches!(
                            bc.connect_for_page_action(BrowserKind::Chrome, &request.context.token)
                                .await,
                            Ok(true)
                        ) || bc.is_active_session_for(None).await)
                    {
                        return Box::new(BrowserCdpBackend::new(Arc::clone(bc)));
                    }
                }
                return Box::new(NativeUiaBackend::new(Arc::clone(&self.platform)));
            }
            if let Some(kind) = browser_kind_from_process(&fg.process_name)
                && matches!(
                    bc.connect_for_page_action(kind, &request.context.token)
                        .await,
                    Ok(true)
                )
            {
                return Box::new(BrowserCdpBackend::new(Arc::clone(bc)));
            }
        }

        if bc.is_active_session_for(None).await {
            Box::new(BrowserCdpBackend::new(Arc::clone(bc)))
        } else {
            Box::new(NativeUiaBackend::new(Arc::clone(&self.platform)))
        }
    }
}

fn browser_kind_from_process(process_name: &str) -> Option<BrowserKind> {
    let lower = process_name.trim().to_ascii_lowercase();
    if lower.contains("chrome") {
        Some(BrowserKind::Chrome)
    } else if lower.contains("msedge") || lower.contains("edge") {
        Some(BrowserKind::Edge)
    } else {
        None
    }
}

fn is_browser_app_id(app_id: &str) -> bool {
    matches!(
        app_id.trim().to_ascii_lowercase().as_str(),
        "chrome" | "edge" | "msedge" | "firefox" | "brave"
    )
}

pub(crate) fn is_browser_process(process_name: &str) -> bool {
    let lower = process_name.trim().to_ascii_lowercase();
    lower.contains("chrome")
        || lower.contains("msedge")
        || lower.contains("firefox")
        || lower.contains("brave")
}

pub(crate) fn is_vca_process(process_name: &str) -> bool {
    let lower = process_name.trim().to_ascii_lowercase();
    lower == "vca.exe" || lower == "vca"
}
