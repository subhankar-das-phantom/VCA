//! Owned by main coordinator: isolated CDP browser controller bridging `BrowserManager`,
//! `CdpClient`, `BrowserNavigator`, `BrowserTargetManager`, `BrowserElementDiscovery`,
//! `BrowserReadinessWaiter`, and `BrowserInteractor` for `ExecutionEngine`.

use crate::automation::application::ApplicationRegistry;
use crate::browser::browser_manager::BrowserManager;
use crate::browser::client::CdpClient;
use crate::browser::discovery::BrowserElementDiscovery;
use crate::browser::errors::BrowserError;
use crate::browser::interaction::BrowserInteractor;
use crate::browser::models::{
    BrowserConnectionState, BrowserElementHint, BrowserKind, BrowserLaunchConfig,
    BrowserOperationResult, BrowserSession, BrowserTab, BrowserTarget, BrowserTargetIdentity,
    BrowserWaitCondition, CdpTransport, extract_origin,
};
use crate::browser::navigation::{BrowserNavigator, build_search_url};
use crate::browser::readiness::BrowserReadinessWaiter;
use crate::browser::targets::BrowserTargetManager;
use crate::browser::transport::{BrowserTransportKind, NativeMessagingCdpTransport};
use crate::execution::action::ScrollDirection;
use crate::execution::cancellation::TaskToken;
use crate::native_messaging::DEFAULT_PIPE_NAME;
use crate::safety::{QuarantinedText, UntrustedDataGuard, UntrustedSource};
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::Mutex;

const TAB_PROBE_TIMEOUT: Duration = Duration::from_millis(750);
const MAX_TARGET_PROBES: usize = 4;

#[derive(Default)]
struct ControllerState {
    manager: Option<BrowserManager>,
    transport: Option<Arc<dyn CdpTransport>>,
    transport_kind: Option<BrowserTransportKind>,
    browser: Option<BrowserKind>,
    cdp_session_id: Option<String>,
    active_target: Option<BrowserTargetIdentity>,
    active_element_hint: Option<BrowserElementHint>,
    active_tab_incognito: bool,
}

/// High-level async CDP controller scoped per `ExecutionEngine` / `VcaSession` instance.
pub struct BrowserController {
    state: Mutex<ControllerState>,
    connect_timeout: Duration,
    op_timeout: Duration,
    search_url_template: String,
    allow_managed_launch: bool,
    native_messaging_pipe: Option<String>,
    stop_scroll_flag: Arc<AtomicBool>,
    last_search_url: std::sync::Mutex<Option<String>>,
}

impl std::fmt::Debug for BrowserController {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BrowserController")
            .field("connect_timeout", &self.connect_timeout)
            .field("op_timeout", &self.op_timeout)
            .field("allow_managed_launch", &self.allow_managed_launch)
            .field("native_messaging_pipe", &self.native_messaging_pipe)
            .finish()
    }
}

impl BrowserController {
    /// Creates an initially disconnected CDP controller that lazily launches/connects VCA's
    /// dedicated persistent automation browser profile when browser automation runs.
    pub fn new(connect_timeout_ms: u64, op_timeout_ms: u64) -> Self {
        Self {
            state: Mutex::new(ControllerState::default()),
            connect_timeout: Duration::from_millis(connect_timeout_ms.max(100)),
            op_timeout: Duration::from_millis(op_timeout_ms.max(100)),
            search_url_template: "https://www.google.com/search?q={query}".to_string(),
            allow_managed_launch: true,
            native_messaging_pipe: Some(DEFAULT_PIPE_NAME.to_string()),
            stop_scroll_flag: Arc::new(AtomicBool::new(false)),
            last_search_url: std::sync::Mutex::new(None),
        }
    }

    /// Creates a pre-connected controller backed by any `CdpTransport` (e.g., `MockCdpTransport`).
    pub fn for_transport(
        browser: BrowserKind,
        transport: Arc<dyn CdpTransport>,
        initial_target: BrowserTargetIdentity,
        cdp_session_id: Option<String>,
        op_timeout: Duration,
    ) -> Self {
        Self {
            state: Mutex::new(ControllerState {
                manager: None,
                transport: Some(transport),
                transport_kind: Some(BrowserTransportKind::ExternalLoopbackCdp),
                browser: Some(browser),
                cdp_session_id,
                active_target: Some(initial_target),
                active_element_hint: None,
                active_tab_incognito: false,
            }),
            connect_timeout: op_timeout,
            op_timeout,
            search_url_template: "https://www.google.com/search?q={query}".to_string(),
            allow_managed_launch: false,
            native_messaging_pipe: None,
            stop_scroll_flag: Arc::new(AtomicBool::new(false)),
            last_search_url: std::sync::Mutex::new(None),
        }
    }

    /// Configures a custom Native Messaging pipe name (or disables it with `None`).
    pub fn with_native_messaging_pipe(mut self, pipe_name: Option<String>) -> Self {
        self.native_messaging_pipe = pipe_name;
        self
    }

    /// Returns the active `BrowserTransportKind`, if connected.
    pub async fn transport_kind(&self) -> Option<BrowserTransportKind> {
        let guard = self.state.lock().await;
        guard
            .transport
            .as_ref()
            .filter(|t| t.connection_state() == BrowserConnectionState::Connected)
            .and(guard.transport_kind)
    }

    /// Returns false when pinned strictly to an injected transport (e.g. `for_transport`).
    pub fn allows_managed_launch(&self) -> bool {
        self.allow_managed_launch
    }

    /// Returns true if a live CDP transport is connected (optionally scoped to `app_id`).
    pub async fn is_active_session_for(&self, app_id: Option<&str>) -> bool {
        let guard = self.state.lock().await;
        let Some(ref transport) = guard.transport else {
            return false;
        };
        if !matches!(
            transport.connection_state(),
            BrowserConnectionState::Connected
        ) {
            return false;
        }
        match (app_id, guard.browser) {
            (Some(id), Some(kind)) => BrowserKind::from_app_id(id) == Some(kind),
            (None, Some(_)) => true,
            _ => false,
        }
    }

    /// Returns the currently active managed browser kind, if connected.
    pub async fn active_browser(&self) -> Option<BrowserKind> {
        let guard = self.state.lock().await;
        guard
            .transport
            .as_ref()
            .filter(|t| t.connection_state() == BrowserConnectionState::Connected)
            .and(guard.browser)
    }

    /// Returns `true` when the currently active connected browser session targets an incognito tab.
    pub async fn is_active_tab_incognito(&self) -> bool {
        let guard = self.state.lock().await;
        guard
            .transport
            .as_ref()
            .is_some_and(|t| t.connection_state() == BrowserConnectionState::Connected)
            && guard.active_tab_incognito
    }

    /// Non-blocking snapshot check for UI/privacy status reporting.
    pub fn try_is_active_tab_incognito(&self) -> bool {
        self.state.try_lock().ok().is_some_and(|guard| {
            guard
                .transport
                .as_ref()
                .is_some_and(|t| t.connection_state() == BrowserConnectionState::Connected)
                && guard.active_tab_incognito
        })
    }

    /// Connects or refreshes an active CDP session for standalone page actions (reading, typing,
    /// clicking, scrolling) without launching a duplicate managed browser or blocking on TCP.
    pub async fn connect_for_page_action(
        &self,
        browser: BrowserKind,
        token: &TaskToken,
    ) -> Result<bool, BrowserError> {
        let (active_kind, transport_kind) = {
            let guard = self.state.lock().await;
            let connected = guard
                .transport
                .as_ref()
                .is_some_and(|t| t.connection_state() == BrowserConnectionState::Connected);
            if connected {
                (guard.browser, guard.transport_kind)
            } else {
                (None, None)
            }
        };

        if active_kind == Some(browser) {
            if transport_kind == Some(BrowserTransportKind::NativeMessagingExtension) {
                return Ok(self.try_connect_existing(browser, token).await?.is_some());
            }
            return Ok(true);
        }

        if browser == BrowserKind::Chrome && self.native_messaging_pipe.is_some() {
            return Ok(self.try_connect_native_messaging(token).await?.is_some());
        }

        Ok(false)
    }

    /// Connects strictly to an existing incognito tab exposed by the browser extension
    /// (available when the user enabled "Allow in Incognito" for VCA Browser Bridge).
    pub async fn connect_incognito_page_action(
        &self,
        browser: BrowserKind,
        token: &TaskToken,
    ) -> Result<bool, BrowserError> {
        if browser != BrowserKind::Chrome {
            return Ok(false);
        }
        let Some(ref pipe_name) = self.native_messaging_pipe else {
            return Ok(false);
        };
        let nm_transport = Arc::new(NativeMessagingCdpTransport::new(
            pipe_name.clone(),
            self.op_timeout,
        ));
        if nm_transport.probe_status(Some(token)).await.is_err() {
            return Ok(false);
        }
        let transport: Arc<dyn CdpTransport> = nm_transport;
        let targets = BrowserTargetManager::new(Arc::clone(&transport));
        let Ok(live_targets) = targets.list_targets(Some(token), self.op_timeout).await else {
            return Ok(false);
        };
        let mut incog_candidates: Vec<_> =
            live_targets.iter().rev().filter(|t| t.incognito).collect();
        incog_candidates.sort_by_key(|t| {
            let tier = match (t.active, is_web_http_url(&t.identity.url)) {
                (true, true) => 3u8,
                (true, false) => 2,
                (false, true) => 1,
                (false, false) => 0,
            };
            std::cmp::Reverse(tier)
        });
        if incog_candidates.is_empty() {
            return Ok(false);
        }
        let probe_timeout = self.op_timeout.min(TAB_PROBE_TIMEOUT);
        for incog in incog_candidates {
            let sid = match targets
                .attach_to_target(&incog.identity.target_id, Some(token), probe_timeout)
                .await
            {
                Ok(sid) => sid,
                Err(err @ (BrowserError::Cancelled(_) | BrowserError::Disconnected(_))) => {
                    return Err(err);
                }
                Err(_) => continue,
            };
            match transport
                .send_command(
                    Some(&sid),
                    "Page.enable",
                    serde_json::json!({}),
                    Some(token),
                    probe_timeout,
                )
                .await
            {
                Ok(_) => {
                    let mut identity = incog.identity.clone();
                    identity.session_id = Some(sid.clone());
                    let tab = BrowserTab {
                        tab_id: identity.target_id.clone(),
                        session_id: Some(sid.clone()),
                        title: identity.title.clone(),
                        url: identity.url.clone(),
                        origin: identity.origin.clone(),
                        active: true,
                        incognito: incog.incognito,
                    };
                    let mut guard = self.state.lock().await;
                    store_connected_session_with_kind(
                        &mut guard,
                        browser,
                        None,
                        transport,
                        BrowserTransportKind::NativeMessagingExtension,
                        &tab,
                        sid,
                    );
                    return Ok(true);
                }
                Err(BrowserError::Cancelled(reason)) => {
                    detach_best_effort(&transport, &sid).await;
                    return Err(BrowserError::Cancelled(reason));
                }
                Err(BrowserError::Disconnected(reason)) => {
                    return Err(BrowserError::Disconnected(reason));
                }
                Err(_) => {
                    detach_best_effort(&transport, &sid).await;
                }
            }
        }
        Ok(false)
    }

