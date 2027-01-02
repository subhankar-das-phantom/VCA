pub mod loader;
pub mod preferences;
pub mod schema;

pub use loader::{
    load_applications_config, load_vca_config, resolve_user_applications_save_path,
    resolve_user_config_save_path, save_applications_config_to, save_vca_config_to,
};
pub use preferences::{
    LoadedPreferences, PREFERENCES_SCHEMA_VERSION, UserPreferences, clear_preferences_at,
    load_or_recover_preferences_from, resolve_user_preferences_path, save_preferences_atomically,
};
pub use schema::{
    AppConfigEntry, ApplicationsConfig, AudioConfig, DiagnosticsConfig, DictationConfig,
    FolderConfigEntry, GeneralConfig, HotkeyConfig, MAX_ROUTINE_STEPS, ReasoningBackend,
    ReasoningConfig, ResponseStyle, RoutineConfig, RoutineStepConfig, SafetyConfig, SpeechConfig,
    SpeechModelKind, VcaConfig, built_in_app_defaults,
};
