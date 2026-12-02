//! Owned by Phase 5 Agent D (Bounded asynchronous CDP navigation & element readiness).

use crate::browser::discovery::{discover_elements_for_hint_with_transport, resolve_elements};
use crate::browser::errors::BrowserError;
use crate::browser::models::{
    BrowserConnectionState, BrowserElement, BrowserElementHint, BrowserTargetIdentity,
    BrowserWaitCondition, CdpTransport,
};
use crate::execution::cancellation::TaskToken;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::broadcast;
use tracing::debug;

const DEFAULT_CDP_CALL_TIMEOUT: Duration = Duration::from_secs(5);
const NAVIGATION_FALLBACK_POLL_MS: u64 = 50;

/// Bounded asynchronous browser readiness waiter over `CdpTransport` events and state polling.
#[derive(Clone)]
pub struct BrowserReadinessWaiter {
    transport: Arc<dyn CdpTransport>,
}

impl BrowserReadinessWaiter {
    pub fn new(transport: Arc<dyn CdpTransport>) -> Self {
        Self { transport }
    }

    pub fn transport(&self) -> &Arc<dyn CdpTransport> {
        &self.transport
    }

    /// Waits for page navigation completion via CDP `Page.*` events (`Page.loadEventFired`,
    /// `Page.frameStoppedLoading`, `Page.navigatedWithinDocument`) with `Page.getNavigationHistory`
    /// and `DOM.getDocument` fallback checks, strictly bounded by `timeout_ms` and `TaskToken`.
    pub async fn wait_for_navigation(
        &self,
        session_id: Option<&str>,
        target_url_hint: Option<&str>,
        timeout_ms: u64,
        token: &TaskToken,
    ) -> Result<(), BrowserError> {
        ensure_not_stale(token, "navigation wait cancelled before start")?;
        ensure_connected(self.transport.as_ref(), "wait_for_navigation")?;

        let mut events_rx = self.transport.subscribe_events();
        let target_label = target_url_hint.unwrap_or("page navigation").to_string();

        if let Some(hint) = target_url_hint
            && let Some(true) = self
                .check_url_fallback(session_id, hint, token, DEFAULT_CDP_CALL_TIMEOUT)
                .await?
        {
            return Ok(());
        }

        let started_at = Instant::now();
        let deadline = started_at + Duration::from_millis(timeout_ms.max(1));
        let poll_step = Duration::from_millis(NAVIGATION_FALLBACK_POLL_MS);

        loop {
            ensure_not_stale(token, "navigation wait cancelled")?;
            let now = Instant::now();
            if now >= deadline {
                return Err(BrowserError::NavigationTimeout {
                    target: target_label,
                    timeout_ms,
                });
            }

            let remaining = deadline - now;
            let wait_dur = if target_url_hint.is_some() {
                remaining.min(poll_step)
            } else {
                remaining
            };

            tokio::select! {
                _ = token.cancelled() => {
                    return Err(BrowserError::Cancelled("navigation wait interrupted".to_string()));
                }
                recv_res = events_rx.recv() => {
                    match recv_res {
                        Ok(event) => {
                            if !session_matches(session_id, event.session_id.as_deref()) {
                                continue;
                            }
                            match event.method.as_str() {
                                "Page.loadEventFired" | "Page.frameStoppedLoading" => {
                                    if let Some(hint) = target_url_hint {
                                        match self
                                            .check_url_fallback(
                                                session_id,
                                                hint,
                                                token,
                                                remaining.min(DEFAULT_CDP_CALL_TIMEOUT),
                                            )
                                            .await?
                                        {
                                            Some(false) => continue,
                                            Some(true) | None => return Ok(()),
                                        }
                                    }
                                    return Ok(());
                                }
                                "Page.navigatedWithinDocument" => {
                                    if let Some(hint) = target_url_hint {
                                        if let Some(url) = event.params.get("url").and_then(Value::as_str) {
                                            if url_matches_hint(url, hint) {
                                                return Ok(());
                                            }
                                            continue;
                                        }
                                        if let Some(false) = self
                                            .check_url_fallback(
                                                session_id,
                                                hint,
                                                token,
                                                remaining.min(DEFAULT_CDP_CALL_TIMEOUT),
                                            )
                                            .await?
                                        {
                                            continue;
                                        }
                                    }
                                    return Ok(());
                                }
                                _ => {}
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(skipped)) => {
                            debug!(skipped, "CDP event stream lagged during wait_for_navigation");
                            if let Some(hint) = target_url_hint
                                && let Some(true) = self
                                    .check_url_fallback(
                                        session_id,
                                        hint,
                                        token,
                                        remaining.min(DEFAULT_CDP_CALL_TIMEOUT),
                                    )
                                    .await?
                            {
                                return Ok(());
                            }
                        }
                        Err(broadcast::error::RecvError::Closed) => {
                            return Err(BrowserError::Disconnected(
                                "CDP event channel closed during navigation wait".to_string(),
                            ));
                        }
                    }
                }
                _ = tokio::time::sleep(wait_dur) => {
                    ensure_not_stale(token, "navigation wait cancelled after sleep")?;
                    if let Some(hint) = target_url_hint
                        && let Some(true) = self
                            .check_url_fallback(
                                session_id,
                                hint,
                                token,
                                Duration::from_millis(timeout_ms.max(1)).min(DEFAULT_CDP_CALL_TIMEOUT),
                            )
                            .await?
                    {
                        return Ok(());
                    }
                    if Instant::now() >= deadline {
                        return Err(BrowserError::NavigationTimeout {
                            target: target_label,
                            timeout_ms,
                        });
                    }
                }
            }
        }
    }

    /// Waits boundedly for `condition` (`LoadComplete`, `DomContentLoaded`, `UrlContains`,
    /// `ElementVisible`, or `ElementEnabled`) while respecting `TaskToken` cancellation.
    pub async fn wait_for_condition(
        &self,
        session_id: Option<&str>,
        target: &BrowserTargetIdentity,
        condition: &BrowserWaitCondition,
        timeout_ms: u64,
        poll_interval_ms: u64,
        token: &TaskToken,
    ) -> Result<Option<BrowserElement>, BrowserError> {
        ensure_not_stale(token, "condition wait cancelled before start")?;
        ensure_connected(self.transport.as_ref(), "wait_for_condition")?;

        match condition {
            BrowserWaitCondition::LoadComplete => {
                self.wait_for_event_condition(session_id, false, timeout_ms, token)
                    .await?;
                Ok(None)
            }
            BrowserWaitCondition::DomContentLoaded => {
                self.wait_for_event_condition(session_id, true, timeout_ms, token)
                    .await?;
                Ok(None)
            }
            BrowserWaitCondition::UrlContains(needle) => {
                self.wait_for_url_contains(session_id, needle, timeout_ms, poll_interval_ms, token)
                    .await?;
                Ok(None)
            }
            BrowserWaitCondition::ElementVisible(hint) => {
                let elem = self
                    .wait_for_element_state(
                        session_id,
                        target,
                        hint,
                        false,
                        timeout_ms,
                        poll_interval_ms,
                        token,
                    )
                    .await?;
                Ok(Some(elem))
            }
            BrowserWaitCondition::ElementEnabled(hint) => {
                let elem = self
                    .wait_for_element_state(
                        session_id,
                        target,
                        hint,
                        true,
                        timeout_ms,
                        poll_interval_ms,
                        token,
                    )
                    .await?;
                Ok(Some(elem))
            }
        }
    }

    async fn wait_for_event_condition(
        &self,
        session_id: Option<&str>,
        accept_dom_content_loaded: bool,
        timeout_ms: u64,
        token: &TaskToken,
    ) -> Result<(), BrowserError> {
        let mut events_rx = self.transport.subscribe_events();
        let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(1));
        let label = if accept_dom_content_loaded {
            "DomContentLoaded"
        } else {
            "LoadComplete"
        };

        loop {
            ensure_not_stale(token, "wait_for_condition cancelled")?;
            let now = Instant::now();
            if now >= deadline {
                return Err(BrowserError::NavigationTimeout {
                    target: label.to_string(),
                    timeout_ms,
                });
            }

            tokio::select! {
                _ = token.cancelled() => {
                    return Err(BrowserError::Cancelled(format!("{label} wait interrupted")));
                }
                recv_res = events_rx.recv() => {
                    match recv_res {
                        Ok(event) => {
                            if !session_matches(session_id, event.session_id.as_deref()) {
                                continue;
                            }
                            let matched = match event.method.as_str() {
                                "Page.loadEventFired" | "Page.frameStoppedLoading" => true,
                                "Page.domContentEventFired" => accept_dom_content_loaded,
                                _ => false,
                            };
                            if matched {
                                return Ok(());
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => {
                            return Err(BrowserError::Disconnected(
                                "CDP event channel closed during condition wait".to_string(),
                            ));
                        }
                    }
                }
                _ = tokio::time::sleep(deadline - now) => {
                    return Err(BrowserError::NavigationTimeout {
                        target: label.to_string(),
                        timeout_ms,
                    });
                }
            }
        }
    }

    async fn wait_for_url_contains(
        &self,
        session_id: Option<&str>,
        needle: &str,
        timeout_ms: u64,
        poll_interval_ms: u64,
        token: &TaskToken,
    ) -> Result<(), BrowserError> {
        let mut events_rx = self.transport.subscribe_events();
        let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(1));
        let poll = Duration::from_millis(poll_interval_ms.max(5));

        loop {
            ensure_not_stale(token, "UrlContains wait cancelled")?;
            let remaining = deadline.saturating_duration_since(Instant::now());
            if let Some(current_url) = self
                .fetch_current_url(
                    session_id,
                    token,
                    remaining
                        .max(Duration::from_millis(50))
                        .min(DEFAULT_CDP_CALL_TIMEOUT),
                )
                .await?
                && current_url.contains(needle)
            {
                return Ok(());
            }

            let now = Instant::now();
            if now >= deadline {
                return Err(BrowserError::NavigationTimeout {
                    target: format!("url containing '{needle}'"),
                    timeout_ms,
                });
            }

            let sleep_dur = (deadline - now).min(poll);
            tokio::select! {
                _ = token.cancelled() => {
                    return Err(BrowserError::Cancelled("UrlContains wait interrupted".to_string()));
                }
                recv_res = events_rx.recv() => {
                    if let Ok(event) = recv_res
                        && session_matches(session_id, event.session_id.as_deref())
                        && matches!(
                            event.method.as_str(),
                            "Page.navigatedWithinDocument" | "Page.frameNavigated"
                        )
                        && let Some(url) = event
                            .params
                            .get("url")
                            .or_else(|| event.params.get("frame").and_then(|f| f.get("url")))
                            .and_then(Value::as_str)
                        && url.contains(needle)
                    {
                        return Ok(());
                    }
                }
                _ = tokio::time::sleep(sleep_dur) => {}
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn wait_for_element_state(
        &self,
        session_id: Option<&str>,
        target: &BrowserTargetIdentity,
        hint: &BrowserElementHint,
        require_enabled: bool,
        timeout_ms: u64,
        poll_interval_ms: u64,
        token: &TaskToken,
    ) -> Result<BrowserElement, BrowserError> {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(1));
        let poll = Duration::from_millis(poll_interval_ms.max(5));
        let op_name = if require_enabled {
            format!("wait for enabled element '{}'", hint.query)
        } else {
            format!("wait for visible element '{}'", hint.query)
        };

        loop {
            ensure_not_stale(token, "element readiness wait cancelled")?;
            let remaining = deadline.saturating_duration_since(Instant::now());
            let call_timeout = remaining
                .max(Duration::from_millis(50))
                .min(DEFAULT_CDP_CALL_TIMEOUT);

            let elements = discover_elements_for_hint_with_transport(
                self.transport.as_ref(),
                session_id,
                target,
                Some(hint),
                Some(token),
                call_timeout,
            )
            .await?;

            // For ElementVisible, a visible but temporarily disabled element still satisfies visibility.
            let candidate_elements: Vec<BrowserElement> = if require_enabled {
                elements
            } else {
                elements
                    .into_iter()
                    .map(|mut e| {
                        if e.visible {
                            e.enabled = true;
                        }
                        e
                    })
                    .collect()
            };

            match resolve_elements(&candidate_elements, hint, target) {
                Ok(elem) => return Ok(elem),
                Err(err @ BrowserError::CrossOriginBlocked { .. })
                | Err(err @ BrowserError::AmbiguousElement { .. })
                | Err(err @ BrowserError::Cancelled(_))
                | Err(err @ BrowserError::Disconnected(_)) => return Err(err),
                Err(BrowserError::ElementNotInteractable { .. }) => {}
                Err(err) => return Err(err),
            }

            let now = Instant::now();
            if now >= deadline {
                return Err(BrowserError::OperationTimeout {
                    op: op_name,
                    timeout_ms,
                });
            }

            let sleep_dur = (deadline - now).min(poll);
            tokio::select! {
                _ = token.cancelled() => {
                    return Err(BrowserError::Cancelled("element readiness wait interrupted".to_string()));
                }
                _ = tokio::time::sleep(sleep_dur) => {}
            }
        }
    }

    async fn check_url_fallback(
        &self,
        session_id: Option<&str>,
        hint: &str,
        token: &TaskToken,
        timeout: Duration,
    ) -> Result<Option<bool>, BrowserError> {
        let Some(url) = self.fetch_current_url(session_id, token, timeout).await? else {
            return Ok(None);
        };
        Ok(Some(url_matches_hint(&url, hint)))
    }

    async fn fetch_current_url(
        &self,
        session_id: Option<&str>,
        token: &TaskToken,
        timeout: Duration,
    ) -> Result<Option<String>, BrowserError> {
        ensure_not_stale(token, "before Page.getNavigationHistory")?;
        match self
            .transport
            .send_command(
                session_id,
                "Page.getNavigationHistory",
                json!({}),
                Some(token),
                timeout,
            )
            .await
        {
            Ok(history) => {
                if let Some(entries) = history.get("entries").and_then(Value::as_array)
                    && !entries.is_empty()
                {
                    let idx = history
                        .get("currentIndex")
                        .and_then(Value::as_u64)
                        .map(|i| i as usize)
                        .unwrap_or_else(|| entries.len().saturating_sub(1));
                    if let Some(url) = entries
                        .get(idx)
                        .and_then(|e| e.get("url"))
                        .and_then(Value::as_str)
                        .filter(|u| !u.trim().is_empty())
                    {
                        return Ok(Some(url.to_string()));
                    }
                }
            }
            Err(BrowserError::ProtocolError {
                code: -32000,
                ref message,
                ..
            }) if message.to_ascii_lowercase().contains("not attached") => {
                debug!(
                    detail = %message,
                    "Page.getNavigationHistory reported transient mid-navigation detach; polling DOM/events"
                );
                return Ok(None);
            }
            Err(err) => return Err(err),
        }

        ensure_not_stale(token, "before DOM.getDocument fallback")?;
        let doc = match self
            .transport
            .send_command(
                session_id,
                "DOM.getDocument",
                json!({ "depth": 0 }),
                Some(token),
                timeout,
            )
            .await
        {
            Ok(doc) => doc,
            Err(BrowserError::ProtocolError {
                code: -32000,
                ref message,
                ..
            }) if message.to_ascii_lowercase().contains("not attached") => return Ok(None),
            Err(err) => return Err(err),
        };

        let url = doc
            .get("root")
            .and_then(|r| r.get("documentURL").or_else(|| r.get("URL")))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|u| !u.is_empty())
            .map(str::to_string);

        Ok(url)
    }
}

fn ensure_not_stale(token: &TaskToken, message: &str) -> Result<(), BrowserError> {
    if token.is_stale() {
        return Err(BrowserError::Cancelled(message.to_string()));
    }
    Ok(())
}

fn ensure_connected(transport: &dyn CdpTransport, op: &str) -> Result<(), BrowserError> {
    if matches!(
        transport.connection_state(),
        BrowserConnectionState::Disconnected | BrowserConnectionState::Closed
    ) {
        return Err(BrowserError::Disconnected(format!(
            "cannot execute '{op}' while browser transport is disconnected"
        )));
    }
    Ok(())
}

fn session_matches(expected: Option<&str>, actual: Option<&str>) -> bool {
    match (expected, actual) {
        (Some(exp), Some(act)) => exp == act,
        (Some(_), None) => true,
        (None, None) => true,
        (None, Some(_)) => false,
    }
}

fn url_matches_hint(actual_url: &str, hint: &str) -> bool {
    let actual = actual_url.trim();
    let expected = hint.trim();
    if expected.is_empty() {
        return !actual.is_empty();
    }
    actual == expected
        || actual.trim_end_matches('/') == expected.trim_end_matches('/')
        || actual.contains(expected)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser::models::{CdpEvent, MockCdpTransport};
    use crate::execution::cancellation::CancellationController;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn sample_target() -> BrowserTargetIdentity {
        BrowserTargetIdentity {
            target_id: "tab-1".to_string(),
            session_id: Some("sess-1".to_string()),
            origin: "https://example.com".to_string(),
            url: "https://example.com/".to_string(),
            title: "Example".to_string(),
        }
    }

    #[tokio::test]
    async fn wait_for_navigation_completes_on_load_event_and_history_fallback() {
        let mock = Arc::new(MockCdpTransport::new());
        let waiter = BrowserReadinessWaiter::new(mock.clone());
        let cancel = CancellationController::new();
        let token = cancel.begin_task(None);

        let emitter = mock.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            emitter.emit_event(CdpEvent {
                session_id: Some("sess-1".to_string()),
                method: "Page.loadEventFired".to_string(),
                params: json!({ "timestamp": 123.4 }),
            });
        });

        waiter
            .wait_for_navigation(
                Some("sess-1"),
                Some("https://example.com/search"),
                500,
                &token,
            )
            .await
            .expect("navigation should complete on Page.loadEventFired");

        // Fallback via Page.getNavigationHistory without event
        let history_mock = Arc::new(MockCdpTransport::new());
        history_mock.push_response(
            "Page.getNavigationHistory",
            Ok(json!({
                "currentIndex": 1,
                "entries": [
                    { "url": "https://example.com/" },
                    { "url": "https://example.com/results?q=rust" }
                ]
            })),
        );
        let history_waiter = BrowserReadinessWaiter::new(history_mock);
        history_waiter
            .wait_for_navigation(Some("sess-1"), Some("results?q=rust"), 200, &token)
            .await
            .expect("navigation should complete via Page.getNavigationHistory fallback");
    }