    /// Checks whether an enabled, visible Send/Submit button is still present after Enter and
    /// clicks it so rich-text React/ProseMirror/Quill composers submit reliably.
    pub async fn click_send_button_if_ready(
        &self,
        token: &TaskToken,
    ) -> Result<Option<BrowserOperationResult>, BrowserError> {
        let (transport, session_id, target) = {
            let guard = self.state.lock().await;
            let Some(transport) = guard
                .transport
                .as_ref()
                .filter(|t| t.connection_state() == BrowserConnectionState::Connected)
                .cloned()
            else {
                return Ok(None);
            };
            let Some(target) = guard.active_target.clone() else {
                return Ok(None);
            };
            (transport, guard.cdp_session_id.clone(), target)
        };

        let is_ai_chat_page = {
            let lower_url = target.url.to_ascii_lowercase();
            lower_url.contains("chatgpt.com")
                || lower_url.contains("gemini.google.com")
                || lower_url.contains("claude.ai")
                || lower_url.contains("deepseek.com")
                || lower_url.contains("perplexity.ai")
        };
        let btn_hint = BrowserElementHint {
            query: String::new(),
            role: Some(crate::browser::models::BrowserElementRole::Button),
            result_index: None,
            include_links: false,
            frame_id: None,
            allow_password_fields: false,
        };
        let max_attempts = if is_ai_chat_page { 4 } else { 1 };
        let mut selected: Option<(crate::browser::models::BrowserElement, String)> = None;

        for attempt in 0..max_attempts {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            let elements =
                match crate::browser::discovery::discover_elements_for_hint_with_transport(
                    transport.as_ref(),
                    session_id.as_deref(),
                    &target,
                    Some(&btn_hint),
                    Some(token),
                    self.op_timeout,
                )
                .await
                {
                    Ok(elems) => elems,
                    Err(err @ BrowserError::Cancelled(_)) => return Err(err),
                    Err(err) => {
                        tracing::warn!(%err, attempt, "click_send_button_if_ready discover_elements failed");
                        return Ok(None);
                    }
                };

            if let Some((send_el, label)) = select_ready_send_button(&elements) {
                selected = Some((send_el.clone(), label.to_string()));
                break;
            }

            // If no enabled Send button is present and a Stop generating/streaming control appeared,
            // Enter already submitted cleanly.
            if elements.iter().any(is_stop_generation_button) {
                tracing::info!(
                    attempt,
                    "click_send_button_if_ready observed active Stop control; Enter already submitted"
                );
                return Ok(None);
            }

            let btn_labels: Vec<String> = elements
                .iter()
                .filter(|el| el.visible)
                .map(|el| format!("{}[{}]", el.redacted_label(), el.enabled))
                .take(12)
                .collect();
            tracing::info!(
                attempt,
                button_count = elements.len(),
                buttons = ?btn_labels,
                "click_send_button_if_ready found no enabled Send button yet"
            );
        }

        let Some((send_el, label)) = selected else {
            return Ok(None);
        };
        tracing::info!(
            target_id = %target.target_id,
            send_label = %label,
            frame_id = %send_el.frame_id,
            rect = ?send_el.rect,
            "click_send_button_if_ready attempting Send click after Enter"
        );
        let hint = BrowserElementHint {
            query: label,
            role: Some(crate::browser::models::BrowserElementRole::Button),
            result_index: None,
            include_links: false,
            frame_id: (!send_el.frame_id.is_empty()).then(|| send_el.frame_id.clone()),
            allow_password_fields: false,
        };

        let interactor = BrowserInteractor::new(transport.clone(), self.op_timeout);
        // Prefer DOM.focus + Enter on the Send button first: it activates native/React <button>
        // controls even when background Chrome tabs throttle compositor frames for dispatchMouseEvent.
        if let Ok(enter_res) = interactor
            .activate_element_via_focus_enter(session_id.as_deref(), &target, &hint, token)
            .await
        {
            if !is_ai_chat_page {
                return Ok(Some(enter_res));
            }
            tokio::time::sleep(Duration::from_millis(160)).await;
            if let Ok(after_elements) =
                crate::browser::discovery::discover_elements_for_hint_with_transport(
                    transport.as_ref(),
                    session_id.as_deref(),
                    &target,
                    Some(&btn_hint),
                    Some(token),
                    self.op_timeout,
                )
                .await
            {
                let stop_now = after_elements.iter().any(is_stop_generation_button);
                let send_still_ready = select_ready_send_button(&after_elements).is_some();
                if stop_now || !send_still_ready {
                    tracing::info!(
                        stop_now,
                        send_still_ready,
                        "click_send_button_if_ready submitted via DOM.focus(Send) + Enter"
                    );
                    return Ok(Some(enter_res));
                }
            }
        }

        let click_fallback_interactor =
            BrowserInteractor::new(transport, self.op_timeout.min(Duration::from_millis(1800)));
        match click_fallback_interactor
            .click_element(session_id.as_deref(), &target, &hint, token)
            .await
        {
            Ok(res) => Ok(Some(res)),
            Err(err @ BrowserError::Cancelled(_)) => Err(err),
            Err(
                ref err @ (BrowserError::TargetNotFound(_)
                | BrowserError::ElementNotInteractable { .. }
                | BrowserError::AmbiguousElement { .. }
                | BrowserError::StaleElement { .. }
                | BrowserError::UnexpectedNavigation { .. }
                | BrowserError::OperationTimeout { .. }),
            ) => {
                tracing::warn!(%err, "click_send_button_if_ready click_element returned recoverable error");
                Ok(None)
            }
            Err(err) => Err(err),
        }
    }

    /// Returns the current managed `BrowserSession` snapshot when active.
    pub async fn session_snapshot(&self) -> Option<BrowserSession> {
        let guard = self.state.lock().await;
        let browser = guard.browser?;
        let transport = guard.transport.as_ref()?;
        let managed = guard
            .manager
            .as_ref()
            .and_then(BrowserManager::managed_process);
        let pid = managed.and_then(|p| p.pid());
        let debug_port = managed.map_or(0, |p| p.debug_port());
        let profile_dir = managed
            .map(|p| p.profile_dir().to_path_buf())
            .unwrap_or_else(|| crate::browser::default_automation_profile_dir(browser));
        Some(BrowserSession {
            session_id: 1,
            browser,
            pid,
            debug_port,
            ws_endpoint: transport.ws_endpoint().unwrap_or_default(),
            profile_dir,
            state: transport.connection_state(),
            active_tab_id: guard.active_target.as_ref().map(|t| t.target_id.clone()),
            managed_by_vca: managed.is_some(),
        })
    }

    /// Returns a cloned snapshot of the connected CDP transport, attached `sessionId`,
    /// `BrowserTargetIdentity`, active `BrowserKind`, and configured per-operation timeout.
    pub async fn active_cdp_binding(
        &self,
    ) -> Result<
        (
            Arc<dyn CdpTransport>,
            String,
            BrowserTargetIdentity,
            Option<BrowserKind>,
            Duration,
        ),
        BrowserError,
    > {
        let mut guard = self.state.lock().await;
        let browser = guard.browser;
        let (transport, session_id, target) = snapshot_session(&mut guard)?;
        Ok((transport, session_id, target, browser, self.op_timeout))
    }

    /// Probes and attaches to an already-running browser session WITHOUT spawning any new browser process.
    /// For Chrome, checks the VCA Extension Native Messaging bridge first (zero external CDP approval dialogs),
    /// then falls back to existing loopback CDP (`DevToolsActivePort` / `127.0.0.1:9222`).
    pub async fn try_connect_existing(
        &self,
        browser: BrowserKind,
        token: &TaskToken,
    ) -> Result<Option<BrowserTab>, BrowserError> {
        if token.is_stale() {
            return Err(BrowserError::Cancelled(
                "browser attach cancelled".to_string(),
            ));
        }

        let mut guard = self.state.lock().await;
        if let Some(tab) = self
            .reuse_or_reattach_existing(&mut guard, browser, token)
            .await?
        {
            return Ok(Some(tab));
        }

        if !self.allow_managed_launch {
            return Ok(None);
        }

        if browser == BrowserKind::Chrome
            && let Some(ref pipe_name) = self.native_messaging_pipe
        {
            let nm_transport = Arc::new(NativeMessagingCdpTransport::new(
                pipe_name.clone(),
                self.op_timeout,
            ));
            if nm_transport.probe_status(Some(token)).await.is_ok() {
                let transport: Arc<dyn CdpTransport> = nm_transport;
                let targets = BrowserTargetManager::new(Arc::clone(&transport));
                let navigator = BrowserNavigator::new(Arc::clone(&transport), self.op_timeout);
                match attach_verified_target(
                    &transport,
                    &targets,
                    &navigator,
                    self.op_timeout,
                    token,
                )
                .await
                {
                    Ok((tab, cdp_session_id)) => {
                        store_connected_session_with_kind(
                            &mut guard,
                            browser,
                            None,
                            transport,
                            BrowserTransportKind::NativeMessagingExtension,
                            &tab,
                            cdp_session_id,
                        );
                        tracing::info!(
                            tab_id = %tab.tab_id,
                            "connected to normal Chrome profile via VCA Extension Native Messaging"
                        );
                        return Ok(Some(tab));
                    }
                    Err(err @ BrowserError::Cancelled(_)) => return Err(err),
                    Err(err) => {
                        tracing::debug!(
                            error = %err,
                            "Native Messaging bridge responded to GetStatus but tab attach failed; falling back to loopback CDP probe"
                        );
                    }
                }
            }
        }

        let mut probe_cfg = BrowserLaunchConfig::new(browser, None);
        probe_cfg.connect_timeout_ms = 350;
        probe_cfg.op_timeout_ms = self.op_timeout.as_millis() as u64;
        probe_cfg.search_url_template = self.search_url_template.clone();
        let mut mgr = BrowserManager::new(probe_cfg)?;

        let Some(session) = mgr.try_attach_existing_loopback_cdp(Some(token)).await? else {
            return Ok(None);
        };

        if !session.managed_by_vca {
            tracing::info!(
                ws_endpoint = %session.ws_endpoint,
                "connecting to running browser loopback CDP; approve Chrome's 'Allow' prompt if shown"
            );
        }
        let ws_timeout = if session.managed_by_vca {
            Duration::from_millis(2_000)
        } else {
            Duration::from_millis(12_000)
        };
        let client = match CdpClient::connect(&session.ws_endpoint, ws_timeout, self.op_timeout)
            .await
        {
            Ok(c) => c,
            Err(err) => {
                tracing::warn!(
                    ws_endpoint = %session.ws_endpoint,
                    error = %err,
                    "loopback CDP endpoint present but WebSocket connect did not complete (approve any Chrome remote-debugging prompt if shown)"
                );
                return Ok(None);
            }
        };
        let transport: Arc<dyn CdpTransport> = Arc::new(client);
        let targets = BrowserTargetManager::new(Arc::clone(&transport));
        let navigator = BrowserNavigator::new(Arc::clone(&transport), self.op_timeout);

        let (tab, cdp_session_id) =
            attach_verified_target(&transport, &targets, &navigator, self.op_timeout, token)
                .await?;
        store_connected_session_with_kind(
            &mut guard,
            browser,
            session.managed_by_vca.then_some(mgr),
            transport,
            BrowserTransportKind::ExternalLoopbackCdp,
            &tab,
            cdp_session_id,
        );

        Ok(Some(tab))
    }

    /// Explicitly probes and attaches via the Chrome Extension Native Messaging bridge.
    pub async fn try_connect_native_messaging(
        &self,
        token: &TaskToken,
    ) -> Result<Option<BrowserTab>, BrowserError> {
        if token.is_stale() {
            return Err(BrowserError::Cancelled(
                "native messaging attach cancelled".to_string(),
            ));
        }
        let Some(ref pipe_name) = self.native_messaging_pipe else {
            return Ok(None);
        };
        let nm_transport = Arc::new(NativeMessagingCdpTransport::new(
            pipe_name.clone(),
            self.op_timeout,
        ));
        nm_transport.probe_status(Some(token)).await?;
        let transport: Arc<dyn CdpTransport> = nm_transport;
        let targets = BrowserTargetManager::new(Arc::clone(&transport));
        let navigator = BrowserNavigator::new(Arc::clone(&transport), self.op_timeout);
        let (tab, cdp_session_id) =
            attach_verified_target(&transport, &targets, &navigator, self.op_timeout, token)
                .await?;
        let mut guard = self.state.lock().await;
        store_connected_session_with_kind(
            &mut guard,
            BrowserKind::Chrome,
            None,
            transport,
            BrowserTransportKind::NativeMessagingExtension,
            &tab,
            cdp_session_id,
        );
        Ok(Some(tab))
    }

    /// Ensures a managed CDP session is launched, connected, and attached to an active page tab.
    pub async fn ensure_connected(
        &self,
        browser: BrowserKind,
        registry: &ApplicationRegistry,
        token: &TaskToken,
    ) -> Result<BrowserTab, BrowserError> {
        if token.is_stale() {
            return Err(BrowserError::Cancelled(
                "browser session start cancelled".to_string(),
            ));
        }

        let mut guard = self.state.lock().await;

        if let Some(ref mut mgr) = guard.manager
            && mgr.managed_process().is_some()
        {
            mgr.poll_exit()?;
        }

        if let Some(tab) = self
            .reuse_or_reattach_existing(&mut guard, browser, token)
            .await?
        {
            return Ok(tab);
        }

        if !self.allow_managed_launch {
            return Err(BrowserError::Disconnected(
                "CDP transport is disconnected and managed launch is disabled".to_string(),
            ));
        }

        if let Some(mut old_mgr) = guard.manager.take() {
            if guard.browser != Some(browser) {
                let _ = old_mgr.shutdown();
            } else if old_mgr.is_process_alive() {
                guard.manager = Some(old_mgr);
            }
        }
        guard.transport = None;
        guard.cdp_session_id = None;
        guard.active_target = None;
        guard.active_element_hint = None;

        let mut mgr = match guard.manager.take() {
            Some(existing) if existing.config().browser == browser => existing,
            _ => {
                let exe = registry
                    .resolve_app(browser.app_id())
                    .and_then(|app| app.executable.clone());
                let mut launch_cfg = BrowserLaunchConfig::new(browser, exe);
                launch_cfg.connect_timeout_ms = self.connect_timeout.as_millis() as u64;
                launch_cfg.op_timeout_ms = self.op_timeout.as_millis() as u64;
                launch_cfg.search_url_template = self.search_url_template.clone();
                BrowserManager::new(launch_cfg)?
            }
        };

        let session = mgr.launch_or_reconnect(Some(token)).await?;
        let ws_url = session.ws_endpoint.clone();
        let client = CdpClient::connect(&ws_url, self.connect_timeout, self.op_timeout).await?;
        let transport: Arc<dyn CdpTransport> = Arc::new(client);

        let targets = BrowserTargetManager::new(Arc::clone(&transport));
        let navigator = BrowserNavigator::new(Arc::clone(&transport), self.op_timeout);

        let (tab, cdp_session_id) =
            attach_verified_target(&transport, &targets, &navigator, self.op_timeout, token)
                .await?;
        store_connected_session(
            &mut guard,
            browser,
            session.managed_by_vca.then_some(mgr),
            transport,
            &tab,
            cdp_session_id,
        );

        Ok(tab)
    }

    pub async fn navigate_url(
        &self,
        browser: BrowserKind,
        url: &str,
        registry: &ApplicationRegistry,
        token: &TaskToken,
    ) -> Result<BrowserOperationResult, BrowserError> {
        self.navigate_with_recovery(browser, url, token, registry)
            .await
    }

    pub async fn search(
        &self,
        browser: BrowserKind,
        query: &str,
        registry: &ApplicationRegistry,
        token: &TaskToken,
    ) -> Result<BrowserOperationResult, BrowserError> {
        let validated_url = build_search_url(query, &self.search_url_template)?;
        let mut res = self
            .navigate_with_recovery(browser, &validated_url, token, registry)
            .await?;
        let recorded = res
            .tab
            .as_ref()
            .map(|t| t.url.clone())
            .filter(|u| !u.trim().is_empty())
            .unwrap_or_else(|| validated_url.clone());
        self.set_last_search_url(Some(recorded));
        res.operation = "search".to_string();
        res.detail = format!("searched '{}' via {validated_url}", query.trim());
        Ok(res)
    }

