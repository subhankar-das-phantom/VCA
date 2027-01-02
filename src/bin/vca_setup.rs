#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

use anyhow::{Context, Result, anyhow};
use clap::{Parser, Subcommand};
use std::fs;
use std::path::{Path, PathBuf};

const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
const SPEECH_MODEL_DIRS: &[&str] = &[
    "moonshine-base",
    "moonshine-tiny",
    "parakeet-tdt-0.6b-v3-ultra-int8",
    "parakeet-tdt-0.6b-v3-int8",
    "parakeet-tdt-0.6b-v3",
    "tinyasr-en",
];

#[derive(Debug, Parser)]
#[command(
    name = "vca_setup",
    version,
    about = "VCA Windows Installer & Uninstaller"
)]
struct SetupCli {
    #[command(subcommand)]
    command: Option<SetupCommand>,
}

#[derive(Debug, Subcommand)]
enum SetupCommand {
    /// Install or upgrade VCA on Windows (preserves existing user configuration).
    Install {
        /// Source directory containing built vca.exe, config/, extension/, docs/.
        #[arg(long)]
        source: Option<PathBuf>,
        /// Target installation directory (defaults to %LOCALAPPDATA%\Programs\VCA).
        #[arg(long)]
        dir: Option<PathBuf>,
        /// Register VCA to launch minimized in the tray on Windows sign-in.
        #[arg(long)]
        startup: bool,
        /// Skip HKCU registry and Start Menu modifications (for isolated testing).
        #[arg(long)]
        skip_os_registration: bool,
        /// Suppress interactive Win32 confirmation dialogs.
        #[arg(long)]
        quiet: bool,
    },
    /// Uninstall VCA from Windows cleanly.
    Uninstall {
        /// Target installation directory (defaults to %LOCALAPPDATA%\Programs\VCA).
        #[arg(long)]
        dir: Option<PathBuf>,
        /// Also remove user configuration files under %APPDATA%\VCA.
        #[arg(long)]
        purge_config: bool,
        /// Skip HKCU registry and Start Menu modifications (for isolated testing).
        #[arg(long)]
        skip_os_registration: bool,
        /// Suppress interactive Win32 confirmation dialogs.
        #[arg(long)]
        quiet: bool,
    },
}

fn default_install_dir() -> PathBuf {
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        PathBuf::from(local).join("Programs").join("VCA")
    } else {
        PathBuf::from(r"C:\Program Files\VCA")
    }
}

fn default_user_config_dir() -> PathBuf {
    if let Some(appdata) = std::env::var_os("APPDATA") {
        PathBuf::from(appdata).join("VCA")
    } else {
        PathBuf::from("config")
    }
}

fn default_log_dir() -> PathBuf {
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        PathBuf::from(local).join("VCA").join("logs")
    } else {
        PathBuf::from("logs")
    }
}

fn default_start_menu_dir() -> Option<PathBuf> {
    std::env::var_os("APPDATA").map(|a| {
        PathBuf::from(a)
            .join("Microsoft")
            .join("Windows")
            .join("Start Menu")
            .join("Programs")
            .join("VCA")
    })
}

fn cleanup_stale_old_files_in_dir(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if (name_str.contains(".old") || name_str.contains(".setup-tmp")) && entry.path().is_file()
        {
            let _ = fs::remove_file(entry.path());
        }
    }
}

fn cleanup_stale_old_files(install_dir: &Path) {
    cleanup_stale_old_files_in_dir(install_dir);
    let models_dir = install_dir.join("models");
    cleanup_stale_old_files_in_dir(&models_dir);
    for variant in SPEECH_MODEL_DIRS {
        cleanup_stale_old_files_in_dir(&models_dir.join(variant));
    }
}

