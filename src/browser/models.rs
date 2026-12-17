use crate::browser::errors::BrowserError;
use crate::execution::cancellation::TaskToken;
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::net::IpAddr;
use std::path::PathBuf;
use std::pin::Pin;
use std::time::Duration;
use tokio::sync::broadcast;
use url::{Host, Url};

/// Boxed `Send` future alias used across the frozen `CdpTransport` contract.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Supported local Chromium-based browsers managed via CDP.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowserKind {
    Chrome,
    Edge,
}

impl BrowserKind {
    pub fn app_id(self) -> &'static str {
        match self {
            Self::Chrome => "chrome",
            Self::Edge => "edge",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Chrome => "Google Chrome",
            Self::Edge => "Microsoft Edge",
        }
    }

    pub fn process_names(self) -> &'static [&'static str] {
        match self {
            Self::Chrome => &["chrome.exe"],
            Self::Edge => &["msedge.exe"],
        }
    }

    pub fn from_app_id(app_id: &str) -> Option<Self> {
        match app_id.trim().to_ascii_lowercase().as_str() {
            "chrome" | "google chrome" => Some(Self::Chrome),
            "edge" | "microsoft edge" | "msedge" => Some(Self::Edge),
            _ => None,
        }
    }
}

/// Lifecycle state of the dedicated CDP actor/connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowserConnectionState {
    Disconnected,
    Launching,
    Connecting,
    Connected,
    Reconnecting,
    Closed,
}

/// Persistent session identity and endpoint metadata for a VCA-managed browser instance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowserSession {
    pub session_id: u64,
    pub browser: BrowserKind,
    pub pid: Option<u32>,
    pub debug_port: u16,
    pub ws_endpoint: String,
    pub profile_dir: PathBuf,
    pub state: BrowserConnectionState,
    pub active_tab_id: Option<String>,
    pub managed_by_vca: bool,
}

/// Stable verification identity captured for a target tab/document before interaction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowserTargetIdentity {
    pub target_id: String,
    pub session_id: Option<String>,
    pub origin: String,
    pub url: String,
    pub title: String,
}

/// Attached or enumerable CDP target snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowserTarget {
    pub identity: BrowserTargetIdentity,
    pub target_type: String,
    pub attached: bool,
    #[serde(default)]
    pub active: bool,
    #[serde(default)]
    pub incognito: bool,
}

/// Simplified tab summary exposed to workflow orchestration and reference resolution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowserTab {
    pub tab_id: String,
    pub session_id: Option<String>,
    pub title: String,
    pub url: String,
    pub origin: String,
    pub active: bool,
    #[serde(default)]
    pub incognito: bool,
}

/// Semantic role inferred from CDP Accessibility + DOM metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowserElementRole {
    SearchBox,
    TextInput,
    EmailField,
    PasswordField,
    MessageField,
    Button,
    Link,
    Combobox,
    Checkbox,
    MenuItem,
    Other(String),
}

/// Natural-language element lookup hint constructed by deterministic parser/workflows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowserElementHint {
    pub query: String,
    pub role: Option<BrowserElementRole>,
    pub result_index: Option<usize>,
    pub include_links: bool,
    pub frame_id: Option<String>,
    pub allow_password_fields: bool,
}

impl BrowserElementHint {
    pub fn for_query(query: impl Into<String>) -> Self {
        Self {
            query: query.into(),
            role: None,
            result_index: None,
            include_links: true,
            frame_id: None,
            allow_password_fields: false,
        }
    }

    pub fn for_result_index(index: usize) -> Self {
        Self {
            query: format!("result {index}"),
            role: Some(BrowserElementRole::Link),
            result_index: Some(index),
            include_links: true,
            frame_id: None,
            allow_password_fields: false,
        }
    }
}

