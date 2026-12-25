use crate::automation::platform::{
    AutomationError, MonitorInfo, WindowInfo, WindowPlacementSnapshot, WindowQuery,
};
use crate::automation::windows::from_wide_slice;
use crate::execution::action::WindowLayoutOp;
use std::path::PathBuf;
use windows::Win32::Foundation::{
    CloseHandle, HANDLE, HWND, LPARAM, RECT, SetLastError, WIN32_ERROR, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITORINFO,
    MonitorFromWindow,
};
use windows::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
use windows::Win32::System::Threading::{
    AttachThreadInput, GetCurrentProcess, GetCurrentProcessId, GetCurrentThreadId, OpenProcess,
    OpenProcessToken, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    QueryFullProcessImageNameW,
};
use windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
use windows::Win32::UI::WindowsAndMessaging::{
    ASFW_ANY, AllowSetForegroundWindow, BringWindowToTop, EnumWindows, GWL_EXSTYLE, GetClassNameW,
    GetForegroundWindow, GetWindowLongW, GetWindowPlacement, GetWindowRect, GetWindowTextLengthW,
    GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible, IsZoomed,
    MONITORINFOF_PRIMARY, PostMessageW, SW_MAXIMIZE, SW_MINIMIZE, SW_RESTORE, SW_SHOW,
    SWP_NOACTIVATE, SWP_NOZORDER, SetForegroundWindow, SetWindowPos, ShowWindow, WINDOWPLACEMENT,
    WM_CLOSE, WS_EX_TOOLWINDOW,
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
        WindowLayoutOp::Maximize
        | WindowLayoutOp::Minimize
        | WindowLayoutOp::Restore
        | WindowLayoutOp::MinimizeAll => None,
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
        WindowLayoutOp::MinimizeAll => {
            let _ = minimize_all_windows()?;
            return Ok(initial_info);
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

/// Enumerates attached display monitors sorted left-to-right by `(work_left, work_top)`.
pub fn enumerate_monitors() -> Result<Vec<MonitorInfo>, AutomationError> {
    let mut monitors: Vec<MonitorInfo> = Vec::with_capacity(4);
    let ptr = (&raw mut monitors) as isize;

    let ok = unsafe { EnumDisplayMonitors(None, None, Some(enum_monitor_proc), LPARAM(ptr)) };
    if !ok.as_bool() && monitors.is_empty() {
        return Err(AutomationError::NativeFailure {
            op: "EnumDisplayMonitors",
            detail: "failed to enumerate attached display monitors".to_string(),
        });
    }

    sort_and_index_monitors(&mut monitors);
    Ok(monitors)
}

unsafe extern "system" fn enum_monitor_proc(
    hmon: HMONITOR,
    _hdc: HDC,
    _lprc: *mut RECT,
    lparam: LPARAM,
) -> BOOL {
    let mut mi = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if unsafe { GetMonitorInfoW(hmon, &mut mi) }.as_bool() {
        let list = unsafe { &mut *(lparam.0 as *mut Vec<MonitorInfo>) };
        list.push(MonitorInfo {
            index: 0,
            is_primary: (mi.dwFlags & MONITORINFOF_PRIMARY) != 0,
            work_left: mi.rcWork.left,
            work_top: mi.rcWork.top,
            work_right: mi.rcWork.right,
            work_bottom: mi.rcWork.bottom,
        });
    }
    BOOL(1)
}

pub(crate) fn sort_and_index_monitors(monitors: &mut [MonitorInfo]) {
    monitors.sort_by_key(|m| (m.work_left, m.work_top, m.work_right, m.work_bottom));
    for (idx, mon) in monitors.iter_mut().enumerate() {
        mon.index = idx;
    }
}

/// Selects the target monitor index from a left-to-right sorted slice.
/// `direction`: `0` = next (wrap), `-1` = left (wrap), `+1` = right (wrap).
pub(crate) fn select_target_monitor_index(
    monitors: &[MonitorInfo],
    current_index: usize,
    direction: i8,
) -> Result<usize, AutomationError> {
    let len = monitors.len();
    if len < 2 {
        return Err(AutomationError::NativeFailure {
            op: "move_window_to_monitor",
            detail: "only one display monitor is connected; cannot move window to another monitor"
                .to_string(),
        });
    }
    let cur = current_index.min(len - 1);
    let target = if direction < 0 {
        (cur + len - 1) % len
    } else {
        (cur + 1) % len
    };
    Ok(target)
}

/// Finds the monitor index in `monitors` matching a window rectangle by largest intersection
/// area, falling back to nearest monitor center when the rect does not intersect any work area.
pub(crate) fn find_monitor_index_for_rect(
    monitors: &[MonitorInfo],
    rect: (i32, i32, i32, i32),
) -> usize {
    if monitors.is_empty() {
        return 0;
    }
    let (l, t, r, b) = rect;
    let mut best_idx = 0;
    let mut best_area = 0i64;
    for (idx, m) in monitors.iter().enumerate() {
        let ix = (r.min(m.work_right) as i64 - l.max(m.work_left) as i64).max(0);
        let iy = (b.min(m.work_bottom) as i64 - t.max(m.work_top) as i64).max(0);
        let area = ix * iy;
        if area > best_area {
            best_area = area;
            best_idx = idx;
        }
    }
    if best_area > 0 {
        return best_idx;
    }

    let cx = (l as i64 + r as i64) / 2;
    let cy = (t as i64 + b as i64) / 2;
    monitors
        .iter()
        .enumerate()
        .min_by_key(|(_, m)| {
            let mcx = (m.work_left as i64 + m.work_right as i64) / 2;
            let mcy = (m.work_top as i64 + m.work_bottom as i64) / 2;
            let dx = cx - mcx;
            let dy = cy - mcy;
            dx * dx + dy * dy
        })
        .map(|(idx, _)| idx)
        .unwrap_or(0)
}

/// Computes `(x, y, width, height)` for moving a window from `src_work` to `dst_work`,
/// preserving relative size/position and clamping strictly inside destination `rcWork`.
pub(crate) fn compute_moved_window_rect(
    src_rect: (i32, i32, i32, i32),
    src_work: &MonitorInfo,
    dst_work: &MonitorInfo,
) -> (i32, i32, i32, i32) {
    let src_w = src_rect.2.saturating_sub(src_rect.0).max(1);
    let src_h = src_rect.3.saturating_sub(src_rect.1).max(1);

    let src_work_w = src_work
        .work_right
        .saturating_sub(src_work.work_left)
        .max(1);
    let src_work_h = src_work
        .work_bottom
        .saturating_sub(src_work.work_top)
        .max(1);
    let dst_work_w = dst_work
        .work_right
        .saturating_sub(dst_work.work_left)
        .max(1);
    let dst_work_h = dst_work
        .work_bottom
        .saturating_sub(dst_work.work_top)
        .max(1);

    let min_w = 200.min(dst_work_w);
    let min_h = 150.min(dst_work_h);

    let scaled_w = ((src_w as f64 / src_work_w as f64) * dst_work_w as f64).round() as i64;
    let scaled_h = ((src_h as f64 / src_work_h as f64) * dst_work_h as f64).round() as i64;

    let w = scaled_w.clamp(min_w as i64, dst_work_w as i64) as i32;
    let h = scaled_h.clamp(min_h as i64, dst_work_h as i64) as i32;

    let rel_x = (src_rect.0 as i64 - src_work.work_left as i64) as f64 / src_work_w as f64;
    let rel_y = (src_rect.1 as i64 - src_work.work_top as i64) as f64 / src_work_h as f64;

    let raw_x = dst_work.work_left as i64 + (rel_x * dst_work_w as f64).round() as i64;
    let raw_y = dst_work.work_top as i64 + (rel_y * dst_work_h as f64).round() as i64;

    let max_x = dst_work.work_right.saturating_sub(w);
    let max_y = dst_work.work_bottom.saturating_sub(h);

    let x = raw_x.clamp(dst_work.work_left as i64, max_x as i64) as i32;
    let y = raw_y.clamp(dst_work.work_top as i64, max_y as i64) as i32;

    (x, y, w, h)
}

/// Captures a window's current placement snapshot (`is_minimized`, `is_maximized`, bounds).
pub fn window_placement(
    hwnd_raw: isize,
) -> Result<Option<WindowPlacementSnapshot>, AutomationError> {
    let hwnd = HWND(hwnd_raw as *mut core::ffi::c_void);
    if hwnd_raw == 0 || !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
        return Ok(None);
    }

    let is_minimized = unsafe { IsIconic(hwnd) }.as_bool();
    let is_maximized = unsafe { IsZoomed(hwnd) }.as_bool();

    let rect = if !is_minimized && !is_maximized {
        let mut r = RECT::default();
        if unsafe { GetWindowRect(hwnd, &mut r) }.is_ok() && r.right > r.left && r.bottom > r.top {
            Some((r.left, r.top, r.right, r.bottom))
        } else {
            None
        }
    } else {
        let mut wp = WINDOWPLACEMENT {
            length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
            ..Default::default()
        };
        if unsafe { GetWindowPlacement(hwnd, &mut wp) }.is_ok() {
            let r = wp.rcNormalPosition;
            if r.right > r.left && r.bottom > r.top {
                Some((r.left, r.top, r.right, r.bottom))
            } else {
                None
            }
        } else {
            None
        }
    };

    Ok(Some(WindowPlacementSnapshot {
        hwnd: hwnd_raw,
        is_minimized,
        is_maximized,
        rect,
    }))
}

/// Restores a previously captured placement snapshot on a validated non-elevated window.
pub fn restore_window_placement(
    snap: &WindowPlacementSnapshot,
) -> Result<WindowInfo, AutomationError> {
    let hwnd = HWND(snap.hwnd as *mut core::ffi::c_void);
    if snap.hwnd == 0 || !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
        return Err(AutomationError::WindowNotFound(format!(
            "HWND {} is no longer valid",
            snap.hwnd
        )));
    }

    let info = inspect_hwnd(hwnd).ok_or_else(|| {
        AutomationError::WindowNotFound(format!("failed to inspect target HWND {}", snap.hwnd))
    })?;
    verify_window_not_elevated(&info)?;

    if snap.is_minimized {
        let _ = unsafe { ShowWindow(hwnd, SW_MINIMIZE) };
    } else if snap.is_maximized {
        if let Some((l, t, r, b)) = snap.rect
            && r > l
            && b > t
        {
            let _ = unsafe { ShowWindow(hwnd, SW_RESTORE) };
            unsafe {
                SetWindowPos(
                    hwnd,
                    None,
                    l,
                    t,
                    r - l,
                    b - t,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                )
            }
            .map_err(|err| AutomationError::NativeFailure {
                op: "SetWindowPos(Restore)",
                detail: err.to_string(),
            })?;
        }
        let _ = unsafe { ShowWindow(hwnd, SW_MAXIMIZE) };
    } else {
        let _ = unsafe { ShowWindow(hwnd, SW_RESTORE) };
        if let Some((l, t, r, b)) = snap.rect
            && r > l
            && b > t
        {
            unsafe {
                SetWindowPos(
                    hwnd,
                    None,
                    l,
                    t,
                    r - l,
                    b - t,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                )
            }
            .map_err(|err| AutomationError::NativeFailure {
                op: "SetWindowPos(Restore)",
                detail: err.to_string(),
            })?;
        }
    }

    inspect_hwnd(hwnd).ok_or_else(|| {
        AutomationError::WindowNotFound(format!("target HWND {} closed during restore", snap.hwnd))
    })
}

