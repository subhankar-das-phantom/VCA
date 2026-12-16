use crate::automation::platform::{AutomationError, WindowInfo, WindowQuery};
use crate::automation::windows::from_wide_slice;
use crate::execution::action::WindowLayoutOp;
use std::path::PathBuf;
use windows::Win32::Foundation::{
    CloseHandle, HANDLE, HWND, LPARAM, SetLastError, WIN32_ERROR, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
};
use windows::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
use windows::Win32::System::Threading::{
    AttachThreadInput, GetCurrentProcess, GetCurrentThreadId, OpenProcess, OpenProcessToken,
    PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
use windows::Win32::UI::WindowsAndMessaging::{
    ASFW_ANY, AllowSetForegroundWindow, BringWindowToTop, EnumWindows, GetClassNameW,
    GetForegroundWindow, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, IsIconic,
    IsWindow, IsWindowVisible, PostMessageW, SW_MAXIMIZE, SW_MINIMIZE, SW_RESTORE, SW_SHOW,
    SWP_NOACTIVATE, SWP_NOZORDER, SetForegroundWindow, SetWindowPos, ShowWindow, WM_CLOSE,
};
use windows::core::{BOOL, PWSTR};

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0.0.is_null() {
            let _ = unsafe { CloseHandle(self.0) };
        }
    }
}

/// RAII guard guaranteeing `AttachThreadInput` detachment on scope exit or early return.
struct ThreadInputAttachment {
    attach_thread: u32,
    attach_to_thread: u32,
    attached: bool,
}

impl ThreadInputAttachment {
    fn attach(attach_thread: u32, attach_to_thread: u32) -> Self {
        let attached = attach_thread != 0
            && attach_to_thread != 0
            && attach_thread != attach_to_thread
            && unsafe { AttachThreadInput(attach_thread, attach_to_thread, true) }.as_bool();
        Self {
            attach_thread,
            attach_to_thread,
            attached,
        }
    }
}

impl Drop for ThreadInputAttachment {
    fn drop(&mut self) {
        if self.attached {
            let _ = unsafe { AttachThreadInput(self.attach_thread, self.attach_to_thread, false) };
            self.attached = false;
        }
    }
}

/// Enumerates visible top-level Win32 windows with process metadata and elevation status.
pub fn enumerate_windows() -> Result<Vec<WindowInfo>, AutomationError> {
    let mut hwnds: Vec<isize> = Vec::with_capacity(64);
    let ptr = (&raw mut hwnds) as isize;

    // Clear any stale Win32 LastError (e.g. WAIT_TIMEOUT from ShellExecuteExW) before EnumWindows.
    unsafe { SetLastError(WIN32_ERROR(0)) };
    if let Err(err) = unsafe { EnumWindows(Some(enum_window_proc), LPARAM(ptr)) } {
        // Win32 EnumWindows returns FALSE with ERROR_SUCCESS (0) on empty desktops, or
        // ERROR_TIMEOUT (0x80070102) if a window stalls during enumeration.
        let code = err.code().0 as u32;
        if code != 0 && (hwnds.is_empty() || code != 0x8007_0102) {
            return Err(AutomationError::NativeFailure {
                op: "EnumWindows",
                detail: err.to_string(),
            });
        }
    }

    let mut windows = Vec::with_capacity(hwnds.len());
    for raw in hwnds {
        let hwnd = HWND(raw as *mut core::ffi::c_void);
        if let Some(info) = inspect_hwnd(hwnd) {
            windows.push(info);
        }
    }
    Ok(windows)
}

unsafe extern "system" fn enum_window_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    if !unsafe { IsWindowVisible(hwnd) }.as_bool() {
        return BOOL(1);
    }

    let list = unsafe { &mut *(lparam.0 as *mut Vec<isize>) };
    list.push(hwnd.0 as isize);
    BOOL(1)
}

