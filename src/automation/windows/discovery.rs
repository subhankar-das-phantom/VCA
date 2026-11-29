use crate::automation::windows::to_wide_null;
use crate::config::AppConfigEntry;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use windows::Win32::Foundation::MAX_PATH;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    CoUninitialize, IPersistFile, STGM_READ,
};
use windows::Win32::UI::Shell::{IShellLinkW, SLGP_RAWPATH, ShellLink};
use windows::core::{Interface, PCWSTR};
use winreg::RegKey;
use winreg::enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};

/// Discovers installed Windows executables dynamically without hardcoded paths.
///
/// Sources checked in priority order:
/// 1. `HKLM\...\App Paths` (stable system-wide registrations)
/// 2. `HKCU\...\App Paths` (per-user registrations, skipping Canary/SxS unless requested)
/// 3. `%LOCALAPPDATA%\Microsoft\WindowsApps` (Store/AppExecutionAliases like `wt.exe`)
/// 4. Start Menu `.lnk` shortcuts via COM `IShellLinkW`
/// 5. Registry `Uninstall` keys (`DisplayIcon` / `InstallLocation`)
/// 6. `PATH` directories
pub fn discover_applications(
    known_apps: &BTreeMap<String, AppConfigEntry>,
) -> BTreeMap<String, (PathBuf, String)> {
    let mut results = BTreeMap::new();
    let shortcuts = collect_start_menu_shortcuts();

    for (app_id, entry) in known_apps {
        if entry.executable.is_some() {
            continue;
        }
        if let Some(found) = discover_single_app(app_id, entry, &shortcuts) {
            results.insert(app_id.clone(), found);
        }
    }

    results
}

fn discover_single_app(
    app_id: &str,
    entry: &AppConfigEntry,
    shortcuts: &[(String, PathBuf)],
) -> Option<(PathBuf, String)> {
    // 1. HKLM App Paths (preferred over HKCU so stable Chrome wins over Chrome Canary)
    for proc_name in &entry.process_names {
        if let Some(path) = query_app_paths(HKEY_LOCAL_MACHINE, proc_name) {
            return Some((path, "registry:HKLM App Paths".to_string()));
        }
    }

    // 2. HKCU App Paths (avoid Chrome SxS Canary when resolving generic "chrome")
    for proc_name in &entry.process_names {
        if let Some(path) = query_app_paths(HKEY_CURRENT_USER, proc_name) {
            let s = path.to_string_lossy().to_ascii_lowercase();
            if app_id == "chrome" && s.contains("sxs") {
                continue;
            }
            return Some((path, "registry:HKCU App Paths".to_string()));
        }
    }

    // 3. WindowsApps execution aliases (critical for wt.exe / UWP apps)
    if let Some(local_appdata) = std::env::var_os("LOCALAPPDATA") {
        let winapps = PathBuf::from(local_appdata)
            .join("Microsoft")
            .join("WindowsApps");
        for candidate_name in alias_exe_names(app_id, entry) {
            let p = winapps.join(&candidate_name);
            if p.exists() {
                return Some((p, "WindowsApps alias".to_string()));
            }
        }
    }

    // 4. Start Menu shortcuts (.lnk -> target exe)
    for (shortcut_name, target_path) in shortcuts {
        let lower_name = shortcut_name.to_ascii_lowercase();
        if entry
            .aliases
            .iter()
            .any(|a| lower_name.contains(&a.to_ascii_lowercase()))
            || lower_name.contains(&entry.display_name.to_ascii_lowercase())
        {
            return Some((target_path.clone(), "Start Menu shortcut".to_string()));
        }
    }

    // 5. PATH lookup
    for proc_name in &entry.process_names {
        if let Some(path) = find_on_path(proc_name) {
            return Some((path, "PATH".to_string()));
        }
    }

    // 6. Registry Uninstall keys
    if let Some(path) = query_uninstall_registry(entry) {
        return Some((path, "registry:Uninstall".to_string()));
    }

    None
}

fn alias_exe_names(app_id: &str, entry: &AppConfigEntry) -> Vec<String> {
    let mut names = entry.process_names.clone();
    if app_id == "terminal" {
        names.insert(0, "wt.exe".to_string());
    }
    names
}