/// Moves a non-elevated window to another monitor (`0` = next, `-1` = left, `+1` = right),
/// preserving relative size clamped cleanly inside the destination monitor's `rcWork`.
pub fn move_window_to_monitor(
    hwnd_raw: isize,
    direction: i8,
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
            "{} is hidden and cannot be moved",
            window_label(&initial_info)
        )));
    }

    let monitors = enumerate_monitors()?;
    if monitors.len() < 2 {
        return Err(AutomationError::NativeFailure {
            op: "move_window_to_monitor",
            detail: "only one display monitor is connected; cannot move window to another monitor"
                .to_string(),
        });
    }

    let was_maximized = unsafe { IsZoomed(hwnd) }.as_bool();
    let was_minimized = unsafe { IsIconic(hwnd) }.as_bool();

    let hmon = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    let mut mi = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    let has_current_mi = unsafe { GetMonitorInfoW(hmon, &mut mi) }.as_bool();

    let mut win_rect = RECT::default();
    let src_rect = if !was_minimized
        && !was_maximized
        && unsafe { GetWindowRect(hwnd, &mut win_rect) }.is_ok()
        && win_rect.right > win_rect.left
        && win_rect.bottom > win_rect.top
    {
        (win_rect.left, win_rect.top, win_rect.right, win_rect.bottom)
    } else {
        let mut wp = WINDOWPLACEMENT {
            length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
            ..Default::default()
        };
        if unsafe { GetWindowPlacement(hwnd, &mut wp) }.is_ok()
            && wp.rcNormalPosition.right > wp.rcNormalPosition.left
            && wp.rcNormalPosition.bottom > wp.rcNormalPosition.top
        {
            (
                wp.rcNormalPosition.left,
                wp.rcNormalPosition.top,
                wp.rcNormalPosition.right,
                wp.rcNormalPosition.bottom,
            )
        } else if has_current_mi {
            (
                mi.rcWork.left,
                mi.rcWork.top,
                mi.rcWork.right,
                mi.rcWork.bottom,
            )
        } else {
            (
                monitors[0].work_left,
                monitors[0].work_top,
                monitors[0].work_right,
                monitors[0].work_bottom,
            )
        }
    };

    let current_index = if has_current_mi {
        monitors
            .iter()
            .position(|m| {
                m.work_left == mi.rcWork.left
                    && m.work_top == mi.rcWork.top
                    && m.work_right == mi.rcWork.right
                    && m.work_bottom == mi.rcWork.bottom
            })
            .unwrap_or_else(|| find_monitor_index_for_rect(&monitors, src_rect))
    } else {
        find_monitor_index_for_rect(&monitors, src_rect)
    };

    let target_index = select_target_monitor_index(&monitors, current_index, direction)?;
    let src_work = &monitors[current_index];
    let dst_work = &monitors[target_index];

    let (x, y, w, h) = compute_moved_window_rect(src_rect, src_work, dst_work);

    if was_minimized || was_maximized {
        let _ = unsafe { ShowWindow(hwnd, SW_RESTORE) };
    }

    unsafe { SetWindowPos(hwnd, None, x, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE) }.map_err(
        |err| AutomationError::NativeFailure {
            op: "SetWindowPos(MoveMonitor)",
            detail: err.to_string(),
        },
    )?;

    if was_maximized {
        let _ = unsafe { ShowWindow(hwnd, SW_MAXIMIZE) };
    }

    inspect_hwnd(hwnd).ok_or_else(|| {
        AutomationError::WindowNotFound(format!("target HWND {hwnd_raw} closed during move"))
    })
}

