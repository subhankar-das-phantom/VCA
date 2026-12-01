pub mod settings;
#[cfg(target_os = "windows")]
pub mod win32_gui;

pub use settings::{SettingsDraft, set_windows_startup_registration};

/// Startup flags controlling Win32 desktop UI launch (including automated GUI smoke testing).
#[derive(Debug, Clone, Default)]
pub struct UiLaunchOptions {
    pub start_minimized: bool,
    pub headless_smoke_ms: Option<u64>,
    pub show_first_run_if_incomplete: bool,
}

#[cfg(target_os = "windows")]
pub use win32_gui::run_desktop_gui;

#[cfg(not(target_os = "windows"))]
pub fn run_desktop_gui(
    _handle: crate::runtime::VcaRuntimeHandle,
    _initial_config: crate::config::VcaConfig,
    _options: UiLaunchOptions,
) -> anyhow::Result<()> {
    anyhow::bail!("Native Win32 desktop UI is supported only on Windows.")
}
