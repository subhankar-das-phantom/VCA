pub mod diagnostics;
pub mod ipc;
pub mod settings;
#[cfg(target_os = "windows")]
pub mod webview_gui;
#[cfg(target_os = "windows")]
pub mod win32_gui;

pub use settings::{SettingsDraft, set_windows_startup_registration};

/// Startup flags controlling desktop UI launch (including automated GUI smoke testing).
#[derive(Debug, Clone, Default)]
pub struct UiLaunchOptions {
    pub start_minimized: bool,
    pub headless_smoke_ms: Option<u64>,
    pub show_first_run_if_incomplete: bool,
}

#[cfg(target_os = "windows")]
pub fn run_desktop_gui(
    handle: crate::runtime::VcaRuntimeHandle,
    initial_config: crate::config::VcaConfig,
    options: UiLaunchOptions,
) -> anyhow::Result<()> {
    let backend_env = std::env::var("VCA_UI_BACKEND").ok();
    let force_gdi = backend_env
        .as_deref()
        .is_some_and(|v| v.eq_ignore_ascii_case("gdi"));
    let force_webview2 = backend_env
        .as_deref()
        .is_some_and(|v| v.eq_ignore_ascii_case("webview2"));
    if force_gdi || (options.headless_smoke_ms.is_some() && !force_webview2) {
        return win32_gui::run_desktop_gui(handle, initial_config, options);
    }
    match webview_gui::run_webview_gui(handle.clone(), initial_config.clone(), options.clone()) {
        Ok(()) => Ok(()),
        Err(err) => {
            tracing::warn!(%err, "WebView2 GUI unavailable; falling back to Win32 GDI GUI");
            win32_gui::run_desktop_gui(handle, initial_config, options)
        }
    }
}

#[cfg(not(target_os = "windows"))]
pub fn run_desktop_gui(
    _handle: crate::runtime::VcaRuntimeHandle,
    _initial_config: crate::config::VcaConfig,
    _options: UiLaunchOptions,
) -> anyhow::Result<()> {
    anyhow::bail!("Native Windows desktop UI is supported only on Windows.")
}