/// Returns information for the current Win32 foreground window.
pub fn foreground_window() -> Result<Option<WindowInfo>, AutomationError> {
    let hwnd = unsafe { GetForegroundWindow() };
    if hwnd.0.is_null() {
        return Ok(None);
    }
    Ok(inspect_hwnd(hwnd))
}

/// Reliably focuses a Win32 window, handling minimized state, UIPI, disabled state,
/// thread input attachment cleanup, and strict foreground verification.
pub fn focus_window(hwnd_raw: isize) -> Result<WindowInfo, AutomationError> {
    let hwnd = HWND(hwnd_raw as *mut core::ffi::c_void);
    if !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
        return Err(AutomationError::WindowNotFound(format!(
            "HWND {hwnd_raw} is no longer valid"
        )));
    }

    let initial_info = inspect_hwnd(hwnd).ok_or_else(|| {
        AutomationError::WindowNotFound(format!("failed to inspect target HWND {hwnd_raw}"))
    })?;

    verify_window_not_elevated(&initial_info)?;

    if !initial_info.is_visible {
        return Err(AutomationError::FocusVerificationFailed {
            title: format!("{} (window is not visible)", window_label(&initial_info)),
        });
    }

    let is_iconic = unsafe { IsIconic(hwnd) }.as_bool();
    let _ = unsafe { ShowWindow(hwnd, if is_iconic { SW_RESTORE } else { SW_SHOW }) };

    verify_hwnd_ready_for_focus(hwnd, &initial_info)?;

    let _ = unsafe { AllowSetForegroundWindow(ASFW_ANY) };
    let fg = unsafe { GetForegroundWindow() };
    let fg_tid = if !fg.0.is_null() {
        unsafe { GetWindowThreadProcessId(fg, None) }
    } else {
        0
    };
    let cur_tid = unsafe { GetCurrentThreadId() };
    {
        let _fg_attach = ThreadInputAttachment::attach(cur_tid, fg_tid);
        let _ = unsafe { BringWindowToTop(hwnd) };
        let _ = unsafe { SetForegroundWindow(hwnd) };
    }

    let target_info = inspect_hwnd(hwnd).ok_or_else(|| {
        AutomationError::WindowNotFound(format!("failed to inspect target HWND {hwnd_raw}"))
    })?;

    verify_window_not_elevated(&target_info)?;
    verify_hwnd_ready_for_focus(hwnd, &target_info)?;

    // Never assume SetForegroundWindow / AttachThreadInput succeeded: inspect actual foreground window.
    let actual_fg = unsafe { GetForegroundWindow() };
    if actual_fg.0.is_null() {
        return Err(AutomationError::FocusVerificationFailed {
            title: format!(
                "{} (no foreground window after SetForegroundWindow)",
                window_label(&target_info)
            ),
        });
    }

    if actual_fg == hwnd {
        return Ok(target_info);
    }

    let actual_fg_info =
        inspect_hwnd(actual_fg).ok_or_else(|| AutomationError::FocusVerificationFailed {
            title: format!(
                "{} (failed to inspect foreground HWND {})",
                window_label(&target_info),
                actual_fg.0 as isize
            ),
        })?;

    verify_window_not_elevated(&actual_fg_info)?;

    if actual_fg_info.pid == 0 || actual_fg_info.pid != target_info.pid {
        return Err(AutomationError::WrongForegroundWindow {
            expected: format!("{} (pid {})", window_label(&target_info), target_info.pid),
            actual: format!(
                "{} (pid {})",
                window_label(&actual_fg_info),
                actual_fg_info.pid
            ),
        });
    }

    if !target_info.process_name.trim().is_empty()
        && !actual_fg_info.process_name.trim().is_empty()
        && !actual_fg_info
            .process_name
            .eq_ignore_ascii_case(&target_info.process_name)
    {
        return Err(AutomationError::WrongForegroundWindow {
            expected: format!(
                "{} ({})",
                window_label(&target_info),
                target_info.process_name
            ),
            actual: format!(
                "{} ({})",
                window_label(&actual_fg_info),
                actual_fg_info.process_name
            ),
        });
    }

    verify_hwnd_ready_for_focus(actual_fg, &actual_fg_info)?;

    Ok(actual_fg_info)
}