#[cfg(target_os = "windows")]
fn stop_installed_vca_processes(install_dir: &Path) -> usize {
    use std::os::windows::ffi::OsStringExt;
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::ProcessStatus::EnumProcesses;
    use windows::Win32::System::Threading::{
        OpenProcess, PROCESS_NAME_FORMAT, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
        PROCESS_TERMINATE, QueryFullProcessImageNameW, TerminateProcess, WaitForSingleObject,
    };
    use windows::core::PWSTR;

    let target_exe = install_dir.join("vca.exe");
    let target_norm = fs::canonicalize(&target_exe)
        .unwrap_or(target_exe)
        .to_string_lossy()
        .trim_start_matches(r"\\?\")
        .to_ascii_lowercase();

    let mut pids = vec![0u32; 2048];
    let mut bytes_returned = 0u32;
    let ok = unsafe {
        EnumProcesses(
            pids.as_mut_ptr(),
            (pids.len() * std::mem::size_of::<u32>()) as u32,
            &mut bytes_returned,
        )
    };
    if ok.is_err() {
        return 0;
    }

    let count = (bytes_returned as usize) / std::mem::size_of::<u32>();
    let self_pid = std::process::id();
    let mut stopped = 0usize;

    for &pid in &pids[..count] {
        if pid == 0 || pid == self_pid {
            continue;
        }
        let Ok(handle) = (unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE | PROCESS_SYNCHRONIZE,
                false,
                pid,
            )
        }) else {
            continue;
        };

        let mut buf = vec![0u16; 1024];
        let mut len = buf.len() as u32;
        let queried = unsafe {
            QueryFullProcessImageNameW(
                handle,
                PROCESS_NAME_FORMAT(0),
                PWSTR(buf.as_mut_ptr()),
                &mut len,
            )
        };
        if queried.is_ok() && len > 0 {
            let exe_path = std::ffi::OsString::from_wide(&buf[..len as usize])
                .to_string_lossy()
                .trim_start_matches(r"\\?\")
                .to_ascii_lowercase();
            if exe_path == target_norm && unsafe { TerminateProcess(handle, 0) }.is_ok() {
                let _ = unsafe { WaitForSingleObject(handle, 2_000) };
                stopped += 1;
            }
        }
        unsafe {
            let _ = CloseHandle(handle);
        }
    }

    stopped
}

#[cfg(not(target_os = "windows"))]
fn stop_installed_vca_processes(_install_dir: &Path) -> usize {
    0
}

fn copy_file_creating_parent(src: &Path, dst: &Path) -> Result<()> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create dir {}", parent.display()))?;
    }
    match fs::copy(src, dst) {
        Ok(_) => Ok(()),
        Err(first_err) if dst.exists() => {
            // On Windows, a mapped binary/DLL (or freshly respawned Chrome nm-host)
            // blocks in-place write (`ERROR_SHARING_VIOLATION`) but permits renaming aside.
            let old_name = format!(
                "{}.old.{}",
                dst.file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("payload"),
                std::process::id()
            );
            let backup = dst.with_file_name(old_name);
            let _ = fs::remove_file(&backup);
            if fs::rename(dst, &backup).is_ok() {
                fs::copy(src, dst).with_context(|| {
                    format!(
                        "failed to copy {} -> {} after moving locked target aside to {}",
                        src.display(),
                        dst.display(),
                        backup.display()
                    )
                })?;
                let _ = fs::remove_file(&backup);
                return Ok(());
            }
            Err(first_err)
                .with_context(|| format!("failed to copy {} -> {}", src.display(), dst.display()))
        }
        Err(err) => Err(err)
            .with_context(|| format!("failed to copy {} -> {}", src.display(), dst.display())),
    }
}

fn copy_speech_dir_if_present(src_dir: &Path, dst_dir: &Path) -> Result<()> {
    if !src_dir.is_dir() {
        return Ok(());
    }
    for entry in fs::read_dir(src_dir)
        .with_context(|| format!("failed to read speech model dir {}", src_dir.display()))?
    {
        let entry = entry?;
        let path = entry.path();
        if path.is_file() {
            let name = entry.file_name();
            copy_file_creating_parent(&path, &dst_dir.join(name))?;
        }
    }
    Ok(())
}

fn resolve_default_source_root() -> PathBuf {
    if let Ok(exe) = std::env::current_exe()
        && let Some(exe_dir) = exe.parent()
    {
        if exe_dir.join("config").join("default.toml").is_file() {
            return exe_dir.to_path_buf();
        }
        // If launched directly from Cargo target\{debug,release}, resolve repo root (..\..\).
        if let Some(target_dir) = exe_dir.parent()
            && target_dir
                .file_name()
                .is_some_and(|n| n.eq_ignore_ascii_case("target"))
            && let Some(repo_root) = target_dir.parent()
            && repo_root.join("config").join("default.toml").is_file()
        {
            return repo_root.to_path_buf();
        }
    }
    if Path::new("config/default.toml").is_file() {
        return PathBuf::from(".");
    }
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("."))
}