    /// Returns the last recorded search results URL, if any.
    pub fn last_search_url(&self) -> Option<String> {
        self.last_search_url
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
    }

    /// Updates or clears the last recorded search results URL.
    pub fn set_last_search_url(&self, url: Option<String>) {
        if let Ok(mut guard) = self.last_search_url.lock() {
            *guard = url;
        }
    }

    /// Returns `true` when no search results URL is recorded or when `current_url` has navigated
    /// away from the recorded search results page (ignoring URL `#fragment` jumps).
    pub fn is_search_results_stale(&self, current_url: &str) -> bool {
        match self.last_search_url() {
            Some(ref saved) => {
                normalize_url_for_compare(saved) != normalize_url_for_compare(current_url)
            }
            None => true,
        }
    }

    /// Signals any active or pending continuous/edge scroll operation to stop immediately.
    pub fn request_stop_scrolling(&self) {
        self.stop_scroll_flag.store(true, Ordering::SeqCst);
    }

    /// Clears any pending stop-scrolling request.
    pub fn clear_stop_scrolling(&self) {
        self.stop_scroll_flag.store(false, Ordering::SeqCst);
    }

    /// Returns `true` if a scroll stop has been requested.
    pub fn is_scroll_stop_requested(&self) -> bool {
        self.stop_scroll_flag.load(Ordering::SeqCst)
    }