/// Sends a graceful `WM_CLOSE` message to the specified window.
pub fn close_window(hwnd_raw: isize) -> Result<(), AutomationError> {
    let hwnd = HWND(hwnd_raw as *mut core::ffi::c_void);
    if !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
        return Err(AutomationError::WindowNotFound(format!(
            "HWND {hwnd_raw} is no longer valid"
        )));
    }

    unsafe { PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)) }.map_err(|err| {
        AutomationError::NativeFailure {
            op: "PostMessageW(WM_CLOSE)",
            detail: err.to_string(),
        }
    })
}

/// Computes target `(x, y, width, height)` inside a monitor's `rcWork` rectangle for tiling ops.
pub(crate) fn compute_snap_bounds(
    work_left: i32,
    work_top: i32,
    work_right: i32,
    work_bottom: i32,
    layout: WindowLayoutOp,
) -> Option<(i32, i32, i32, i32)> {
    let total_w = work_right.saturating_sub(work_left).max(200);
    let total_h = work_bottom.saturating_sub(work_top).max(150);
    let half_w = total_w / 2;
    match layout {
        WindowLayoutOp::SnapLeft => Some((work_left, work_top, half_w, total_h)),
        WindowLayoutOp::SnapRight => Some((
            work_left + half_w,
            work_top,
            total_w.saturating_sub(half_w),
            total_h,
        )),
        WindowLayoutOp::Maximize | WindowLayoutOp::Minimize | WindowLayoutOp::Restore => None,
    }
}

/// Applies maximize/minimize/restore/snap-half placement on a validated non-elevated Win32 window.
pub fn set_window_layout(
    hwnd_raw: isize,
    layout: WindowLayoutOp,
) -> Result<WindowInfo, AutomationError> {
    let hwnd = HWND(hwnd_raw as *mut core::ffi::c_void);
    if !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
        return Err(AutomationError::WindowNotFound(format!(
            "HWND {hwnd_raw} is no longer valid"
        )));
    }

    let initial_info = inspect_hwnd(hwnd).ok_or_else(|| {
        AutomationError::WindowNotFound(format!("failed to inspect target HWND {hwnd_raw}"))
    })?;
    verify_window_not_elevated(&initial_info)?;

    if !initial_info.is_visible {
        return Err(AutomationError::WindowNotFound(format!(
            "{} is hidden and cannot be repositioned",
            window_label(&initial_info)
        )));
    }

    match layout {
        WindowLayoutOp::Maximize => {
            let _ = unsafe { ShowWindow(hwnd, SW_MAXIMIZE) };
        }
        WindowLayoutOp::Minimize => {
            let _ = unsafe { ShowWindow(hwnd, SW_MINIMIZE) };
        }
        WindowLayoutOp::Restore => {
            let _ = unsafe { ShowWindow(hwnd, SW_RESTORE) };
        }
        WindowLayoutOp::SnapLeft | WindowLayoutOp::SnapRight => {
            let _ = unsafe { ShowWindow(hwnd, SW_RESTORE) };
            let hmon = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
            let mut mi = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if !unsafe { GetMonitorInfoW(hmon, &mut mi) }.as_bool() {
                return Err(AutomationError::NativeFailure {
                    op: "GetMonitorInfoW",
                    detail: format!("failed to query monitor work area for HWND {hwnd_raw}"),
                });
            }
            if let Some((x, y, w, h)) = compute_snap_bounds(
                mi.rcWork.left,
                mi.rcWork.top,
                mi.rcWork.right,
                mi.rcWork.bottom,
                layout,
            ) {
                unsafe { SetWindowPos(hwnd, None, x, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE) }
                    .map_err(|err| AutomationError::NativeFailure {
                        op: "SetWindowPos(Snap)",
                        detail: err.to_string(),
                    })?;
            }
        }
    }

    inspect_hwnd(hwnd).ok_or_else(|| {
        AutomationError::WindowNotFound(format!("target HWND {hwnd_raw} closed during resize"))
    })
}