fn install_payload_files(
    source_root: &Path,
    install_dir: &Path,
    user_config_dir: &Path,
    log_dir: &Path,
) -> Result<()> {
    fs::create_dir_all(install_dir)
        .with_context(|| format!("failed to create install dir {}", install_dir.display()))?;
    fs::create_dir_all(user_config_dir).with_context(|| {
        format!(
            "failed to create user config dir {}",
            user_config_dir.display()
        )
    })?;
    fs::create_dir_all(log_dir)
        .with_context(|| format!("failed to create log dir {}", log_dir.display()))?;

    // Stop any running processes launched from `install_dir\vca.exe` (both GUI and
    // Chrome native-messaging hosts) and sweep stale `.old.*` backups before copying.
    let _ = stop_installed_vca_processes(install_dir);
    cleanup_stale_old_files(install_dir);

    // Locate vca.exe either directly in source_root or target\release\vca.exe
    let src_vca = if source_root.join("vca.exe").is_file() {
        source_root.join("vca.exe")
    } else if source_root
        .join("target")
        .join("release")
        .join("vca.exe")
        .is_file()
    {
        source_root.join("target").join("release").join("vca.exe")
    } else {
        return Err(anyhow!(
            "release executable vca.exe not found under '{}'",
            source_root.display()
        ));
    };
    copy_file_creating_parent(&src_vca, &install_dir.join("vca.exe"))?;

    // Copy setup/uninstaller binary if present
    if let Ok(cur_exe) = std::env::current_exe()
        && cur_exe.is_file()
    {
        let target_uninstall = install_dir.join("uninstall.exe");
        if cur_exe != target_uninstall {
            let _ = copy_file_creating_parent(&cur_exe, &target_uninstall);
        }
    }

    for rel in [
        r"config\default.toml",
        r"config\applications.example.toml",
        r"extension\manifest.json",
        r"extension\background.js",
        r"extension\popup.html",
        r"extension\popup.js",
        r"extension\README.md",
        r"README.md",
        r"docs\LICENSES.md",
        r"models\onnxruntime.dll",
        r"models\silero_vad_v4.onnx",
        r"models\silero_vad_v5.onnx",
        r"models\README.md",
    ] {
        let src = source_root.join(rel);
        if src.is_file() {
            copy_file_creating_parent(&src, &install_dir.join(rel))?;
        }
    }

    // Copy optional local speech ONNX weights if present (never bundles large LLMs)
    for variant in SPEECH_MODEL_DIRS {
        copy_speech_dir_if_present(
            &source_root.join("models").join(variant),
            &install_dir.join("models").join(variant),
        )?;
    }

    // Seed user config ONLY if absent so upgrades preserve user settings cleanly
    let user_cfg = user_config_dir.join("config.toml");
    let default_cfg = source_root.join(r"config\default.toml");
    if !user_cfg.exists() && default_cfg.is_file() {
        let tmp_cfg = user_config_dir.join(format!("config.toml.setup-tmp.{}", std::process::id()));
        if fs::copy(&default_cfg, &tmp_cfg).is_ok() {
            let _ = fs::rename(&tmp_cfg, &user_cfg);
        }
    }

    Ok(())
}

#[cfg(target_os = "windows")]
fn create_windows_shortcut(link_path: &Path, target: &Path, args: &str, desc: &str) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
        CoUninitialize, IPersistFile,
    };
    use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};
    use windows::core::{Interface, PCWSTR};

    fn to_w(s: &str) -> Vec<u16> {
        std::ffi::OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    if let Some(parent) = link_path.parent() {
        fs::create_dir_all(parent)?;
    }

    unsafe {
        let hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let res = (|| -> Result<()> {
            let shell_link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)
                .map_err(|e| anyhow!("CoCreateInstance(ShellLink) failed: {e}"))?;
            let target_w = to_w(&target.to_string_lossy());
            let args_w = to_w(args);
            let desc_w = to_w(desc);
            let work_w = to_w(
                &target
                    .parent()
                    .unwrap_or_else(|| Path::new("."))
                    .to_string_lossy(),
            );
            shell_link.SetPath(PCWSTR(target_w.as_ptr()))?;
            if !args.is_empty() {
                shell_link.SetArguments(PCWSTR(args_w.as_ptr()))?;
            }
            shell_link.SetWorkingDirectory(PCWSTR(work_w.as_ptr()))?;
            shell_link.SetDescription(PCWSTR(desc_w.as_ptr()))?;

            let persist: IPersistFile = shell_link.cast()?;
            let link_w = to_w(&link_path.to_string_lossy());
            persist.Save(PCWSTR(link_w.as_ptr()), true)?;
            Ok(())
        })();
        if hr.is_ok() {
            CoUninitialize();
        }
        res
    }
}

