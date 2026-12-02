use serde::{Deserialize, Serialize};

/// Registered Chrome Native Messaging host name (`HKCU\SOFTWARE\Google\Chrome\NativeMessagingHosts\com.vca.bridge`).
pub const VCA_NATIVE_HOST_NAME: &str = "com.vca.bridge";

/// Deterministic Chrome extension ID derived from the RSA-2048 public key in `extension/manifest.json`.
pub const VCA_EXTENSION_ID: &str = "appenmknalkpliajihhbmolknikffipc";

/// Current typed protocol version.
pub const NM_PROTOCOL_VERSION: u32 = 1;

/// Chrome limits messages from native host to extension to 1 MiB.
pub const MAX_NM_MESSAGE_BYTES: usize = 1024 * 1024;

/// Chrome allows messages from extension to native host up to 64 MiB (AX/DOM trees on rich
/// SPAs like Gemini/ChatGPT routinely exceed 1 MiB); cap boundedly at 32 MiB.
pub const MAX_NM_CHROME_RESPONSE_BYTES: usize = 32 * 1024 * 1024;

/// Default per-request Native Messaging operation timeout.
pub const DEFAULT_NM_TIMEOUT_MS: u64 = 5_000;

/// CDP methods permanently blocked from forwarding over Native Messaging (`chrome.debugger`).
pub const BLOCKED_CDP_METHODS: &[&str] = &[
    "Runtime.evaluate",
    "Runtime.callFunctionOn",
    "Runtime.compileScript",
    "Runtime.runScript",
    "Page.addScriptToEvaluateOnNewDocument",
];

/// Returns true if `method` is an arbitrary JavaScript execution CDP method.
pub fn is_blocked_cdp_method(method: &str) -> bool {
    let trimmed = method.trim();
    BLOCKED_CDP_METHODS
        .iter()
        .any(|blocked| blocked.eq_ignore_ascii_case(trimmed))
}

/// Validates that an origin string matches an expected `chrome-extension://<32-char-id>/` origin
/// and is never a wildcard.
pub fn validate_extension_origin(origin: &str, expected_extension_id: &str) -> Result<(), String> {
    let trimmed = origin.trim();
    if trimmed.contains('*') {
        return Err("wildcard origins are strictly forbidden".to_string());
    }
    let expected_origin = format!("chrome-extension://{expected_extension_id}/");
    if trimmed != expected_origin {
        return Err(format!(
            "unexpected extension origin '{trimmed}'; expected '{expected_origin}'"
        ));
    }
    Ok(())
}

/// Closed set of typed commands permitted over Chrome Native Messaging.
/// Arbitrary shell or OS commands are excluded by design.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum NmCommand {
    Ping,
    GetStatus,
    ListTabs,
    AttachTab {
        tab_id: String,
    },
    DetachTab {
        tab_id: String,
    },
    SendCdpCommand {
        tab_id: String,
        method: String,
        #[serde(default)]
        params: serde_json::Value,
    },
    CancelRequest {
        target_request_id: String,
    },
}

/// Typed request envelope sent from VCA to the Chrome extension via Native Messaging.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NmRequest {
    pub version: u32,
    pub id: String,
    pub timeout_ms: u64,
    pub command: NmCommand,
}

impl NmRequest {
    pub fn new(id: impl Into<String>, timeout_ms: u64, command: NmCommand) -> Self {
        Self {
            version: NM_PROTOCOL_VERSION,
            id: id.into(),
            timeout_ms,
            command,
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.version != NM_PROTOCOL_VERSION {
            return Err(format!(
                "unsupported protocol version {}; expected {}",
                self.version, NM_PROTOCOL_VERSION
            ));
        }
        if self.id.trim().is_empty() {
            return Err("request id must not be empty".to_string());
        }
        if self.timeout_ms == 0 || self.timeout_ms > 60_000 {
            return Err(format!("invalid timeout_ms {}", self.timeout_ms));
        }
        if let NmCommand::SendCdpCommand { method, tab_id, .. } = &self.command {
            if tab_id.trim().is_empty() {
                return Err("tab_id must not be empty".to_string());
            }
            if is_blocked_cdp_method(method) {
                return Err(format!(
                    "CDP method '{method}' is blocked by VCA security policy"
                ));
            }
        }
        Ok(())
    }
}

/// Typed Native Messaging error codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NmErrorCode {
    InvalidProtocol,
    UnknownCommand,
    ExtensionDisconnected,
    DebuggerAttachFailed,
    InternalPageBlocked,
    ArbitraryJsBlocked,
    TabNotFound,
    StaleTarget,
    Timeout,
    Cancelled,
    ProtocolError,
    BridgeUnavailable,
}

/// Typed Native Messaging error payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NmError {
    pub code: NmErrorCode,
    pub message: String,
}

/// Minimal tab descriptor returned by the Chrome extension (`chrome.tabs.query`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NmTabInfo {
    pub tab_id: String,
    pub window_id: Option<i64>,
    pub title: String,
    pub url: String,
    pub active: bool,
    pub attached: bool,
    #[serde(default)]
    pub incognito: bool,
}

/// Typed response envelope returned from the Chrome extension to VCA.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NmResponse {
    pub version: u32,
    pub id: String,
    pub ok: bool,
    #[serde(default)]
    pub result: Option<serde_json::Value>,
    #[serde(default)]
    pub error: Option<NmError>,
}

/// Returns a redacted diagnostic string for logs without leaking page contents, cookies, or tokens.
pub fn redact_nm_summary(req: &NmRequest) -> String {
    let op = match &req.command {
        NmCommand::Ping => "ping".to_string(),
        NmCommand::GetStatus => "get_status".to_string(),
        NmCommand::ListTabs => "list_tabs".to_string(),
        NmCommand::AttachTab { tab_id } => format!("attach_tab(tab_id={tab_id})"),
        NmCommand::DetachTab { tab_id } => format!("detach_tab(tab_id={tab_id})"),
        NmCommand::SendCdpCommand { tab_id, method, .. } => {
            format!("send_cdp(tab_id={tab_id}, method={method})")
        }
        NmCommand::CancelRequest { target_request_id } => {
            format!("cancel(target_id={target_request_id})")
        }
    };
    format!("nm_req[v{} id={} {}]", req.version, req.id, op)
}