/// Checks whether the current VCA process itself is running elevated.
pub fn is_current_process_elevated() -> bool {
    is_process_handle_elevated(unsafe { GetCurrentProcess() })
}

/// Refuses elevated target windows when VCA is non-elevated (Win32 UIPI blocks input/focus).
pub fn verify_window_not_elevated(win: &WindowInfo) -> Result<(), AutomationError> {
    check_elevation_compatible(win, is_current_process_elevated())
}

/// Verifies process name, optional PID, optional `exe_path` consistency, and title fallback.
pub fn verify_process_identity(
    win: &WindowInfo,
    query: &WindowQuery,
) -> Result<(), AutomationError> {
    if win.pid == 0 {
        return Err(AutomationError::WrongForegroundWindow {
            expected: format_expected_query(query),
            actual: format!("{} (pid 0)", window_label(win)),
        });
    }

    if let Some(ref exe_path) = win.exe_path {
        let exe_name = exe_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        if exe_name.is_empty()
            || (!win.process_name.trim().is_empty()
                && !exe_name.eq_ignore_ascii_case(&win.process_name))
        {
            return Err(AutomationError::WrongForegroundWindow {
                expected: format_expected_query(query),
                actual: format!(
                    "{} (exe '{}' != process '{}')",
                    window_label(win),
                    exe_path.display(),
                    win.process_name
                ),
            });
        }
    }

    if !query.process_names.is_empty() {
        let proc_matched = !win.process_name.trim().is_empty()
            && query
                .process_names
                .iter()
                .any(|p| p.eq_ignore_ascii_case(&win.process_name));
        if !proc_matched {
            return Err(AutomationError::WrongForegroundWindow {
                expected: format_expected_query(query),
                actual: format_actual_window(win),
            });
        }
    } else if query.pid.is_none() && !query.title_contains.is_empty() {
        let title_lower = win.title.to_ascii_lowercase();
        let title_matched = !win.title.trim().is_empty()
            && query
                .title_contains
                .iter()
                .any(|t| title_lower.contains(&t.to_ascii_lowercase()));
        if !title_matched {
            return Err(AutomationError::WrongForegroundWindow {
                expected: format_expected_query(query),
                actual: format_actual_window(win),
            });
        }
    } else if query.pid.is_none() {
        return Err(AutomationError::WrongForegroundWindow {
            expected: format_expected_query(query),
            actual: format_actual_window(win),
        });
    }

    if let Some(expected_pid) = query.pid
        && win.pid != expected_pid
    {
        return Err(AutomationError::WrongForegroundWindow {
            expected: format!("{} (pid {})", format_expected_query(query), expected_pid),
            actual: format!("{} (pid {})", format_actual_window(win), win.pid),
        });
    }

    Ok(())
}

/// Verifies window visibility, non-elevated integrity (UIPI), process name, optional PID,
/// and optional `exe_path` consistency against `query`.
pub fn verify_window_identity(
    win: &WindowInfo,
    query: &WindowQuery,
) -> Result<(), AutomationError> {
    if !win.is_visible {
        return Err(AutomationError::WindowNotFound(format!(
            "window '{}' (hwnd {}) is not visible",
            window_label(win),
            win.hwnd
        )));
    }

    verify_window_not_elevated(win)?;
    verify_process_identity(win, query)?;
    Ok(())
}

fn check_elevation_compatible(
    win: &WindowInfo,
    self_elevated: bool,
) -> Result<(), AutomationError> {
    if win.is_elevated && !self_elevated {
        return Err(AutomationError::ElevatedTargetBlocked {
            title: window_label(win),
        });
    }
    Ok(())
}