#[cfg(target_os = "windows")]
fn register_os_integration(install_dir: &Path, startup: bool) -> Result<()> {
    use winreg::RegKey;
    use winreg::enums::HKEY_CURRENT_USER;

    let vca_exe = install_dir.join("vca.exe");
    let uninstall_exe = install_dir.join("uninstall.exe");

    // 1. Register Chrome Native Messaging host pointing at installed vca.exe
    // (Never silently installs Chrome extensions or approves Chrome permissions.)
    vca::native_messaging::install_native_messaging_host(Some(vca_exe.clone()), None)
        .map_err(|e| anyhow!("failed to register Chrome Native Messaging host: {e}"))?;

    // 2. Register Start Menu shortcuts
    if let Some(sm) = default_start_menu_dir() {
        create_windows_shortcut(
            &sm.join("VCA.lnk"),
            &vca_exe,
            "gui",
            "Launch VCA Voice Controlled Actions",
        )?;
        create_windows_shortcut(
            &sm.join("Uninstall VCA.lnk"),
            &uninstall_exe,
            "uninstall",
            "Uninstall VCA",
        )?;
    }

    // 3. Register Windows Add/Remove Programs (HKCU per-user uninstall entry)
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let (uninst_key, _) =
        hkcu.create_subkey(r"Software\Microsoft\Windows\CurrentVersion\Uninstall\VCA")?;
    uninst_key.set_value("DisplayName", &"VCA — Voice Controlled Actions")?;
    uninst_key.set_value("DisplayVersion", &APP_VERSION)?;
    uninst_key.set_value("Publisher", &"VCA Project")?;
    uninst_key.set_value("InstallLocation", &install_dir.to_string_lossy().as_ref())?;
    uninst_key.set_value(
        "UninstallString",
        &format!("\"{}\" uninstall", uninstall_exe.display()),
    )?;
    uninst_key.set_value("DisplayIcon", &vca_exe.to_string_lossy().as_ref())?;
    uninst_key.set_value("NoModify", &1u32)?;
    uninst_key.set_value("NoRepair", &1u32)?;

    // 4. Optional Windows sign-in launch
    if startup {
        vca::ui::set_windows_startup_registration(true, Some(&vca_exe))?;
    }

    Ok(())
}

#[cfg(target_os = "windows")]
fn unregister_os_integration() {
    use winreg::RegKey;
    use winreg::enums::{HKEY_CURRENT_USER, KEY_READ, KEY_WRITE};

    let _ = vca::ui::set_windows_startup_registration(false, None);

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let _ = hkcu.delete_subkey_all(r"Software\Microsoft\Windows\CurrentVersion\Uninstall\VCA");
    if let Ok(nm) = hkcu.open_subkey_with_flags(
        r"SOFTWARE\Google\Chrome\NativeMessagingHosts",
        KEY_READ | KEY_WRITE,
    ) {
        let _ = nm.delete_subkey_all(vca::native_messaging::VCA_NATIVE_HOST_NAME);
    }

    let manifest = vca::native_messaging::native_messaging_manifest_path();
    let _ = fs::remove_file(manifest);

    if let Some(sm) = default_start_menu_dir() {
        let _ = fs::remove_dir_all(sm);
    }
}

