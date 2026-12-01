pub mod loader;
pub mod schema;

pub use loader::{
    load_applications_config, load_vca_config, resolve_user_applications_save_path,
    resolve_user_config_save_path, save_applications_config_to, save_vca_config_to,
};
pub use schema::{
    AppConfigEntry, ApplicationsConfig, AudioConfig, DiagnosticsConfig, DictationConfig,
    FolderConfigEntry, GeneralConfig, HotkeyConfig, ReasoningBackend, ReasoningConfig,
    SafetyConfig, SpeechConfig, VcaConfig, built_in_app_defaults,
};