fn verify_hwnd_ready_for_focus(hwnd: HWND, info: &WindowInfo) -> Result<(), AutomationError> {
    if !unsafe { IsWindowVisible(hwnd) }.as_bool() {
        return Err(AutomationError::FocusVerificationFailed {
            title: format!("{} (window is not visible)", window_label(info)),
        });
    }
    if unsafe { IsIconic(hwnd) }.as_bool() {
        return Err(AutomationError::FocusVerificationFailed {
            title: format!(
                "{} (window remained minimized after restore)",
                window_label(info)
            ),
        });
    }
    if !unsafe { IsWindowEnabled(hwnd) }.as_bool() {
        return Err(AutomationError::FocusVerificationFailed {
            title: format!(
                "{} (window is disabled or blocked by a modal dialog)",
                window_label(info)
            ),
        });
    }
    Ok(())
}

fn window_label(win: &WindowInfo) -> String {
    if !win.title.trim().is_empty() {
        win.title.clone()
    } else if !win.process_name.trim().is_empty() {
        win.process_name.clone()
    } else {
        format!("HWND {}", win.hwnd)
    }
}

fn format_expected_query(query: &WindowQuery) -> String {
    if !query.app_id.trim().is_empty() {
        query.app_id.clone()
    } else if !query.process_names.is_empty() {
        query.process_names.join(", ")
    } else if !query.title_contains.is_empty() {
        query.title_contains.join(", ")
    } else if let Some(pid) = query.pid {
        format!("pid {pid}")
    } else {
        "<unspecified target>".to_string()
    }
}

fn format_actual_window(win: &WindowInfo) -> String {
    if win.process_name.trim().is_empty() {
        window_label(win)
    } else if win.title.trim().is_empty() {
        win.process_name.clone()
    } else {
        format!("{} ({})", win.process_name, win.title)
    }
}

fn inspect_hwnd(hwnd: HWND) -> Option<WindowInfo> {
    let mut pid: u32 = 0;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    if pid == 0 {
        return None;
    }

    let title = read_window_title(hwnd);
    let class_name = read_window_class(hwnd);
    let is_visible = unsafe { IsWindowVisible(hwnd) }.as_bool();
    let is_minimized = unsafe { IsIconic(hwnd) }.as_bool();
    let (exe_path, process_name, is_elevated) = query_process_details(pid);

    Some(WindowInfo {
        hwnd: hwnd.0 as isize,
        pid,
        process_name,
        exe_path,
        title,
        class_name,
        is_visible,
        is_minimized,
        is_elevated,
    })
}

fn read_window_title(hwnd: HWND) -> String {
    let len = unsafe { GetWindowTextLengthW(hwnd) };
    if len <= 0 {
        return String::new();
    }
    let mut buf = vec![0u16; (len as usize) + 2];
    let copied = unsafe { GetWindowTextW(hwnd, &mut buf) };
    if copied <= 0 {
        return String::new();
    }
    from_wide_slice(&buf[..copied as usize])
}

fn read_window_class(hwnd: HWND) -> String {
    let mut buf = vec![0u16; 256];
    let copied = unsafe { GetClassNameW(hwnd, &mut buf) };
    if copied <= 0 {
        return String::new();
    }
    from_wide_slice(&buf[..copied as usize])
}

fn query_process_details(pid: u32) -> (Option<PathBuf>, String, bool) {
    let Ok(raw_handle) = (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) })
    else {
        return (None, String::new(), false);
    };
    let handle = OwnedHandle(raw_handle);

    let mut buf = vec![0u16; 1024];
    let mut size = buf.len() as u32;
    let exe_path = if unsafe {
        QueryFullProcessImageNameW(
            handle.0,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut size,
        )
    }
    .is_ok()
    {
        Some(PathBuf::from(from_wide_slice(&buf[..size as usize])))
    } else {
        None
    };

    let process_name = exe_path
        .as_ref()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .unwrap_or_default()
        .to_string();

    let elevated = is_process_handle_elevated(handle.0);
    (exe_path, process_name, elevated)
}