/// Semantic element representation combining CDP AXTree + DOM attributes & layout bounds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BrowserElement {
    pub element_id: String,
    pub backend_node_id: i64,
    pub ax_node_id: Option<String>,
    pub frame_id: String,
    pub origin: String,
    pub target_id: String,
    pub role: BrowserElementRole,
    pub tag: String,
    pub name: String,
    pub text: String,
    pub placeholder: String,
    pub input_type: Option<String>,
    pub enabled: bool,
    pub editable: bool,
    pub visible: bool,
    pub is_password: bool,
    pub focused: bool,
    pub rect: Option<(f64, f64, f64, f64)>,
}

impl BrowserElement {
    /// Returns a redacted label safe for structured logs & transcripts without leaking field values.
    pub fn redacted_label(&self) -> String {
        if self.is_password {
            return format!("<password field id={}>", self.element_id);
        }
        let label = if !self.name.trim().is_empty() {
            self.name.trim()
        } else if !self.placeholder.trim().is_empty() {
            self.placeholder.trim()
        } else if !self.text.trim().is_empty() {
            self.text.trim()
        } else {
            self.tag.as_str()
        };
        redact_sensitive_text(label, 96)
    }
}

/// Bounded asynchronous browser readiness criteria.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowserWaitCondition {
    LoadComplete,
    DomContentLoaded,
    UrlContains(String),
    ElementVisible(BrowserElementHint),
    ElementEnabled(BrowserElementHint),
}

/// Typed, strongly validated browser operation primitive executed over CDP.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowserOperation {
    Navigate {
        url: String,
    },
    Search {
        query: String,
    },
    Back,
    Forward,
    Reload,
    NewTab {
        url: Option<String>,
    },
    SwitchTab {
        query: String,
    },
    CloseTab {
        tab_id: Option<String>,
    },
    FocusElement {
        hint: BrowserElementHint,
    },
    TypeIntoElement {
        hint: BrowserElementHint,
        text: String,
        expected_target: Option<BrowserTargetIdentity>,
    },
    ClickElement {
        hint: BrowserElementHint,
        expected_target: Option<BrowserTargetIdentity>,
    },
    PressKey {
        key: String,
        expected_target: Option<BrowserTargetIdentity>,
    },
    Scroll {
        delta_x: i32,
        delta_y: i32,
    },
    ReadPage {
        max_chars: usize,
    },
    Wait {
        condition: BrowserWaitCondition,
        timeout_ms: u64,
    },
}

/// Structured, telemetry-instrumented output returned by a CDP browser operation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BrowserOperationResult {
    pub operation: String,
    pub tab: Option<BrowserTab>,
    pub matched_element: Option<BrowserElement>,
    pub page_text: Option<String>,
    pub elapsed_ms: f64,
    pub verified: bool,
    pub detail: String,
}

/// Configuration used to launch or attach cleanly to a dedicated persistent VCA browser profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowserLaunchConfig {
    pub browser: BrowserKind,
    pub executable: Option<PathBuf>,
    pub profile_dir: PathBuf,
    pub debug_port: Option<u16>,
    pub connect_timeout_ms: u64,
    pub op_timeout_ms: u64,
    pub search_url_template: String,
}

impl BrowserLaunchConfig {
    pub fn new(browser: BrowserKind, executable: Option<PathBuf>) -> Self {
        Self {
            browser,
            executable,
            profile_dir: default_automation_profile_dir(browser),
            debug_port: None,
            connect_timeout_ms: 8_000,
            op_timeout_ms: 5_000,
            search_url_template: "https://www.google.com/search?q={query}".to_string(),
        }
    }
}

/// Returns VCA's dedicated persistent browser automation directory without touching the user's daily profile.
pub fn default_automation_profile_dir(browser: BrowserKind) -> PathBuf {
    #[cfg(target_os = "windows")]
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("VCA")
        .join("browser-profiles");
    #[cfg(not(target_os = "windows"))]
    let base = std::env::temp_dir().join("vca").join("browser-profiles");

    base.join(browser.app_id())
}

