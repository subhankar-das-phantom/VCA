use crate::browser::models::BrowserElement;
use thiserror::Error;

/// Typed, recoverable errors across Phase 5 CDP launch, connection, discovery, readiness, and interaction.
#[derive(Debug, Error)]
pub enum BrowserError {
    #[error("refusing non-loopback CDP endpoint '{url}'")]
    LoopbackOnlyViolation { url: String },

    #[error("navigation rejected for disallowed scheme '{scheme}' in '{url}'")]
    DisallowedScheme { scheme: String, url: String },

    #[error("browser executable not found for {0}")]
    BrowserExecutableNotFound(String),

    #[error("automation profile '{profile_dir}' is locked or unsafe: {detail}")]
    ProfileLockedOrInUse { profile_dir: String, detail: String },

    #[error(
        "an existing unmanaged {browser_id} instance is running without a managed CDP session ({hint})"
    )]
    NonManagedBrowserRunning { browser_id: String, hint: String },

    #[error("CDP connection failed: {0}")]
    ConnectionFailed(String),

    #[error("CDP connection closed or lost: {0}")]
    Disconnected(String),

    #[error("managed browser process exited unexpectedly (code={exit_code:?})")]
    ProcessExited { exit_code: Option<i32> },

    #[error("CDP protocol error in '{method}' (code {code}): {message}")]
    ProtocolError {
        method: String,
        code: i64,
        message: String,
    },

    #[error("browser target not found: {0}")]
    TargetNotFound(String),

    #[error("browser target '{0}' was closed or detached")]
    TargetClosed(String),

    #[error("stale or detached DOM/AX element '{element_id}': {reason}")]
    StaleElement { element_id: String, reason: String },

    #[error("multiple plausible browser controls match '{hint}': {summary}")]
    AmbiguousElement {
        hint: String,
        summary: String,
        candidates: Vec<BrowserElement>,
    },

    #[error("browser control '{element}' is not interactable: {reason}")]
    ElementNotInteractable { element: String, reason: String },

    #[error("navigation timed out after {timeout_ms} ms waiting for '{target}'")]
    NavigationTimeout { target: String, timeout_ms: u64 },

    #[error("browser operation '{op}' timed out after {timeout_ms} ms")]
    OperationTimeout { op: String, timeout_ms: u64 },

    #[error("browser operation cancelled: {0}")]
    Cancelled(String),

    #[error(
        "cross-origin frame interaction blocked: expected '{expected_origin}', found '{actual_origin}'"
    )]
    CrossOriginBlocked {
        expected_origin: String,
        actual_origin: String,
    },

    #[error(
        "unexpected navigation during interaction: expected '{expected_url}', found '{actual_url}'"
    )]
    UnexpectedNavigation {
        expected_url: String,
        actual_url: String,
    },

    #[error("active browser tab changed: expected '{expected_tab}', found '{actual_tab}'")]
    TabMismatch {
        expected_tab: String,
        actual_tab: String,
    },

    #[error("arbitrary JavaScript execution is disabled by VCA browser safety policy: {0}")]
    ArbitraryJsBlocked(String),

    #[error("browser subsystem I/O error in {op}: {detail}")]
    Io { op: &'static str, detail: String },
}