fn remove_installed_files(
    install_dir: &Path,
    user_config_dir: &Path,
    purge_config: bool,
) -> Result<()> {
    let _ = stop_installed_vca_processes(install_dir);
    cleanup_stale_old_files(install_dir);
    for rel in [
        "vca.exe",
        r"config\default.toml",
        r"config\applications.example.toml",
        r"extension\manifest.json",
        r"extension\background.js",
        r"extension\popup.html",
        r"extension\popup.js",
        r"extension\README.md",
        "README.md",
        r"docs\LICENSES.md",
        r"models\onnxruntime.dll",
        r"models\silero_vad_v4.onnx",
        r"models\silero_vad_v5.onnx",
        r"models\README.md",
    ] {
        let target = install_dir.join(rel);
        if target.exists() {
            let _ = fs::remove_file(&target);
        }
    }
    for variant in SPEECH_MODEL_DIRS {
        let dir = install_dir.join("models").join(variant);
        if dir.exists() {
            let _ = fs::remove_dir_all(&dir);
        }
    }
    for sub in ["config", "extension", "docs", "models"] {
        let _ = fs::remove_dir(install_dir.join(sub));
    }

    // Attempt removing uninstall.exe if not currently running from that exact path
    let cur_exe = std::env::current_exe().ok();
    let uninst = install_dir.join("uninstall.exe");
    if uninst.exists() && cur_exe.as_ref() != Some(&uninst) {
        let _ = fs::remove_file(&uninst);
    }
    let _ = fs::remove_dir(install_dir);

    if purge_config && user_config_dir.exists() {
        let _ = fs::remove_dir_all(user_config_dir);
    }
    Ok(())
}

#[cfg(target_os = "windows")]
fn show_info_box(title: &str, body: &str, yes_no: bool) -> bool {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::UI::WindowsAndMessaging::{
        IDYES, MB_ICONINFORMATION, MB_OK, MB_YESNO, MessageBoxW,
    };
    use windows::core::PCWSTR;

    let t: Vec<u16> = std::ffi::OsStr::new(title)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let b: Vec<u16> = std::ffi::OsStr::new(body)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let flags = if yes_no {
        MB_YESNO | MB_ICONINFORMATION
    } else {
        MB_OK | MB_ICONINFORMATION
    };
    let res = unsafe { MessageBoxW(None, PCWSTR(b.as_ptr()), PCWSTR(t.as_ptr()), flags) };
    res == IDYES
}