/// Broadcast CDP protocol event routed from the WebSocket connection actor.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CdpEvent {
    pub session_id: Option<String>,
    pub method: String,
    pub params: serde_json::Value,
}

/// Frozen transport abstraction allowing deterministic unit tests alongside the live `tokio-tungstenite` client.
pub trait CdpTransport: Send + Sync {
    fn connection_state(&self) -> BrowserConnectionState;

    fn ws_endpoint(&self) -> Option<String>;

    fn is_simulated(&self) -> bool {
        false
    }

    fn send_command<'a>(
        &'a self,
        session_id: Option<&'a str>,
        method: &'a str,
        params: serde_json::Value,
        token: Option<&'a TaskToken>,
        timeout: Duration,
    ) -> BoxFuture<'a, Result<serde_json::Value, BrowserError>>;

    fn subscribe_events(&self) -> broadcast::Receiver<CdpEvent>;

    fn close(&self) -> BoxFuture<'_, Result<(), BrowserError>>;
}

/// Validates navigation URLs: permits `http://` and `https://` only by default; rejects `javascript:`, `vbscript:`, `file:`, `data:`, etc.
pub fn validate_navigation_url(raw: &str) -> Result<String, BrowserError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(BrowserError::DisallowedScheme {
            scheme: "<empty>".to_string(),
            url: raw.to_string(),
        });
    }

    let parsed = Url::parse(trimmed).map_err(|_| {
        let scheme = trimmed
            .split(':')
            .next()
            .filter(|_s| trimmed.contains(':'))
            .unwrap_or("unknown")
            .to_ascii_lowercase();
        BrowserError::DisallowedScheme {
            scheme,
            url: raw.to_string(),
        }
    })?;

    match parsed.scheme() {
        "http" | "https" => {
            if parsed.host_str().is_none_or(|h| h.trim().is_empty()) {
                return Err(BrowserError::DisallowedScheme {
                    scheme: parsed.scheme().to_string(),
                    url: raw.to_string(),
                });
            }
            Ok(parsed.to_string())
        }
        other => Err(BrowserError::DisallowedScheme {
            scheme: other.to_string(),
            url: raw.to_string(),
        }),
    }
}

/// Returns true if `raw` parses as an allowed `http://` or `https://` URL.
pub fn is_safe_http_url(raw: &str) -> bool {
    validate_navigation_url(raw).is_ok()
}

/// Validates a CDP WebSocket URL is strictly loopback (`127.0.0.1`, `::1`, or `localhost` on `ws://`).
pub fn validate_loopback_ws_url(ws_url: &str) -> Result<Url, BrowserError> {
    let parsed = Url::parse(ws_url.trim()).map_err(|_| BrowserError::LoopbackOnlyViolation {
        url: ws_url.to_string(),
    })?;
    if parsed.scheme() != "ws" {
        return Err(BrowserError::LoopbackOnlyViolation {
            url: ws_url.to_string(),
        });
    }
    ensure_loopback_host(&parsed, ws_url)?;
    if parsed.port().is_none() {
        return Err(BrowserError::LoopbackOnlyViolation {
            url: ws_url.to_string(),
        });
    }
    Ok(parsed)
}

/// Validates an HTTP CDP discovery URL (`/json/version`, `/json/list`) is strictly loopback `http://`.
pub fn validate_loopback_http_url(http_url: &str) -> Result<Url, BrowserError> {
    let parsed = Url::parse(http_url.trim()).map_err(|_| BrowserError::LoopbackOnlyViolation {
        url: http_url.to_string(),
    })?;
    if parsed.scheme() != "http" {
        return Err(BrowserError::LoopbackOnlyViolation {
            url: http_url.to_string(),
        });
    }
    ensure_loopback_host(&parsed, http_url)?;
    if parsed.port().is_none() {
        return Err(BrowserError::LoopbackOnlyViolation {
            url: http_url.to_string(),
        });
    }
    Ok(parsed)
}