    /// Returns a cloned handle to the controller's interruptible scroll stop flag.
    pub fn stop_scroll_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.stop_scroll_flag)
    }

    async fn reuse_or_reattach_existing(
        &self,
        guard: &mut ControllerState,
        browser: BrowserKind,
        token: &TaskToken,
    ) -> Result<Option<BrowserTab>, BrowserError> {
        let already_connected = guard.browser == Some(browser)
            && guard
                .transport
                .as_ref()
                .is_some_and(|t| t.connection_state() == BrowserConnectionState::Connected);
        if !already_connected {
            return Ok(None);
        }

        let transport = Arc::clone(guard.transport.as_ref().expect("checked connected"));
        let targets = BrowserTargetManager::new(Arc::clone(&transport));

        if guard.transport_kind == Some(BrowserTransportKind::NativeMessagingExtension) {
            match targets.list_targets(Some(token), self.op_timeout).await {
                Ok(live_targets) => {
                    let active_web_id = live_targets
                        .iter()
                        .find(|t| {
                            t.incognito == guard.active_tab_incognito
                                && t.active
                                && is_web_http_url(&t.identity.url)
                        })
                        .map(|t| t.identity.target_id.clone());
                    if let Some(target) = guard.active_target.as_ref() {
                        let switched_tab = active_web_id
                            .as_deref()
                            .is_some_and(|id| id != target.target_id);
                        if !switched_tab
                            && let Some(live) = live_targets
                                .into_iter()
                                .find(|t| t.identity.target_id == target.target_id)
                        {
                            let identity = live.identity;
                            guard.active_target = Some(identity.clone());
                            guard.active_tab_incognito = live.incognito;
                            return Ok(Some(BrowserTab {
                                tab_id: identity.target_id,
                                session_id: identity
                                    .session_id
                                    .or_else(|| guard.cdp_session_id.clone()),
                                title: identity.title,
                                url: identity.url,
                                origin: identity.origin,
                                active: true,
                                incognito: live.incognito,
                            }));
                        }
                    }
                    clear_active_tab(guard);
                }
                Err(err @ BrowserError::Cancelled(_)) => return Err(err),
                Err(BrowserError::Disconnected(_)) => {
                    guard.transport = None;
                    clear_active_tab(guard);
                    return Ok(None);
                }
                Err(_) => {
                    clear_active_tab(guard);
                }
            }
        } else if let Some(target) = guard.active_target.as_ref() {
            match targets
                .verify_target_live_with_meta(target, Some(token), self.op_timeout)
                .await
            {
                Ok(found) => {
                    let live = found.identity;
                    guard.active_target = Some(live.clone());
                    guard.active_tab_incognito = found.incognito;
                    return Ok(Some(BrowserTab {
                        tab_id: live.target_id,
                        session_id: live.session_id.or_else(|| guard.cdp_session_id.clone()),
                        title: live.title,
                        url: live.url,
                        origin: live.origin,
                        active: true,
                        incognito: found.incognito,
                    }));
                }
                Err(err @ BrowserError::Cancelled(_)) => return Err(err),
                Err(BrowserError::Disconnected(_)) => {
                    guard.transport = None;
                    clear_active_tab(guard);
                    return Ok(None);
                }
                Err(BrowserError::UnexpectedNavigation { .. })
                | Err(BrowserError::CrossOriginBlocked { .. }) => {
                    // Tab navigated since the previous action (e.g., clicking a link or form submit).
                    // Refresh target attachment on the live connected transport instead of reporting disconnected.
                    clear_active_tab(guard);
                }
                Err(_) => {
                    clear_active_tab(guard);
                    if !self.allow_managed_launch {
                        return Ok(None);
                    }
                }
            }
        }

        if transport.connection_state() != BrowserConnectionState::Connected {
            guard.transport = None;
            clear_active_tab(guard);
            return Ok(None);
        }

        let navigator = BrowserNavigator::new(Arc::clone(&transport), self.op_timeout);
        match attach_verified_target(&transport, &targets, &navigator, self.op_timeout, token).await
        {
            Ok((tab, sid)) => {
                guard.cdp_session_id = Some(sid.clone());
                guard.active_target = Some(identity_from_tab(&tab, Some(sid)));
                guard.active_tab_incognito = tab.incognito;
                guard.active_element_hint = None;
                Ok(Some(tab))
            }
            Err(err @ BrowserError::Disconnected(_)) => {
                guard.transport = None;
                clear_active_tab(guard);
                if !self.allow_managed_launch {
                    Err(err)
                } else {
                    Ok(None)
                }
            }
            Err(err) => Err(err),
        }
    }

    async fn navigate_with_recovery(
        &self,
        browser: BrowserKind,
        validated_url: &str,
        token: &TaskToken,
        registry: &ApplicationRegistry,
    ) -> Result<BrowserOperationResult, BrowserError> {
        self.ensure_connected(browser, registry, token).await?;
        let wait_ms = self.op_timeout.as_millis() as u64;
        let mut guard = self.state.lock().await;
        let (transport, session_id, target) = snapshot_session(&mut guard)?;
        if let Some(res) = try_reuse_open_ai_chat_tab(
            &mut guard,
            &transport,
            &session_id,
            &target,
            validated_url,
            self.op_timeout,
            token,
        )
        .await?
        {
            return Ok(res);
        }
        let navigator = BrowserNavigator::new(Arc::clone(&transport), self.op_timeout);
        match navigator
            .open_url(
                &session_id,
                &target.target_id,
                validated_url,
                wait_ms,
                token,
            )
            .await
        {
            Ok(res) => {
                if let Some(ref tab) = res.tab {
                    guard.active_target = Some(identity_from_tab(tab, Some(session_id)));
                    guard.active_element_hint = None;
                }
                Ok(res)
            }
            Err(err)
                if is_stale_or_hung_target_error(&err)
                    && !token.is_stale()
                    && transport.connection_state() == BrowserConnectionState::Connected =>
            {
                tracing::warn!(
                    target_id = %target.target_id,
                    error = %err,
                    "active CDP tab stale or stalled on Page.enable; recovering in fresh tab"
                );
                detach_best_effort(&transport, &session_id).await;
                clear_active_tab(&mut guard);
                let (tab, new_sid) = navigator
                    .new_tab(Some(validated_url), wait_ms, token)
                    .await?;
                guard.cdp_session_id = Some(new_sid.clone());
                guard.active_target = Some(identity_from_tab(&tab, Some(new_sid)));
                guard.active_element_hint = None;
                Ok(tab_nav_result(
                    "navigate",
                    tab.clone(),
                    format!("navigated to {}", tab.url),
                ))
            }
            Err(err) => {
                if is_stale_or_hung_target_error(&err) {
                    detach_best_effort(&transport, &session_id).await;
                    clear_active_tab(&mut guard);
                }
                Err(err)
            }
        }
    }

    pub async fn go_back(
        &self,
        browser: Option<BrowserKind>,
        registry: &ApplicationRegistry,
        token: &TaskToken,
    ) -> Result<BrowserOperationResult, BrowserError> {
        if let Some(kind) = browser {
            self.ensure_connected(kind, registry, token).await?;
        }
        let mut guard = self.state.lock().await;
        let (transport, session_id, target) = snapshot_session(&mut guard)?;
        let navigator = BrowserNavigator::new(transport, self.op_timeout);
        let tab = navigator
            .go_back(
                &session_id,
                &target.target_id,
                self.op_timeout.as_millis() as u64,
                token,
            )
            .await?;
        guard.active_target = Some(identity_from_tab(&tab, Some(session_id)));
        guard.active_element_hint = None;
        Ok(tab_nav_result(
            "go_back",
            tab.clone(),
            format!("Navigated back to '{}'", tab.url),
        ))
    }

    pub async fn go_forward(
        &self,
        browser: Option<BrowserKind>,
        registry: &ApplicationRegistry,
        token: &TaskToken,
    ) -> Result<BrowserOperationResult, BrowserError> {
        if let Some(kind) = browser {
            self.ensure_connected(kind, registry, token).await?;
        }
        let mut guard = self.state.lock().await;
        let (transport, session_id, target) = snapshot_session(&mut guard)?;
        let navigator = BrowserNavigator::new(transport, self.op_timeout);
        let tab = navigator
            .go_forward(
                &session_id,
                &target.target_id,
                self.op_timeout.as_millis() as u64,
                token,
            )
            .await?;
        guard.active_target = Some(identity_from_tab(&tab, Some(session_id)));
        guard.active_element_hint = None;
        Ok(tab_nav_result(
            "go_forward",
            tab.clone(),
            format!("Navigated forward to '{}'", tab.url),
        ))
    }

    pub async fn reload(
        &self,
        browser: Option<BrowserKind>,
        registry: &ApplicationRegistry,
        token: &TaskToken,
    ) -> Result<BrowserOperationResult, BrowserError> {
        if let Some(kind) = browser {
            self.ensure_connected(kind, registry, token).await?;
        }
        let mut guard = self.state.lock().await;
        let (transport, session_id, target) = snapshot_session(&mut guard)?;
        let navigator = BrowserNavigator::new(transport, self.op_timeout);
        let tab = navigator
            .reload(
                &session_id,
                &target.target_id,
                false,
                self.op_timeout.as_millis() as u64,
                token,
            )
            .await?;
        guard.active_target = Some(identity_from_tab(&tab, Some(session_id)));
        guard.active_element_hint = None;
        Ok(tab_nav_result(
            "reload",
            tab.clone(),
            format!("Reloaded '{}'", tab.url),
        ))
    }

    pub async fn new_tab(
        &self,
        browser: BrowserKind,
        url: Option<&str>,
        registry: &ApplicationRegistry,
        token: &TaskToken,
    ) -> Result<BrowserOperationResult, BrowserError> {
        self.ensure_connected(browser, registry, token).await?;
        let mut guard = self.state.lock().await;
        let (transport, _, _) = snapshot_session(&mut guard)?;
        let navigator = BrowserNavigator::new(transport, self.op_timeout);
        let (tab, new_sid) = navigator
            .new_tab(url, self.op_timeout.as_millis() as u64, token)
            .await?;
        guard.cdp_session_id = Some(new_sid.clone());
        guard.active_target = Some(identity_from_tab(&tab, Some(new_sid)));
        guard.active_tab_incognito = tab.incognito;
        guard.active_element_hint = None;
        Ok(BrowserOperationResult {
            operation: "new_tab".to_string(),
            tab: Some(tab.clone()),
            matched_element: None,
            page_text: None,
            elapsed_ms: 0.0,
            verified: true,
            detail: format!("Opened tab '{}' ({})", tab.title, tab.url),
        })
    }

    pub async fn switch_tab(
        &self,
        browser: BrowserKind,
        query: &str,
        registry: &ApplicationRegistry,
        token: &TaskToken,
    ) -> Result<BrowserOperationResult, BrowserError> {
        self.ensure_connected(browser, registry, token).await?;
        let mut guard = self.state.lock().await;
        let (transport, _, _) = snapshot_session(&mut guard)?;
        let navigator = BrowserNavigator::new(transport, self.op_timeout);
        let (tab, new_sid) = navigator.switch_tab(query, token).await?;
        guard.cdp_session_id = Some(new_sid.clone());
        guard.active_target = Some(identity_from_tab(&tab, Some(new_sid)));
        guard.active_tab_incognito = tab.incognito;
        guard.active_element_hint = None;
        Ok(BrowserOperationResult {
            operation: "switch_tab".to_string(),
            tab: Some(tab.clone()),
            matched_element: None,
            page_text: None,
            elapsed_ms: 0.0,
            verified: true,
            detail: format!("Switched to tab '{}' ({})", tab.title, tab.url),
        })
    }

    pub async fn switch_to_other_tab(
        &self,
        browser: BrowserKind,
        registry: &ApplicationRegistry,
        token: &TaskToken,
    ) -> Result<BrowserOperationResult, BrowserError> {
        self.ensure_connected(browser, registry, token).await?;
        let mut guard = self.state.lock().await;
        let current_target_id = guard.active_target.as_ref().map(|t| t.target_id.clone());
        let current_incog = guard.active_tab_incognito;
        let (transport, _, _) = snapshot_session(&mut guard)?;
        let navigator = BrowserNavigator::new(transport, self.op_timeout);
        let (tab, new_sid) = navigator
            .switch_to_other_tab(current_target_id.as_deref(), Some(current_incog), token)
            .await?;
        guard.cdp_session_id = Some(new_sid.clone());
        guard.active_target = Some(identity_from_tab(&tab, Some(new_sid)));
        guard.active_tab_incognito = tab.incognito;
        guard.active_element_hint = None;
        Ok(BrowserOperationResult {
            operation: "switch_other_tab".to_string(),
            tab: Some(tab.clone()),
            matched_element: None,
            page_text: None,
            elapsed_ms: 0.0,
            verified: true,
            detail: format!("Switched to the other tab '{}' ({})", tab.title, tab.url),
        })
    }

    pub async fn close_tab(
        &self,
        target_query: Option<&str>,
        token: &TaskToken,
    ) -> Result<BrowserOperationResult, BrowserError> {
        let mut guard = self.state.lock().await;
        let (transport, _, target) = snapshot_session(&mut guard)?;
        let navigator = BrowserNavigator::new(Arc::clone(&transport), self.op_timeout);
        let targets = BrowserTargetManager::new(transport);
        let tab_id = if let Some(q) = target_query.map(str::trim).filter(|s| !s.is_empty()) {
            targets
                .select_active_tab(q, Some(token), self.op_timeout)
                .await?
                .tab_id
        } else {
            target.target_id.clone()
        };
        let res = navigator.close_tab(&tab_id, token).await?;
        if guard
            .active_target
            .as_ref()
            .is_some_and(|t| t.target_id == tab_id)
        {
            guard.active_target = None;
            guard.cdp_session_id = None;
            guard.active_element_hint = None;
        }
        Ok(res)
    }

    /// Lists open tabs scoped strictly to the active incognito/normal context isolation boundary.
    pub async fn list_tabs_detailed(
        &self,
        token: &TaskToken,
    ) -> Result<Vec<BrowserTab>, BrowserError> {
        let (transport, current_target_id, current_incog) = {
            let mut guard = self.state.lock().await;
            let (transport, _, target) = snapshot_session(&mut guard)?;
            (transport, target.target_id, guard.active_tab_incognito)
        };
        let navigator = BrowserNavigator::new(transport, self.op_timeout);
        navigator
            .list_tabs_detailed(Some(&current_target_id), Some(current_incog), token)
            .await
    }

    /// Cycles to the next (`delta > 0`) or previous (`delta < 0`) tab in the active context,
    /// wrapping cleanly around the open tabs list.
    pub async fn cycle_tab(
        &self,
        delta: i8,
        token: &TaskToken,
    ) -> Result<BrowserTab, BrowserError> {
        let mut guard = self.state.lock().await;
        let current_target_id = guard.active_target.as_ref().map(|t| t.target_id.clone());
        let current_incog = guard.active_tab_incognito;
        let (transport, _, _) = snapshot_session(&mut guard)?;
        let navigator = BrowserNavigator::new(transport, self.op_timeout);
        let (tab, new_sid) = navigator
            .cycle_tab(
                current_target_id.as_deref(),
                Some(current_incog),
                delta,
                token,
            )
            .await?;
        guard.cdp_session_id = Some(new_sid.clone());
        guard.active_target = Some(identity_from_tab(&tab, Some(new_sid)));
        guard.active_tab_incognito = tab.incognito;
        guard.active_element_hint = None;
        Ok(tab)
    }

    /// Switches to the 1-based tab index within the active context, returning an explicit error
    /// if the index is 0 or out of bounds.
    pub async fn switch_tab_index(
        &self,
        index_1based: usize,
        token: &TaskToken,
    ) -> Result<BrowserTab, BrowserError> {
        let mut guard = self.state.lock().await;
        let current_incog = guard.active_tab_incognito;
        let (transport, _, _) = snapshot_session(&mut guard)?;
        let navigator = BrowserNavigator::new(transport, self.op_timeout);
        let (tab, new_sid) = navigator
            .switch_tab_index(index_1based, Some(current_incog), token)
            .await?;
        guard.cdp_session_id = Some(new_sid.clone());
        guard.active_target = Some(identity_from_tab(&tab, Some(new_sid)));
        guard.active_tab_incognito = tab.incognito;
        guard.active_element_hint = None;
        Ok(tab)
    }

    /// Attempts to reopen the last closed tab via safe CDP `Ctrl+Shift+T` key dispatch
    /// (never `Runtime.evaluate`), refusing cleanly when disconnected or in incognito context.
    pub async fn reopen_closed_tab(&self, token: &TaskToken) -> Result<String, BrowserError> {
        let (transport, session_id, is_incognito) = {
            let mut guard = self.state.lock().await;
            let (transport, session_id, _) = snapshot_session(&mut guard)?;
            (transport, session_id, guard.active_tab_incognito)
        };
        let navigator = BrowserNavigator::new(transport, self.op_timeout);
        navigator
            .reopen_closed_tab(&session_id, is_incognito, token)
            .await
    }

    /// Scrolls the active page to the bottom (`to_bottom = true`) or top (`to_bottom = false`)
    /// using CDP `Input.dispatchKeyEvent` (`End`/`Home`), interruptible via `token` or
    /// `request_stop_scrolling()`.
    pub async fn scroll_to_edge(
        &self,
        to_bottom: bool,
        token: &TaskToken,
    ) -> Result<String, BrowserError> {
        let (transport, session_id) = {
            let mut guard = self.state.lock().await;
            let (transport, session_id, _) = snapshot_session(&mut guard)?;
            (transport, session_id)
        };
        let navigator = BrowserNavigator::new(transport, self.op_timeout);
        navigator
            .scroll_to_edge(&session_id, to_bottom, &self.stop_scroll_flag, token)
            .await
    }

    pub async fn read_page(
        &self,
        max_chars: usize,
        token: &TaskToken,
    ) -> Result<(BrowserOperationResult, QuarantinedText), BrowserError> {
        let (transport, session_id, target, cached_incognito) = {
            let mut guard = self.state.lock().await;
            let (transport, session_id, target) = snapshot_session(&mut guard)?;
            (transport, session_id, target, guard.active_tab_incognito)
        };
        let incognito = self
            .resolve_tab_incognito(&transport, &target.target_id, cached_incognito, token)
            .await;
        let discovery = BrowserElementDiscovery::new(transport);
        let raw = discovery
            .read_page_text(Some(&session_id), max_chars, Some(token), self.op_timeout)
            .await?;
        let quarantined = UntrustedDataGuard::wrap_untrusted_text(UntrustedSource::WebPage, &raw);
        Ok((
            BrowserOperationResult {
                operation: "read_page".to_string(),
                tab: Some(BrowserTab {
                    tab_id: target.target_id,
                    session_id: Some(session_id),
                    title: target.title,
                    url: target.url,
                    origin: target.origin,
                    active: true,
                    incognito,
                }),
                matched_element: None,
                page_text: Some(raw),
                elapsed_ms: 0.0,
                verified: true,
                detail: "Extracted visible accessibility page text (quarantined untrusted data)"
                    .to_string(),
            },
            quarantined,
        ))
    }

    /// Reads a bounded section of visible page text starting at `offset_chars`, slicing cleanly
    /// at paragraph, sentence, or word boundaries without duplicating or fabricating content.
    /// Returns `(operation_result, quarantined_text, next_offset_chars, total_chars)`.
    pub async fn read_page_section(
        &self,
        offset_chars: usize,
        section_chars: usize,
        token: &TaskToken,
    ) -> Result<(BrowserOperationResult, QuarantinedText, usize, usize), BrowserError> {
        let (transport, session_id, target, cached_incognito) = {
            let mut guard = self.state.lock().await;
            let (transport, session_id, target) = snapshot_session(&mut guard)?;
            (transport, session_id, target, guard.active_tab_incognito)
        };
        let incognito = self
            .resolve_tab_incognito(&transport, &target.target_id, cached_incognito, token)
            .await;
        let max_fetch = offset_chars.saturating_add(section_chars).max(200_000);
        let discovery = BrowserElementDiscovery::new(transport);
        let raw = discovery
            .read_page_text(Some(&session_id), max_fetch, Some(token), self.op_timeout)
            .await?;
        let (section_text, next_offset, total_chars) =
            slice_page_section(&raw, offset_chars, section_chars);
        let quarantined =
            UntrustedDataGuard::wrap_untrusted_text(UntrustedSource::WebPage, &section_text);
        Ok((
            BrowserOperationResult {
                operation: "read_page_section".to_string(),
                tab: Some(BrowserTab {
                    tab_id: target.target_id,
                    session_id: Some(session_id),
                    title: target.title,
                    url: target.url,
                    origin: target.origin,
                    active: true,
                    incognito,
                }),
                matched_element: None,
                page_text: Some(section_text),
                elapsed_ms: 0.0,
                verified: true,
                detail: format!(
                    "Read page section offset={offset_chars} next_offset={next_offset} total_chars={total_chars} (quarantined untrusted data)"
                ),
            },
            quarantined,
            next_offset,
            total_chars,
        ))
    }

    /// Extracts organic search-result links from the active page via CDP `Accessibility` + `DOM`
    /// and records `last_search_url` so callers can detect stale result lists after navigation.
    pub async fn extract_search_result_links(
        &self,
        token: &TaskToken,
    ) -> Result<Vec<crate::browser::models::BrowserElement>, BrowserError> {
        let (transport, session_id, target) = {
            let mut guard = self.state.lock().await;
            snapshot_session(&mut guard)?
        };
        let discovery = BrowserElementDiscovery::new(transport);
        let links = discovery
            .extract_search_result_links(Some(&session_id), &target, Some(token), self.op_timeout)
            .await?;
        self.set_last_search_url(Some(target.url));
        Ok(links)
    }

    async fn resolve_tab_incognito(
        &self,
        transport: &Arc<dyn CdpTransport>,
        target_id: &str,
        cached_incognito: bool,
        token: &TaskToken,
    ) -> bool {
        let refreshed_incog = if cached_incognito || transport.is_simulated() {
            None
        } else {
            match crate::browser::targets::BrowserTargetManager::new(Arc::clone(transport))
                .list_targets(Some(token), self.op_timeout.min(Duration::from_millis(800)))
                .await
            {
                Ok(targets) => targets
                    .into_iter()
                    .find(|t| t.identity.target_id == target_id)
                    .map(|t| t.incognito),
                Err(_) => None,
            }
        };
        if let Some(incog) = refreshed_incog {
            self.state.lock().await.active_tab_incognito = incog;
            incog
        } else {
            cached_incognito
        }
    }

    pub async fn clear_active_element_hint(&self) {
        self.state.lock().await.active_element_hint = None;
    }

    pub async fn focus_element(
        &self,
        hint_query: &str,
        token: &TaskToken,
    ) -> Result<BrowserOperationResult, BrowserError> {
        let mut guard = self.state.lock().await;
        let (transport, session_id, target) = snapshot_session(&mut guard)?;
        wake_native_messaging_tab_focus(
            &transport,
            guard.transport_kind,
            Some(&session_id),
            token,
            self.op_timeout,
        )
        .await;
        let hint = parse_browser_element_hint(hint_query);
        let interactor = BrowserInteractor::new(transport, self.op_timeout);
        let res = interactor
            .focus_element(Some(&session_id), &target, &hint, token)
            .await?;
        guard.active_element_hint = Some(hint);
        Ok(res)
    }

    pub async fn type_text(
        &self,
        hint_override: Option<&str>,
        text: &str,
        token: &TaskToken,
    ) -> Result<BrowserOperationResult, BrowserError> {
        let mut guard = self.state.lock().await;
        let (transport, session_id, target) = snapshot_session(&mut guard)?;
        wake_native_messaging_tab_focus(
            &transport,
            guard.transport_kind,
            Some(&session_id),
            token,
            self.op_timeout,
        )
        .await;
        let hint = if let Some(raw) = hint_override.map(str::trim).filter(|s| !s.is_empty()) {
            parse_browser_element_hint(raw)
        } else if let Some(ref active) = guard.active_element_hint {
            active.clone()
        } else {
            BrowserElementHint::for_query("")
        };
        let interactor = BrowserInteractor::new(transport, self.op_timeout);
        let res = interactor
            .type_into_element(Some(&session_id), &target, &hint, text, token)
            .await?;
        guard.active_element_hint = Some(hint);
        Ok(res)
    }

    pub async fn click_element(
        &self,
        target_phrase: &str,
        token: &TaskToken,
    ) -> Result<BrowserOperationResult, BrowserError> {
        let mut guard = self.state.lock().await;
        let (transport, session_id, target) = snapshot_session(&mut guard)?;
        wake_native_messaging_tab_focus(
            &transport,
            guard.transport_kind,
            Some(&session_id),
            token,
            self.op_timeout,
        )
        .await;
        let hint = parse_browser_element_hint(target_phrase);
        let interactor = BrowserInteractor::new(transport, self.op_timeout);
        let res = interactor
            .click_element(Some(&session_id), &target, &hint, token)
            .await?;
        if let Some(ref tab) = res.tab {
            guard.active_target = Some(identity_from_tab(tab, Some(session_id)));
        }
        Ok(res)
    }

    pub async fn press_key(
        &self,
        key: &str,
        token: &TaskToken,
    ) -> Result<BrowserOperationResult, BrowserError> {
        let mut guard = self.state.lock().await;
        let (transport, session_id, target) = snapshot_session(&mut guard)?;
        wake_native_messaging_tab_focus(
            &transport,
            guard.transport_kind,
            Some(&session_id),
            token,
            self.op_timeout,
        )
        .await;
        let interactor = BrowserInteractor::new(transport, self.op_timeout);
        interactor
            .press_key(Some(&session_id), &target, key, token)
            .await
    }

    pub async fn scroll(
        &self,
        direction: ScrollDirection,
        amount: i32,
        token: &TaskToken,
    ) -> Result<BrowserOperationResult, BrowserError> {
        if self.stop_scroll_flag.swap(false, Ordering::SeqCst) {
            return Err(BrowserError::Cancelled(
                "scrolling stopped by user".to_string(),
            ));
        }
        let mut guard = self.state.lock().await;
        let (transport, session_id, target) = snapshot_session(&mut guard)?;
        let mag = amount.abs().max(120);
        let (dx, dy) = match direction {
            ScrollDirection::Down => (0, mag),
            ScrollDirection::Up => (0, -mag),
            ScrollDirection::Right => (mag, 0),
            ScrollDirection::Left => (-mag, 0),
        };
        let interactor = BrowserInteractor::new(transport, self.op_timeout);
        interactor
            .scroll_page(Some(&session_id), &target, dx, dy, token)
            .await
    }

    pub async fn wait_for_element(
        &self,
        selector: &str,
        timeout_ms: u64,
        token: &TaskToken,
    ) -> Result<BrowserOperationResult, BrowserError> {
        let mut guard = self.state.lock().await;
        let (transport, session_id, target) = snapshot_session(&mut guard)?;
        let hint = parse_browser_element_hint(selector);
        let waiter = BrowserReadinessWaiter::new(transport);
        let eff_timeout = if timeout_ms == 0 {
            self.op_timeout.as_millis() as u64
        } else {
            timeout_ms
        };
        let matched = waiter
            .wait_for_condition(
                Some(&session_id),
                &target,
                &BrowserWaitCondition::ElementVisible(hint),
                eff_timeout,
                40,
                token,
            )
            .await?;
        Ok(BrowserOperationResult {
            operation: "wait_for_element".to_string(),
            tab: Some(BrowserTab {
                tab_id: target.target_id,
                session_id: Some(session_id),
                title: target.title,
                url: target.url,
                origin: target.origin,
                active: true,
                incognito: false,
            }),
            matched_element: matched,
            page_text: None,
            elapsed_ms: 0.0,
            verified: true,
            detail: format!("Element '{selector}' became visible"),
        })
    }

    /// Cleanly closes the CDP transport and terminates only the VCA-owned browser process if present.
    pub async fn shutdown(&self) {
        let (transport, mgr) = {
            let mut guard = self.state.lock().await;
            guard.cdp_session_id = None;
            guard.active_target = None;
            guard.active_element_hint = None;
            guard.browser = None;
            (guard.transport.take(), guard.manager.take())
        };
        if let Some(t) = transport {
            let _ = t.close().await;
        }
        if let Some(mut m) = mgr {
            let _ = m.shutdown();
        }
    }
}

