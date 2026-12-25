use crate::execution::action::{
    ExpandDesiredState, KeyChord, ScrollDirection, ToggleDesiredState, WindowLayoutOp,
};
use crate::execution::cancellation::TaskToken;
use crate::perception::{CapturedFrame, OcrError, OcrLimits, ScreenOcrBackend, ScreenRect};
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

/// Snapshot of an attached display monitor's usable work area (`rcWork`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonitorInfo {
    pub index: usize,
    pub is_primary: bool,
    pub work_left: i32,
    pub work_top: i32,
    pub work_right: i32,
    pub work_bottom: i32,
}

/// Snapshot of a window's placement state for reversible window actions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowPlacementSnapshot {
    pub hwnd: isize,
    pub is_minimized: bool,
    pub is_maximized: bool,
    pub rect: Option<(i32, i32, i32, i32)>,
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
    /// Returns `true` when `win` matches `self.process_names` (or is a Windows 10/11
    /// `ApplicationFrameHost.exe` UWP container whose title matches `self.title_contains`).
    pub fn matches_process_or_uwp_frame(&self, win: &WindowInfo) -> bool {
        if !self.process_names.is_empty() {
            if !win.process_name.trim().is_empty()
                && self
                    .process_names
                    .iter()
                    .any(|p| p.eq_ignore_ascii_case(&win.process_name))
            {
                return true;
            }
            if win
                .process_name
                .eq_ignore_ascii_case("ApplicationFrameHost.exe")
                && !self.title_contains.is_empty()
                && !win.title.trim().is_empty()
            {
                let title_lower = win.title.to_ascii_lowercase();
                return self
                    .title_contains
                    .iter()
                    .any(|t| title_lower.contains(&t.to_ascii_lowercase()));
            }
            return false;
        }
        let title_lower = win.title.to_ascii_lowercase();
        !win.title.trim().is_empty()
            && self
                .title_contains
                .iter()
                .any(|t| title_lower.contains(&t.to_ascii_lowercase()))
    }

    pub fn matches(&self, win: &WindowInfo) -> bool {
        if !win.is_visible {
            return false;
        }
        if let Some(pid) = self.pid
            && win.pid == pid
        {
            return true;
        }
        self.matches_process_or_uwp_frame(win)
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

/// UIA pattern support bitmap discovered on a native Windows control.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct UiaPatternSupport {
    pub invoke: bool,
    pub value: bool,
    pub text: bool,
    pub selection_item: bool,
    pub selection: bool,
    pub toggle: bool,
    pub expand_collapse: bool,
    pub scroll: bool,
    pub keyboard_focus: bool,
}

/// Expanded UIA control metadata spanning buttons, edits, checkboxes, radios, combos,
/// menus, links, tabs, scroll containers, and dialog children.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InteractiveControlInfo {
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
    pub is_dialog_child: bool,
    pub dialog_title: Option<String>,
    pub patterns: UiaPatternSupport,
    pub selection_state: Option<bool>,
    pub toggle_state: Option<bool>,
    pub expand_state: Option<bool>,
    pub bounding_rect: Option<ScreenRect>,
    pub hwnd: isize,
    pub pid: u32,
    pub runtime_id: Vec<i32>,
}

impl InteractiveControlInfo {
    pub fn from_editable(ctrl: &EditableControlInfo) -> Self {
        Self {
            name: ctrl.name.clone(),
            automation_id: ctrl.automation_id.clone(),
            control_type: ctrl.control_type.clone(),
            class_name: ctrl.class_name.clone(),
            is_enabled: ctrl.is_enabled,
            is_offscreen: ctrl.is_offscreen,
            is_keyboard_focusable: ctrl.is_keyboard_focusable,
            has_keyboard_focus: ctrl.has_keyboard_focus,
            is_read_only: ctrl.is_read_only,
            is_password: ctrl.is_password,
            supports_text_or_value: ctrl.supports_text_or_value,
            is_dialog_child: false,
            dialog_title: None,
            patterns: UiaPatternSupport {
                value: ctrl.supports_text_or_value,
                text: ctrl.supports_text_or_value,
                keyboard_focus: ctrl.is_keyboard_focusable,
                ..UiaPatternSupport::default()
            },
            selection_state: None,
            toggle_state: None,
            expand_state: None,
            bounding_rect: None,
            hwnd: ctrl.hwnd,
            pid: ctrl.pid,
            runtime_id: ctrl.runtime_id.clone(),
        }
    }
}

/// Pattern-level native interaction request executed inside the isolated COM STA UIA worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiaPatternAction {
    Invoke,
    Focus,
    SetValue(String),
    SelectItem {
        option: Option<String>,
    },
    Toggle(ToggleDesiredState),
    ExpandCollapse(ExpandDesiredState),
    Scroll {
        direction: ScrollDirection,
        amount: i32,
    },
}