    #[tokio::test]
    async fn wait_for_navigation_times_out_and_honors_instant_cancellation() {
        let mock = Arc::new(MockCdpTransport::new());
        let waiter = BrowserReadinessWaiter::new(mock);
        let cancel = CancellationController::new();
        let token = cancel.begin_task(None);

        let timeout_err = waiter
            .wait_for_navigation(Some("sess-1"), Some("https://example.com/slow"), 40, &token)
            .await
            .unwrap_err();
        assert!(matches!(
            timeout_err,
            BrowserError::NavigationTimeout { .. }
        ));

        // Instant TaskToken cancellation interrupts a long wait cleanly
        let cancel_clone = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(15)).await;
            cancel_clone.cancel_active("user requested stop");
        });

        let started = Instant::now();
        let cancel_err = waiter
            .wait_for_navigation(Some("sess-1"), None, 10_000, &token)
            .await
            .unwrap_err();
        assert!(matches!(cancel_err, BrowserError::Cancelled(_)));
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "cancellation should wake immediately without waiting full timeout"
        );
    }

    #[tokio::test]
    async fn wait_for_condition_polls_until_element_visible_and_enabled() {
        let mock = Arc::new(MockCdpTransport::new());
        let polls = Arc::new(AtomicUsize::new(0));
        let polls_clone = polls.clone();

        mock.set_handler(move |_sess, method, _params| {
            if method == "Accessibility.getFullAXTree" {
                let attempt = polls_clone.fetch_add(1, Ordering::SeqCst) + 1;
                if attempt < 3 {
                    // First two polls: button is hidden/disabled
                    return Ok(json!({
                        "nodes": [
                            {
                                "nodeId": "1",
                                "role": { "value": "button" },
                                "name": { "value": "Continue" },
                                "backendDOMNodeId": 77,
                                "properties": [
                                    { "name": "hidden", "value": { "value": true } },
                                    { "name": "disabled", "value": { "value": true } }
                                ]
                            }
                        ]
                    }));
                }
                return Ok(json!({
                    "nodes": [
                        {
                            "nodeId": "1",
                            "role": { "value": "button" },
                            "name": { "value": "Continue" },
                            "backendDOMNodeId": 77
                        }
                    ]
                }));
            }
            Ok(json!({}))
        });

        let waiter = BrowserReadinessWaiter::new(mock);
        let cancel = CancellationController::new();
        let token = cancel.begin_task(None);
        let target = sample_target();

        let elem = waiter
            .wait_for_condition(
                Some("sess-1"),
                &target,
                &BrowserWaitCondition::ElementEnabled(BrowserElementHint::for_query(
                    "Continue button",
                )),
                500,
                10,
                &token,
            )
            .await
            .expect("polling should succeed once button becomes visible & enabled")
            .expect("element condition should return matched BrowserElement");

        assert_eq!(elem.backend_node_id, 77);
        assert!(polls.load(Ordering::SeqCst) >= 3);
    }

    #[tokio::test]
    async fn wait_for_condition_url_contains_and_element_visible_timeout() {
        let mock = Arc::new(MockCdpTransport::new());
        mock.push_response(
            "Page.getNavigationHistory",
            Ok(json!({
                "currentIndex": 0,
                "entries": [{ "url": "https://example.com/login" }]
            })),
        );
        mock.push_response(
            "Page.getNavigationHistory",
            Ok(json!({
                "currentIndex": 0,
                "entries": [{ "url": "https://example.com/dashboard" }]
            })),
        );

        let waiter = BrowserReadinessWaiter::new(mock);
        let cancel = CancellationController::new();
        let token = cancel.begin_task(None);
        let target = sample_target();

        let res = waiter
            .wait_for_condition(
                Some("sess-1"),
                &target,
                &BrowserWaitCondition::UrlContains("/dashboard".to_string()),
                300,
                10,
                &token,
            )
            .await
            .expect("UrlContains should succeed on second poll");
        assert!(res.is_none());

        // ElementVisible times out cleanly when element never appears
        let empty_mock = Arc::new(MockCdpTransport::new());
        let empty_waiter = BrowserReadinessWaiter::new(empty_mock);
        let err = empty_waiter
            .wait_for_condition(
                Some("sess-1"),
                &target,
                &BrowserWaitCondition::ElementVisible(BrowserElementHint::for_query(
                    "Missing Button",
                )),
                40,
                10,
                &token,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, BrowserError::OperationTimeout { .. }));
    }

    #[tokio::test]
    async fn wait_for_condition_dom_content_loaded_and_visible_while_disabled() {
        let mock = Arc::new(MockCdpTransport::new());
        let waiter = BrowserReadinessWaiter::new(mock.clone());
        let cancel = CancellationController::new();
        let token = cancel.begin_task(None);
        let target = sample_target();

        let emitter = mock.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(15)).await;
            emitter.emit_event(CdpEvent {
                session_id: Some("sess-1".to_string()),
                method: "Page.domContentEventFired".to_string(),
                params: json!({ "timestamp": 55.0 }),
            });
        });

        let res = waiter
            .wait_for_condition(
                Some("sess-1"),
                &target,
                &BrowserWaitCondition::DomContentLoaded,
                300,
                10,
                &token,
            )
            .await
            .expect("DomContentLoaded should resolve on Page.domContentEventFired");
        assert!(res.is_none());

        // ElementVisible succeeds even when button is visible=true & enabled=false
        mock.push_response(
            "Accessibility.getFullAXTree",
            Ok(json!({
                "nodes": [
                    {
                        "nodeId": "1",
                        "role": { "value": "button" },
                        "name": { "value": "Submit" },
                        "backendDOMNodeId": 88,
                        "properties": [
                            { "name": "disabled", "value": { "value": true } }
                        ]
                    }
                ]
            })),
        );
        let vis = waiter
            .wait_for_condition(
                Some("sess-1"),
                &target,
                &BrowserWaitCondition::ElementVisible(BrowserElementHint::for_query(
                    "Submit button",
                )),
                200,
                10,
                &token,
            )
            .await
            .expect("ElementVisible should succeed for visible disabled button")
            .expect("should return BrowserElement");
        assert_eq!(vis.backend_node_id, 88);
    }
}
