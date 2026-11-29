pub mod application;
pub mod platform;

#[cfg(target_os = "windows")]
pub mod windows;

#[cfg(target_os = "windows")]
pub type NativePlatform = windows::WindowsPlatform;
