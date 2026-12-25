//! Owned by Phase 5 Agent C (CDP URL navigation, search, history, and tab operations).

use crate::browser::errors::BrowserError;
use crate::browser::models::{
    BrowserOperationResult, BrowserTab, BrowserTarget, CdpTransport, extract_origin,
    validate_navigation_url,
};
use crate::browser::readiness::BrowserReadinessWaiter;
use crate::browser::targets::BrowserTargetManager;
use crate::execution::cancellation::TaskToken;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawNavigationEntry {
    id: i64,
    #[serde(default)]
    url: String,
    #[serde(default)]
    title: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GetNavigationHistoryResponse {
    current_index: Option<isize>,
    #[serde(default)]
    entries: Vec<RawNavigationEntry>,
}

/// Executes typed CDP page navigation, search, history traversal, reload, and tab operations
/// without using `Runtime.evaluate` or arbitrary JavaScript execution.
#[derive(Clone)]
pub struct BrowserNavigator {
    transport: Arc<dyn CdpTransport>,
    targets: BrowserTargetManager,
    waiter: BrowserReadinessWaiter,
    op_timeout: Duration,
}

impl std::fmt::Debug for BrowserNavigator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BrowserNavigator")
            .field("connection_state", &self.transport.connection_state())
            .field("ws_endpoint", &self.transport.ws_endpoint())
            .field("op_timeout", &self.op_timeout)
            .finish()
    }
}

impl BrowserNavigator {
    /// Creates a new `BrowserNavigator` sharing `transport` across target management and readiness waits.
    pub fn new(transport: Arc<dyn CdpTransport>, op_timeout: Duration) -> Self {
        let targets = BrowserTargetManager::new(Arc::clone(&transport));
        let waiter = BrowserReadinessWaiter::new(Arc::clone(&transport));
        Self {
            transport,
            targets,
            waiter,
            op_timeout,
        }
    }

    pub fn transport(&self) -> &Arc<dyn CdpTransport> {
        &self.transport
    }

    pub fn targets(&self) -> &BrowserTargetManager {
        &self.targets
    }

    pub fn waiter(&self) -> &BrowserReadinessWaiter {
        &self.waiter
    }

    pub fn op_timeout(&self) -> Duration {
        self.op_timeout
    }

    /// Validates `url` strictly (HTTP/HTTPS only) before dispatching any CDP command,
    /// navigates the target session via `Page.navigate`, waits for readiness, and returns tab metadata.
    pub async fn open_url(
        &self,
        session_id: &str,
        target_id: &str,
        url: &str,
        wait_timeout_ms: u64,
        token: &TaskToken,
    ) -> Result<BrowserOperationResult, BrowserError> {
        let validated_url = validate_navigation_url(url)?;
        ensure_not_stale(token, "open_url cancelled before dispatch")?;

        let started = Instant::now();
        self.enable_page_domain(session_id, token).await?;

        let nav_res = self
            .transport
            .send_command(
                Some(session_id),
                "Page.navigate",
                json!({ "url": validated_url }),
                Some(token),
                self.op_timeout,
            )
            .await?;

        if let Some(err_text) = nav_res
            .get("errorText")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Err(BrowserError::ProtocolError {
                method: "Page.navigate".to_string(),
                code: -32000,
                message: format!("navigation failed for '{validated_url}': {err_text}"),
            });
        }

        self.waiter
            .wait_for_navigation(
                Some(session_id),
                Some(&validated_url),
                wait_timeout_ms,
                token,
            )
            .await?;

        let mut tab = self.current_tab_info(session_id, target_id, token).await?;
        if tab.url.trim().is_empty() {
            tab.url = validated_url.clone();
            tab.origin = extract_origin(&validated_url);
        }