pub(crate) fn is_shell_window_class(class_name: &str) -> bool {
    matches!(
        class_name.to_ascii_lowercase().as_str(),
        "shell_traywnd"
            | "shell_secondarytraywnd"
            | "progman"
            | "workerw"
            | "windows.ui.core.corewindow"
    )
}

pub(crate) fn should_minimize_window(
    win: &WindowInfo,
    self_pid: u32,
    self_elevated: bool,
    is_tool_window: bool,
) -> bool {
    win.is_visible
        && !win.is_minimized
        && win.pid != 0
        && win.pid != self_pid
        && !(win.is_elevated && !self_elevated)
        && !win.title.trim().is_empty()
        && !is_shell_window_class(&win.class_name)
        && !is_tool_window
}

/// Minimizes visible, non-minimized, non-elevated, non-VCA user top-level windows with titles.
/// Skips shell windows (`Shell_TrayWnd`, `Progman`, `WorkerW`) and never closes or terminates apps.
pub fn minimize_all_windows() -> Result<usize, AutomationError> {
    let windows = enumerate_windows()?;
    let self_pid = unsafe { GetCurrentProcessId() };
    let self_elevated = is_current_process_elevated();

    let mut minimized = 0usize;
    for win in windows {
        let hwnd = HWND(win.hwnd as *mut core::ffi::c_void);
        if !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
            continue;
        }
        let ex_style = unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) } as u32;
        let is_tool_window = (ex_style & WS_EX_TOOLWINDOW.0) != 0;
        if !should_minimize_window(&win, self_pid, self_elevated, is_tool_window) {
            continue;
        }
        let _ = unsafe { ShowWindow(hwnd, SW_MINIMIZE) };
        if unsafe { IsIconic(hwnd) }.as_bool() {
            minimized += 1;
        }
    }
    Ok(minimized)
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

    if !query.process_names.is_empty() || (query.pid.is_none() && !query.title_contains.is_empty())
    {
        if !query.matches_process_or_uwp_frame(win) {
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

    fn mon(
        index: usize,
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
        primary: bool,
    ) -> MonitorInfo {
        MonitorInfo {
            index,
            is_primary: primary,
            work_left: left,
            work_top: top,
            work_right: right,
            work_bottom: bottom,
        }
    }

    #[test]
    fn select_target_monitor_index_handles_left_right_next_wrap_and_single_monitor() {
        let single = vec![mon(0, 0, 0, 1920, 1040, true)];
        assert!(matches!(
            select_target_monitor_index(&single, 0, 0).unwrap_err(),
            AutomationError::NativeFailure {
                op: "move_window_to_monitor",
                ..
            }
        ));
        assert!(select_target_monitor_index(&single, 0, -1).is_err());
        assert!(select_target_monitor_index(&single, 0, 1).is_err());

        let three = vec![
            mon(0, -1920, 0, 0, 1040, false),
            mon(1, 0, 0, 1920, 1040, true),
            mon(2, 1920, 0, 3840, 1040, false),
        ];
        // From center monitor
        assert_eq!(select_target_monitor_index(&three, 1, -1).unwrap(), 0);
        assert_eq!(select_target_monitor_index(&three, 1, 1).unwrap(), 2);
        assert_eq!(select_target_monitor_index(&three, 1, 0).unwrap(), 2);
        // Wrapping left from leftmost and right/next from rightmost
        assert_eq!(select_target_monitor_index(&three, 0, -1).unwrap(), 2);
        assert_eq!(select_target_monitor_index(&three, 2, 1).unwrap(), 0);
        assert_eq!(select_target_monitor_index(&three, 2, 0).unwrap(), 0);
    }

    #[test]
    fn sort_and_index_monitors_orders_left_to_right_with_negative_coords() {
        let mut monitors = vec![
            mon(9, 1920, 0, 3840, 1040, false),
            mon(4, 0, 0, 1920, 1040, true),
            mon(2, -1920, 0, 0, 1040, false),
        ];
        sort_and_index_monitors(&mut monitors);
        assert_eq!(monitors[0].work_left, -1920);
        assert_eq!(monitors[0].index, 0);
        assert_eq!(monitors[1].work_left, 0);
        assert_eq!(monitors[1].index, 1);
        assert_eq!(monitors[2].work_left, 1920);
        assert_eq!(monitors[2].index, 2);
    }

    #[test]
    fn compute_moved_window_rect_clamps_into_negative_secondary_and_smaller_work_area() {
        let primary = mon(1, 0, 0, 1920, 1040, true);
        let left_neg = mon(0, -1920, 0, 0, 1040, false);

        // Exact same work area: preserves size and relative position onto negative coordinates.
        assert_eq!(
            compute_moved_window_rect((100, 50, 900, 650), &primary, &left_neg),
            (-1820, 50, 800, 600)
        );

        // Move back from negative left monitor to primary.
        assert_eq!(
            compute_moved_window_rect((-1820, 50, -1020, 650), &left_neg, &primary),
            (100, 50, 800, 600)
        );

        // Larger/partially offscreen window moved to a smaller DPI-scaled monitor clamps inside rcWork.
        let small = mon(0, -1280, 40, 0, 760, false);
        let (x, y, w, h) = compute_moved_window_rect((-200, -100, 2200, 1200), &primary, &small);
        assert!(x >= small.work_left);
        assert!(y >= small.work_top);
        assert!(x + w <= small.work_right);
        assert!(y + h <= small.work_bottom);
        assert_eq!((x, y, w, h), (-1280, 40, 1280, 720));
    }

    #[test]
    fn should_minimize_window_skips_shell_self_elevated_and_tool_windows() {
        let win = sample_window();
        assert!(should_minimize_window(&win, 9999, false, false));
        assert!(!should_minimize_window(&win, win.pid, false, false));
        assert!(!should_minimize_window(&win, 9999, false, true));

        let mut elevated = sample_window();
        elevated.is_elevated = true;
        assert!(!should_minimize_window(&elevated, 9999, false, false));
        assert!(should_minimize_window(&elevated, 9999, true, false));

        for shell_class in [
            "Shell_TrayWnd",
            "Progman",
            "WorkerW",
            "Shell_SecondaryTrayWnd",
        ] {
            let mut shell = sample_window();
            shell.class_name = shell_class.to_string();
            assert!(!should_minimize_window(&shell, 9999, false, false));
        }

        let mut untitled = sample_window();
        untitled.title = "   ".to_string();
        assert!(!should_minimize_window(&untitled, 9999, false, false));

        let mut already_min = sample_window();
        already_min.is_minimized = true;
        assert!(!should_minimize_window(&already_min, 9999, false, false));
    }
}
