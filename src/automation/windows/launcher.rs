use crate::automation::platform::{AutomationError, LaunchResult};
use crate::automation::windows::to_wide_null;
use std::path::Path;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::Threading::GetProcessId;
use windows::Win32::UI::Shell::{
    SEE_MASK_FLAG_NO_UI, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::{PCWSTR, w};

/// Launches an application via Win32 `ShellExecuteExW` and returns immediately.
/// Never waits for the application UI or web page to finish booting.
pub fn launch_application(
    executable: &Path,
    args: &[String],
) -> Result<LaunchResult, AutomationError> {
    let exe_str = executable.to_string_lossy();
    let params_joined = join_windows_args(args);
    let pid = shell_execute_open(
        &exe_str,
        (!params_joined.is_empty()).then_some(&params_joined),
    )?;

    Ok(LaunchResult {
        pid,
        launched_target: executable.to_path_buf(),
    })
}

/// Opens a verified directory in Windows Explorer via `ShellExecuteExW`.
pub fn open_folder(path: &Path) -> Result<(), AutomationError> {
    if !path.exists() || !path.is_dir() {
        return Err(AutomationError::PathNotFound(path.display().to_string()));
    }
    let target = path.to_string_lossy();
    shell_execute_open(&target, None)?;
    Ok(())
}

/// Opens a verified file with its registered default Windows application.
pub fn open_file(path: &Path) -> Result<(), AutomationError> {
    if !path.exists() {
        return Err(AutomationError::PathNotFound(path.display().to_string()));
    }
    let target = path.to_string_lossy();
    shell_execute_open(&target, None)?;
    Ok(())
}

fn shell_execute_open(
    target: &str,
    parameters: Option<&str>,
) -> Result<Option<u32>, AutomationError> {
    let file_wide = to_wide_null(target);
    let params_wide = parameters.map(to_wide_null);

    let mut sei = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_FLAG_NO_UI,
        lpVerb: w!("open"),
        lpFile: PCWSTR(file_wide.as_ptr()),
        lpParameters: params_wide
            .as_ref()
            .map_or(PCWSTR::null(), |v| PCWSTR(v.as_ptr())),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };

    unsafe { ShellExecuteExW(&mut sei) }.map_err(|err| AutomationError::NativeFailure {
        op: "ShellExecuteExW",
        detail: format!("failed to open '{target}': {err}"),
    })?;

    let pid = extract_and_close_process_handle(sei.hProcess);
    Ok(pid)
}

fn extract_and_close_process_handle(handle: HANDLE) -> Option<u32> {
    if handle.is_invalid() || handle.0.is_null() {
        return None;
    }
    let pid = unsafe { GetProcessId(handle) };
    let _ = unsafe { CloseHandle(handle) };
    (pid != 0).then_some(pid)
}

fn join_windows_args(args: &[String]) -> String {
    args.iter()
        .map(|arg| {
            if arg.is_empty() || arg.contains([' ', '\t', '"']) {
                let escaped = arg.replace('"', "\\\"");
                format!("\"{escaped}\"")
            } else {
                arg.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}