        Ok(BrowserOperationResult {
            operation: "navigate".to_string(),
            detail: format!("navigated to {}", tab.url),
            tab: Some(tab),
            matched_element: None,
            page_text: None,
            elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
            verified: true,
        })
    }

    /// Percent-encodes `query` into `search_url_template` (`{query}`), validates the resulting URL,
    /// and navigates via `open_url`.
    pub async fn search(
        &self,
        session_id: &str,
        target_id: &str,
        query: &str,
        search_url_template: &str,
        wait_timeout_ms: u64,
        token: &TaskToken,
    ) -> Result<BrowserOperationResult, BrowserError> {
        let trimmed_query = query.trim();
        let validated_url = build_search_url(trimmed_query, search_url_template)?;

        let mut result = self
            .open_url(
                session_id,
                target_id,
                &validated_url,
                wait_timeout_ms,
                token,
            )
            .await?;
        result.operation = "search".to_string();
        result.detail = format!("searched '{trimmed_query}' via {validated_url}");
        Ok(result)
    }

    /// Navigates one step backward in the tab's CDP navigation history.
    pub async fn go_back(
        &self,
        session_id: &str,
        target_id: &str,
        wait_timeout_ms: u64,
        token: &TaskToken,
    ) -> Result<BrowserTab, BrowserError> {
        self.navigate_history(session_id, target_id, -1, wait_timeout_ms, token)
            .await
    }

    /// Navigates one step forward in the tab's CDP navigation history.
    pub async fn go_forward(
        &self,
        session_id: &str,
        target_id: &str,
        wait_timeout_ms: u64,
        token: &TaskToken,
    ) -> Result<BrowserTab, BrowserError> {
        self.navigate_history(session_id, target_id, 1, wait_timeout_ms, token)
            .await
    }

    async fn navigate_history(
        &self,
        session_id: &str,
        target_id: &str,
        delta: isize,
        wait_timeout_ms: u64,
        token: &TaskToken,
    ) -> Result<BrowserTab, BrowserError> {
        ensure_not_stale(token, "history navigation cancelled before start")?;

        let history = match self.fetch_navigation_history(session_id, token).await {
            Ok(h) => h,
            Err(BrowserError::ProtocolError { .. }) => {
                let _ = self.enable_page_domain(session_id, token).await;
                self.fetch_navigation_history(session_id, token).await?
            }
            Err(err) => return Err(err),
        };
        if history.entries.is_empty() {
            return Err(BrowserError::ProtocolError {
                method: "Page.getNavigationHistory".to_string(),
                code: -32000,
                message: "no navigation history entries available".to_string(),
            });
        }

        let current_idx = history
            .current_index
            .ok_or_else(|| BrowserError::ProtocolError {
                method: "Page.getNavigationHistory".to_string(),
                code: -32603,
                message: "missing currentIndex in Page.getNavigationHistory response".to_string(),
            })?;

        let target_idx = current_idx + delta;
        if target_idx < 0 || (target_idx as usize) >= history.entries.len() {
            let direction = if delta < 0 { "previous" } else { "next" };
            return Err(BrowserError::ProtocolError {
                method: "Page.navigateToHistoryEntry".to_string(),
                code: -32000,
                message: format!("no {direction} navigation history entry available"),
            });
        }

        let entry = &history.entries[target_idx as usize];
        validate_history_entry_url(&entry.url)?;

        self.transport
            .send_command(
                Some(session_id),
                "Page.navigateToHistoryEntry",
                json!({ "entryId": entry.id }),
                Some(token),
                self.op_timeout,
            )
            .await?;

        self.waiter
            .wait_for_navigation(Some(session_id), Some(&entry.url), wait_timeout_ms, token)
            .await?;

        let mut tab = self.current_tab_info(session_id, target_id, token).await?;
        if tab.url.trim().is_empty() {
            tab.url = entry.url.clone();
            tab.origin = extract_origin(&entry.url);
        }
        if tab.title.trim().is_empty() && !entry.title.trim().is_empty() {
            tab.title = entry.title.clone();
        }
        Ok(tab)
    }

    /// Reloads the active page via `Page.reload`, waits for load completion, and returns updated tab info.
    pub async fn reload(
        &self,
        session_id: &str,
        target_id: &str,
        ignore_cache: bool,
        wait_timeout_ms: u64,
        token: &TaskToken,
    ) -> Result<BrowserTab, BrowserError> {
        ensure_not_stale(token, "reload cancelled before dispatch")?;

        self.transport
            .send_command(
                Some(session_id),
                "Page.reload",
                json!({ "ignoreCache": ignore_cache }),
                Some(token),
                self.op_timeout,
            )
            .await?;

        self.waiter
            .wait_for_navigation(Some(session_id), None, wait_timeout_ms, token)
            .await?;

        self.current_tab_info(session_id, target_id, token).await
    }

    /// Creates a new browser tab (`about:blank` or validated HTTP/HTTPS URL), attaches a flattened
    /// session, enables `Page`, waits for initial navigation if a URL was supplied, and returns `(tab, session_id)`.
    pub async fn new_tab(
        &self,
        url: Option<&str>,
        wait_timeout_ms: u64,
        token: &TaskToken,
    ) -> Result<(BrowserTab, String), BrowserError> {
        let (target_url, should_wait) = match url {
            Some(raw) => (validate_navigation_url(raw)?, true),
            None => ("about:blank".to_string(), false),
        };
        ensure_not_stale(token, "new_tab cancelled before dispatch")?;

        let created = self
            .transport
            .send_command(
                None,
                "Target.createTarget",
                json!({ "url": target_url }),
                Some(token),
                self.op_timeout,
            )
            .await?;

        let target_id = created
            .get("targetId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| BrowserError::ProtocolError {
                method: "Target.createTarget".to_string(),
                code: -32603,
                message: "missing targetId in Target.createTarget response".to_string(),
            })?
            .to_string();

        let session_id = self
            .targets
            .attach_to_target(&target_id, Some(token), self.op_timeout)
            .await?;

        self.enable_page_domain(&session_id, token).await?;

        if should_wait {
            self.waiter
                .wait_for_navigation(Some(&session_id), Some(&target_url), wait_timeout_ms, token)
                .await?;
        }

        let mut tab = self
            .current_tab_info(&session_id, &target_id, token)
            .await?;
        tab.tab_id = target_id;
        tab.session_id = Some(session_id.clone());
        tab.active = true;
        if tab.url.trim().is_empty() {
            tab.url = target_url.clone();
            tab.origin = extract_origin(&target_url);
        }

        Ok((tab, session_id))
    }

    /// Resolves a unique matching tab via `BrowserTargetManager::select_active_tab`, activates it
    /// with `Target.activateTarget`, attaches a flattened session, and returns `(tab, session_id)`.
    pub async fn switch_tab(
        &self,
        query: &str,
        token: &TaskToken,
    ) -> Result<(BrowserTab, String), BrowserError> {
        ensure_not_stale(token, "switch_tab cancelled before dispatch")?;

        let mut tab = self
            .targets
            .select_active_tab(query, Some(token), self.op_timeout)
            .await?;

        self.transport
            .send_command(
                None,
                "Target.activateTarget",
                json!({ "targetId": tab.tab_id }),
                Some(token),
                self.op_timeout,
            )
            .await?;

        let session_id = self
            .targets
            .attach_to_target(&tab.tab_id, Some(token), self.op_timeout)
            .await?;

        let _ = self.enable_page_domain(&session_id, token).await;
        tab.session_id = Some(session_id.clone());
        tab.active = true;
        Ok((tab, session_id))
    }

    /// Switches to the unique other open tab when exactly two tabs exist in the current
    /// incognito/normal isolation boundary; fails with an explicit ambiguity/single-tab error
    /// otherwise rather than silently guessing.
    pub async fn switch_to_other_tab(
        &self,
        active_target_id: Option<&str>,
        expected_incognito: Option<bool>,
        token: &TaskToken,
    ) -> Result<(BrowserTab, String), BrowserError> {
        ensure_not_stale(token, "switch_to_other_tab cancelled before dispatch")?;

        let tabs = self
            .targets
            .list_tabs(active_target_id, Some(token), self.op_timeout)
            .await?;

        let scoped_tabs: Vec<BrowserTab> = match expected_incognito {
            Some(incog) => tabs.into_iter().filter(|t| t.incognito == incog).collect(),
            None => tabs,
        };

        let others: Vec<BrowserTab> = scoped_tabs
            .iter()
            .filter(|t| {
                let is_current = active_target_id.is_some_and(|id| id == t.tab_id) || t.active;
                !is_current
            })
            .cloned()
            .collect();

        match others.len() {
            0 => Err(BrowserError::TargetNotFound(
                "only one browser tab is open in this session; there is no other tab to switch to"
                    .to_string(),
            )),
            1 => {
                let mut tab = others.into_iter().next().expect("checked len == 1");
                self.transport
                    .send_command(
                        None,
                        "Target.activateTarget",
                        json!({ "targetId": tab.tab_id }),
                        Some(token),
                        self.op_timeout,
                    )
                    .await?;

                let session_id = self
                    .targets
                    .attach_to_target(&tab.tab_id, Some(token), self.op_timeout)
                    .await?;

                tab.session_id = Some(session_id.clone());
                tab.active = true;
                Ok((tab, session_id))
            }
            n => {
                let titles = others
                    .iter()
                    .take(5)
                    .map(|t| format!("'{}'", t.title))
                    .collect::<Vec<_>>()
                    .join(", ");
                Err(BrowserError::TargetNotFound(format!(
                    "ambiguous request 'use the other tab': {n} other tabs are open ({titles}); please name which tab to switch to"
                )))
            }
        }
    }

    /// Lists open browser tabs scoped to the requested incognito isolation context,
    /// accurately marking the active tab and preserving each tab's `incognito` flag.
    pub async fn list_tabs_detailed(
        &self,
        active_target_id: Option<&str>,
        expected_incognito: Option<bool>,
        token: &TaskToken,
    ) -> Result<Vec<BrowserTab>, BrowserError> {
        ensure_not_stale(token, "list_tabs_detailed cancelled before dispatch")?;

        let targets = self
            .targets
            .list_targets(Some(token), self.op_timeout)
            .await?;

        let tabs = targets
            .into_iter()
            .filter(|t| expected_incognito.is_none_or(|incog| t.incognito == incog))
            .map(|target| {
                let active = match active_target_id {
                    Some(expected_id) => expected_id == target.identity.target_id,
                    None => target.active,
                };
                BrowserTab {
                    tab_id: target.identity.target_id,
                    session_id: target.identity.session_id,
                    title: target.identity.title,
                    url: target.identity.url,
                    origin: target.identity.origin,
                    active,
                    incognito: target.incognito,
                }
            })
            .collect();

        Ok(tabs)
    }

    /// Cycles to the next (`delta > 0`) or previous (`delta < 0`) tab within the current
    /// incognito/normal isolation boundary, wrapping cleanly around the open tab list.
    pub async fn cycle_tab(
        &self,
        active_target_id: Option<&str>,
        expected_incognito: Option<bool>,
        delta: i8,
        token: &TaskToken,
    ) -> Result<(BrowserTab, String), BrowserError> {
        ensure_not_stale(token, "cycle_tab cancelled before dispatch")?;
        if delta == 0 {
            return Err(BrowserError::ProtocolError {
                method: "cycle_tab".to_string(),
                code: -32602,
                message: "cycle_tab delta must be non-zero".to_string(),
            });
        }

        let targets = self
            .targets
            .list_targets(Some(token), self.op_timeout)
            .await?;
        let scoped: Vec<BrowserTarget> = targets
            .into_iter()
            .filter(|t| expected_incognito.is_none_or(|incog| t.incognito == incog))
            .collect();

        if scoped.len() < 2 {
            return Err(BrowserError::TargetNotFound(format!(
                "cannot cycle tabs: only {} tab(s) open in this context",
                scoped.len()
            )));
        }

        let current_idx = active_target_id
            .and_then(|id| scoped.iter().position(|t| t.identity.target_id == id))
            .or_else(|| scoped.iter().position(|t| t.active))
            .unwrap_or(0);
        let next_idx =
            ((current_idx as isize) + (delta as isize)).rem_euclid(scoped.len() as isize) as usize;

        self.activate_and_attach_target(&scoped[next_idx], token)
            .await
    }

    /// Switches to the 1-based tab index within the current incognito/normal isolation boundary,
    /// returning an explicit error when `index_1based` is 0 or out of bounds.
    pub async fn switch_tab_index(
        &self,
        index_1based: usize,
        expected_incognito: Option<bool>,
        token: &TaskToken,
    ) -> Result<(BrowserTab, String), BrowserError> {
        ensure_not_stale(token, "switch_tab_index cancelled before dispatch")?;

        let targets = self
            .targets
            .list_targets(Some(token), self.op_timeout)
            .await?;
        let scoped: Vec<BrowserTarget> = targets
            .into_iter()
            .filter(|t| expected_incognito.is_none_or(|incog| t.incognito == incog))
            .collect();

        if index_1based == 0 || index_1based > scoped.len() {
            return Err(BrowserError::TargetNotFound(format!(
                "tab index {index_1based} is out of bounds ({} tab(s) open in this context)",
                scoped.len()
            )));
        }

        self.activate_and_attach_target(&scoped[index_1based - 1], token)
            .await
    }

    /// Attempts to reopen the last closed tab by dispatching a safe `Ctrl+Shift+T` key chord
    /// via CDP `Input.dispatchKeyEvent` (no `Runtime.evaluate` or broad `sessions` permission).
    /// Returns an honest error in incognito mode or when disconnected.
    pub async fn reopen_closed_tab(
        &self,
        session_id: &str,
        is_incognito: bool,
        token: &TaskToken,
    ) -> Result<String, BrowserError> {
        ensure_not_stale(token, "reopen_closed_tab cancelled before dispatch")?;
        if is_incognito {
            return Err(BrowserError::ProtocolError {
                method: "reopen_closed_tab".to_string(),
                code: -32000,
                message: "reopening closed tabs is not supported in incognito context".to_string(),
            });
        }

        let probe_timeout = self.op_timeout.min(Duration::from_millis(600));
        let before_ids: Option<HashSet<String>> = self
            .targets
            .list_targets(Some(token), probe_timeout)
            .await
            .ok()
            .map(|list| list.into_iter().map(|t| t.identity.target_id).collect());

        // CDP modifier bitmask: Alt=1, Ctrl=2, Meta=4, Shift=8 => Ctrl+Shift = 10.
        let key_events = [
            json!({
                "type": "rawKeyDown",
                "key": "Control",
                "code": "ControlLeft",
                "modifiers": 2,
                "windowsVirtualKeyCode": 17,
                "nativeVirtualKeyCode": 17,
            }),
            json!({
                "type": "rawKeyDown",
                "key": "Shift",
                "code": "ShiftLeft",
                "modifiers": 10,
                "windowsVirtualKeyCode": 16,
                "nativeVirtualKeyCode": 16,
            }),
            json!({
                "type": "rawKeyDown",
                "key": "T",
                "code": "KeyT",
                "modifiers": 10,
                "windowsVirtualKeyCode": 84,
                "nativeVirtualKeyCode": 84,
            }),
            json!({
                "type": "keyUp",
                "key": "T",
                "code": "KeyT",
                "modifiers": 10,
                "windowsVirtualKeyCode": 84,
                "nativeVirtualKeyCode": 84,
            }),
            json!({
                "type": "keyUp",
                "key": "Shift",
                "code": "ShiftLeft",
                "modifiers": 2,
                "windowsVirtualKeyCode": 16,
                "nativeVirtualKeyCode": 16,
            }),
            json!({
                "type": "keyUp",
                "key": "Control",
                "code": "ControlLeft",
                "modifiers": 0,
                "windowsVirtualKeyCode": 17,
                "nativeVirtualKeyCode": 17,
            }),
        ];

        for params in key_events {
            ensure_not_stale(token, "reopen_closed_tab cancelled during key dispatch")?;
            self.transport
                .send_command(
                    Some(session_id),
                    "Input.dispatchKeyEvent",
                    params,
                    Some(token),
                    self.op_timeout,
                )
                .await?;
        }

        if let Some(prev_ids) = before_ids
            && !prev_ids.is_empty()
            && let Ok(after_targets) = self.targets.list_targets(Some(token), probe_timeout).await
            && let Some(reopened) = after_targets
                .into_iter()
                .find(|t| !t.incognito && !prev_ids.contains(&t.identity.target_id))
        {
            return Ok(format!(
                "Reopened closed tab '{}' ({})",
                reopened.identity.title, reopened.identity.url
            ));
        }

        Ok("Sent Ctrl+Shift+T to reopen the last closed tab (browser-level shortcuts may be ignored if the tab is unfocused or chrome.sessions permission is unavailable)".to_string())
    }

    /// Scrolls the focused page directly to the bottom (`End`) or top (`Home`) using safe CDP
    /// `Input.dispatchKeyEvent` commands without JavaScript evaluation. Interruptible via
    /// both `token` and `stop_flag`.
    pub async fn scroll_to_edge(
        &self,
        session_id: &str,
        to_bottom: bool,
        stop_flag: &AtomicBool,
        token: &TaskToken,
    ) -> Result<String, BrowserError> {
        ensure_not_stale(token, "scroll_to_edge cancelled before dispatch")?;
        if stop_flag.swap(false, Ordering::SeqCst) {
            return Err(BrowserError::Cancelled(
                "scrolling stopped by user".to_string(),
            ));
        }

        let (key, code, vk, label) = if to_bottom {
            ("End", "End", 35, "bottom")
        } else {
            ("Home", "Home", 36, "top")
        };

        self.transport
            .send_command(
                Some(session_id),
                "Input.dispatchKeyEvent",
                json!({
                    "type": "rawKeyDown",
                    "key": key,
                    "code": code,
                    "windowsVirtualKeyCode": vk,
                    "nativeVirtualKeyCode": vk,
                }),
                Some(token),
                self.op_timeout,
            )
            .await?;

        // Always attempt keyUp after keyDown so the key cannot get stuck, then check stop state.
        let key_up_res = self
            .transport
            .send_command(
                Some(session_id),
                "Input.dispatchKeyEvent",
                json!({
                    "type": "keyUp",
                    "key": key,
                    "code": code,
                    "windowsVirtualKeyCode": vk,
                    "nativeVirtualKeyCode": vk,
                }),
                Some(token),
                self.op_timeout,
            )
            .await;

        if stop_flag.swap(false, Ordering::SeqCst) {
            return Err(BrowserError::Cancelled(
                "scrolling stopped by user".to_string(),
            ));
        }
        key_up_res?;

        Ok(format!("Scrolled to {label} of page"))
    }

    async fn activate_and_attach_target(
        &self,
        target: &BrowserTarget,
        token: &TaskToken,
    ) -> Result<(BrowserTab, String), BrowserError> {
        self.transport
            .send_command(
                None,
                "Target.activateTarget",
                json!({ "targetId": target.identity.target_id }),
                Some(token),
                self.op_timeout,
            )
            .await?;

        let session_id = self
            .targets
            .attach_to_target(&target.identity.target_id, Some(token), self.op_timeout)
            .await?;

        let _ = self.enable_page_domain(&session_id, token).await;
        Ok((
            BrowserTab {
                tab_id: target.identity.target_id.clone(),
                session_id: Some(session_id.clone()),
                title: target.identity.title.clone(),
                url: target.identity.url.clone(),
                origin: target.identity.origin.clone(),
                active: true,
                incognito: target.incognito,
            },
            session_id,
        ))
    }

    /// Closes `tab_id` via `Target.closeTarget` and verifies `success: true` when present.
    pub async fn close_tab(
        &self,
        tab_id: &str,
        token: &TaskToken,
    ) -> Result<BrowserOperationResult, BrowserError> {
        ensure_not_stale(token, "close_tab cancelled before dispatch")?;

        let trimmed = tab_id.trim();
        if trimmed.is_empty() {
            return Err(BrowserError::TargetNotFound(
                "tab_id must not be empty".to_string(),
            ));
        }

        let started = Instant::now();
        let res = self
            .transport
            .send_command(
                None,
                "Target.closeTarget",
                json!({ "targetId": trimmed }),
                Some(token),
                self.op_timeout,
            )
            .await?;

        if let Some(success) = res.get("success").and_then(Value::as_bool)
            && !success
        {
            return Err(BrowserError::TargetNotFound(format!(
                "Target.closeTarget reported success=false for '{trimmed}'"
            )));
        }

        Ok(BrowserOperationResult {
            operation: "close_tab".to_string(),
            tab: None,
            matched_element: None,
            page_text: None,
            elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
            verified: true,
            detail: format!("closed tab '{trimmed}'"),
        })
    }

    /// Inspects current tab metadata using `Target.getTargets` and falls back to
    /// `Page.getNavigationHistory` so `title`, `url`, and `origin` remain accurate.
    pub async fn current_tab_info(
        &self,
        session_id: &str,
        target_id: &str,
        token: &TaskToken,
    ) -> Result<BrowserTab, BrowserError> {
        ensure_not_stale(token, "current_tab_info cancelled before dispatch")?;

        let targets = self
            .targets
            .list_targets(Some(token), self.op_timeout)
            .await?;
        let has_other_targets = !targets.is_empty();
        let matched = targets
            .into_iter()
            .find(|t| t.identity.target_id == target_id);

        let needs_history_fallback = match &matched {
            None => true,
            Some(t) => t.identity.url.trim().is_empty() || t.identity.title.trim().is_empty(),
        };

        let history_entry = if needs_history_fallback {
            match self.fetch_navigation_history(session_id, token).await {
                Ok(history) => current_history_entry(&history),
                Err(BrowserError::ProtocolError {
                    code: -32000,
                    ref message,
                    ..
                }) if matched.is_some()
                    && message.to_ascii_lowercase().contains("not attached") =>
                {
                    None
                }
                Err(err) => return Err(err),
            }
        } else {
            None
        };

        if matched.is_none() && history_entry.is_none() && has_other_targets {
            return Err(BrowserError::TargetNotFound(target_id.to_string()));
        }

        let (mut url, mut title) = match matched {
            Some(t) => (t.identity.url, t.identity.title),
            None => (String::new(), String::new()),
        };

        if let Some((hist_url, hist_title)) = history_entry {
            if url.trim().is_empty() && !hist_url.trim().is_empty() {
                url = hist_url;
            }
            if title.trim().is_empty() && !hist_title.trim().is_empty() {
                title = hist_title;
            }
        }

        let origin = extract_origin(&url);
        Ok(BrowserTab {
            tab_id: target_id.to_string(),
            session_id: Some(session_id.to_string()),
            title,
            url,
            origin,
            active: true,
            incognito: false,
        })
    }

    async fn enable_page_domain(
        &self,
        session_id: &str,
        token: &TaskToken,
    ) -> Result<(), BrowserError> {
        ensure_not_stale(token, "Page.enable cancelled")?;
        self.transport
            .send_command(
                Some(session_id),
                "Page.enable",
                json!({}),
                Some(token),
                self.op_timeout,
            )
            .await?;
        Ok(())
    }

    async fn fetch_navigation_history(
        &self,
        session_id: &str,
        token: &TaskToken,
    ) -> Result<GetNavigationHistoryResponse, BrowserError> {
        ensure_not_stale(token, "Page.getNavigationHistory cancelled")?;
        let raw = self
            .transport
            .send_command(
                Some(session_id),
                "Page.getNavigationHistory",
                json!({}),
                Some(token),
                self.op_timeout,
            )
            .await?;

        serde_json::from_value(raw).map_err(|err| BrowserError::ProtocolError {
            method: "Page.getNavigationHistory".to_string(),
            code: -32603,
            message: format!("invalid Page.getNavigationHistory response: {err}"),
        })
    }
}

