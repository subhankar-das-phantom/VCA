use crate::automation::platform::{AutomationError, WindowInfo};
use crate::automation::windows::from_wide_slice;
use std::path::PathBuf;
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, WPARAM};
use windows::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
use windows::Win32::System::Threading::{
    AttachThreadInput, GetCurrentProcess, GetCurrentThreadId, OpenProcess, OpenProcessToken,
    PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    ASFW_ANY, AllowSetForegroundWindow, BringWindowToTop, EnumWindows, GetClassNameW,
    GetForegroundWindow, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, IsIconic,
    IsWindow, IsWindowVisible, PostMessageW, SW_RESTORE, SW_SHOW, SetForegroundWindow, ShowWindow,
    WM_CLOSE,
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

/// Enumerates visible top-level Win32 windows with process metadata and elevation status.
pub fn enumerate_windows() -> Result<Vec<WindowInfo>, AutomationError> {
    let mut windows: Vec<WindowInfo> = Vec::with_capacity(64);
    let ptr = (&raw mut windows) as isize;

    if let Err(err) = unsafe { EnumWindows(Some(enum_window_proc), LPARAM(ptr)) } {
        // Win32 EnumWindows returns FALSE with ERROR_SUCCESS (0) on an empty/headless desktop.
        if err.code().0 != 0 {
            return Err(AutomationError::NativeFailure {
                op: "EnumWindows",
                detail: err.to_string(),
            });
        }
    }

    Ok(windows)
}

unsafe extern "system" fn enum_window_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    if !unsafe { IsWindowVisible(hwnd) }.as_bool() {
        return BOOL(1);
    }

    let list = unsafe { &mut *(lparam.0 as *mut Vec<WindowInfo>) };
    if let Some(info) = inspect_hwnd(hwnd) {
        list.push(info);
    }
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

/// Reliably focuses a Win32 window, handling minimized state and foreground-lock restrictions.
pub fn focus_window(hwnd_raw: isize) -> Result<WindowInfo, AutomationError> {
    let hwnd = HWND(hwnd_raw as *mut core::ffi::c_void);
    if !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
        return Err(AutomationError::WindowNotFound(format!(
            "HWND {hwnd_raw} is no longer valid"
        )));
    }

    let is_iconic = unsafe { IsIconic(hwnd) }.as_bool();
    let _ = unsafe { ShowWindow(hwnd, if is_iconic { SW_RESTORE } else { SW_SHOW }) };

    let _ = unsafe { AllowSetForegroundWindow(ASFW_ANY) };
    let fg = unsafe { GetForegroundWindow() };
    let fg_tid = if !fg.0.is_null() {
        unsafe { GetWindowThreadProcessId(fg, None) }
    } else {
        0
    };
    let cur_tid = unsafe { GetCurrentThreadId() };
    let attached = fg_tid != 0
        && fg_tid != cur_tid
        && unsafe { AttachThreadInput(cur_tid, fg_tid, true) }.as_bool();

    let _ = unsafe { BringWindowToTop(hwnd) };
    let _ = unsafe { SetForegroundWindow(hwnd) };

    if attached {
        let _ = unsafe { AttachThreadInput(cur_tid, fg_tid, false) };
    }

    let target_info = inspect_hwnd(hwnd).ok_or_else(|| {
        AutomationError::WindowNotFound(format!("failed to inspect target HWND {hwnd_raw}"))
    })?;

    // Never assume SetForegroundWindow / AttachThreadInput succeeded: verify foreground HWND or PID.
    let actual_fg = unsafe { GetForegroundWindow() };
    let fg_matches = if actual_fg == hwnd {
        true
    } else if !actual_fg.0.is_null() {
        let mut fg_pid = 0u32;
        unsafe { GetWindowThreadProcessId(actual_fg, Some(&mut fg_pid)) };
        fg_pid != 0 && fg_pid == target_info.pid
    } else {
        false
    };

    if !fg_matches {
        let label = if target_info.title.is_empty() {
            target_info.process_name.clone()
        } else {
            target_info.title.clone()
        };
        return Err(AutomationError::FocusVerificationFailed { title: label });
    }

    Ok(target_info)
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

/// Checks whether the current VCA process itself is running elevated.
pub fn is_current_process_elevated() -> bool {
    is_process_handle_elevated(unsafe { GetCurrentProcess() })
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
