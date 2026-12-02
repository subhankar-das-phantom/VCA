use crate::browser::browser_manager::BrowserManager;
use crate::browser::client::CdpClient;
use crate::browser::errors::BrowserError;
use crate::browser::models::{
    BoxFuture, BrowserConnectionState, BrowserKind, BrowserLaunchConfig, BrowserTab, CdpEvent,
    CdpTransport, extract_origin,
};
use crate::execution::cancellation::TaskToken;
use crate::native_messaging::{
    DEFAULT_PIPE_NAME, NativeMessagingBridgeClient, NmCommand, NmRequest, NmTabInfo,
    is_blocked_cdp_method,
};
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::{Mutex, broadcast};

/// Identifies which underlying transport backs browser CDP operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrowserTransportKind {
    ExternalLoopbackCdp,
    NativeMessagingExtension,
}

/// High-level browser transport abstraction supporting both direct loopback CDP
/// (`ExternalCdpTransport`) and the VCA Chrome Extension via Native Messaging (`NativeMessagingCdpTransport`).
pub trait BrowserTransport: Send + Sync {
    fn transport_kind(&self) -> BrowserTransportKind;

    fn display_name(&self) -> &'static str;

    fn connection_state(&self) -> BrowserConnectionState;

    fn list_tabs<'a>(
        &'a self,
        token: Option<&'a TaskToken>,
    ) -> BoxFuture<'a, Result<Vec<BrowserTab>, BrowserError>>;

    fn attach_tab<'a>(
        &'a self,
        tab_id: &'a str,
        token: Option<&'a TaskToken>,
    ) -> BoxFuture<'a, Result<String, BrowserError>>;

    fn detach_tab<'a>(
        &'a self,
        tab_id: &'a str,
        token: Option<&'a TaskToken>,
    ) -> BoxFuture<'a, Result<(), BrowserError>>;

    fn cdp_transport(&self) -> Option<Arc<dyn CdpTransport>>;
}

/// Existing Phase 5 external loopback CDP transport (`BrowserManager` + `CdpClient`).
pub struct ExternalCdpTransport {
    browser: BrowserKind,
    client: Arc<CdpClient>,
    _manager: Option<Mutex<BrowserManager>>,
}

impl ExternalCdpTransport {
    pub fn from_client(
        browser: BrowserKind,
        client: Arc<CdpClient>,
        manager: Option<BrowserManager>,
    ) -> Self {
        Self {
            browser,
            client,
            _manager: manager.map(Mutex::new),
        }
    }

    pub async fn connect_existing(
        browser: BrowserKind,
        connect_timeout: Duration,
        op_timeout: Duration,
        token: &TaskToken,
    ) -> Result<Option<Self>, BrowserError> {
        let mut cfg = BrowserLaunchConfig::new(browser, None);
        cfg.connect_timeout_ms = connect_timeout.as_millis() as u64;
        cfg.op_timeout_ms = op_timeout.as_millis() as u64;
        let mut mgr = BrowserManager::new(cfg)?;
        let Some(session) = mgr.try_attach_existing_loopback_cdp(Some(token)).await? else {
            return Ok(None);
        };
        let client =
            Arc::new(CdpClient::connect(&session.ws_endpoint, connect_timeout, op_timeout).await?);
        Ok(Some(Self::from_client(
            browser,
            client,
            session.managed_by_vca.then_some(mgr),
        )))
    }

    pub fn browser(&self) -> BrowserKind {
        self.browser
    }
}

impl BrowserTransport for ExternalCdpTransport {
    fn transport_kind(&self) -> BrowserTransportKind {
        BrowserTransportKind::ExternalLoopbackCdp
    }