fn current_history_entry(history: &GetNavigationHistoryResponse) -> Option<(String, String)> {
    if history.entries.is_empty() {
        return None;
    }
    let idx = history
        .current_index
        .and_then(|i| usize::try_from(i).ok())
        .unwrap_or_else(|| history.entries.len().saturating_sub(1));
    history
        .entries
        .get(idx)
        .map(|entry| (entry.url.clone(), entry.title.clone()))
}

fn validate_history_entry_url(raw_url: &str) -> Result<(), BrowserError> {
    if raw_url.trim().eq_ignore_ascii_case("about:blank") {
        return Ok(());
    }
    validate_navigation_url(raw_url).map(|_| ())
}

pub(crate) fn build_search_url(
    query: &str,
    search_url_template: &str,
) -> Result<String, BrowserError> {
    let trimmed_query = query.trim();
    if trimmed_query.is_empty() {
        return Err(BrowserError::ProtocolError {
            method: "search".to_string(),
            code: -32602,
            message: "search query must not be empty".to_string(),
        });
    }
    if !search_url_template.contains("{query}") {
        return Err(BrowserError::ProtocolError {
            method: "search".to_string(),
            code: -32602,
            message: "search_url_template must contain '{query}' placeholder".to_string(),
        });
    }

    let encoded: String = url::form_urlencoded::byte_serialize(trimmed_query.as_bytes()).collect();
    let search_url = search_url_template.replace("{query}", &encoded);
    validate_navigation_url(&search_url)
}