#[cfg(target_os = "windows")]
fn attach_parent_console_if_needed() {
    use windows::Win32::System::Console::{
        ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_OUTPUT_HANDLE,
    };
    unsafe {
        let stdout = GetStdHandle(STD_OUTPUT_HANDLE).unwrap_or_default();
        if stdout.is_invalid() || stdout.0.is_null() {
            let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
}

fn main() -> Result<()> {
    #[cfg(target_os = "windows")]
    attach_parent_console_if_needed();

    let cli = SetupCli::parse();
    let cmd = match cli.command {
        Some(c) => c,
        None => {
            #[cfg(target_os = "windows")]
            {
                let install_dir = default_install_dir();
                let confirmed = show_info_box(
                    "VCA Setup",
                    &format!(
                        "Install or upgrade VCA v{APP_VERSION} to:\n{}\n\n\
                        - Works offline with deterministic voice & text commands\n\
                        - Preserves your existing configuration\n\
                        - Never downloads large LLM weights or silently modifies Chrome extensions\n\n\
                        Proceed with installation?",
                        install_dir.display()
                    ),
                    true,
                );
                if !confirmed {
                    return Ok(());
                }
            }
            SetupCommand::Install {
                source: None,
                dir: None,
                startup: false,
                skip_os_registration: false,
                quiet: false,
            }
        }
    };

    match cmd {
        SetupCommand::Install {
            source,
            dir,
            startup,
            skip_os_registration,
            quiet,
        } => {
            let source_root = source.unwrap_or_else(resolve_default_source_root);
            let install_dir = dir.unwrap_or_else(default_install_dir);
            let cfg_dir = default_user_config_dir();
            let log_dir = default_log_dir();

            install_payload_files(&source_root, &install_dir, &cfg_dir, &log_dir)?;
            #[cfg(target_os = "windows")]
            if !skip_os_registration {
                register_os_integration(&install_dir, startup)?;
            }

            let summary = format!(
                "VCA v{APP_VERSION} installed cleanly.\n\
                Install dir : {}\n\
                Config dir  : {}\n\
                Logs dir    : {}\n\
                Startup     : {}",
                install_dir.display(),
                cfg_dir.display(),
                log_dir.display(),
                startup
            );
            println!("{summary}");
            #[cfg(target_os = "windows")]
            if !quiet && !skip_os_registration {
                show_info_box("VCA Setup Complete", &summary, false);
            }
        }
        SetupCommand::Uninstall {
            dir,
            purge_config,
            skip_os_registration,
            quiet,
        } => {
            let install_dir = dir.unwrap_or_else(default_install_dir);
            let cfg_dir = default_user_config_dir();
            #[cfg(target_os = "windows")]
            if !quiet && !skip_os_registration {
                let ok = show_info_box(
                    "Uninstall VCA",
                    &format!("Remove VCA from {}?", install_dir.display()),
                    true,
                );
                if !ok {
                    return Ok(());
                }
            }
            #[cfg(target_os = "windows")]
            if !skip_os_registration {
                unregister_os_integration();
            }
            remove_installed_files(&install_dir, &cfg_dir, purge_config)?;
            println!("VCA uninstalled from {}", install_dir.display());
            #[cfg(target_os = "windows")]
            if !quiet && !skip_os_registration {
                show_info_box("VCA Uninstalled", "VCA has been removed cleanly.", false);
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_upgrade_preserves_user_config_and_uninstall_cleans_payload() {
        let base = std::env::temp_dir().join(format!("vca-setup-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let src = base.join("src");
        let dst = base.join("install");
        let cfg = base.join("user_cfg");
        let logs = base.join("logs");

        fs::create_dir_all(src.join("config")).unwrap();
        fs::create_dir_all(src.join("extension")).unwrap();
        fs::create_dir_all(src.join("docs")).unwrap();
        fs::create_dir_all(src.join("models/moonshine-base")).unwrap();
        fs::create_dir_all(src.join("models/llm")).unwrap();

        fs::write(src.join("vca.exe"), b"MZ-MOCK-EXE-V1").unwrap();
        fs::write(
            src.join("config/default.toml"),
            b"[general]\napp_name = \"VCA\"\n",
        )
        .unwrap();
        fs::write(src.join("config/applications.example.toml"), b"[folders]\n").unwrap();
        fs::write(src.join("extension/manifest.json"), b"{}").unwrap();
        fs::write(src.join("README.md"), b"# VCA").unwrap();
        fs::write(src.join("models/onnxruntime.dll"), b"MOCK-ORT").unwrap();
        fs::write(src.join("models/silero_vad_v4.onnx"), b"MOCK-VAD").unwrap();
        fs::write(
            src.join("models/moonshine-base/encoder_model.int8.onnx"),
            b"MOCK-ENC",
        )
        .unwrap();
        fs::write(src.join("models/llm/huge.gguf"), b"MOCK-LLM").unwrap();

        // 1. Fresh install
        install_payload_files(&src, &dst, &cfg, &logs).unwrap();
        assert!(dst.join("vca.exe").is_file());
        assert!(dst.join("config/default.toml").is_file());
        assert!(dst.join("extension/manifest.json").is_file());
        assert!(dst.join("models/onnxruntime.dll").is_file());
        assert!(dst.join("models/silero_vad_v4.onnx").is_file());
        assert!(
            dst.join("models/moonshine-base/encoder_model.int8.onnx")
                .is_file()
        );
        assert!(
            !dst.join("models/llm/huge.gguf").exists(),
            "large optional LLM weights must never be copied by setup"
        );
        assert!(cfg.join("config.toml").is_file());
        assert!(logs.is_dir());

        // 2. Simulate user customizing %APPDATA%\VCA\config.toml, then upgrade
        let custom_cfg = b"[reasoning]\nenabled = true\n";
        fs::write(cfg.join("config.toml"), custom_cfg).unwrap();
        fs::write(src.join("vca.exe"), b"MZ-MOCK-EXE-V2").unwrap();

        install_payload_files(&src, &dst, &cfg, &logs).unwrap();
        assert_eq!(fs::read(dst.join("vca.exe")).unwrap(), b"MZ-MOCK-EXE-V2");
        assert_eq!(
            fs::read(cfg.join("config.toml")).unwrap(),
            custom_cfg,
            "upgrade MUST preserve user config.toml"
        );

        // 3. Uninstall cleanly without purging user config
        remove_installed_files(&dst, &cfg, false).unwrap();
        assert!(!dst.join("vca.exe").exists());
        assert!(!dst.join("models/onnxruntime.dll").exists());
        assert!(!dst.join("models/moonshine-base").exists());
        assert!(cfg.join("config.toml").is_file());

        // 4. Uninstall with purge_config removes user config too
        remove_installed_files(&dst, &cfg, true).unwrap();
        assert!(!cfg.exists());

        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn upgrade_replaces_file_locked_against_overwrite_via_rename_and_cleans_stale_backups() {
        use std::os::windows::fs::OpenOptionsExt;

        const FILE_SHARE_DELETE: u32 = 0x0000_0004;

        let base = std::env::temp_dir().join(format!("vca-setup-lock-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let src = base.join("src");
        let dst = base.join("install");
        let cfg = base.join("user_cfg");
        let logs = base.join("logs");

        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&dst).unwrap();
        fs::write(src.join("vca.exe"), b"MZ-MOCK-EXE-NEW").unwrap();
        fs::write(dst.join("vca.exe"), b"MZ-MOCK-EXE-LOCKED").unwrap();
        fs::write(dst.join("vca.exe.old.999999"), b"STALE-OLD").unwrap();

        // Hold an open handle allowing rename/delete-on-close while blocking overwrite
        // (matching how mapped Windows executables behave when running).
        let locked_handle = fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_DELETE)
            .open(dst.join("vca.exe"))
            .unwrap();

        install_payload_files(&src, &dst, &cfg, &logs).unwrap();
        assert_eq!(fs::read(dst.join("vca.exe")).unwrap(), b"MZ-MOCK-EXE-NEW");
        assert!(
            !dst.join("vca.exe.old.999999").exists(),
            "stale .old backups should be cleaned during install"
        );

        drop(locked_handle);
        cleanup_stale_old_files(&dst);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn upgrade_preserves_preferences_local_models_and_recovers_from_interrupted_install() {
        let base =
            std::env::temp_dir().join(format!("vca-setup-recovery-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let src = base.join("src");
        let dst = base.join("install");
        let cfg = base.join("user_cfg");
        let logs = base.join("logs");

        fs::create_dir_all(src.join("config")).unwrap();
        fs::create_dir_all(src.join("models/parakeet-tdt-0.6b-v3-int8")).unwrap();
        fs::write(src.join("vca.exe"), b"MZ-MOCK-V1").unwrap();
        fs::write(
            src.join("config/default.toml"),
            b"[general]\napp_name = \"VCA\"\n",
        )
        .unwrap();
        fs::write(
            src.join("models/parakeet-tdt-0.6b-v3-int8/encoder-model.int8.onnx"),
            b"MOCK-PARAKEET",
        )
        .unwrap();

        install_payload_files(&src, &dst, &cfg, &logs).unwrap();
        assert!(
            dst.join("models/parakeet-tdt-0.6b-v3-int8/encoder-model.int8.onnx")
                .is_file()
        );

        // Simulate user preferences, custom local speech model downloaded later, and interrupted install remnants.
        let custom_prefs = b"schema_version = 1\npreferred_browser = \"edge\"\n";
        fs::write(cfg.join("preferences.toml"), custom_prefs).unwrap();
        fs::write(cfg.join("config.toml"), b"[reasoning]\nenabled = true\n").unwrap();
        fs::create_dir_all(dst.join("models/custom-user-model")).unwrap();
        fs::write(
            dst.join("models/custom-user-model/weights.bin"),
            b"USER-WEIGHTS",
        )
        .unwrap();
        fs::write(dst.join("vca.exe.old.777"), b"CRASHED-OLD").unwrap();
        fs::write(
            dst.join("models/parakeet-tdt-0.6b-v3-int8/x.onnx.setup-tmp"),
            b"PARTIAL",
        )
        .unwrap();

        // Upgrade with a payload that doesn't re-ship Parakeet weights.
        let _ = fs::remove_dir_all(src.join("models/parakeet-tdt-0.6b-v3-int8"));
        fs::write(src.join("vca.exe"), b"MZ-MOCK-V2").unwrap();
        install_payload_files(&src, &dst, &cfg, &logs).unwrap();

        assert_eq!(fs::read(dst.join("vca.exe")).unwrap(), b"MZ-MOCK-V2");
        assert!(!dst.join("vca.exe.old.777").exists());
        assert!(
            !dst.join("models/parakeet-tdt-0.6b-v3-int8/x.onnx.setup-tmp")
                .exists()
        );
        assert_eq!(
            fs::read(cfg.join("preferences.toml")).unwrap(),
            custom_prefs
        );
        assert!(
            dst.join("models/parakeet-tdt-0.6b-v3-int8/encoder-model.int8.onnx")
                .is_file()
        );
        assert!(dst.join("models/custom-user-model/weights.bin").is_file());

        let _ = fs::remove_dir_all(&base);
    }
}