fn normalize_url_for_compare(raw: &str) -> String {
    let trimmed = raw.trim();
    trimmed
        .split('#')
        .next()
        .unwrap_or(trimmed)
        .trim_end_matches('/')
        .to_string()
}

fn slice_page_section(
    raw: &str,
    offset_chars: usize,
    section_chars: usize,
) -> (String, usize, usize) {
    let chars: Vec<char> = raw.chars().collect();
    let total_chars = chars.len();
    if offset_chars >= total_chars {
        return (String::new(), total_chars, total_chars);
    }
    if section_chars == 0 {
        return (String::new(), offset_chars, total_chars);
    }

    let raw_end = offset_chars.saturating_add(section_chars).min(total_chars);
    let slice_end = if raw_end == total_chars {
        total_chars
    } else {
        let min_break = offset_chars.saturating_add(section_chars / 3);
        let mut chosen = None;

        // 1. Prefer paragraph break (double newline or single newline).
        let mut i = raw_end;
        while i > min_break {
            i -= 1;
            if chars[i] == '\n' {
                if i > min_break && chars[i - 1] == '\n' {
                    chosen = Some(i - 1);
                    break;
                }
                if chosen.is_none() {
                    chosen = Some(i);
                }
            }
        }

        // 2. Otherwise prefer sentence boundary (., !, ? followed by whitespace).
        if chosen.is_none() {
            let mut j = raw_end;
            while j > min_break {
                j -= 1;
                if matches!(chars[j], '.' | '!' | '?')
                    && j + 1 < total_chars
                    && chars[j + 1].is_whitespace()
                {
                    chosen = Some(j + 1);
                    break;
                }
            }
        }

        // 3. Otherwise break on whitespace.
        if chosen.is_none() {
            let mut k = raw_end;
            while k > min_break {
                k -= 1;
                if chars[k].is_whitespace() {
                    chosen = Some(k);
                    break;
                }
            }
        }

        chosen.unwrap_or(raw_end)
    };

    let section: String = chars[offset_chars..slice_end]
        .iter()
        .collect::<String>()
        .trim_end()
        .to_string();

    let mut next_offset = slice_end;
    while next_offset < total_chars && chars[next_offset].is_whitespace() {
        next_offset += 1;
    }
    if next_offset <= offset_chars {
        next_offset = raw_end.max(offset_chars.saturating_add(1)).min(total_chars);
    }

    (section, next_offset, total_chars)
}

fn tab_nav_result(operation: &str, tab: BrowserTab, detail: String) -> BrowserOperationResult {
    BrowserOperationResult {
        operation: operation.to_string(),
        tab: Some(tab),
        matched_element: None,
        page_text: None,
        elapsed_ms: 0.0,
        verified: true,
        detail,
    }
}

fn snapshot_session(
    guard: &mut ControllerState,
) -> Result<(Arc<dyn CdpTransport>, String, BrowserTargetIdentity), BrowserError> {
    if let Some(ref mut mgr) = guard.manager
        && mgr.managed_process().is_some()
    {
        mgr.poll_exit()?;
    }
    let transport = guard.transport.clone().ok_or_else(|| {
        BrowserError::Disconnected(
            "no active CDP browser session; open Chrome or Edge first".to_string(),
        )
    })?;
    if matches!(
        transport.connection_state(),
        BrowserConnectionState::Disconnected | BrowserConnectionState::Closed
    ) {
        return Err(BrowserError::Disconnected(
            "CDP browser connection is disconnected".to_string(),
        ));
    }
    let target = guard.active_target.clone().ok_or_else(|| {
        BrowserError::TargetNotFound("no active CDP browser tab attached".to_string())
    })?;
    let session_id = guard
        .cdp_session_id
        .clone()
        .or_else(|| target.session_id.clone())
        .ok_or_else(|| {
            BrowserError::TargetNotFound("missing attached CDP sessionId".to_string())
        })?;
    Ok((transport, session_id, target))
}

fn identity_from_tab(tab: &BrowserTab, session_id: Option<String>) -> BrowserTargetIdentity {
    let origin = if tab.origin.is_empty() {
        extract_origin(&tab.url)
    } else {
        tab.origin.clone()
    };
    BrowserTargetIdentity {
        target_id: tab.tab_id.clone(),
        session_id: session_id.or_else(|| tab.session_id.clone()),
        origin,
        url: tab.url.clone(),
        title: tab.title.clone(),
    }
}

/// Converts natural phrases like `"first result"`, `"2nd result"`, or `"search box"` into `BrowserElementHint`.
pub fn parse_browser_element_hint(raw: &str) -> BrowserElementHint {
    let cleaned = raw.trim().trim_end_matches(['.', '!', '?']).trim();
    let lower = cleaned.to_ascii_lowercase();
    let without_article = lower
        .strip_prefix("the ")
        .or_else(|| lower.strip_prefix("a "))
        .or_else(|| lower.strip_prefix("an "))
        .unwrap_or(&lower)
        .trim();

    let ordinal = match without_article {
        "first result" | "1st result" | "first link" | "1st link" => Some(1),
        "second result" | "2nd result" | "second link" | "2nd link" => Some(2),
        "third result" | "3rd result" | "third link" | "3rd link" => Some(3),
        "fourth result" | "4th result" | "fourth link" | "4th link" => Some(4),
        "fifth result" | "5th result" | "fifth link" | "5th link" => Some(5),
        _ => None,
    };

    if let Some(idx) = ordinal {
        BrowserElementHint::for_result_index(idx)
    } else {
        let stripped = cleaned
            .strip_prefix("the ")
            .or_else(|| cleaned.strip_prefix("The "))
            .unwrap_or(cleaned)
            .trim();
        BrowserElementHint::for_query(stripped)
    }
}

async fn wake_native_messaging_tab_focus(
    transport: &Arc<dyn CdpTransport>,
    transport_kind: Option<BrowserTransportKind>,
    session_id: Option<&str>,
    token: &TaskToken,
    timeout: Duration,
) {
    if transport.is_simulated() {
        return;
    }
    let quick = timeout.min(Duration::from_millis(800));
    if transport_kind == Some(BrowserTransportKind::NativeMessagingExtension) {
        let _ = transport
            .send_command(
                session_id,
                "Target.activateTarget",
                serde_json::json!({}),
                Some(token),
                quick,
            )
            .await;
    } else if transport_kind != Some(BrowserTransportKind::ExternalLoopbackCdp) {
        return;
    }
    let _ = transport
        .send_command(
            session_id,
            "Page.bringToFront",
            serde_json::json!({}),
            Some(token),
            quick,
        )
        .await;
    let _ = transport
        .send_command(
            session_id,
            "Emulation.setFocusEmulationEnabled",
            serde_json::json!({ "enabled": true }),
            Some(token),
            quick,
        )
        .await;
}

fn clear_active_tab(guard: &mut ControllerState) {
    guard.cdp_session_id = None;
    guard.active_target = None;
    guard.active_element_hint = None;
    guard.active_tab_incognito = false;
}

fn store_connected_session(
    guard: &mut ControllerState,
    browser: BrowserKind,
    managed_mgr: Option<BrowserManager>,
    transport: Arc<dyn CdpTransport>,
    tab: &BrowserTab,
    cdp_session_id: String,
) {
    store_connected_session_with_kind(
        guard,
        browser,
        managed_mgr,
        transport,
        BrowserTransportKind::ExternalLoopbackCdp,
        tab,
        cdp_session_id,
    );
}

fn store_connected_session_with_kind(
    guard: &mut ControllerState,
    browser: BrowserKind,
    managed_mgr: Option<BrowserManager>,
    transport: Arc<dyn CdpTransport>,
    transport_kind: BrowserTransportKind,
    tab: &BrowserTab,
    cdp_session_id: String,
) {
    let mut identity = identity_from_tab(tab, Some(cdp_session_id.clone()));
    if identity.origin.is_empty() && !identity.url.is_empty() {
        identity.origin = extract_origin(&identity.url);
    }
    if let Some(mgr) = managed_mgr {
        guard.manager = Some(mgr);
    }
    guard.transport = Some(transport);
    guard.transport_kind = Some(transport_kind);
    guard.browser = Some(browser);
    guard.cdp_session_id = Some(cdp_session_id);
    guard.active_target = Some(identity);
    guard.active_element_hint = None;
    guard.active_tab_incognito = tab.incognito;
}

fn is_stale_or_hung_target_error(err: &BrowserError) -> bool {
    match err {
        BrowserError::TargetClosed(_) | BrowserError::TargetNotFound(_) => true,
        BrowserError::OperationTimeout { op, .. } => op == "Page.enable",
        _ => false,
    }
}

async fn detach_best_effort(transport: &Arc<dyn CdpTransport>, session_id: &str) {
    if session_id.trim().is_empty() {
        return;
    }
    let _ = transport
        .send_command(
            None,
            "Target.detachFromTarget",
            serde_json::json!({ "sessionId": session_id }),
            None,
            Duration::from_millis(250),
        )
        .await;
}

fn is_web_http_url(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

fn is_browser_settings_or_devtools_url(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    lower.starts_with("chrome://inspect")
        || lower.starts_with("edge://inspect")
        || lower.starts_with("devtools://")
}

fn push_unique_candidate<'a>(
    out: &mut Vec<&'a BrowserTarget>,
    seen: &mut HashSet<&'a str>,
    candidate: &'a BrowserTarget,
) {
    if seen.insert(candidate.identity.target_id.as_str()) {
        out.push(candidate);
    }
}

fn select_ready_send_button(
    elements: &[crate::browser::models::BrowserElement],
) -> Option<(&crate::browser::models::BrowserElement, &str)> {
    elements
        .iter()
        .filter(|el| {
            el.role == crate::browser::models::BrowserElementRole::Button
                && el.enabled
                && el.visible
                && el.rect.is_none_or(|r| r.2 > 1.0 && r.3 > 1.0)
        })
        .filter_map(|el| {
            let label = if !el.name.trim().is_empty() {
                el.name.trim()
            } else if !el.text.trim().is_empty() {
                el.text.trim()
            } else {
                el.placeholder.trim()
            };
            let score = score_send_button_label(label)?;
            let y_bias = el.rect.map_or(0_i64, |r| r.1 as i64);
            Some((score, y_bias, el, label))
        })
        .max_by_key(|(score, y_bias, _, _)| (*score, *y_bias))
        .map(|(_, _, el, label)| (el, label))
}

fn score_send_button_label(raw: &str) -> Option<u8> {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.is_empty()
        || [
            "stop",
            "cancel",
            "resend",
            "regenerate",
            "feedback",
            "voice",
            "microphone",
            "mic",
            "dictate",
            "attach",
            "upload",
            "file",
            "new chat",
            "share",
            "copy",
            "edit",
            "menu",
            "settings",
            "search",
            "more",
        ]
        .iter()
        .any(|bad| lower.contains(bad))
    {
        return None;
    }

    match lower.as_str() {
        "send prompt" | "send message" => Some(4),
        "send" => Some(3),
        "submit prompt" | "submit" => Some(2),
        _ if lower.starts_with("send ") => Some(1),
        _ => None,
    }
}

