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
    BrowserOperationResult, BrowserSession, BrowserTab, BrowserTargetIdentity,
    BrowserWaitCondition, CdpTransport, extract_origin,
};
use crate::browser::navigation::BrowserNavigator;
use crate::browser::readiness::BrowserReadinessWaiter;
use crate::browser::targets::BrowserTargetManager;
use crate::execution::action::ScrollDirection;
use crate::execution::cancellation::TaskToken;
use crate::safety::{QuarantinedText, UntrustedDataGuard, UntrustedSource};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;

#[derive(Default)]
struct ControllerState {
    manager: Option<BrowserManager>,
    transport: Option<Arc<dyn CdpTransport>>,
    browser: Option<BrowserKind>,
    cdp_session_id: Option<String>,
    active_target: Option<BrowserTargetIdentity>,
    active_element_hint: Option<BrowserElementHint>,
}

/// High-level async CDP controller scoped per `ExecutionEngine` / `VcaSession` instance.
pub struct BrowserController {
    state: Mutex<ControllerState>,
    connect_timeout: Duration,
    op_timeout: Duration,
    search_url_template: String,
    allow_managed_launch: bool,
}

impl std::fmt::Debug for BrowserController {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BrowserController")
            .field("connect_timeout", &self.connect_timeout)
            .field("op_timeout", &self.op_timeout)
            .field("allow_managed_launch", &self.allow_managed_launch)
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
                browser: Some(browser),
                cdp_session_id,
                active_target: Some(initial_target),
                active_element_hint: None,
            }),
            connect_timeout: op_timeout,
            op_timeout,
            search_url_template: "https://www.google.com/search?q={query}".to_string(),
            allow_managed_launch: false,
        }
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

    /// Probes and attaches to an already-running loopback CDP session (either VCA's persistent
    /// profile or the user's running Chrome/Edge if `chrome://inspect/#remote-debugging` / port
    /// `9222` is enabled) WITHOUT spawning any new browser process.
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
        let same_browser = guard.browser == Some(browser);
        let already_connected = same_browser
            && guard
                .transport
                .as_ref()
                .is_some_and(|t| t.connection_state() == BrowserConnectionState::Connected);

        if already_connected
            && let (Some(transport), Some(target)) = (&guard.transport, &guard.active_target)
        {
            let targets = BrowserTargetManager::new(Arc::clone(transport));
            if let Ok(live) = targets
                .verify_target_live(target, Some(token), self.op_timeout)
                .await
            {
                guard.active_target = Some(live.clone());
                return Ok(Some(BrowserTab {
                    tab_id: live.target_id,
                    session_id: live.session_id.or_else(|| guard.cdp_session_id.clone()),
                    title: live.title,
                    url: live.url,
                    origin: live.origin,
                    active: true,
                }));
            }
        }

        if !self.allow_managed_launch {
            return Ok(None);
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

        let existing_targets = targets.list_targets(Some(token), self.op_timeout).await?;
        let preferred_target = existing_targets
            .iter()
            .find(|t| {
                let url_l = t.identity.url.to_ascii_lowercase();
                url_l.starts_with("http://") || url_l.starts_with("https://")
            })
            .cloned()
            .or_else(|| existing_targets.into_iter().next());
        let (tab, cdp_session_id) = if let Some(first) = preferred_target {
            let sid = targets
                .attach_to_target(&first.identity.target_id, Some(token), self.op_timeout)
                .await?;
            let _ = transport
                .send_command(
                    Some(&sid),
                    "Page.enable",
                    serde_json::json!({}),
                    Some(token),
                    self.op_timeout,
                )
                .await;
            (
                BrowserTab {
                    tab_id: first.identity.target_id,
                    session_id: Some(sid.clone()),
                    title: first.identity.title,
                    url: first.identity.url,
                    origin: first.identity.origin,
                    active: true,
                },
                sid,
            )
        } else {
            navigator.new_tab(None, 2_000, token).await?
        };

        let mut identity = identity_from_tab(&tab, Some(cdp_session_id.clone()));
        if identity.origin.is_empty() && !identity.url.is_empty() {
            identity.origin = extract_origin(&identity.url);
        }

        if session.managed_by_vca {
            guard.manager = Some(mgr);
        }
        guard.transport = Some(transport);
        guard.browser = Some(browser);
        guard.cdp_session_id = Some(cdp_session_id);
        guard.active_target = Some(identity);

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

        let same_browser = guard.browser == Some(browser);
        let already_connected = same_browser
            && guard
                .transport
                .as_ref()
                .is_some_and(|t| t.connection_state() == BrowserConnectionState::Connected);

        if already_connected
            && let (Some(transport), Some(target)) = (&guard.transport, &guard.active_target)
        {
            let targets = BrowserTargetManager::new(Arc::clone(transport));
            if let Ok(live) = targets
                .verify_target_live(target, Some(token), self.op_timeout)
                .await
            {
                guard.active_target = Some(live.clone());
                return Ok(BrowserTab {
                    tab_id: live.target_id,
                    session_id: live.session_id.or_else(|| guard.cdp_session_id.clone()),
                    title: live.title,
                    url: live.url,
                    origin: live.origin,
                    active: true,
                });
            }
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

        let existing_targets = targets.list_targets(Some(token), self.op_timeout).await?;
        let preferred_target = existing_targets
            .iter()
            .find(|t| {
                let url_l = t.identity.url.to_ascii_lowercase();
                url_l.starts_with("http://") || url_l.starts_with("https://")
            })
            .cloned()
            .or_else(|| existing_targets.into_iter().next());
        let (tab, cdp_session_id) = if let Some(first) = preferred_target {
            let sid = targets
                .attach_to_target(&first.identity.target_id, Some(token), self.op_timeout)
                .await?;
            let _ = transport
                .send_command(
                    Some(&sid),
                    "Page.enable",
                    serde_json::json!({}),
                    Some(token),
                    self.op_timeout,
                )
                .await;
            (
                BrowserTab {
                    tab_id: first.identity.target_id,
                    session_id: Some(sid.clone()),
                    title: first.identity.title,
                    url: first.identity.url,
                    origin: first.identity.origin,
                    active: true,
                },
                sid,
            )
        } else {
            navigator.new_tab(None, 2_000, token).await?
        };

        let mut identity = identity_from_tab(&tab, Some(cdp_session_id.clone()));
        if identity.origin.is_empty() && !identity.url.is_empty() {
            identity.origin = extract_origin(&identity.url);
        }

        if session.managed_by_vca {
            guard.manager = Some(mgr);
        }
        guard.transport = Some(transport);
        guard.browser = Some(browser);
        guard.cdp_session_id = Some(cdp_session_id);
        guard.active_target = Some(identity);

        Ok(tab)
    }

    pub async fn navigate_url(
        &self,
        browser: BrowserKind,
        url: &str,
        registry: &ApplicationRegistry,
        token: &TaskToken,
    ) -> Result<BrowserOperationResult, BrowserError> {
        self.ensure_connected(browser, registry, token).await?;
        let mut guard = self.state.lock().await;
        let (transport, session_id, target) = snapshot_session(&mut guard)?;
        let navigator = BrowserNavigator::new(transport, self.op_timeout);
        let res = navigator
            .open_url(
                &session_id,
                &target.target_id,
                url,
                self.op_timeout.as_millis() as u64,
                token,
            )
            .await?;
        if let Some(ref tab) = res.tab {
            guard.active_target = Some(identity_from_tab(tab, Some(session_id)));
            guard.active_element_hint = None;
        }
        Ok(res)
    }

    pub async fn search(
        &self,
        browser: BrowserKind,
        query: &str,
        registry: &ApplicationRegistry,
        token: &TaskToken,
    ) -> Result<BrowserOperationResult, BrowserError> {
        self.ensure_connected(browser, registry, token).await?;
        let mut guard = self.state.lock().await;
        let (transport, session_id, target) = snapshot_session(&mut guard)?;
        let navigator = BrowserNavigator::new(transport, self.op_timeout);
        let res = navigator
            .search(
                &session_id,
                &target.target_id,
                query,
                &self.search_url_template,
                self.op_timeout.as_millis() as u64,
                token,
            )
            .await?;
        if let Some(ref tab) = res.tab {
            guard.active_target = Some(identity_from_tab(tab, Some(session_id)));
            guard.active_element_hint = None;
        }
        Ok(res)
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

    pub async fn read_page(
        &self,
        max_chars: usize,
        token: &TaskToken,
    ) -> Result<(BrowserOperationResult, QuarantinedText), BrowserError> {
        let mut guard = self.state.lock().await;
        let (transport, session_id, target) = snapshot_session(&mut guard)?;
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