    fn display_name(&self) -> &'static str {
        "ExternalLoopbackCdp"
    }

    fn connection_state(&self) -> BrowserConnectionState {
        self.client.connection_state()
    }

    fn list_tabs<'a>(
        &'a self,
        token: Option<&'a TaskToken>,
    ) -> BoxFuture<'a, Result<Vec<BrowserTab>, BrowserError>> {
        Box::pin(async move {
            let val = self
                .client
                .send_command(
                    None,
                    "Target.getTargets",
                    json!({}),
                    token,
                    Duration::from_millis(3_000),
                )
                .await?;
            let infos = val
                .get("targetInfos")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            let mut tabs = Vec::new();
            for info in infos {
                if info.get("type").and_then(|v| v.as_str()) != Some("page") {
                    continue;
                }
                let Some(id) = info.get("targetId").and_then(|v| v.as_str()) else {
                    continue;
                };
                let url = info
                    .get("url")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let title = info
                    .get("title")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                tabs.push(BrowserTab {
                    tab_id: id.to_string(),
                    session_id: None,
                    title,
                    origin: extract_origin(&url),
                    url,
                    active: info
                        .get("attached")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false),
                    incognito: false,
                });
            }
            Ok(tabs)
        })
    }

    fn attach_tab<'a>(
        &'a self,
        tab_id: &'a str,
        token: Option<&'a TaskToken>,
    ) -> BoxFuture<'a, Result<String, BrowserError>> {
        Box::pin(async move {
            let val = self
                .client
                .send_command(
                    None,
                    "Target.attachToTarget",
                    json!({ "targetId": tab_id, "flatten": true }),
                    token,
                    Duration::from_millis(3_000),
                )
                .await?;
            val.get("sessionId")
                .and_then(|v| v.as_str())
                .map(ToOwned::to_owned)
                .ok_or_else(|| {
                    BrowserError::ConnectionFailed("Target.attachToTarget missing sessionId".into())
                })
        })
    }

    fn detach_tab<'a>(
        &'a self,
        tab_id: &'a str,
        token: Option<&'a TaskToken>,
    ) -> BoxFuture<'a, Result<(), BrowserError>> {
        Box::pin(async move {
            let _ = self
                .client
                .send_command(
                    None,
                    "Target.detachFromTarget",
                    json!({ "targetId": tab_id }),
                    token,
                    Duration::from_millis(3_000),
                )
                .await?;
            Ok(())
        })
    }

    fn cdp_transport(&self) -> Option<Arc<dyn CdpTransport>> {
        Some(Arc::clone(&self.client) as Arc<dyn CdpTransport>)
    }
}

/// Extension-backed Native Messaging CDP transport (`VCA <-> Native Messaging <-> VCA Extension <-> chrome.debugger`).
pub struct NativeMessagingCdpTransport {
    bridge: NativeMessagingBridgeClient,
    events: broadcast::Sender<CdpEvent>,
    next_req_id: AtomicU64,
    op_timeout: Duration,
    state: std::sync::RwLock<BrowserConnectionState>,
    active_tab_id: Mutex<Option<String>>,
}

impl NativeMessagingCdpTransport {
    pub fn new(pipe_name: impl Into<String>, op_timeout: Duration) -> Self {
        let (events, _) = broadcast::channel(64);
        Self {
            bridge: NativeMessagingBridgeClient::new(pipe_name),
            events,
            next_req_id: AtomicU64::new(1),
            op_timeout: op_timeout.max(Duration::from_millis(250)),
            state: std::sync::RwLock::new(BrowserConnectionState::Disconnected),
            active_tab_id: Mutex::new(None),
        }
    }

    pub fn default_bridge(op_timeout: Duration) -> Self {
        Self::new(DEFAULT_PIPE_NAME, op_timeout)
    }

    fn next_id(&self) -> String {
        format!("nm-{}", self.next_req_id.fetch_add(1, Ordering::Relaxed))
    }

    fn set_state(&self, next: BrowserConnectionState) {
        if let Ok(mut guard) = self.state.write() {
            *guard = next;
        }
    }

    fn map_send_error(&self, err: String, op: &str, timeout: Duration) -> BrowserError {
        if err.starts_with("Cancelled:") {
            BrowserError::Cancelled(err)
        } else if err.starts_with("Timeout:") || err.contains("timed out") {
            BrowserError::OperationTimeout {
                op: op.to_string(),
                timeout_ms: timeout.as_millis() as u64,
            }
        } else {
            self.set_state(BrowserConnectionState::Disconnected);
            BrowserError::Disconnected(err)
        }
    }

