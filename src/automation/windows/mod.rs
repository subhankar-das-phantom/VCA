pub mod discovery;
pub mod hotkey;
pub mod input;
pub mod launcher;
pub mod uia;
pub mod window;

use crate::automation::platform::{
    AutomationError, LaunchResult, PlatformAutomation, PlatformCapabilities, UiAutomationBackend,
    WindowInfo, WindowQuery,
};
use crate::execution::action::{KeyChord, WindowLayoutOp};
use std::path::Path;
use std::sync::OnceLock;

/// Native Windows automation implementation calling Win32 & COM APIs directly.
#[derive(Debug, Default)]
pub struct WindowsPlatform {
    uia_worker: OnceLock<Option<uia::WindowsUiaWorker>>,
}

impl WindowsPlatform {
    pub fn new() -> Self {
        Self::default()
    }
}

impl PlatformAutomation for WindowsPlatform {
    fn capabilities(&self) -> PlatformCapabilities {
        PlatformCapabilities {
            platform_name: "windows-win32",
            can_launch_apps: true,
            can_enumerate_windows: true,
            can_focus_windows: true,
            can_inject_input: true,
            can_read_accessibility_tree: true,
            can_capture_global_ptt: true,
            notes: "Win32 native backend + isolated COM STA UIA worker; UIPI prevents SendInput into elevated Admin windows unless VCA is elevated.",
        }
    }

    fn uia_backend(&self) -> Option<&dyn UiAutomationBackend> {
        self.uia_worker
            .get_or_init(|| match uia::WindowsUiaWorker::new() {
                Ok(w) => Some(w),
                Err(err) => {
                    tracing::warn!(error = %err, "failed to start Windows COM STA UIA worker");
                    None
                }
            })
            .as_ref()
            .map(|w| w as &dyn UiAutomationBackend)
    }
    fn launch_application(
        &self,
        executable: &Path,
        args: &[String],
    ) -> Result<LaunchResult, AutomationError> {
        launcher::launch_application(executable, args)
    }

    fn open_folder(&self, path: &Path) -> Result<(), AutomationError> {
        launcher::open_folder(path)
    }

    fn open_file(&self, path: &Path) -> Result<(), AutomationError> {
        launcher::open_file(path)
    }

    fn enumerate_windows(&self) -> Result<Vec<WindowInfo>, AutomationError> {
        window::enumerate_windows()
    }

    fn foreground_window(&self) -> Result<Option<WindowInfo>, AutomationError> {
        window::foreground_window()
    }

    fn focus_window(&self, hwnd: isize) -> Result<WindowInfo, AutomationError> {
        window::focus_window(hwnd)
    }

    fn close_window(&self, hwnd: isize) -> Result<(), AutomationError> {
        window::close_window(hwnd)
    }

    fn type_text(
        &self,
        text: &str,
        expected_target: Option<&WindowQuery>,
    ) -> Result<(), AutomationError> {
        input::type_text(text, expected_target)
    }

    fn press_key(
        &self,
        chord: &KeyChord,
        expected_target: Option<&WindowQuery>,
    ) -> Result<(), AutomationError> {
        input::press_key(chord, expected_target)
    }

    fn set_window_layout(
        &self,
        hwnd: isize,
        layout: WindowLayoutOp,
    ) -> Result<WindowInfo, AutomationError> {
        window::set_window_layout(hwnd, layout)
    }

    fn read_clipboard_text(&self, max_chars: usize) -> Result<Option<String>, AutomationError> {
        input::read_clipboard_text(max_chars)
    }

    fn write_clipboard_text(&self, text: &str) -> Result<(), AutomationError> {
        input::write_clipboard_text(text)
    }
}

/// Encodes a Rust string slice into a null-terminated UTF-16 buffer for Win32 FFI.
pub(crate) fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Decodes a null-terminated UTF-16 slice (or buffer) into a `String`.
pub(crate) fn from_wide_slice(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}
