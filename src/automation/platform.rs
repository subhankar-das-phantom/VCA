use crate::execution::action::KeyChord;
use crate::execution::cancellation::TaskToken;
use std::path::{Path, PathBuf};
use thiserror::Error;

/// Snapshot of an OS top-level window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowInfo {
    pub hwnd: isize,
    pub pid: u32,
    pub process_name: String,
    pub exe_path: Option<PathBuf>,
    pub title: String,
    pub class_name: String,
    pub is_visible: bool,
    pub is_minimized: bool,
    pub is_elevated: bool,
}

/// Criteria used to match an application's main or active window.
#[derive(Debug, Clone, Default)]
pub struct WindowQuery {
    pub app_id: String,
    pub process_names: Vec<String>,
    pub title_contains: Vec<String>,
    pub pid: Option<u32>,
}

impl WindowQuery {
    pub fn matches(&self, win: &WindowInfo) -> bool {
        if !win.is_visible {
            return false;
        }
        if let Some(pid) = self.pid
            && win.pid == pid
        {
            return true;
        }
        let proc_lower = win.process_name.to_ascii_lowercase();
        let proc_matched = self
            .process_names
            .iter()
            .any(|p| p.eq_ignore_ascii_case(&proc_lower));

        let title_lower = win.title.to_ascii_lowercase();
        let title_matched = !win.title.trim().is_empty()
            && self
                .title_contains
                .iter()
                .any(|t| title_lower.contains(&t.to_ascii_lowercase()));

        if !self.process_names.is_empty() {
            proc_matched
        } else {
            title_matched
        }
    }
}

/// Capability flags reported transparently by the active compile-time platform backend.
/// Restricted environments (such as strict Wayland compositors) report `false` for
/// capabilities the compositor does not permit rather than pretending parity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlatformCapabilities {
    pub platform_name: &'static str,
    pub can_launch_apps: bool,
    pub can_enumerate_windows: bool,
    pub can_focus_windows: bool,
    pub can_inject_input: bool,
    pub can_read_accessibility_tree: bool,
    pub can_capture_global_ptt: bool,
    pub notes: &'static str,
}

/// Immediate result returned by `launch_application` without waiting for full app boot.
#[derive(Debug, Clone)]
pub struct LaunchResult {
    pub pid: Option<u32>,
    pub launched_target: PathBuf,
}

/// Errors emitted by platform automation backends.
#[derive(Debug, Error)]
pub enum AutomationError {
    #[error("application '{0}' is not registered or installed on this machine")]
    ApplicationNotFound(String),

    #[error("path does not exist: {0}")]
    PathNotFound(String),

    #[error("no matching visible window found for '{0}'")]
    WindowNotFound(String),

    #[error("failed to acquire verified foreground focus on window '{title}'")]
    FocusVerificationFailed { title: String },

    #[error("timed out after {timeout_ms} ms waiting for '{target}'")]
    WaitTimeout { target: String, timeout_ms: u64 },

    #[error(
        "target window '{title}' is running elevated (Administrator); Win32 UIPI blocks input from a non-elevated process"
    )]
    ElevatedTargetBlocked { title: String },

    #[error("foreground window mismatch: expected '{expected}', found '{actual}'")]
    WrongForegroundWindow { expected: String, actual: String },

    #[error("no enabled editable control found in '{app}'")]
    NoEditableControl { app: String },

    #[error("multiple plausible editable controls found in '{app}': {detail}")]
    AmbiguousTarget { app: String, detail: String },

    #[error("control '{control}' is not ready or not editable: {reason}")]
    ControlNotEditable { control: String, reason: String },

    #[error("UI Automation operation cancelled: {0}")]
    UiaCancelled(String),

    #[error("invalid keyboard chord '{0}'")]
    InvalidChord(String),

    #[error("native platform failure in {op}: {detail}")]
    NativeFailure { op: &'static str, detail: String },
}

/// Bounded snapshot of a UI Automation control discovered for target verification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditableControlInfo {
    pub name: String,
    pub automation_id: String,
    pub control_type: String,
    pub class_name: String,
    pub is_enabled: bool,
    pub is_offscreen: bool,
    pub is_keyboard_focusable: bool,
    pub has_keyboard_focus: bool,
    pub is_read_only: bool,
    pub is_password: bool,
    pub supports_text_or_value: bool,
    pub hwnd: isize,
    pub pid: u32,
    pub runtime_id: Vec<i32>,
}