    pub async fn probe_status(&self, token: Option<&TaskToken>) -> Result<Value, BrowserError> {
        let req = NmRequest::new(
            self.next_id(),
            self.op_timeout.as_millis() as u64,
            NmCommand::GetStatus,
        );
        let resp = self
            .bridge
            .send_request(req, token, self.op_timeout)
            .await
            .map_err(|e| self.map_send_error(e, "GetStatus", self.op_timeout))?;
        if resp.ok {
            self.set_state(BrowserConnectionState::Connected);
            Ok(resp.result.unwrap_or_else(|| json!({ "ok": true })))
        } else {
            self.set_state(BrowserConnectionState::Disconnected);
            let msg = resp
                .error
                .map_or_else(|| "extension status failed".to_string(), |e| e.message);
            Err(BrowserError::Disconnected(msg))
        }
    }
}

impl BrowserTransport for NativeMessagingCdpTransport {
    fn transport_kind(&self) -> BrowserTransportKind {
        BrowserTransportKind::NativeMessagingExtension
    }

    fn display_name(&self) -> &'static str {
        "NativeMessagingExtensionCdp"
    }

    fn connection_state(&self) -> BrowserConnectionState {
        self.state
            .read()
            .map(|s| *s)
            .unwrap_or(BrowserConnectionState::Disconnected)
    }

    fn list_tabs<'a>(
        &'a self,
        token: Option<&'a TaskToken>,
    ) -> BoxFuture<'a, Result<Vec<BrowserTab>, BrowserError>> {
        Box::pin(async move {
            let req = NmRequest::new(
                self.next_id(),
                self.op_timeout.as_millis() as u64,
                NmCommand::ListTabs,
            );
            let resp = self
                .bridge
                .send_request(req, token, self.op_timeout)
                .await
                .map_err(|e| self.map_send_error(e, "ListTabs", self.op_timeout))?;
            if !resp.ok {
                let msg = resp
                    .error
                    .map_or_else(|| "list_tabs failed".to_string(), |e| e.message);
                return Err(BrowserError::ConnectionFailed(msg));
            }
            self.set_state(BrowserConnectionState::Connected);
            let tabs_val = resp
                .result
                .as_ref()
                .and_then(|v| v.get("tabs"))
                .cloned()
                .unwrap_or_else(|| json!([]));
            let raw_tabs: Vec<NmTabInfo> =
                serde_json::from_value(tabs_val).map_err(|err| BrowserError::ProtocolError {
                    method: "ListTabs".to_string(),
                    code: -32000,
                    message: err.to_string(),
                })?;
            Ok(raw_tabs
                .into_iter()
                .map(|t| BrowserTab {
                    origin: extract_origin(&t.url),
                    session_id: t.attached.then(|| format!("nm-tab-{}", t.tab_id)),
                    tab_id: t.tab_id,
                    title: t.title,
                    url: t.url,
                    active: t.active,
                    incognito: t.incognito,
                })
                .collect())
        })
    }

    fn attach_tab<'a>(
        &'a self,
        tab_id: &'a str,
        token: Option<&'a TaskToken>,
    ) -> BoxFuture<'a, Result<String, BrowserError>> {
        Box::pin(async move {
            let req = NmRequest::new(
                self.next_id(),
                self.op_timeout.as_millis() as u64,
                NmCommand::AttachTab {
                    tab_id: tab_id.to_string(),
                },
            );
            let resp = self
                .bridge
                .send_request(req, token, self.op_timeout)
                .await
                .map_err(|e| self.map_send_error(e, "AttachTab", self.op_timeout))?;
            if !resp.ok {
                let msg = resp
                    .error
                    .map_or_else(|| "attach_tab failed".to_string(), |e| e.message);
                return Err(BrowserError::ConnectionFailed(msg));
            }
            *self.active_tab_id.lock().await = Some(tab_id.to_string());
            self.set_state(BrowserConnectionState::Connected);
            Ok(format!("nm-tab-{tab_id}"))
        })
    }

    fn detach_tab<'a>(
        &'a self,
        tab_id: &'a str,
        token: Option<&'a TaskToken>,
    ) -> BoxFuture<'a, Result<(), BrowserError>> {
        Box::pin(async move {
            let req = NmRequest::new(
                self.next_id(),
                self.op_timeout.as_millis() as u64,
                NmCommand::DetachTab {
                    tab_id: tab_id.to_string(),
                },
            );
            let resp = self
                .bridge
                .send_request(req, token, self.op_timeout)
                .await
                .map_err(|e| self.map_send_error(e, "DetachTab", self.op_timeout))?;
            if !resp.ok {
                let msg = resp
                    .error
                    .map_or_else(|| "detach_tab failed".to_string(), |e| e.message);
                return Err(BrowserError::ConnectionFailed(msg));
            }
            let mut active = self.active_tab_id.lock().await;
            if active.as_deref() == Some(tab_id) {
                *active = None;
            }
            Ok(())
        })
    }

    fn cdp_transport(&self) -> Option<Arc<dyn CdpTransport>> {
        None
    }
}