fn is_stop_generation_button(el: &crate::browser::models::BrowserElement) -> bool {
    if !el.enabled || !el.visible {
        return false;
    }
    let name_lower = el.name.trim().to_ascii_lowercase();
    let text_lower = el.text.trim().to_ascii_lowercase();
    [name_lower.as_str(), text_lower.as_str()]
        .into_iter()
        .any(|s| s == "stop" || s.starts_with("stop "))
}

fn ai_chat_root_host(validated_url: &str) -> Option<&'static str> {
    let parsed = url::Url::parse(validated_url).ok()?;
    if parsed.query().is_some() {
        return None;
    }
    let host = parsed.host_str()?.to_ascii_lowercase();
    let path = parsed.path();
    if (host == "chatgpt.com" || host == "www.chatgpt.com" || host == "chat.openai.com")
        && (path.is_empty() || path == "/")
    {
        Some("chatgpt.com")
    } else if host == "gemini.google.com"
        && (path.is_empty() || path == "/" || path == "/app" || path == "/app/")
    {
        Some("gemini.google.com")
    } else {
        None
    }
}

fn url_matches_ai_host(raw: &str, ai_host: &str) -> bool {
    let Ok(parsed) = url::Url::parse(raw) else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let lower = host.to_ascii_lowercase();
    match ai_host {
        "chatgpt.com" => {
            lower == "chatgpt.com" || lower == "www.chatgpt.com" || lower == "chat.openai.com"
        }
        "gemini.google.com" => lower == "gemini.google.com",
        _ => false,
    }
}

fn is_ai_conversation_thread_url(raw: &str) -> bool {
    let Ok(parsed) = url::Url::parse(raw) else {
        return false;
    };
    let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
    let path = parsed.path().to_ascii_lowercase();
    if host.contains("chatgpt.com") || host == "chat.openai.com" {
        return path.starts_with("/c/") && path.len() > 3;
    }
    if host == "gemini.google.com"
        && let Some(idx) = path.find("/app/")
    {
        return path.len() > idx + "/app/".len();
    }
    false
}

async fn try_reuse_open_ai_chat_tab(
    guard: &mut ControllerState,
    transport: &Arc<dyn CdpTransport>,
    session_id: &str,
    current_target: &BrowserTargetIdentity,
    validated_url: &str,
    op_timeout: Duration,
    token: &TaskToken,
) -> Result<Option<BrowserOperationResult>, BrowserError> {
    let Some(ai_host) = ai_chat_root_host(validated_url) else {
        return Ok(None);
    };
    let is_nm = guard.transport_kind == Some(BrowserTransportKind::NativeMessagingExtension);
    let already_in_thread = is_ai_conversation_thread_url(&current_target.url);
    if !is_nm && !already_in_thread {
        return Ok(None);
    }

    let targets = BrowserTargetManager::new(Arc::clone(transport));
    let live_targets = match targets.list_targets(Some(token), op_timeout).await {
        Ok(list) => list,
        Err(err @ BrowserError::Cancelled(_)) => return Err(err),
        Err(_) => return Ok(None),
    };
    let current_incognito = live_targets
        .iter()
        .find(|t| t.identity.target_id == current_target.target_id)
        .map_or(guard.active_tab_incognito, |t| t.incognito);

    let best = live_targets
        .into_iter()
        .filter(|t| {
            t.incognito == current_incognito && url_matches_ai_host(&t.identity.url, ai_host)
        })
        .max_by_key(|t| {
            let thread_score = u8::from(is_ai_conversation_thread_url(&t.identity.url)) * 8;
            let cur_score = u8::from(t.identity.target_id == current_target.target_id) * 4;
            let active_score = u8::from(t.active) * 2;
            let attached_score = u8::from(t.attached);
            thread_score + cur_score + active_score + attached_score
        });

    let Some(chosen) = best else {
        return Ok(None);
    };

    if chosen.identity.target_id == current_target.target_id {
        let mut identity = chosen.identity;
        identity.session_id = Some(session_id.to_string());
        guard.active_target = Some(identity.clone());
        guard.active_element_hint = None;
        guard.active_tab_incognito = chosen.incognito;
        wake_native_messaging_tab_focus(
            transport,
            guard.transport_kind,
            Some(session_id),
            token,
            op_timeout,
        )
        .await;
        let tab = BrowserTab {
            tab_id: identity.target_id,
            session_id: Some(session_id.to_string()),
            title: identity.title,
            url: identity.url.clone(),
            origin: identity.origin,
            active: true,
            incognito: chosen.incognito,
        };
        return Ok(Some(tab_nav_result(
            "continue_chat",
            tab,
            format!("continued active {ai_host} chat in '{}'", identity.url),
        )));
    }

    let probe_timeout = op_timeout.min(TAB_PROBE_TIMEOUT);
    let new_sid = match targets
        .attach_to_target(&chosen.identity.target_id, Some(token), probe_timeout)
        .await
    {
        Ok(sid) => sid,
        Err(err @ (BrowserError::Cancelled(_) | BrowserError::Disconnected(_))) => {
            return Err(err);
        }
        Err(_) => return Ok(None),
    };
    if let Err(err) = transport
        .send_command(
            Some(&new_sid),
            "Page.enable",
            serde_json::json!({}),
            Some(token),
            probe_timeout,
        )
        .await
    {
        if matches!(
            err,
            BrowserError::Cancelled(_) | BrowserError::Disconnected(_)
        ) {
            return Err(err);
        }
        detach_best_effort(transport, &new_sid).await;
        return Ok(None);
    }

    let mut identity = chosen.identity;
    identity.session_id = Some(new_sid.clone());
    guard.cdp_session_id = Some(new_sid.clone());
    guard.active_target = Some(identity.clone());
    guard.active_element_hint = None;
    guard.active_tab_incognito = chosen.incognito;
    wake_native_messaging_tab_focus(
        transport,
        guard.transport_kind,
        Some(&new_sid),
        token,
        op_timeout,
    )
    .await;

    let tab = BrowserTab {
        tab_id: identity.target_id,
        session_id: Some(new_sid),
        title: identity.title,
        url: identity.url.clone(),
        origin: identity.origin,
        active: true,
        incognito: chosen.incognito,
    };
    Ok(Some(tab_nav_result(
        "continue_chat",
        tab,
        format!("switched to active {ai_host} chat in '{}'", identity.url),
    )))
}

fn select_target_candidates(targets: &[BrowserTarget]) -> Vec<&BrowserTarget> {
    let mut out = Vec::with_capacity(targets.len());
    let mut seen = HashSet::with_capacity(targets.len());

    // Tier 0: The user's currently active non-incognito HTTP/HTTPS browser tab always comes first,
    // even if the VCA extension already left a debugger session attached to it.
    for t in targets.iter().rev() {
        if t.active && !t.incognito && is_web_http_url(&t.identity.url) {
            push_unique_candidate(&mut out, &mut seen, t);
        }
    }

    // Tier 1: unattached non-incognito http/https pages; try newest (last) and first before middle tabs
    // because Chrome lists older sleeping Memory Saver tabs alongside recently active tabs.
    let unattached_http: Vec<&BrowserTarget> = targets
        .iter()
        .filter(|t| !t.attached && !t.incognito && is_web_http_url(&t.identity.url))
        .collect();
    if let Some(last) = unattached_http.last().copied() {
        push_unique_candidate(&mut out, &mut seen, last);
    }
    if let Some(first) = unattached_http.first().copied() {
        push_unique_candidate(&mut out, &mut seen, first);
    }
    for t in unattached_http.into_iter().rev() {
        push_unique_candidate(&mut out, &mut seen, t);
    }

    // Tier 2: unattached non-incognito neutral pages (e.g. about:blank, chrome://newtab), preserving chrome://inspect.
    for t in targets.iter().rev() {
        if !t.attached && !t.incognito && !is_browser_settings_or_devtools_url(&t.identity.url) {
            push_unique_candidate(&mut out, &mut seen, t);
        }
    }

    // Tier 3: already-attached non-incognito http/https tabs (e.g. user opened DevTools on an active tab).
    for t in targets.iter().rev() {
        if t.attached && !t.incognito && is_web_http_url(&t.identity.url) {
            push_unique_candidate(&mut out, &mut seen, t);
        }
    }

    out
}