/// Strict bounds and timeout settings for COM STA UI Automation queries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UiaSearchOptions {
    pub timeout_ms: u64,
    pub max_depth: usize,
    pub max_nodes: usize,
}

impl Default for UiaSearchOptions {
    fn default() -> Self {
        Self {
            timeout_ms: 1500,
            max_depth: 14,
            max_nodes: 400,
        }
    }
}

impl UiaSearchOptions {
    /// Deeper bounded UIA tree budget suited for Electron/Chromium IDEs (VS Code, Antigravity).
    pub fn for_ide() -> Self {
        Self {
            timeout_ms: 1800,
            max_depth: 28,
            max_nodes: 1500,
        }
    }
}

/// Optional UI Automation backend exposed cleanly without putting UIA on the launch fast path.
pub trait UiAutomationBackend: Send + Sync {
    fn discover_editable_controls(
        &self,
        hwnd: isize,
        options: &UiaSearchOptions,
        token: Option<&TaskToken>,
    ) -> Result<Vec<EditableControlInfo>, AutomationError>;

    fn focused_control(
        &self,
        hwnd: isize,
        options: &UiaSearchOptions,
        token: Option<&TaskToken>,
    ) -> Result<Option<EditableControlInfo>, AutomationError>;

    fn focus_control(
        &self,
        control: &EditableControlInfo,
        options: &UiaSearchOptions,
        token: Option<&TaskToken>,
    ) -> Result<EditableControlInfo, AutomationError>;
}

/// Thin platform interface implemented directly by `WindowsPlatform` on Windows
/// (and future `LinuxPlatform` via compile-time `#[cfg(target_os = "linux")]`).
pub trait PlatformAutomation: Send + Sync {
    /// Reports which desktop automation features this platform backend supports.
    fn capabilities(&self) -> PlatformCapabilities;

    /// Returns an optional bounded UI Automation backend (never called on app launch).
    fn uia_backend(&self) -> Option<&dyn UiAutomationBackend> {
        None
    }
    /// Launches an executable with optional arguments and returns immediately.
    fn launch_application(
        &self,
        executable: &Path,
        args: &[String],
    ) -> Result<LaunchResult, AutomationError>;

    /// Opens a directory in the native file manager (e.g. Explorer).
    fn open_folder(&self, path: &Path) -> Result<(), AutomationError>;

    /// Opens a file with its registered default handler or shell association.
    fn open_file(&self, path: &Path) -> Result<(), AutomationError>;

    /// Enumerates visible top-level windows.
    fn enumerate_windows(&self) -> Result<Vec<WindowInfo>, AutomationError>;

    /// Returns the currently focused foreground window if available.
    fn foreground_window(&self) -> Result<Option<WindowInfo>, AutomationError>;

    /// Finds the best matching visible window for `query` (prefers non-minimized/titled windows).
    fn find_window(&self, query: &WindowQuery) -> Result<Option<WindowInfo>, AutomationError> {
        let windows = self.enumerate_windows()?;
        let mut candidates: Vec<WindowInfo> =
            windows.into_iter().filter(|w| query.matches(w)).collect();
        candidates.sort_by_key(|w| (w.title.trim().is_empty(), w.is_minimized));
        Ok(candidates.into_iter().next())
    }

    /// Focuses and activates a target window by handle.
    fn focus_window(&self, hwnd: isize) -> Result<WindowInfo, AutomationError>;

    /// Requests a graceful window close (`WM_CLOSE` on Windows).
    fn close_window(&self, hwnd: isize) -> Result<(), AutomationError>;

    /// Inserts literal Unicode text into the active input, optionally verifying target process/window first.
    fn type_text(
        &self,
        text: &str,
        expected_target: Option<&WindowQuery>,
    ) -> Result<(), AutomationError>;

    /// Dispatches a keyboard chord (e.g. `Ctrl+L`, `Enter`), optionally verifying target first.
    fn press_key(
        &self,
        chord: &KeyChord,
        expected_target: Option<&WindowQuery>,
    ) -> Result<(), AutomationError>;
}