impl CdpTransport for NativeMessagingCdpTransport {
    fn connection_state(&self) -> BrowserConnectionState {
        BrowserTransport::connection_state(self)
    }

    fn ws_endpoint(&self) -> Option<String> {
        Some(format!("native-messaging://{}", self.bridge.pipe_name()))
    }

    fn send_command<'a>(
        &'a self,
        session_id: Option<&'a str>,
        method: &'a str,
        params: Value,
        token: Option<&'a TaskToken>,
        timeout: Duration,
    ) -> BoxFuture<'a, Result<Value, BrowserError>> {
        Box::pin(async move {
            if token.is_some_and(TaskToken::is_stale) {
                return Err(BrowserError::Cancelled(
                    "native messaging CDP command cancelled".to_string(),
                ));
            }
            if is_blocked_cdp_method(method) {
                return Err(BrowserError::ArbitraryJsBlocked(method.to_string()));
            }

            if method == "Target.getTargets" {
                let mut tabs = self.list_tabs(token).await?;
                // Sort incognito & inactive tabs first and active non-incognito tabs last so
                // BrowserController's `.rev()` selects the user's normal active tab first.
                tabs.sort_by_key(|t| (!t.incognito, t.active));
                let infos: Vec<Value> = tabs
                    .into_iter()
                    .map(|t| {
                        json!({
                            "targetId": t.tab_id,
                            "type": "page",
                            "title": t.title,
                            "url": t.url,
                            "attached": t.session_id.is_some(),
                            "active": t.active,
                            "incognito": t.incognito,
                        })
                    })
                    .collect();
                return Ok(json!({ "targetInfos": infos }));
            }

            if method == "Target.getTargetInfo" {
                // Keep Native Messaging target identity in the extension's numeric `tab_id`
                // namespace instead of forwarding Chrome's internal 32-char hex CDP `targetId`.
                let requested_id = session_id
                    .map(|s| s.strip_prefix("nm-tab-").unwrap_or(s).to_string())
                    .or_else(|| {
                        params
                            .get("targetId")
                            .and_then(|v| v.as_str())
                            .map(ToOwned::to_owned)
                    })
                    .or(self.active_tab_id.lock().await.clone());

                let tabs = self.list_tabs(token).await?;
                let matched = if let Some(ref tid) = requested_id {
                    tabs.into_iter().find(|t| t.tab_id == *tid)
                } else {
                    tabs.into_iter().find(|t| t.active)
                };

                if let Some(tab) = matched {
                    return Ok(json!({
                        "targetInfo": {
                            "targetId": tab.tab_id,
                            "type": "page",
                            "title": tab.title,
                            "url": tab.url,
                            "attached": tab.session_id.is_some(),
                            "active": tab.active,
                            "incognito": tab.incognito,
                        }
                    }));
                }

                if let Some(tid) = requested_id {
                    let mut active = self.active_tab_id.lock().await;
                    if active.as_deref() == Some(tid.as_str()) {
                        *active = None;
                    }
                    return Err(BrowserError::TargetClosed(format!("tab '{tid}' closed")));
                }

                return Err(BrowserError::TargetNotFound(
                    "no active Chrome tab for Target.getTargetInfo".to_string(),
                ));
            }

            if method == "Target.attachToTarget" {
                let target_id = params
                    .get("targetId")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| BrowserError::TargetNotFound("missing targetId".into()))?;
                let sid = self.attach_tab(target_id, token).await?;
                return Ok(json!({ "sessionId": sid }));
            }

            if method == "Target.detachFromTarget" {
                let target_id = params
                    .get("targetId")
                    .and_then(|v| v.as_str())
                    .map(ToOwned::to_owned)
                    .or_else(|| {
                        params
                            .get("sessionId")
                            .and_then(|v| v.as_str())
                            .map(|s| s.strip_prefix("nm-tab-").unwrap_or(s).to_string())
                    });
                if let Some(tid) = target_id {
                    self.detach_tab(&tid, token).await?;
                }
                return Ok(json!({}));
            }

            let tab_id = if matches!(method, "Target.activateTarget" | "Target.closeTarget") {
                params
                    .get("targetId")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| BrowserError::TargetNotFound("missing targetId".into()))?
                    .to_string()
            } else if method == "Target.createTarget" {
                "0".to_string()
            } else if let Some(sid) = session_id {
                sid.strip_prefix("nm-tab-").unwrap_or(sid).to_string()
            } else if let Some(active) = self.active_tab_id.lock().await.clone() {
                active
            } else {
                return Err(BrowserError::TargetNotFound(
                    "no attached Chrome tab for Native Messaging CDP command".to_string(),
                ));
            };

            let req = NmRequest::new(
                self.next_id(),
                timeout.as_millis().max(250) as u64,
                NmCommand::SendCdpCommand {
                    tab_id: tab_id.clone(),
                    method: method.to_string(),
                    params,
                },
            );
            let resp = self
                .bridge
                .send_request(req, token, timeout)
                .await
                .map_err(|e| self.map_send_error(e, method, timeout))?;
            if !resp.ok {
                let err = resp.error.unwrap_or(crate::native_messaging::NmError {
                    code: crate::native_messaging::NmErrorCode::ProtocolError,
                    message: "unknown Native Messaging error".to_string(),
                });
                return match err.code {
                    crate::native_messaging::NmErrorCode::Cancelled => {
                        Err(BrowserError::Cancelled(err.message))
                    }
                    crate::native_messaging::NmErrorCode::Timeout => {
                        Err(BrowserError::OperationTimeout {
                            op: method.to_string(),
                            timeout_ms: timeout.as_millis() as u64,
                        })
                    }
                    crate::native_messaging::NmErrorCode::TabNotFound
                    | crate::native_messaging::NmErrorCode::StaleTarget => {
                        let mut active = self.active_tab_id.lock().await;
                        if active.as_deref() == Some(tab_id.as_str()) {
                            *active = None;
                        }
                        Err(BrowserError::TargetClosed(err.message))
                    }
                    crate::native_messaging::NmErrorCode::ArbitraryJsBlocked => {
                        Err(BrowserError::ArbitraryJsBlocked(err.message))
                    }
                    crate::native_messaging::NmErrorCode::ExtensionDisconnected
                    | crate::native_messaging::NmErrorCode::BridgeUnavailable => {
                        self.set_state(BrowserConnectionState::Disconnected);
                        Err(BrowserError::Disconnected(err.message))
                    }
                    _ => Err(BrowserError::ProtocolError {
                        method: method.to_string(),
                        code: -32000,
                        message: err.message,
                    }),
                };
            }
            Ok(resp.result.unwrap_or_else(|| json!({})))
        })
    }

    fn subscribe_events(&self) -> broadcast::Receiver<CdpEvent> {
        self.events.subscribe()
    }

    fn close(&self) -> BoxFuture<'_, Result<(), BrowserError>> {
        Box::pin(async move {
            let active = self.active_tab_id.lock().await.clone();
            if let Some(tab_id) = active {
                let _ = self.detach_tab(&tab_id, None).await;
            }
            self.set_state(BrowserConnectionState::Closed);
            Ok(())
        })
    }
}