fn query_app_paths(root: winreg::HKEY, exe_name: &str) -> Option<PathBuf> {
    let hkey = RegKey::predef(root);
    let subkey = format!(r"SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths\{exe_name}");
    let key = hkey.open_subkey(subkey).ok()?;
    let raw: String = key.get_value("").ok()?;
    clean_existing_exe(&raw)
}

fn query_uninstall_registry(entry: &AppConfigEntry) -> Option<PathBuf> {
    let roots = [
        (
            HKEY_LOCAL_MACHINE,
            r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall",
        ),
        (
            HKEY_LOCAL_MACHINE,
            r"SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall",
        ),
        (
            HKEY_CURRENT_USER,
            r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall",
        ),
    ];

    let disp_lower = entry.display_name.to_ascii_lowercase();
    for (hive, base) in roots {
        let Ok(parent) = RegKey::predef(hive).open_subkey(base) else {
            continue;
        };
        for name in parent.enum_keys().flatten() {
            let Ok(sub) = parent.open_subkey(&name) else {
                continue;
            };
            let Ok(display_name) = sub.get_value::<String, _>("DisplayName") else {
                continue;
            };
            if !display_name.to_ascii_lowercase().contains(&disp_lower) {
                continue;
            }
            if let Ok(icon) = sub.get_value::<String, _>("DisplayIcon")
                && let Some(p) = clean_existing_exe(&icon)
            {
                return Some(p);
            }
            if let Ok(loc) = sub.get_value::<String, _>("InstallLocation") {
                let base_dir = PathBuf::from(loc.trim_matches('"'));
                for proc_name in &entry.process_names {
                    let candidate = base_dir.join(proc_name);
                    if candidate.exists() {
                        return Some(candidate);
                    }
                }
            }
        }
    }
    None
}

fn find_on_path(exe_name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(exe_name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn clean_existing_exe(raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim().trim_matches('"');
    let without_icon_idx = trimmed.split(',').next().unwrap_or(trimmed).trim();
    let path = PathBuf::from(without_icon_idx);
    if path.is_file() { Some(path) } else { None }
}

struct ComApartmentGuard {
    should_uninit: bool,
}

impl ComApartmentGuard {
    fn init() -> Self {
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        Self {
            should_uninit: hr.is_ok(),
        }
    }
}

impl Drop for ComApartmentGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            unsafe { CoUninitialize() };
        }
    }
}

fn collect_start_menu_shortcuts() -> Vec<(String, PathBuf)> {
    let _com = ComApartmentGuard::init();
    let mut out = Vec::new();
    let mut dirs = Vec::new();
    if let Some(appdata) = std::env::var_os("APPDATA") {
        dirs.push(PathBuf::from(appdata).join(r"Microsoft\Windows\Start Menu\Programs"));
    }
    if let Some(program_data) = std::env::var_os("ProgramData") {
        dirs.push(PathBuf::from(program_data).join(r"Microsoft\Windows\Start Menu\Programs"));
    }

    for dir in dirs {
        scan_lnk_dir(&dir, 0, &mut out);
    }
    out
}

fn scan_lnk_dir(dir: &Path, depth: usize, out: &mut Vec<(String, PathBuf)>) {
    if depth > 3 || !dir.is_dir() {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            scan_lnk_dir(&path, depth + 1, out);
        } else if path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("lnk"))
            && let Some(target) = resolve_lnk_target(&path)
            && target
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("exe"))
            && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
        {
            out.push((stem.to_string(), target));
        }
    }
}

fn resolve_lnk_target(lnk_path: &Path) -> Option<PathBuf> {
    let link: IShellLinkW =
        unsafe { CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER) }.ok()?;
    let persist: IPersistFile = link.cast().ok()?;
    let wide = to_wide_null(&lnk_path.to_string_lossy());
    unsafe { persist.Load(PCWSTR(wide.as_ptr()), STGM_READ) }.ok()?;

    let mut target_buf = vec![0u16; MAX_PATH as usize];
    let mut find_data = Default::default();
    unsafe {
        link.GetPath(&mut target_buf, &mut find_data, SLGP_RAWPATH.0 as u32)
            .ok()?;
    }
    let resolved = crate::automation::windows::from_wide_slice(&target_buf);
    let candidate = PathBuf::from(resolved.trim());
    if candidate.is_file() {
        Some(candidate)
    } else {
        None
    }
}