fn ensure_loopback_host(parsed: &Url, raw: &str) -> Result<(), BrowserError> {
    let is_loopback = match parsed.host() {
        Some(Host::Domain(d)) => d.eq_ignore_ascii_case("localhost"),
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    };
    if !is_loopback {
        return Err(BrowserError::LoopbackOnlyViolation {
            url: raw.to_string(),
        });
    }
    if let Some(ip) = parsed
        .host_str()
        .and_then(|s| s.trim_matches(['[', ']']).parse::<IpAddr>().ok())
        && !ip.is_loopback()
    {
        return Err(BrowserError::LoopbackOnlyViolation {
            url: raw.to_string(),
        });
    }
    Ok(())
}

/// Extracts `scheme://host[:port]` origin cleanly (used for cross-origin frame and navigation guards).
pub fn extract_origin(raw_url: &str) -> String {
    let Ok(parsed) = Url::parse(raw_url.trim()) else {
        return String::new();
    };
    match (parsed.scheme(), parsed.host_str(), parsed.port()) {
        (scheme, Some(host), Some(port)) => format!("{scheme}://{host}:{port}"),
        (scheme, Some(host), None) => format!("{scheme}://{host}"),
        _ => String::new(),
    }
}

/// Sanitizes control chars and caps strings before structured logging.
pub fn redact_sensitive_text(text: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for ch in text.chars().filter(|c| !c.is_control()) {
        if out.chars().count() >= max_chars {
            out.push_str("...");
            break;
        }
        out.push(ch);
    }
    out
}

/// Deterministic in-memory `CdpTransport` implementation shared across unit & integration tests
/// so browser modules and adversarial tests share one mock without duplication.
pub struct MockCdpTransport {
    state: std::sync::RwLock<BrowserConnectionState>,
    ws_url: std::sync::RwLock<Option<String>>,
    events_tx: broadcast::Sender<CdpEvent>,
    commands: std::sync::Mutex<Vec<(Option<String>, String, serde_json::Value)>>,
    queues: std::sync::Mutex<
        std::collections::HashMap<
            String,
            std::collections::VecDeque<Result<serde_json::Value, BrowserError>>,
        >,
    >,
    #[allow(clippy::type_complexity)]
    fallback_handler: std::sync::Mutex<
        Option<
            std::sync::Arc<
                dyn Fn(
                        Option<&str>,
                        &str,
                        &serde_json::Value,
                    ) -> Result<serde_json::Value, BrowserError>
                    + Send
                    + Sync,
            >,
        >,
    >,
}

impl Default for MockCdpTransport {
    fn default() -> Self {
        Self::new()
    }
}

impl MockCdpTransport {
    pub fn new() -> Self {
        let (events_tx, _) = broadcast::channel(64);
        Self {
            state: std::sync::RwLock::new(BrowserConnectionState::Connected),
            ws_url: std::sync::RwLock::new(Some(
                "ws://127.0.0.1:9222/devtools/browser/mock".to_string(),
            )),
            events_tx,
            commands: std::sync::Mutex::new(Vec::new()),
            queues: std::sync::Mutex::new(std::collections::HashMap::new()),
            fallback_handler: std::sync::Mutex::new(None),
        }
    }

    pub fn set_state(&self, state: BrowserConnectionState) {
        *self.state.write().unwrap() = state;
    }

    pub fn push_response(&self, method: &str, result: Result<serde_json::Value, BrowserError>) {
        self.queues
            .lock()
            .unwrap()
            .entry(method.to_string())
            .or_default()
            .push_back(result);
    }

    pub fn set_handler<F>(&self, f: F)
    where
        F: Fn(Option<&str>, &str, &serde_json::Value) -> Result<serde_json::Value, BrowserError>
            + Send
            + Sync
            + 'static,
    {
        *self.fallback_handler.lock().unwrap() = Some(std::sync::Arc::new(f));
    }

    pub fn emit_event(&self, event: CdpEvent) {
        let _ = self.events_tx.send(event);
    }