fn ensure_not_stale(token: &TaskToken, reason: &str) -> Result<(), BrowserError> {
    if token.is_stale() {
        return Err(BrowserError::Cancelled(reason.to_string()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser::models::{CdpEvent, MockCdpTransport};
    use crate::execution::cancellation::CancellationController;

    fn target_payload(target_id: &str, title: &str, url: &str) -> Value {
        json!({
            "targetInfos": [
                {
                    "targetId": target_id,
                    "type": "page",
                    "title": title,
                    "url": url,
                    "attached": true
                }
            ]
        })
    }

    #[tokio::test]
    async fn open_url_rejects_dangerous_schemes_before_any_cdp_command() {
        let transport = Arc::new(MockCdpTransport::new());
        let navigator = BrowserNavigator::new(transport.clone(), Duration::from_secs(2));
        let cancel = CancellationController::new();
        let token = cancel.begin_task(None);

        for dangerous in [
            "javascript:alert(1)",
            "JAVASCRIPT:document.cookie",
            "vbscript:msgbox(1)",
            "file:///C:/Windows/System32/cmd.exe",
            "data:text/html,<script>alert(1)</script>",
            "   ",
        ] {
            let err = navigator
                .open_url("sess-1", "tab-1", dangerous, 500, &token)
                .await
                .expect_err("dangerous scheme must be rejected");
            assert!(
                matches!(err, BrowserError::DisallowedScheme { .. }),
                "expected DisallowedScheme for {dangerous}, got {err:?}"
            );
            assert!(
                transport.take_commands().is_empty(),
                "zero CDP commands may be dispatched for rejected URL '{dangerous}'"
            );
        }
    }

    #[tokio::test]
    async fn open_url_and_search_succeed_with_url_encoding_events_and_tab_info() {
        let transport = Arc::new(MockCdpTransport::new());
        transport.push_response("Page.navigate", Ok(json!({ "frameId": "f1" })));
        transport.push_response(
            "Target.getTargets",
            Ok(target_payload(
                "tab-1",
                "Example Domain",
                "https://example.com/docs",
            )),
        );

        let emitter = transport.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(15)).await;
            emitter.emit_event(CdpEvent {
                session_id: Some("sess-1".to_string()),
                method: "Page.loadEventFired".to_string(),
                params: json!({ "timestamp": 100.0 }),
            });
        });

        let navigator = BrowserNavigator::new(transport.clone(), Duration::from_secs(2));
        let cancel = CancellationController::new();
        let token = cancel.begin_task(None);

        let nav_result = navigator
            .open_url("sess-1", "tab-1", "https://example.com/docs", 500, &token)
            .await
            .expect("open_url should succeed");
        assert_eq!(nav_result.operation, "navigate");
        assert!(nav_result.verified);
        let nav_tab = nav_result.tab.expect("tab info should be present");
        assert_eq!(nav_tab.tab_id, "tab-1");
        assert_eq!(nav_tab.title, "Example Domain");
        assert_eq!(nav_tab.url, "https://example.com/docs");
        assert_eq!(nav_tab.origin, "https://example.com");

        let cmds = transport.take_commands();
        assert!(cmds.iter().any(|(s, m, p)| {
            s.as_deref() == Some("sess-1")
                && m == "Page.navigate"
                && p == &json!({ "url": "https://example.com/docs" })
        }));

        // Search encodes query cleanly, falls back to Page.getNavigationHistory when Target.getTargets is empty
        transport.push_response("Page.navigate", Ok(json!({ "frameId": "f1" })));
        transport.push_response(
            "Page.getNavigationHistory",
            Ok(json!({
                "currentIndex": 0,
                "entries": [{
                    "id": 1,
                    "url": "https://www.google.com/search?q=rust+cdp+%26+tests",
                    "title": "rust cdp & tests - Google Search"
                }]
            })),
        );
        // Second history entry response for current_tab_info fallback (Target.getTargets returns {})
        transport.push_response(
            "Page.getNavigationHistory",
            Ok(json!({
                "currentIndex": 0,
                "entries": [{
                    "id": 1,
                    "url": "https://www.google.com/search?q=rust+cdp+%26+tests",
                    "title": "rust cdp & tests - Google Search"
                }]
            })),
        );

        let search_result = navigator
            .search(
                "sess-1",
                "tab-1",
                "rust cdp & tests",
                "https://www.google.com/search?q={query}",
                500,
                &token,
            )
            .await
            .expect("search should succeed");
        assert_eq!(search_result.operation, "search");
        let search_tab = search_result
            .tab
            .expect("search tab info should be present");
        assert_eq!(
            search_tab.url,
            "https://www.google.com/search?q=rust+cdp+%26+tests"
        );
        assert_eq!(search_tab.title, "rust cdp & tests - Google Search");
        assert_eq!(search_tab.origin, "https://www.google.com");

        let search_cmds = transport.take_commands();
        assert!(search_cmds.iter().any(|(_, m, p)| {
            m == "Page.navigate" && p["url"] == "https://www.google.com/search?q=rust+cdp+%26+tests"
        }));
    }

    #[tokio::test]
    async fn go_back_go_forward_boundaries_and_reload() {
        let transport = Arc::new(MockCdpTransport::new());
        let navigator = BrowserNavigator::new(transport.clone(), Duration::from_secs(2));
        let cancel = CancellationController::new();
        let token = cancel.begin_task(None);

        // Boundary: cannot go back from index 0
        transport.push_response(
            "Page.getNavigationHistory",
            Ok(json!({
                "currentIndex": 0,
                "entries": [
                    { "id": 10, "url": "about:blank", "title": "" },
                    { "id": 11, "url": "https://example.com/page1", "title": "Page 1" }
                ]
            })),
        );
        let back_boundary = navigator
            .go_back("sess-1", "tab-1", 300, &token)
            .await
            .expect_err("go_back at index 0 should fail cleanly");
        assert!(matches!(back_boundary, BrowserError::ProtocolError { .. }));

        // Boundary: cannot go forward at last entry
        transport.push_response(
            "Page.getNavigationHistory",
            Ok(json!({
                "currentIndex": 1,
                "entries": [
                    { "id": 10, "url": "about:blank", "title": "" },
                    { "id": 11, "url": "https://example.com/page1", "title": "Page 1" }
                ]
            })),
        );
        let fwd_boundary = navigator
            .go_forward("sess-1", "tab-1", 300, &token)
            .await
            .expect_err("go_forward at end should fail cleanly");
        assert!(matches!(fwd_boundary, BrowserError::ProtocolError { .. }));
        let _ = transport.take_commands();

        // Successful go_back from index 1 to 0 (about:blank allowed)
        transport.push_response(
            "Page.getNavigationHistory",
            Ok(json!({
                "currentIndex": 1,
                "entries": [
                    { "id": 10, "url": "about:blank", "title": "Blank" },
                    { "id": 11, "url": "https://example.com/page1", "title": "Page 1" }
                ]
            })),
        );
        transport.push_response(
            "Page.getNavigationHistory",
            Ok(json!({
                "currentIndex": 0,
                "entries": [
                    { "id": 10, "url": "about:blank", "title": "Blank" },
                    { "id": 11, "url": "https://example.com/page1", "title": "Page 1" }
                ]
            })),
        );
        transport.push_response(
            "Target.getTargets",
            Ok(target_payload("tab-1", "Blank", "about:blank")),
        );
        let back_tab = navigator
            .go_back("sess-1", "tab-1", 300, &token)
            .await
            .expect("go_back to about:blank should succeed");
        assert_eq!(back_tab.url, "about:blank");

        let back_cmds = transport.take_commands();
        assert!(back_cmds.iter().any(|(s, m, p)| {
            s.as_deref() == Some("sess-1")
                && m == "Page.navigateToHistoryEntry"
                && p == &json!({ "entryId": 10 })
        }));

        // Successful go_forward from index 0 to 1
        transport.push_response(
            "Page.getNavigationHistory",
            Ok(json!({
                "currentIndex": 0,
                "entries": [
                    { "id": 10, "url": "about:blank", "title": "Blank" },
                    { "id": 11, "url": "https://example.com/page1", "title": "Page 1" }
                ]
            })),
        );
        transport.push_response(
            "Page.getNavigationHistory",
            Ok(json!({
                "currentIndex": 1,
                "entries": [
                    { "id": 10, "url": "about:blank", "title": "Blank" },
                    { "id": 11, "url": "https://example.com/page1", "title": "Page 1" }
                ]
            })),
        );
        transport.push_response(
            "Target.getTargets",
            Ok(target_payload(
                "tab-1",
                "Page 1",
                "https://example.com/page1",
            )),
        );
        let fwd_tab = navigator
            .go_forward("sess-1", "tab-1", 300, &token)
            .await
            .expect("go_forward should succeed");
        assert_eq!(fwd_tab.url, "https://example.com/page1");
        assert_eq!(fwd_tab.title, "Page 1");

        // Reload waits for load event and returns updated tab
        let _ = transport.take_commands();
        transport.push_response(
            "Target.getTargets",
            Ok(target_payload(
                "tab-1",
                "Page 1 Reloaded",
                "https://example.com/page1",
            )),
        );
        let emitter = transport.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(15)).await;
            emitter.emit_event(CdpEvent {
                session_id: Some("sess-1".to_string()),
                method: "Page.loadEventFired".to_string(),
                params: json!({}),
            });
        });

        let reloaded = navigator
            .reload("sess-1", "tab-1", true, 400, &token)
            .await
            .expect("reload should succeed");
        assert_eq!(reloaded.title, "Page 1 Reloaded");
        let reload_cmds = transport.take_commands();
        assert!(reload_cmds.iter().any(|(s, m, p)| {
            s.as_deref() == Some("sess-1")
                && m == "Page.reload"
                && p == &json!({ "ignoreCache": true })
        }));
    }

    #[tokio::test]
    async fn new_tab_switch_tab_and_close_tab_workflows() {
        let transport = Arc::new(MockCdpTransport::new());
        let navigator = BrowserNavigator::new(transport.clone(), Duration::from_secs(2));
        let cancel = CancellationController::new();
        let token = cancel.begin_task(None);

        // Rejects dangerous scheme in new_tab without dispatching CDP
        let bad_tab = navigator
            .new_tab(Some("file:///C:/secret.txt"), 300, &token)
            .await
            .expect_err("file:// in new_tab must be rejected");
        assert!(matches!(bad_tab, BrowserError::DisallowedScheme { .. }));
        assert!(transport.take_commands().is_empty());

        // Blank new_tab
        transport.push_response(
            "Target.createTarget",
            Ok(json!({ "targetId": "tab-blank" })),
        );
        transport.push_response(
            "Target.attachToTarget",
            Ok(json!({ "sessionId": "sess-blank" })),
        );
        let (blank_tab, blank_sid) = navigator
            .new_tab(None, 300, &token)
            .await
            .expect("blank new_tab should succeed");
        assert_eq!(blank_tab.tab_id, "tab-blank");
        assert_eq!(blank_sid, "sess-blank");
        assert_eq!(blank_tab.url, "about:blank");
        assert!(blank_tab.active);

        // HTTP URL new_tab
        let _ = transport.take_commands();
        transport.push_response("Target.createTarget", Ok(json!({ "targetId": "tab-docs" })));
        transport.push_response(
            "Target.attachToTarget",
            Ok(json!({ "sessionId": "sess-docs" })),
        );
        transport.push_response(
            "Page.getNavigationHistory",
            Ok(json!({
                "currentIndex": 0,
                "entries": [{ "id": 1, "url": "https://doc.rust-lang.org/", "title": "Rust Docs" }]
            })),
        );
        transport.push_response(
            "Target.getTargets",
            Ok(target_payload(
                "tab-docs",
                "Rust Docs",
                "https://doc.rust-lang.org/",
            )),
        );
        let (docs_tab, docs_sid) = navigator
            .new_tab(Some("https://doc.rust-lang.org/"), 400, &token)
            .await
            .expect("URL new_tab should succeed");
        assert_eq!(docs_tab.tab_id, "tab-docs");
        assert_eq!(docs_sid, "sess-docs");
        assert_eq!(docs_tab.title, "Rust Docs");
        assert_eq!(docs_tab.origin, "https://doc.rust-lang.org");

        // switch_tab: ambiguity & missing errors
        let multi_targets = json!({
            "targetInfos": [
                { "targetId": "t1", "type": "page", "title": "Mail - Inbox", "url": "https://mail.example.com/inbox", "attached": false },
                { "targetId": "t2", "type": "page", "title": "Mail - Sent", "url": "https://mail.example.com/sent", "attached": false },
                { "targetId": "t3", "type": "page", "title": "GitHub", "url": "https://github.com", "attached": true }
            ]
        });
        transport.push_response("Target.getTargets", Ok(multi_targets.clone()));
        let amb_err = navigator
            .switch_tab("mail", &token)
            .await
            .expect_err("ambiguous switch_tab should fail");
        assert!(matches!(amb_err, BrowserError::TargetNotFound(_)));

        transport.push_response("Target.getTargets", Ok(multi_targets.clone()));
        let missing_err = navigator
            .switch_tab("nonexistent", &token)
            .await
            .expect_err("missing switch_tab should fail");
        assert!(matches!(missing_err, BrowserError::TargetNotFound(_)));

        // switch_tab: unique match activates & attaches
        let _ = transport.take_commands();
        transport.push_response("Target.getTargets", Ok(multi_targets));
        transport.push_response(
            "Target.attachToTarget",
            Ok(json!({ "sessionId": "sess-gh" })),
        );
        let (switched_tab, switched_sid) = navigator
            .switch_tab("github", &token)
            .await
            .expect("unique switch_tab should succeed");
        assert_eq!(switched_tab.tab_id, "t3");
        assert_eq!(switched_sid, "sess-gh");
        assert!(switched_tab.active);
        let switch_cmds = transport.take_commands();
        assert!(switch_cmds.iter().any(|(_, m, p)| {
            m == "Target.activateTarget" && p == &json!({ "targetId": "t3" })
        }));

        // close_tab: verifies success=true and rejects success=false
        transport.push_response("Target.closeTarget", Ok(json!({ "success": true })));
        let close_ok = navigator
            .close_tab("t3", &token)
            .await
            .expect("close_tab with success=true should succeed");
        assert_eq!(close_ok.operation, "close_tab");
        assert!(close_ok.verified);

        transport.push_response("Target.closeTarget", Ok(json!({ "success": false })));
        let close_err = navigator
            .close_tab("t3", &token)
            .await
            .expect_err("close_tab with success=false should error");
        assert!(matches!(close_err, BrowserError::TargetNotFound(_)));
    }

    #[tokio::test]
    async fn task_token_cancellation_aborts_navigation_promptly() {
        let transport = Arc::new(MockCdpTransport::new());
        let navigator = BrowserNavigator::new(transport.clone(), Duration::from_secs(2));
        let cancel = CancellationController::new();
        let token = cancel.begin_task(None);

        // Mid-navigation cancellation while waiting for load event
        let cancel_clone = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            cancel_clone.cancel_active("user said stop");
        });

        let started = Instant::now();
        let err = navigator
            .open_url(
                "sess-1",
                "tab-1",
                "https://example.com/slow",
                10_000,
                &token,
            )
            .await
            .expect_err("cancelled navigation must abort");
        assert!(matches!(err, BrowserError::Cancelled(_)));
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "cancellation must abort promptly without waiting full timeout"
        );

        // Pre-cancelled stale token aborts before dispatching any CDP commands
        let _ = transport.take_commands();
        let stale_err = navigator
            .switch_tab("example", &token)
            .await
            .expect_err("stale token must abort switch_tab");
        assert!(matches!(stale_err, BrowserError::Cancelled(_)));
        assert!(transport.take_commands().is_empty());
    }

    #[tokio::test]
    async fn list_tabs_detailed_cycle_tab_and_switch_tab_index_respect_incognito_and_bounds() {
        let transport = Arc::new(MockCdpTransport::new());
        let navigator = BrowserNavigator::new(transport.clone(), Duration::from_secs(2));
        let cancel = CancellationController::new();
        let token = cancel.begin_task(None);

        let mixed_targets = json!({
            "targetInfos": [
                { "targetId": "t1", "type": "page", "title": "Docs", "url": "https://docs.example/", "attached": true, "active": false, "incognito": false },
                { "targetId": "ti", "type": "page", "title": "Secret", "url": "https://secret.example/", "attached": false, "active": true, "incognito": true },
                { "targetId": "t2", "type": "page", "title": "Mail", "url": "https://mail.example/", "attached": false, "active": true, "incognito": false },
                { "targetId": "t3", "type": "page", "title": "Repo", "url": "https://repo.example/", "attached": false, "active": false, "incognito": false }
            ]
        });

        transport.push_response("Target.getTargets", Ok(mixed_targets.clone()));
        let normal_tabs = navigator
            .list_tabs_detailed(Some("t2"), Some(false), &token)
            .await
            .expect("list_tabs_detailed should succeed");
        assert_eq!(normal_tabs.len(), 3);
        assert!(normal_tabs.iter().all(|t| !t.incognito));
        assert!(normal_tabs[1].active);
        assert!(!normal_tabs[0].active);

        // cycle_tab +1 wraps t3 -> t1
        transport.push_response("Target.getTargets", Ok(mixed_targets.clone()));
        transport.push_response("Target.attachToTarget", Ok(json!({ "sessionId": "s-t1" })));
        let (next_tab, next_sid) = navigator
            .cycle_tab(Some("t3"), Some(false), 1, &token)
            .await
            .expect("cycle_tab +1 should wrap");
        assert_eq!(next_tab.tab_id, "t1");
        assert_eq!(next_sid, "s-t1");

        // cycle_tab -1 wraps t1 -> t3
        transport.push_response("Target.getTargets", Ok(mixed_targets.clone()));
        transport.push_response("Target.attachToTarget", Ok(json!({ "sessionId": "s-t3" })));
        let (prev_tab, prev_sid) = navigator
            .cycle_tab(Some("t1"), Some(false), -1, &token)
            .await
            .expect("cycle_tab -1 should wrap");
        assert_eq!(prev_tab.tab_id, "t3");
        assert_eq!(prev_sid, "s-t3");

        // cycle_tab errors cleanly when < 2 tabs in context
        transport.push_response("Target.getTargets", Ok(mixed_targets.clone()));
        let single_err = navigator
            .cycle_tab(Some("ti"), Some(true), 1, &token)
            .await
            .expect_err("single incognito tab cannot cycle");
        assert!(matches!(single_err, BrowserError::TargetNotFound(_)));

        // switch_tab_index 1-based valid + out-of-bounds
        transport.push_response("Target.getTargets", Ok(mixed_targets.clone()));
        transport.push_response("Target.attachToTarget", Ok(json!({ "sessionId": "s-t2" })));
        let (idx_tab, _) = navigator
            .switch_tab_index(2, Some(false), &token)
            .await
            .expect("2nd normal tab should switch cleanly");
        assert_eq!(idx_tab.tab_id, "t2");

        for bad_idx in [0, 4] {
            transport.push_response("Target.getTargets", Ok(mixed_targets.clone()));
            let err = navigator
                .switch_tab_index(bad_idx, Some(false), &token)
                .await
                .expect_err("out of bounds index must error");
            assert!(matches!(err, BrowserError::TargetNotFound(_)));
        }
    }

    #[tokio::test]
    async fn reopen_closed_tab_and_scroll_to_edge_dispatch_safe_key_events() {
        let transport = Arc::new(MockCdpTransport::new());
        let navigator = BrowserNavigator::new(transport.clone(), Duration::from_secs(2));
        let cancel = CancellationController::new();
        let token = cancel.begin_task(None);

        // Incognito refused honestly
        let incog_err = navigator
            .reopen_closed_tab("s1", true, &token)
            .await
            .expect_err("incognito reopen_closed_tab must fail honestly");
        assert!(matches!(incog_err, BrowserError::ProtocolError { .. }));
        assert!(transport.take_commands().is_empty());

        // Normal reopen sends Ctrl+Shift+T without Runtime.evaluate
        transport.push_response(
            "Target.getTargets",
            Ok(target_payload("t1", "Page", "https://example.com")),
        );
        transport.push_response(
            "Target.getTargets",
            Ok(json!({
                "targetInfos": [
                    { "targetId": "t1", "type": "page", "title": "Page", "url": "https://example.com", "attached": true },
                    { "targetId": "t-reopened", "type": "page", "title": "Restored Tab", "url": "https://restored.example", "attached": false }
                ]
            })),
        );
        let msg = navigator
            .reopen_closed_tab("s1", false, &token)
            .await
            .expect("reopen_closed_tab should succeed");
        assert!(msg.contains("Restored Tab"));
        let cmds = transport.take_commands();
        assert!(!cmds.iter().any(|(_, m, _)| m == "Runtime.evaluate"));
        assert!(cmds.iter().any(|(_, m, p)| {
            m == "Input.dispatchKeyEvent" && p["key"] == "T" && p["modifiers"] == 10
        }));

        // scroll_to_edge sends End/Home and respects stop flag
        let stop = AtomicBool::new(false);
        let bottom_msg = navigator
            .scroll_to_edge("s1", true, &stop, &token)
            .await
            .expect("scroll to bottom should succeed");
        assert!(bottom_msg.contains("bottom"));
        let top_msg = navigator
            .scroll_to_edge("s1", false, &stop, &token)
            .await
            .expect("scroll to top should succeed");
        assert!(top_msg.contains("top"));
        let scroll_cmds = transport.take_commands();
        assert!(
            scroll_cmds
                .iter()
                .any(|(_, m, p)| m == "Input.dispatchKeyEvent" && p["key"] == "End")
        );
        assert!(
            scroll_cmds
                .iter()
                .any(|(_, m, p)| m == "Input.dispatchKeyEvent" && p["key"] == "Home")
        );

        stop.store(true, Ordering::SeqCst);
        let stopped_err = navigator
            .scroll_to_edge("s1", true, &stop, &token)
            .await
            .expect_err("stop flag must cancel scroll_to_edge immediately");
        assert!(matches!(stopped_err, BrowserError::Cancelled(_)));
        assert!(transport.take_commands().is_empty());
    }
}
