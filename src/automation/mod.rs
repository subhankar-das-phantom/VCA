pub mod application;
pub mod controls;
pub mod ide;
pub mod platform;
pub mod readiness;

#[cfg(target_os = "windows")]
pub mod windows;

#[cfg(target_os = "windows")]
pub type NativePlatform = windows::WindowsPlatform;

#[cfg(not(target_os = "windows"))]
compile_error!("Phase 1 VCA implements WindowsPlatform; LinuxPlatform will be added in Phase 8.");