    pub fn take_commands(&self) -> Vec<(Option<String>, String, serde_json::Value)> {
        std::mem::take(&mut *self.commands.lock().unwrap())
    }
}

impl CdpTransport for MockCdpTransport {
    fn connection_state(&self) -> BrowserConnectionState {
        *self.state.read().unwrap()
    }

    fn ws_endpoint(&self) -> Option<String> {
        self.ws_url.read().unwrap().clone()
    }

    fn is_simulated(&self) -> bool {
        true
    }

    fn send_command<'a>(
        &'a self,
        session_id: Option<&'a str>,
        method: &'a str,
        params: serde_json::Value,
        token: Option<&'a TaskToken>,
        _timeout: Duration,
    ) -> BoxFuture<'a, Result<serde_json::Value, BrowserError>> {
        Box::pin(async move {
            if token.is_some_and(TaskToken::is_stale) {
                return Err(BrowserError::Cancelled(format!(
                    "stale task token before CDP '{method}'"
                )));
            }
            if matches!(method, "Runtime.evaluate" | "Runtime.callFunctionOn") {
                return Err(BrowserError::ArbitraryJsBlocked(method.to_string()));
            }
            if matches!(
                self.connection_state(),
                BrowserConnectionState::Disconnected | BrowserConnectionState::Closed
            ) {
                return Err(BrowserError::Disconnected(format!(
                    "cannot dispatch '{method}' while disconnected"
                )));
            }

            self.commands.lock().unwrap().push((
                session_id.map(str::to_string),
                method.to_string(),
                params.clone(),
            ));

            if let Some(queued) = self
                .queues
                .lock()
                .unwrap()
                .get_mut(method)
                .and_then(|q| q.pop_front())
            {
                return queued;
            }
            if let Some(handler) = self.fallback_handler.lock().unwrap().clone() {
                return handler(session_id, method, &params);
            }
            Ok(serde_json::json!({}))
        })
    }

    fn subscribe_events(&self) -> broadcast::Receiver<CdpEvent> {
        self.events_tx.subscribe()
    }

    fn close(&self) -> BoxFuture<'_, Result<(), BrowserError>> {
        Box::pin(async move {
            *self.state.write().unwrap() = BrowserConnectionState::Closed;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_navigation_schemes_and_rejects_dangerous_urls() {
        assert!(validate_navigation_url("https://example.com/path?a=1").is_ok());
        assert!(validate_navigation_url("http://127.0.0.1:8080/health").is_ok());

        for bad in [
            "javascript:alert(1)",
            "JAVASCRIPT:void(0)",
            "vbscript:msgbox(1)",
            "file:///C:/Windows/System32/calc.exe",
            "data:text/html,<script>alert(1)</script>",
            "",
        ] {
            assert!(
                matches!(
                    validate_navigation_url(bad),
                    Err(BrowserError::DisallowedScheme { .. })
                ),
                "expected DisallowedScheme for {bad}"
            );
        }
    }

    #[test]
    fn validates_loopback_cdp_endpoints_strictly() {
        assert!(validate_loopback_ws_url("ws://127.0.0.1:9222/devtools/browser/abc").is_ok());
        assert!(validate_loopback_ws_url("ws://localhost:9222/devtools/page/1").is_ok());
        assert!(validate_loopback_ws_url("ws://[::1]:9222/devtools/browser/abc").is_ok());
        assert!(validate_loopback_http_url("http://127.0.0.1:9222/json/version").is_ok());

        for non_loopback in [
            "ws://0.0.0.0:9222/devtools/browser/abc",
            "ws://192.168.1.50:9222/devtools/browser/abc",
            "wss://evil.example.com:9222/devtools/browser/abc",
            "ws://127.0.0.1/devtools/browser/abc",
        ] {
            assert!(
                matches!(
                    validate_loopback_ws_url(non_loopback),
                    Err(BrowserError::LoopbackOnlyViolation { .. })
                ),
                "expected LoopbackOnlyViolation for {non_loopback}"
            );
        }
    }
}