fn is_process_handle_elevated(process_handle: HANDLE) -> bool {
    let mut token = HANDLE::default();
    if unsafe { OpenProcessToken(process_handle, TOKEN_QUERY, &mut token) }.is_err() {
        return false;
    }
    let _token_guard = OwnedHandle(token);

    let mut elevation = TOKEN_ELEVATION::default();
    let mut returned_len = 0u32;
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenElevation,
            Some((&raw mut elevation).cast()),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut returned_len,
        )
    };
    ok.is_ok() && elevation.TokenIsElevated != 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_window() -> WindowInfo {
        WindowInfo {
            hwnd: 101,
            pid: 4242,
            process_name: "notepad.exe".to_string(),
            exe_path: Some(PathBuf::from(r"C:\Windows\System32\notepad.exe")),
            title: "Untitled - Notepad".to_string(),
            class_name: "Notepad".to_string(),
            is_visible: true,
            is_minimized: false,
            is_elevated: false,
        }
    }

    fn sample_query() -> WindowQuery {
        WindowQuery {
            app_id: "notepad".to_string(),
            process_names: vec!["notepad.exe".to_string()],
            title_contains: vec!["Notepad".to_string()],
            pid: Some(4242),
        }
    }

    #[test]
    fn verify_window_identity_accepts_consistent_visible_non_elevated_window() {
        let win = sample_window();
        let query = sample_query();
        assert!(verify_window_identity(&win, &query).is_ok());
    }

    #[test]
    fn verify_window_identity_rejects_invisible_window() {
        let mut win = sample_window();
        win.is_visible = false;
        let err = verify_window_identity(&win, &sample_query()).unwrap_err();
        assert!(matches!(err, AutomationError::WindowNotFound(_)));
    }

    #[test]
    fn verify_window_identity_flags_elevated_target_for_uipi() {
        let mut win = sample_window();
        win.is_elevated = true;
        let err = check_elevation_compatible(&win, false).unwrap_err();
        assert!(matches!(err, AutomationError::ElevatedTargetBlocked { .. }));
        assert!(check_elevation_compatible(&win, true).is_ok());
    }

    #[test]
    fn verify_window_identity_rejects_process_pid_and_exe_path_mismatches() {
        let query = sample_query();

        let mut wrong_proc = sample_window();
        wrong_proc.process_name = "calc.exe".to_string();
        wrong_proc.exe_path = Some(PathBuf::from(r"C:\Windows\System32\calc.exe"));
        assert!(matches!(
            verify_window_identity(&wrong_proc, &query).unwrap_err(),
            AutomationError::WrongForegroundWindow { .. }
        ));

        let mut wrong_pid = sample_window();
        wrong_pid.pid = 9999;
        assert!(matches!(
            verify_window_identity(&wrong_pid, &query).unwrap_err(),
            AutomationError::WrongForegroundWindow { .. }
        ));

        let mut spoofed_exe = sample_window();
        spoofed_exe.exe_path = Some(PathBuf::from(r"C:\Temp\evil.exe"));
        assert!(matches!(
            verify_window_identity(&spoofed_exe, &query).unwrap_err(),
            AutomationError::WrongForegroundWindow { .. }
        ));
    }

    #[test]
    fn compute_snap_bounds_splits_work_area_evenly_with_taskbar_offset() {
        // 1921px wide odd monitor width starting at x=100, taskbar inset top=40 bottom=1040.
        assert_eq!(
            compute_snap_bounds(100, 40, 2021, 1040, WindowLayoutOp::SnapLeft),
            Some((100, 40, 960, 1000))
        );
        assert_eq!(
            compute_snap_bounds(100, 40, 2021, 1040, WindowLayoutOp::SnapRight),
            Some((1060, 40, 961, 1000))
        );
        assert_eq!(
            compute_snap_bounds(0, 0, 1920, 1080, WindowLayoutOp::Maximize),
            None
        );
    }
}