async fn attach_verified_target(
    transport: &Arc<dyn CdpTransport>,
    targets: &BrowserTargetManager,
    navigator: &BrowserNavigator,
    op_timeout: Duration,
    token: &TaskToken,
) -> Result<(BrowserTab, String), BrowserError> {
    let probe_timeout = op_timeout.min(TAB_PROBE_TIMEOUT);
    let existing_targets = targets.list_targets(Some(token), op_timeout).await?;

    for candidate in select_target_candidates(&existing_targets)
        .into_iter()
        .take(MAX_TARGET_PROBES)
    {
        let sid = match targets
            .attach_to_target(&candidate.identity.target_id, Some(token), probe_timeout)
            .await
        {
            Ok(sid) => sid,
            Err(err @ (BrowserError::Cancelled(_) | BrowserError::Disconnected(_))) => {
                return Err(err);
            }
            Err(err) => {
                tracing::debug!(
                    target_id = %candidate.identity.target_id,
                    url = %candidate.identity.url,
                    error = %err,
                    "skipping candidate CDP target during attach"
                );
                continue;
            }
        };

        match transport
            .send_command(
                Some(&sid),
                "Page.enable",
                serde_json::json!({}),
                Some(token),
                probe_timeout,
            )
            .await
        {
            Ok(_) => {
                return Ok((
                    BrowserTab {
                        tab_id: candidate.identity.target_id.clone(),
                        session_id: Some(sid.clone()),
                        title: candidate.identity.title.clone(),
                        url: candidate.identity.url.clone(),
                        origin: candidate.identity.origin.clone(),
                        active: true,
                        incognito: candidate.incognito,
                    },
                    sid,
                ));
            }
            Err(BrowserError::Cancelled(reason)) => {
                detach_best_effort(transport, &sid).await;
                return Err(BrowserError::Cancelled(reason));
            }
            Err(BrowserError::Disconnected(reason)) => {
                return Err(BrowserError::Disconnected(reason));
            }
            Err(err) => {
                tracing::warn!(
                    target_id = %candidate.identity.target_id,
                    url = %candidate.identity.url,
                    error = %err,
                    "candidate CDP target failed Page.enable probe; detaching and trying next tab"
                );
                detach_best_effort(transport, &sid).await;
            }
        }
    }

    navigator.new_tab(None, 2_000, token).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser::models::{CdpEvent, MockCdpTransport};
    use crate::execution::cancellation::CancellationController;
    use serde_json::json;
    use std::sync::atomic::{AtomicBool, Ordering};

    fn make_target(id: &str, url: &str, attached: bool) -> BrowserTarget {
        BrowserTarget {
            identity: BrowserTargetIdentity {
                target_id: id.to_string(),
                session_id: None,
                origin: extract_origin(url),
                url: url.to_string(),
                title: id.to_string(),
            },
            target_type: "page".to_string(),
            attached,
            active: false,
            incognito: false,
        }
    }

    #[test]
    fn select_target_candidates_prioritizes_unattached_web_and_preserves_inspect() {
        let targets = vec![
            make_target("inspect-1", "chrome://inspect/#remote-debugging", false),
            make_target("attached-web", "https://devtools.example/", true),
            make_target("old-web", "https://old.example/", false),
            make_target("newtab-1", "chrome://newtab/", false),
            make_target("newest-web", "https://newest.example/", false),
        ];

        let ordered_ids: Vec<&str> = select_target_candidates(&targets)
            .into_iter()
            .map(|t| t.identity.target_id.as_str())
            .collect();

        assert_eq!(
            ordered_ids,
            vec!["newest-web", "old-web", "newtab-1", "attached-web"]
        );
    }

    #[tokio::test]
    async fn attach_verified_target_detaches_hung_tab_and_selects_live_tab() {
        let transport_concrete = Arc::new(MockCdpTransport::new());
        let transport: Arc<dyn CdpTransport> =
            Arc::clone(&transport_concrete) as Arc<dyn CdpTransport>;
        transport_concrete.set_handler(|sid, method, params| match method {
            "Target.getTargets" => Ok(json!({
                "targetInfos": [
                    {
                        "targetId": "tab-discarded",
                        "type": "page",
                        "title": "Sleeping Tab",
                        "url": "https://sleeping.example/",
                        "attached": false
                    },
                    {
                        "targetId": "tab-live",
                        "type": "page",
                        "title": "Live Tab",
                        "url": "https://live.example/",
                        "attached": false
                    }
                ]
            })),
            "Target.attachToTarget" => {
                let tid = params["targetId"].as_str().unwrap_or("");
                Ok(json!({ "sessionId": format!("sid-{tid}") }))
            }
            "Page.enable" => {
                if sid == Some("sid-tab-live") {
                    Err(BrowserError::OperationTimeout {
                        op: "Page.enable".to_string(),
                        timeout_ms: 750,
                    })
                } else {
                    Ok(json!({}))
                }
            }
            "Target.detachFromTarget" => Ok(json!({})),
            "Page.getNavigationHistory" => Ok(json!({
                "currentIndex": 0,
                "entries": [{ "id": 1, "url": "https://github.com/", "title": "GitHub" }]
            })),
            "Page.navigate" => Ok(json!({ "frameId": "main", "loaderId": "loader-1" })),
            other => panic!("unexpected CDP method '{other}'"),
        });

        let targets = BrowserTargetManager::new(Arc::clone(&transport));
        let navigator = BrowserNavigator::new(Arc::clone(&transport), Duration::from_secs(2));
        let cancel = CancellationController::new();
        let token = cancel.begin_task(None);

        let (tab, sid) = attach_verified_target(
            &transport,
            &targets,
            &navigator,
            Duration::from_secs(2),
            &token,
        )
        .await
        .expect("should fall back to live responsive tab");

        assert_eq!(tab.tab_id, "tab-discarded");
        assert_eq!(sid, "sid-tab-discarded");

        let cmds = transport_concrete.take_commands();
        assert!(cmds.iter().any(|(_, m, p)| {
            m == "Target.detachFromTarget" && p["sessionId"] == "sid-tab-live"
        }));
    }

    #[tokio::test]
    async fn attach_verified_target_creates_new_tab_when_existing_tabs_fail_page_enable() {
        let transport_concrete = Arc::new(MockCdpTransport::new());
        let transport: Arc<dyn CdpTransport> =
            Arc::clone(&transport_concrete) as Arc<dyn CdpTransport>;
        transport_concrete.set_handler(|sid, method, params| match method {
            "Target.getTargets" => Ok(json!({
                "targetInfos": [
                    {
                        "targetId": "tab-inspect",
                        "type": "page",
                        "title": "Inspect",
                        "url": "chrome://inspect/#remote-debugging",
                        "attached": false
                    },
                    {
                        "targetId": "tab-hung",
                        "type": "page",
                        "title": "Hung",
                        "url": "https://hung.example/",
                        "attached": false
                    }
                ]
            })),
            "Target.attachToTarget" => {
                let tid = params["targetId"].as_str().unwrap_or("");
                Ok(json!({ "sessionId": format!("sid-{tid}") }))
            }
            "Target.createTarget" => Ok(json!({ "targetId": "tab-fresh" })),
            "Page.enable" => {
                if sid == Some("sid-tab-fresh") {
                    Ok(json!({}))
                } else {
                    Err(BrowserError::OperationTimeout {
                        op: "Page.enable".to_string(),
                        timeout_ms: 750,
                    })
                }
            }
            "Target.detachFromTarget" => Ok(json!({})),
            "Page.getNavigationHistory" => Ok(json!({
                "currentIndex": 0,
                "entries": [{ "id": 1, "url": "about:blank", "title": "about:blank" }]
            })),
            "Runtime.evaluate" => panic!("no JS evaluation allowed"),
            other => panic!("unexpected CDP method '{other}'"),
        });

        let targets = BrowserTargetManager::new(Arc::clone(&transport));
        let navigator = BrowserNavigator::new(Arc::clone(&transport), Duration::from_secs(2));
        let cancel = CancellationController::new();
        let token = cancel.begin_task(None);

        let (tab, sid) = attach_verified_target(
            &transport,
            &targets,
            &navigator,
            Duration::from_secs(2),
            &token,
        )
        .await
        .expect("should create fresh blank tab instead of using hung or inspect tabs");

        assert_eq!(tab.tab_id, "tab-fresh");
        assert_eq!(sid, "sid-tab-fresh");
    }

    #[tokio::test]
    async fn navigate_url_recovers_in_fresh_tab_when_active_session_stalls_on_page_enable() {
        let transport = Arc::new(MockCdpTransport::new());
        let weak_transport = Arc::downgrade(&transport);
        let recovered_created = Arc::new(AtomicBool::new(false));
        let created_flag = Arc::clone(&recovered_created);

        transport.set_handler(move |sid, method, params| match method {
            "Target.getTargets" => {
                let mut infos = vec![json!({
                    "targetId": "tab-stale",
                    "type": "page",
                    "title": "Stale",
                    "url": "https://stale.example/",
                    "attached": true
                })];
                if created_flag.load(Ordering::Relaxed) {
                    infos.push(json!({
                        "targetId": "tab-fresh",
                        "type": "page",
                        "title": "GitHub",
                        "url": "https://github.com/",
                        "attached": true
                    }));
                }
                Ok(json!({ "targetInfos": infos }))
            }
            "Page.enable" => {
                if sid == Some("sid-stale") {
                    Err(BrowserError::OperationTimeout {
                        op: "Page.enable".to_string(),
                        timeout_ms: 5000,
                    })
                } else {
                    if let Some(tx) = weak_transport.upgrade() {
                        let emit_sid = sid.map(str::to_string);
                        tokio::spawn(async move {
                            tokio::time::sleep(Duration::from_millis(5)).await;
                            tx.emit_event(CdpEvent {
                                session_id: emit_sid,
                                method: "Page.loadEventFired".to_string(),
                                params: json!({ "timestamp": 1.0 }),
                            });
                        });
                    }
                    Ok(json!({}))
                }
            }
            "Target.createTarget" => {
                created_flag.store(true, Ordering::Relaxed);
                Ok(json!({ "targetId": "tab-fresh" }))
            }
            "Target.attachToTarget" => {
                let tid = params["targetId"].as_str().unwrap_or("");
                Ok(json!({ "sessionId": format!("sid-{tid}") }))
            }
            "Target.detachFromTarget" => Ok(json!({})),
            "Page.getNavigationHistory" => Ok(json!({
                "currentIndex": 0,
                "entries": [{ "id": 1, "url": "https://github.com/", "title": "GitHub" }]
            })),
            "Page.navigate" => Ok(json!({ "frameId": "main", "loaderId": "loader-1" })),
            other => panic!("unexpected CDP method '{other}'"),
        });

        let controller = BrowserController::for_transport(
            BrowserKind::Chrome,
            Arc::clone(&transport) as Arc<dyn CdpTransport>,
            BrowserTargetIdentity {
                target_id: "tab-stale".to_string(),
                session_id: Some("sid-stale".to_string()),
                origin: "https://stale.example".to_string(),
                url: "https://stale.example/".to_string(),
                title: "Stale".to_string(),
            },
            Some("sid-stale".to_string()),
            Duration::from_secs(2),
        );

        let registry = ApplicationRegistry::default();
        let cancel = CancellationController::new();
        let token = cancel.begin_task(None);

        let res = controller
            .navigate_url(
                BrowserKind::Chrome,
                "https://github.com/",
                &registry,
                &token,
            )
            .await
            .expect("stale Page.enable should recover cleanly on fresh tab");

        let tab = res.tab.expect("navigation result includes tab");
        assert_eq!(tab.tab_id, "tab-fresh");
        assert_eq!(
            controller
                .session_snapshot()
                .await
                .and_then(|s| s.active_tab_id)
                .as_deref(),
            Some("tab-fresh")
        );

        let cmds = transport.take_commands();
        assert!(
            cmds.iter().any(|(_, m, p)| {
                m == "Target.detachFromTarget" && p["sessionId"] == "sid-stale"
            })
        );
    }

    #[tokio::test]
    async fn try_connect_existing_reattaches_without_reconnect_after_close_tab() {
        let transport = Arc::new(MockCdpTransport::new());
        transport.set_handler(|_sid, method, params| match method {
            "Target.closeTarget" => Ok(json!({ "success": true })),
            "Target.getTargets" => Ok(json!({
                "targetInfos": [{
                    "targetId": "tab-remaining",
                    "type": "page",
                    "title": "Docs",
                    "url": "https://doc.rust-lang.org/",
                    "attached": false
                }]
            })),
            "Target.attachToTarget" => {
                let tid = params["targetId"].as_str().unwrap_or("");
                Ok(json!({ "sessionId": format!("sid-{tid}") }))
            }
            "Page.enable" => Ok(json!({})),
            other => panic!("unexpected CDP method '{other}'"),
        });

        let controller = BrowserController::for_transport(
            BrowserKind::Chrome,
            Arc::clone(&transport) as Arc<dyn CdpTransport>,
            BrowserTargetIdentity {
                target_id: "tab-old".to_string(),
                session_id: Some("sid-old".to_string()),
                origin: "https://old.example".to_string(),
                url: "https://old.example/".to_string(),
                title: "Old".to_string(),
            },
            Some("sid-old".to_string()),
            Duration::from_secs(2),
        );

        let cancel = CancellationController::new();
        let token = cancel.begin_task(None);

        controller
            .close_tab(None, &token)
            .await
            .expect("close_tab should clear active target while keeping transport");

        let reattached = controller
            .try_connect_existing(BrowserKind::Chrome, &token)
            .await
            .expect("reattach on connected transport must not error")
            .expect("should reattach remaining live tab on same connected transport");

        assert_eq!(reattached.tab_id, "tab-remaining");
        assert_eq!(
            controller
                .session_snapshot()
                .await
                .and_then(|s| s.active_tab_id)
                .as_deref(),
            Some("tab-remaining")
        );
    }

    #[test]
    fn select_target_candidates_prioritizes_active_web_tab_even_when_attached() {
        let mut active_chatgpt = make_target("137750795", "https://chatgpt.com/", true);
        active_chatgpt.active = true;
        let bg_callback = make_target("137750792", "http://localhost:57269/auth/callback", false);
        let bg_other = make_target("137750789", "https://example.com/", false);
        let targets = vec![bg_other, bg_callback, active_chatgpt];

        let ordered_ids: Vec<&str> = select_target_candidates(&targets)
            .into_iter()
            .map(|t| t.identity.target_id.as_str())
            .collect();

        assert_eq!(ordered_ids[0], "137750795");
    }

    #[tokio::test]
    async fn click_send_button_if_ready_clicks_enabled_send_and_ignores_stop() {
        let transport = Arc::new(MockCdpTransport::new());
        transport.set_handler(|_sid, method, params| match method {
            "Accessibility.getFullAXTree" => Ok(json!({
                "nodes": [
                    {
                        "nodeId": "1",
                        "role": { "value": "button" },
                        "name": { "value": "Use voice mode" },
                        "backendDOMNodeId": 201,
                        "frameId": "main"
                    },
                    {
                        "nodeId": "2",
                        "role": { "value": "button" },
                        "name": { "value": "Send" },
                        "backendDOMNodeId": 202,
                        "frameId": "main"
                    }
                ]
            })),
            "DOM.getDocument" => Ok(json!({
                "root": {
                    "nodeId": 1,
                    "backendNodeId": 1,
                    "documentURL": "https://chatgpt.com/",
                    "frameId": "main",
                    "children": [
                        { "backendNodeId": 201, "localName": "button", "attributes": [] },
                        { "backendNodeId": 202, "localName": "button", "attributes": [] }
                    ]
                }
            })),
            "DOM.describeNode" => Ok(json!({
                "node": {
                    "localName": "button",
                    "attributes": []
                }
            })),
            "DOM.getBoxModel" => {
                let b_id = params["backendNodeId"].as_i64().unwrap_or(0);
                let y = if b_id == 202 { 372.0 } else { 300.0 };
                Ok(json!({
                    "model": { "content": [1335.0, y, 1371.0, y, 1371.0, y + 36.0, 1335.0, y + 36.0] }
                }))
            }
            "DOM.getContentQuads" => {
                let b_id = params["backendNodeId"].as_i64().unwrap_or(0);
                let y = if b_id == 202 { 372.0 } else { 300.0 };
                Ok(json!({
                    "quads": [[1335.0, y, 1371.0, y, 1371.0, y + 36.0, 1335.0, y + 36.0]]
                }))
            }
            "Target.getTargetInfo" => Ok(json!({
                "targetInfo": {
                    "targetId": "tab-chat",
                    "type": "page",
                    "title": "ChatGPT",
                    "url": "https://chatgpt.com/"
                }
            })),
            "Target.getTargets" => Ok(json!({
                "targetInfos": [{
                    "targetId": "tab-chat",
                    "type": "page",
                    "title": "ChatGPT",
                    "url": "https://chatgpt.com/",
                    "attached": true,
                    "active": true
                }]
            })),
            "DOM.scrollIntoViewIfNeeded" => Ok(json!({})),
            "DOM.focus" => Ok(json!({})),
            "Input.dispatchKeyEvent" => Ok(json!({})),
            "Input.dispatchMouseEvent" => Ok(json!({})),
            other => panic!("unexpected CDP method '{other}'"),
        });

        let controller = BrowserController::for_transport(
            BrowserKind::Chrome,
            Arc::clone(&transport) as Arc<dyn CdpTransport>,
            BrowserTargetIdentity {
                target_id: "tab-chat".to_string(),
                session_id: Some("sid-chat".to_string()),
                origin: "https://chatgpt.com".to_string(),
                url: "https://chatgpt.com/".to_string(),
                title: "ChatGPT".to_string(),
            },
            Some("sid-chat".to_string()),
            Duration::from_secs(2),
        );

        let cancel = CancellationController::new();
        let token = cancel.begin_task(None);
        let clicked = controller
            .click_send_button_if_ready(&token)
            .await
            .expect("send fallback should succeed")
            .expect("Send button should be clicked");
        assert!(clicked.detail.contains("Send") || clicked.matched_element.is_some());

        let cmds = transport.take_commands();
        assert!(cmds.iter().any(|(_, m, _)| m == "DOM.focus"));
        assert!(cmds.iter().any(|(_, m, _)| m == "Input.dispatchKeyEvent"));
        assert!(cmds.iter().any(|(_, m, _)| m == "Input.dispatchMouseEvent"));
    }

    #[tokio::test]
    async fn navigate_url_ai_root_reuses_existing_active_chat_without_reloading() {
        let attached_to_chat = Arc::new(AtomicBool::new(false));
        let attached_flag = Arc::clone(&attached_to_chat);
        let transport = Arc::new(MockCdpTransport::new());
        transport.set_handler(move |_sid, method, params| match method {
            "Target.getTargets" => Ok(json!({
                "targetInfos": [
                    {
                        "targetId": "tab-extensions",
                        "type": "page",
                        "title": "Extensions",
                        "url": "chrome://extensions/",
                        "attached": true,
                        "active": true,
                        "incognito": false
                    },
                    {
                        "targetId": "tab-incog-chat",
                        "type": "page",
                        "title": "Secret Chat",
                        "url": "https://chatgpt.com/c/secret-incog",
                        "attached": false,
                        "active": true,
                        "incognito": true
                    },
                    {
                        "targetId": "tab-chat",
                        "type": "page",
                        "title": "Existing Conversation",
                        "url": "https://chatgpt.com/c/691234-prev",
                        "attached": false,
                        "active": false,
                        "incognito": false
                    }
                ]
            })),
            "Target.getTargetInfo" => Ok(json!({
                "targetInfo": {
                    "targetId": "tab-extensions",
                    "type": "page",
                    "title": "Extensions",
                    "url": "chrome://extensions/",
                    "active": true,
                    "incognito": false
                }
            })),
            "Target.attachToTarget" => {
                assert_eq!(params["targetId"].as_str(), Some("tab-chat"));
                attached_flag.store(true, Ordering::SeqCst);
                Ok(json!({ "sessionId": "sid-chat" }))
            }
            "Page.enable"
            | "Page.bringToFront"
            | "Target.activateTarget"
            | "Emulation.setFocusEmulationEnabled" => Ok(json!({})),
            other => panic!("unexpected CDP method '{other}' (must not Page.navigate!)"),
        });

        let controller = BrowserController::for_transport(
            BrowserKind::Chrome,
            Arc::clone(&transport) as Arc<dyn CdpTransport>,
            BrowserTargetIdentity {
                target_id: "tab-extensions".to_string(),
                session_id: Some("sid-ext".to_string()),
                origin: "chrome://extensions".to_string(),
                url: "chrome://extensions/".to_string(),
                title: "Extensions".to_string(),
            },
            Some("sid-ext".to_string()),
            Duration::from_secs(2),
        );
        controller.state.lock().await.transport_kind =
            Some(BrowserTransportKind::NativeMessagingExtension);

        let reg = ApplicationRegistry::default();
        let cancel = CancellationController::new();
        let token = cancel.begin_task(None);
        let res = controller
            .navigate_url(BrowserKind::Chrome, "https://chatgpt.com/", &reg, &token)
            .await
            .expect("should reuse existing normal ChatGPT conversation tab");
        assert!(attached_to_chat.load(Ordering::SeqCst));
        assert_eq!(
            res.tab.as_ref().map(|t| t.url.as_str()),
            Some("https://chatgpt.com/c/691234-prev")
        );
        assert_eq!(res.tab.as_ref().map(|t| t.incognito), Some(false));
        assert!(!controller.is_active_tab_incognito().await);
        assert!(
            !transport
                .take_commands()
                .iter()
                .any(|(_, m, _)| m == "Page.navigate")
        );
    }

    #[test]
    fn select_target_candidates_skips_incognito_for_normal_navigation() {
        let mut incog = make_target("tab-incog", "https://chatgpt.com/c/secret", false);
        incog.active = true;
        incog.incognito = true;
        let mut normal = make_target("tab-norm", "https://chatgpt.com/", false);
        normal.active = false;
        normal.incognito = false;

        let targets = [incog, normal];
        let chosen = select_target_candidates(&targets);
        assert_eq!(chosen.len(), 1);
        assert_eq!(chosen[0].identity.target_id, "tab-norm");
        assert!(!chosen[0].incognito);
    }

    #[tokio::test]
    async fn read_page_preserves_active_tab_incognito_flag() {
        let transport = Arc::new(MockCdpTransport::new());
        transport.set_handler(|_sid, method, _params| match method {
            "Accessibility.getFullAXTree" => Ok(json!({
                "nodes": [
                    {
                        "nodeId": "0",
                        "role": { "value": "RootWebArea" },
                        "name": { "value": "Private Page" },
                        "childIds": ["1"]
                    },
                    {
                        "nodeId": "1",
                        "parentId": "0",
                        "role": { "value": "StaticText" },
                        "name": { "value": "Secret note" }
                    }
                ]
            })),
            other => panic!("unexpected CDP method '{other}'"),
        });

        let controller = BrowserController::for_transport(
            BrowserKind::Chrome,
            Arc::clone(&transport) as Arc<dyn CdpTransport>,
            BrowserTargetIdentity {
                target_id: "tab-incog".to_string(),
                session_id: Some("sid-incog".to_string()),
                origin: "https://example.com".to_string(),
                url: "https://example.com/private".to_string(),
                title: "Private Page".to_string(),
            },
            Some("sid-incog".to_string()),
            Duration::from_secs(2),
        );
        controller.state.lock().await.active_tab_incognito = true;

        let cancel = CancellationController::new();
        let token = cancel.begin_task(None);
        let (res, quarantined) = controller.read_page(1000, &token).await.unwrap();
        assert_eq!(res.tab.as_ref().map(|t| t.incognito), Some(true));
        assert!(quarantined.as_escaped_body().contains("Secret note"));
    }

    #[tokio::test]
    async fn browser_controller_fails_honestly_on_disconnect_and_recovers_when_reconnected() {
        let transport = Arc::new(MockCdpTransport::new());
        transport.set_handler(|_sid, method, _params| match method {
            "Target.getTargets" => Ok(json!({
                "targetInfos": [{
                    "targetId": "tab-live",
                    "type": "page",
                    "title": "Rust Docs",
                    "url": "https://doc.rust-lang.org/",
                    "attached": true
                }]
            })),
            "Target.attachToTarget" => Ok(json!({ "sessionId": "sid-live" })),
            "Page.enable" => Ok(json!({})),
            "Accessibility.getFullAXTree" => Ok(json!({
                "nodes": [
                    { "nodeId": "0", "role": { "value": "RootWebArea" }, "name": { "value": "Rust Docs" }, "childIds": ["1"] },
                    { "nodeId": "1", "parentId": "0", "role": { "value": "StaticText" }, "name": { "value": "Recovered cleanly" } }
                ]
            })),
            _ => Ok(json!({})),
        });

        let controller = BrowserController::for_transport(
            BrowserKind::Chrome,
            Arc::clone(&transport) as Arc<dyn CdpTransport>,
            BrowserTargetIdentity {
                target_id: "tab-live".to_string(),
                session_id: Some("sid-live".to_string()),
                origin: "https://doc.rust-lang.org".to_string(),
                url: "https://doc.rust-lang.org/".to_string(),
                title: "Rust Docs".to_string(),
            },
            Some("sid-live".to_string()),
            Duration::from_secs(2),
        );

        let cancel = CancellationController::new();
        let token = cancel.begin_task(None);

        // Simulate browser crash / transport disconnect.
        transport.set_state(BrowserConnectionState::Disconnected);
        let err = controller.read_page(500, &token).await.unwrap_err();
        assert!(matches!(err, BrowserError::Disconnected(_)));

        // Reconnect succeeds once transport returns to Connected without lingering wedged state.
        transport.set_state(BrowserConnectionState::Connected);
        let reattached = controller
            .try_connect_existing(BrowserKind::Chrome, &token)
            .await
            .unwrap()
            .expect("should reattach cleanly after reconnect");
        assert_eq!(reattached.tab_id, "tab-live");

        let (_res, quarantined) = controller.read_page(500, &token).await.unwrap();
        assert!(quarantined.as_escaped_body().contains("Recovered cleanly"));
    }

    #[tokio::test]
    async fn go_back_succeeds_after_tab_url_changes_on_connected_transport() {
        let transport = Arc::new(MockCdpTransport::new());
        let reg = ApplicationRegistry::default();
        transport.set_handler(|_sid, method, _params| match method {
            "Target.getTargets" => Ok(json!({
                "targetInfos": [{
                    "targetId": "tab-nav",
                    "type": "page",
                    "title": "Second Page",
                    "url": "http://127.0.0.1:8080/second",
                    "attached": true
                }]
            })),
            "Target.attachToTarget" => Ok(json!({ "sessionId": "sid-nav" })),
            "Page.enable" | "Page.navigateToHistoryEntry" | "Page.bringToFront" => Ok(json!({})),
            "Page.getNavigationHistory" => Ok(json!({
                "currentIndex": 1,
                "entries": [
                    { "id": 1, "url": "http://127.0.0.1:8080/", "title": "Root Page" },
                    { "id": 2, "url": "http://127.0.0.1:8080/second", "title": "Second Page" }
                ]
            })),
            "Runtime.getProperties" => Ok(json!({ "result": [] })),
            "Page.getFrameTree" => Ok(json!({
                "frameTree": {
                    "frame": { "id": "main", "url": "http://127.0.0.1:8080/", "loaderId": "l1" }
                }
            })),
            "Target.getTargetInfo" => Ok(json!({
                "targetInfo": {
                    "targetId": "tab-nav",
                    "type": "page",
                    "title": "Root Page",
                    "url": "http://127.0.0.1:8080/"
                }
            })),
            _ => Ok(json!({})),
        });

        // Initial target held URL `/`, while Chrome tab already navigated to `/second`.
        let controller = BrowserController::for_transport(
            BrowserKind::Chrome,
            Arc::clone(&transport) as Arc<dyn CdpTransport>,
            BrowserTargetIdentity {
                target_id: "tab-nav".to_string(),
                session_id: Some("sid-nav".to_string()),
                origin: "http://127.0.0.1:8080".to_string(),
                url: "http://127.0.0.1:8080/".to_string(),
                title: "Root Page".to_string(),
            },
            Some("sid-nav".to_string()),
            Duration::from_secs(2),
        );

        let cancel = CancellationController::new();
        let token = cancel.begin_task(None);
        let back_res = controller
            .go_back(Some(BrowserKind::Chrome), &reg, &token)
            .await
            .expect("go_back must refresh live target instead of reporting disconnected after link navigation");
        assert!(back_res.detail.contains("http://127.0.0.1:8080/"));
    }

    #[tokio::test]
    async fn read_page_section_pages_without_duplication_and_tracks_stale_search_url() {
        let full_text = "First paragraph.\n\nSecond paragraph is here. Third sentence follows.";
        let (s1, next1, total1) = slice_page_section(full_text, 0, 30);
        assert_eq!(total1, full_text.chars().count());
        assert_eq!(s1, "First paragraph.");
        assert!(next1 > 0 && next1 < total1);

        let (s2, next2, total2) = slice_page_section(full_text, next1, 30);
        assert_eq!(total2, total1);
        assert_eq!(s2, "Second paragraph is here.");
        assert!(next2 > next1 && next2 < total2);

        let (s3, next3, total3) = slice_page_section(full_text, next2, 30);
        assert_eq!(total3, total1);
        assert_eq!(s3, "Third sentence follows.");
        assert_eq!(next3, total3);

        let (s4, next4, _) = slice_page_section(full_text, next3, 30);
        assert!(s4.is_empty());
        assert_eq!(next4, total3);

        // Stale search URL detection + read_page_section + stop scrolling flag
        let transport = Arc::new(MockCdpTransport::new());
        transport.set_handler(|_sid, method, _params| match method {
            "Accessibility.getFullAXTree" => Ok(json!({
                "nodes": [
                    { "nodeId": "0", "role": { "value": "RootWebArea" }, "name": { "value": "SERP" }, "childIds": ["r1"] },
                    { "nodeId": "r1", "parentId": "0", "role": { "value": "link" }, "name": { "value": "Result One" }, "childIds": ["h1"], "backendDOMNodeId": 50 },
                    { "nodeId": "h1", "parentId": "r1", "role": { "value": "heading" }, "name": { "value": "Result One" } }
                ]
            })),
            "DOM.getDocument" => Ok(json!({
                "root": { "nodeId": 1, "backendNodeId": 1, "documentURL": "https://www.google.com/search?q=vca", "frameId": "main", "children": [] }
            })),
            "DOM.describeNode" => Ok(json!({
                "node": { "localName": "a", "attributes": ["href", "https://example.org/one"] }
            })),
            "DOM.getBoxModel" => Ok(json!({
                "model": { "content": [0.0, 0.0, 100.0, 0.0, 100.0, 20.0, 0.0, 20.0] }
            })),
            _ => Ok(json!({})),
        });

        let controller = BrowserController::for_transport(
            BrowserKind::Chrome,
            Arc::clone(&transport) as Arc<dyn CdpTransport>,
            BrowserTargetIdentity {
                target_id: "tab-serp".to_string(),
                session_id: Some("sid-serp".to_string()),
                origin: "https://www.google.com".to_string(),
                url: "https://www.google.com/search?q=vca".to_string(),
                title: "vca - Google Search".to_string(),
            },
            Some("sid-serp".to_string()),
            Duration::from_secs(2),
        );
        assert!(controller.is_search_results_stale("https://www.google.com/search?q=vca"));

        let cancel = CancellationController::new();
        let token = cancel.begin_task(None);
        let links = controller
            .extract_search_result_links(&token)
            .await
            .expect("extract_search_result_links should succeed");
        assert_eq!(links.len(), 1);
        assert_eq!(
            controller.last_search_url().as_deref(),
            Some("https://www.google.com/search?q=vca")
        );
        assert!(!controller.is_search_results_stale("https://www.google.com/search?q=vca"));
        assert!(!controller.is_search_results_stale("https://www.google.com/search?q=vca#top"));
        assert!(controller.is_search_results_stale("https://example.org/one"));

        controller.request_stop_scrolling();
        assert!(controller.is_scroll_stop_requested());
        let stopped = controller
            .scroll_to_edge(true, &token)
            .await
            .expect_err("stop flag must cancel scroll_to_edge");
        assert!(matches!(stopped, BrowserError::Cancelled(_)));
        assert!(!controller.is_scroll_stop_requested());
    }
}