/// Structured result returned after revalidation and pattern execution on `vca-uia-sta`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiaPatternOutcome {
    pub updated_control: InteractiveControlInfo,
    pub detail: String,
    pub verified: bool,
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

    /// Discovers general interactive UIA controls (buttons, edits, checkboxes, radios, combos,
    /// list/menu items, links, tabs, groups, scroll containers) bounded by `options` and `token`.
    fn discover_interactive_controls(
        &self,
        hwnd: isize,
        options: &UiaSearchOptions,
        token: Option<&TaskToken>,
    ) -> Result<Vec<InteractiveControlInfo>, AutomationError> {
        Ok(self
            .discover_editable_controls(hwnd, options, token)?
            .iter()
            .map(InteractiveControlInfo::from_editable)
            .collect())
    }

    /// Revalidates that `control` still exists under `control.hwnd` and refreshes its live metadata.
    fn revalidate_interactive_control(
        &self,
        control: &InteractiveControlInfo,
        options: &UiaSearchOptions,
        token: Option<&TaskToken>,
    ) -> Result<InteractiveControlInfo, AutomationError> {
        let _ = (options, token);
        Err(AutomationError::NativeFailure {
            op: "revalidate_interactive_control",
            detail: format!(
                "UIA backend does not implement interactive revalidation for '{}'",
                control.name
            ),
        })
    }

    /// Executes a pattern-aware UIA operation on a revalidated native control inside the COM STA worker.
    fn execute_pattern_action(
        &self,
        control: &InteractiveControlInfo,
        action: &UiaPatternAction,
        options: &UiaSearchOptions,
        token: Option<&TaskToken>,
    ) -> Result<UiaPatternOutcome, AutomationError> {
        let _ = (action, options, token);
        Err(AutomationError::NativeFailure {
            op: "execute_pattern_action",
            detail: format!(
                "UIA backend does not implement pattern execution for '{}'",
                control.name
            ),
        })
    }

    /// Extracts visible non-sensitive text snippets from a native window's UIA tree,
    /// skipping offscreen controls and redacting password fields.
    fn inspect_window_text(
        &self,
        hwnd: isize,
        max_chars: usize,
        options: &UiaSearchOptions,
        token: Option<&TaskToken>,
    ) -> Result<Vec<String>, AutomationError> {
        let _ = (hwnd, max_chars, options, token);
        Ok(Vec::new())
    }

    /// Extracts currently selected text inside a visible non-password UIA text control.
    fn inspect_selected_text(
        &self,
        hwnd: isize,
        max_chars: usize,
        options: &UiaSearchOptions,
        token: Option<&TaskToken>,
    ) -> Result<Option<String>, AutomationError> {
        let _ = (hwnd, max_chars, options, token);
        Ok(None)
    }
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

    /// Returns an optional strictly local OCR engine (lazy-initialized on demand).
    fn ocr_backend(&self) -> Option<&dyn ScreenOcrBackend> {
        None
    }

    /// Explicitly captures a single non-elevated visible window (or bounded sub-region) for local OCR.
    fn capture_window_for_ocr(
        &self,
        _win: &WindowInfo,
        _region: Option<ScreenRect>,
        _limits: &OcrLimits,
        _token: Option<&TaskToken>,
    ) -> Result<CapturedFrame, OcrError> {
        Err(OcrError::InitFailed(
            "window screenshot capture not supported on this backend".to_string(),
        ))
    }

    /// Queries the live screen bounding rectangle of `hwnd` if visible.
    fn window_bounds(&self, _hwnd: isize) -> Result<Option<ScreenRect>, AutomationError> {
        Ok(None)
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

    /// Applies a native window layout state (maximize, minimize, restore, snap left/right).
    fn set_window_layout(
        &self,
        hwnd: isize,
        layout: WindowLayoutOp,
    ) -> Result<WindowInfo, AutomationError> {
        let _ = (hwnd, layout);
        Err(AutomationError::NativeFailure {
            op: "set_window_layout",
            detail: "window layout control not supported on this backend".to_string(),
        })
    }

    /// Enumerates attached display monitors ordered left-to-right by work area origin.
    fn enumerate_monitors(&self) -> Result<Vec<MonitorInfo>, AutomationError> {
        Ok(Vec::new())
    }

    /// Captures a window's current placement snapshot (min/max flags and bounds).
    fn window_placement(
        &self,
        _hwnd: isize,
    ) -> Result<Option<WindowPlacementSnapshot>, AutomationError> {
        Ok(None)
    }

    /// Restores a previously captured window placement snapshot.
    fn restore_window_placement(
        &self,
        _snap: &WindowPlacementSnapshot,
    ) -> Result<WindowInfo, AutomationError> {
        Err(AutomationError::NativeFailure {
            op: "restore_window_placement",
            detail: "window placement restore not supported on this backend".to_string(),
        })
    }

    /// Moves a window to another monitor (`0` = next, `-1` = left, `+1` = right).
    fn move_window_to_monitor(
        &self,
        _hwnd: isize,
        _direction: i8,
    ) -> Result<WindowInfo, AutomationError> {
        Err(AutomationError::NativeFailure {
            op: "move_window_to_monitor",
            detail: "cross-monitor window move not supported on this backend".to_string(),
        })
    }

    /// Minimizes visible non-elevated user top-level windows without closing any app.
    fn minimize_all_windows(&self) -> Result<usize, AutomationError> {
        Err(AutomationError::NativeFailure {
            op: "minimize_all_windows",
            detail: "minimize all windows not supported on this backend".to_string(),
        })
    }

    /// Reads plain Unicode text from the OS clipboard without modifying clipboard contents.
    fn read_clipboard_text(&self, max_chars: usize) -> Result<Option<String>, AutomationError> {
        let _ = max_chars;
        Ok(None)
    }

    /// Writes plain Unicode text onto the OS clipboard (`CF_UNICODETEXT`).
    fn write_clipboard_text(&self, text: &str) -> Result<(), AutomationError> {
        let _ = text;
        Ok(())
    }

    /// Clicks a verified physical screen coordinate `(x, y)` inside an active non-elevated window
    /// after validating foreground identity and containment (fallback only when UIA/CDP cannot act).
    fn click_screen_point(
        &self,
        x: i32,
        y: i32,
        expected_hwnd: Option<isize>,
    ) -> Result<(), AutomationError> {
        let _ = (x, y, expected_hwnd);
        Err(AutomationError::NativeFailure {
            op: "click_screen_point",
            detail: "screen coordinate mouse click not supported on this backend".to_string(),
        })
    }
}
