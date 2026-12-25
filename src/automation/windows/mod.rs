pub mod capture;
pub mod discovery;
pub mod hotkey;
pub mod input;
pub mod launcher;
pub mod ocr;
pub mod uia;
pub mod window;

use crate::automation::platform::{
    AutomationError, LaunchResult, MonitorInfo, PlatformAutomation, PlatformCapabilities,
    UiAutomationBackend, WindowInfo, WindowPlacementSnapshot, WindowQuery,
};
use crate::execution::action::{KeyChord, WindowLayoutOp};
use crate::execution::cancellation::TaskToken;
use crate::perception::{CapturedFrame, OcrError, OcrLimits, ScreenOcrBackend, ScreenRect};
use std::path::Path;
use std::sync::OnceLock;

/// Native Windows automation implementation calling Win32 & COM APIs directly.
#[derive(Debug, Default)]
pub struct WindowsPlatform {
    uia_worker: OnceLock<Option<uia::WindowsUiaWorker>>,
    ocr_worker: OnceLock<Option<ocr::WindowsOcrWorker>>,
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

    fn ocr_backend(&self) -> Option<&dyn ScreenOcrBackend> {
        self.ocr_worker
            .get_or_init(|| match ocr::WindowsOcrWorker::new() {
                Ok(w) => Some(w),
                Err(err) => {
                    tracing::warn!(error = %err, "failed to start Windows local OCR worker");
                    None
                }
            })
            .as_ref()
            .map(|w| w as &dyn ScreenOcrBackend)
    }

    fn capture_window_for_ocr(
        &self,
        win: &WindowInfo,
        region: Option<ScreenRect>,
        limits: &OcrLimits,
        token: Option<&TaskToken>,
    ) -> Result<CapturedFrame, OcrError> {
        capture::capture_window_frame(win, region, limits, token)
    }

    fn window_bounds(&self, hwnd: isize) -> Result<Option<ScreenRect>, AutomationError> {
        use windows::Win32::Foundation::{HWND, RECT};
        use windows::Win32::UI::WindowsAndMessaging::{GetWindowRect, IsWindow, IsWindowVisible};
        let raw = HWND(hwnd as *mut core::ffi::c_void);
        if hwnd == 0
            || !unsafe { IsWindow(Some(raw)) }.as_bool()
            || !unsafe { IsWindowVisible(raw) }.as_bool()
        {
            return Ok(None);
        }
        let mut rect = RECT::default();
        if unsafe { GetWindowRect(raw, &mut rect) }.is_err() {
            return Ok(None);
        }
        let r = ScreenRect::from_ltrb(rect.left, rect.top, rect.right, rect.bottom);
        Ok((!r.is_empty()).then_some(r))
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

    fn click_screen_point(
        &self,
        x: i32,
        y: i32,
        expected_hwnd: Option<isize>,
    ) -> Result<(), AutomationError> {
        input::click_screen_point(x, y, expected_hwnd)
    }

    fn set_window_layout(
        &self,
        hwnd: isize,
        layout: WindowLayoutOp,
    ) -> Result<WindowInfo, AutomationError> {
        window::set_window_layout(hwnd, layout)
    }

    fn enumerate_monitors(&self) -> Result<Vec<MonitorInfo>, AutomationError> {
        window::enumerate_monitors()
    }

    fn window_placement(
        &self,
        hwnd: isize,
    ) -> Result<Option<WindowPlacementSnapshot>, AutomationError> {
        window::window_placement(hwnd)
    }

    fn restore_window_placement(
        &self,
        snap: &WindowPlacementSnapshot,
    ) -> Result<WindowInfo, AutomationError> {
        window::restore_window_placement(snap)
    }

    fn move_window_to_monitor(
        &self,
        hwnd: isize,
        direction: i8,
    ) -> Result<WindowInfo, AutomationError> {
        window::move_window_to_monitor(hwnd, direction)
    }

    fn minimize_all_windows(&self) -> Result<usize, AutomationError> {
        window::minimize_all_windows()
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
