use crate::automation::platform::{AutomationError, LaunchResult};
use crate::automation::windows::to_wide_null;
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::Threading::GetProcessId;
use windows::Win32::UI::Shell::{
    SEE_MASK_FLAG_NO_UI, SEE_MASK_NO_CONSOLE, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW,
    ShellExecuteExW,
};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::{PCWSTR, w};

const DETACHED_PROCESS: u32 = 0x0000_0008;
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

/// Launches an application and returns immediately without waiting for UI readiness.
/// Direct `.exe` binaries outside `WindowsApps` spawn detached with null stdio so Electron/Chromium
/// children (`Code.exe`, `Antigravity IDE.exe`, `chrome.exe`) never inherit VCA's console and flood stdout/stderr.
/// AppX/Store aliases (`WindowsApps`), UAC-elevated binaries, and non-`.exe` targets fall back to `ShellExecuteExW`.
pub fn launch_application(
    executable: &Path,
    args: &[String],
) -> Result<LaunchResult, AutomationError> {
    if should_spawn_detached_exe(executable)
        && let Ok(child) = Command::new(executable)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP)
            .spawn()
    {
        return Ok(LaunchResult {
            pid: Some(child.id()),
            launched_target: executable.to_path_buf(),
        });
    }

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

fn should_spawn_detached_exe(executable: &Path) -> bool {
    let is_exe = executable
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("exe"));
    if !is_exe {
        return false;
    }
    let lower = executable.to_string_lossy().to_ascii_lowercase();
    !lower.contains("\\windowsapps\\")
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
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_FLAG_NO_UI | SEE_MASK_NO_CONSOLE,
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

#[cfg(test)]
mod tests {
    use super::should_spawn_detached_exe;
    use std::path::Path;

    #[test]
    fn detaches_standard_exe_and_preserves_shell_execute_for_windowsapps() {
        assert!(should_spawn_detached_exe(Path::new(
            r"C:\Program Files\Microsoft VS Code\Code.exe"
        )));
        assert!(!should_spawn_detached_exe(Path::new(
            r"C:\Users\user\AppData\Local\Microsoft\WindowsApps\wt.exe"
        )));
        assert!(!should_spawn_detached_exe(Path::new(
            r"C:\Users\user\Desktop\App.lnk"
        )));
    }
}
