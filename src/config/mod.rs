pub mod loader;
pub mod schema;

pub use loader::{load_applications_config, load_vca_config};
pub use schema::{
    AppConfigEntry, ApplicationsConfig, AudioConfig, DiagnosticsConfig, DictationConfig,
    FolderConfigEntry, GeneralConfig, HotkeyConfig, SafetyConfig, SpeechConfig, VcaConfig,
    built_in_app_defaults,
};
