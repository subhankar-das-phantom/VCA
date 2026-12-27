use crate::config::preferences::{MAX_TTS_RATE, MAX_TTS_VOLUME, MIN_TTS_RATE};
use crate::config::{
    ApplicationsConfig, FolderConfigEntry, ReasoningBackend, ResponseStyle, UserPreferences,
    VcaConfig, resolve_user_applications_save_path, resolve_user_config_save_path,
    save_applications_config_to, save_vca_config_to,
};
use anyhow::{Context, Result, anyhow};
use std::path::{Path, PathBuf};

/// Parses a human-entered response style label into `ResponseStyle`.
pub fn parse_response_style(raw: &str) -> Result<ResponseStyle> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "silent" => Ok(ResponseStyle::Silent),
        "brief" => Ok(ResponseStyle::Brief),
        "conversational" | "conv" => Ok(ResponseStyle::Conversational),
        "detailed" | "detail" | "det" => Ok(ResponseStyle::Detailed),
        other => Err(anyhow!(
            "Unsupported response style '{other}'; use 'silent', 'brief', 'conversational', or 'detailed'."
        )),
    }
}

/// Editable settings draft synchronized between the Win32 Settings window and `VcaConfig`.
/// Intentionally exposes NO option to bypass `SafetyPolicy`.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SettingsDraft {
    pub push_to_talk: String,
    pub cancel_hotkey: String,
    pub finish_dictation: String,
    pub preferred_audio_device: String,
    pub audio_sample_rate: String,
    pub vad_threshold: String,
    pub reasoning_enabled: bool,
    pub reasoning_backend: String,
    pub ollama_model: String,
    pub gguf_model_path: String,
    pub ctx_size: String,
    pub max_tokens: String,
    pub request_timeout_ms: String,
    pub ollama_keep_alive: String,
    pub auto_start_ollama: bool,
    pub default_browser: String,
    pub log_level: String,
    pub start_minimized: bool,
    pub launch_on_windows_startup: bool,
    pub response_style: ResponseStyle,
    pub clipboard_history_enabled: bool,
    pub tts_rate: i32,
    pub tts_volume: u32,
    #[serde(default)]
    pub tts_engine: String,
    #[serde(default)]
    pub tts_voice: String,
    pub new_folder_name: String,
    pub new_folder_path: String,
}

impl SettingsDraft {
    pub fn from_config(cfg: &VcaConfig) -> Self {
        let backend = match cfg.reasoning.backend {
            ReasoningBackend::Ollama => "ollama",
            ReasoningBackend::LlamaServer => "llama_server",
        }
        .to_string();
        Self {
            push_to_talk: cfg.hotkeys.push_to_talk.clone(),
            cancel_hotkey: cfg.hotkeys.cancel.clone(),
            finish_dictation: cfg.hotkeys.finish_dictation.clone(),
            preferred_audio_device: cfg.audio.preferred_device.clone().unwrap_or_default(),
            audio_sample_rate: cfg.audio.target_sample_rate.to_string(),
            vad_threshold: format!("{:.2}", cfg.speech.vad_threshold),
            reasoning_enabled: cfg.reasoning.enabled,
            reasoning_backend: backend,
            ollama_model: cfg.reasoning.ollama_model.clone(),
            gguf_model_path: cfg.reasoning.model_path.display().to_string(),
            ctx_size: cfg.reasoning.ctx_size.to_string(),
            max_tokens: cfg.reasoning.max_tokens.to_string(),
            request_timeout_ms: cfg.reasoning.request_timeout_ms.to_string(),
            ollama_keep_alive: cfg.reasoning.ollama_keep_alive.clone(),
            auto_start_ollama: cfg.reasoning.auto_start_ollama,
            default_browser: cfg.general.default_browser.clone(),
            log_level: cfg.diagnostics.log_level.clone(),
            start_minimized: cfg.general.start_minimized,
            launch_on_windows_startup: cfg.general.launch_on_windows_startup,
            response_style: ResponseStyle::Brief,
            clipboard_history_enabled: cfg.general.clipboard_history_enabled,
            tts_rate: 0,
            tts_volume: 100,
            tts_engine: String::new(),
            tts_voice: String::new(),
            new_folder_name: String::new(),
            new_folder_path: String::new(),
        }
    }

    pub fn from_config_and_preferences(cfg: &VcaConfig, prefs: &UserPreferences) -> Self {
        let mut draft = Self::from_config(cfg);
        draft.response_style = prefs.response_style;
        draft.clipboard_history_enabled =
            cfg.general.clipboard_history_enabled || prefs.clipboard_history_enabled;
        draft.tts_rate = prefs.tts_rate.clamp(MIN_TTS_RATE, MAX_TTS_RATE);
        draft.tts_volume = prefs.tts_volume.min(MAX_TTS_VOLUME);
        draft.tts_engine = prefs.tts_engine.clone().unwrap_or_default();
        draft.tts_voice = prefs.tts_voice.clone().unwrap_or_default();
        draft
    }

    /// Validates user edits without mutating config or preferences.
    pub fn validate(&self) -> Result<()> {
        let _ = self.apply_to_config(&VcaConfig::default())?;
        let _ = self.apply_to_preferences(&UserPreferences::default())?;
        Ok(())
    }

    /// Validates TTS and preference fields and applies them to a cloned `UserPreferences`.
    pub fn apply_to_preferences(&self, base: &UserPreferences) -> Result<UserPreferences> {
        if !(MIN_TTS_RATE..=MAX_TTS_RATE).contains(&self.tts_rate) {
            return Err(anyhow!(
                "TTS rate must be between {MIN_TTS_RATE} and {MAX_TTS_RATE}."
            ));
        }
        if self.tts_volume > MAX_TTS_VOLUME {
            return Err(anyhow!(
                "TTS volume must be between 0 and {MAX_TTS_VOLUME}."
            ));
        }
        let engine_raw = self.tts_engine.trim().to_ascii_lowercase();
        let tts_engine = if engine_raw.is_empty() {
            None
        } else if matches!(engine_raw.as_str(), "auto" | "onecore" | "kokoro" | "sapi") {
            Some(engine_raw)
        } else {
            return Err(anyhow!(
                "Unsupported TTS engine '{engine_raw}'; use 'auto', 'onecore', 'kokoro', or 'sapi'."
            ));
        };
        let voice_raw = self.tts_voice.trim();
        let tts_voice = if voice_raw.is_empty() {
            None
        } else if voice_raw.chars().count() > 160 {
            return Err(anyhow!("TTS voice name must be at most 160 characters."));
        } else if voice_raw.chars().any(char::is_control) {
            return Err(anyhow!(
                "TTS voice name must not contain control characters."
            ));
        } else {
            Some(voice_raw.to_string())
        };
        let mut next = base.clone();
        next.response_style = self.response_style;
        next.clipboard_history_enabled = self.clipboard_history_enabled;
        next.tts_rate = self.tts_rate;
        next.tts_volume = self.tts_volume;
        next.tts_engine = tts_engine;
        next.tts_voice = tts_voice;
        next.normalized()
    }

    /// Validates user edits and applies them to a cloned `VcaConfig` without touching `SafetyConfig`.
    pub fn apply_to_config(&self, base: &VcaConfig) -> Result<VcaConfig> {
        let mut next = base.clone();

        let ptt = self.push_to_talk.trim();
        let cancel = self.cancel_hotkey.trim();
        let finish = self.finish_dictation.trim();
        validate_hotkey_field("Push-to-talk", ptt)?;
        validate_hotkey_field("Cancel", cancel)?;
        validate_hotkey_field("Finish dictation", finish)?;
        next.hotkeys.push_to_talk = ptt.to_string();
        next.hotkeys.cancel = cancel.to_string();
        next.hotkeys.finish_dictation = finish.to_string();

        let pref_dev = self.preferred_audio_device.trim();
        next.audio.preferred_device = (!pref_dev.is_empty()).then(|| pref_dev.to_string());
        let sr: u32 = self
            .audio_sample_rate
            .trim()
            .parse()
            .context("Audio sample rate must be an integer (e.g. 16000)")?;
        if !(8_000..=48_000).contains(&sr) {
            return Err(anyhow!(
                "Audio sample rate must be between 8000 and 48000 Hz."
            ));
        }
        next.audio.target_sample_rate = sr;

        let vad: f32 = self
            .vad_threshold
            .trim()
            .parse()
            .context("VAD threshold must be a decimal between 0.05 and 0.95")?;
        if !(0.05..=0.95).contains(&vad) {
            return Err(anyhow!("VAD threshold must be between 0.05 and 0.95."));
        }
        next.speech.vad_threshold = vad;

        next.reasoning.enabled = self.reasoning_enabled;
        next.reasoning.backend = match self.reasoning_backend.trim().to_ascii_lowercase().as_str() {
            "ollama" => ReasoningBackend::Ollama,
            "llama_server" | "llama-server" | "llama.cpp" => ReasoningBackend::LlamaServer,
            other => {
                return Err(anyhow!(
                    "Unsupported reasoning backend '{other}'; use 'ollama' or 'llama_server'."
                ));
            }
        };
        next.reasoning.ollama_model = self.ollama_model.trim().to_string();
        next.reasoning.model_path = PathBuf::from(self.gguf_model_path.trim());
        if next.reasoning.enabled
            && next.reasoning.backend == ReasoningBackend::LlamaServer
            && next.reasoning.model_path.as_os_str().is_empty()
        {
            if !next.reasoning.ollama_model.is_empty() {
                next.reasoning.backend = ReasoningBackend::Ollama;
            } else {
                return Err(anyhow!(
                    "GGUF model path is empty for llama_server. Set a .gguf path, switch backend to 'ollama', or click Use on a model in the main window."
                ));
            }
        }
        if next.reasoning.enabled
            && next.reasoning.backend == ReasoningBackend::Ollama
            && next.reasoning.ollama_model.is_empty()
        {
            return Err(anyhow!(
                "Ollama model tag is empty. Enter a model tag (e.g. q35-2b-igpu:latest) or click Use on a model in the main window."
            ));
        }

        let ctx: u32 = self
            .ctx_size
            .trim()
            .parse()
            .context("Context size must be a valid integer")?;
        if !(512..=8192).contains(&ctx) {
            return Err(anyhow!("Context size must be between 512 and 8192 tokens."));
        }
        next.reasoning.ctx_size = ctx;

        let max_tok: u32 = self
            .max_tokens
            .trim()
            .parse()
            .context("Max tokens must be a valid integer")?;
        if !(64..=1024).contains(&max_tok) {
            return Err(anyhow!("Max tokens must be between 64 and 1024."));
        }
        next.reasoning.max_tokens = max_tok;

        let timeout_ms: u64 = self
            .request_timeout_ms
            .trim()
            .parse()
            .context("Request timeout must be an integer in milliseconds")?;
        if !(500..=120_000).contains(&timeout_ms) {
            return Err(anyhow!(
                "Request timeout must be between 500 and 120000 ms."
            ));
        }
        next.reasoning.request_timeout_ms = timeout_ms;

        let keep_alive = self.ollama_keep_alive.trim();
        next.reasoning.ollama_keep_alive = if keep_alive.is_empty() {
            "3m".to_string()
        } else {
            keep_alive.to_string()
        };
        next.reasoning.auto_start_ollama = self.auto_start_ollama;

        let browser = self.default_browser.trim().to_ascii_lowercase();
        if !matches!(browser.as_str(), "chrome" | "edge" | "firefox") {
            return Err(anyhow!(
                "Default browser must be 'chrome', 'edge', or 'firefox'."
            ));
        }
        next.general.default_browser = browser;

        let log_lvl = self.log_level.trim().to_ascii_lowercase();
        if !matches!(
            log_lvl.as_str(),
            "error" | "warn" | "info" | "debug" | "trace"
        ) {
            return Err(anyhow!(
                "Log level must be one of error, warn, info, debug, trace."
            ));
        }
        next.diagnostics.log_level = log_lvl;
        next.general.start_minimized = self.start_minimized;
        next.general.launch_on_windows_startup = self.launch_on_windows_startup;
        next.general.clipboard_history_enabled = self.clipboard_history_enabled;

        if !(MIN_TTS_RATE..=MAX_TTS_RATE).contains(&self.tts_rate) {
            return Err(anyhow!(
                "TTS rate must be between {MIN_TTS_RATE} and {MAX_TTS_RATE}."
            ));
        }
        if self.tts_volume > MAX_TTS_VOLUME {
            return Err(anyhow!(
                "TTS volume must be between 0 and {MAX_TTS_VOLUME}."
            ));
        }

        Ok(next)
    }

    /// Validates, persists `VcaConfig` (and optional new project folder entry), and returns updated config.
    pub fn validate_and_save(
        &self,
        base: &VcaConfig,
        explicit_config_path: Option<&Path>,
        explicit_apps_path: Option<&Path>,
    ) -> Result<(VcaConfig, PathBuf)> {
        let updated = self.apply_to_config(base)?;
        let _ = self.apply_to_preferences(&UserPreferences::default())?;

        // Validate optional folder pair and parse any existing applications.toml BEFORE writing config.toml.
        let folder_name = self.new_folder_name.trim();
        let folder_path = self.new_folder_path.trim();
        let pending_apps_save = if !folder_name.is_empty() || !folder_path.is_empty() {
            if folder_name.is_empty() || folder_path.is_empty() {
                return Err(anyhow!(
                    "Both Project Folder Name and Folder Path are required to register a folder."
                ));
            }
            let apps_path = resolve_user_applications_save_path(explicit_apps_path);
            let mut apps_cfg = if apps_path.exists() {
                let raw = std::fs::read_to_string(&apps_path)
                    .with_context(|| format!("failed to read {}", apps_path.display()))?;
                toml::from_str::<ApplicationsConfig>(&raw).with_context(|| {
                    format!(
                        "failed to parse existing {}; refusing to overwrite",
                        apps_path.display()
                    )
                })?
            } else {
                ApplicationsConfig::default()
            };
            let id = folder_name.to_ascii_lowercase().replace([' ', '-'], "_");
            apps_cfg.folders.insert(
                id,
                FolderConfigEntry {
                    display_name: folder_name.to_string(),
                    aliases: vec![folder_name.to_ascii_lowercase()],
                    path: PathBuf::from(folder_path),
                },
            );
            Some((apps_path, apps_cfg))
        } else {
            None
        };

        let cfg_path = resolve_user_config_save_path(explicit_config_path);
        save_vca_config_to(&cfg_path, &updated)?;
        if let Some((apps_path, apps_cfg)) = pending_apps_save {
            save_applications_config_to(&apps_path, &apps_cfg)?;
        }

        Ok((updated, cfg_path))
    }
}

fn validate_hotkey_field(label: &str, raw: &str) -> Result<()> {
    if raw.is_empty() {
        return Err(anyhow!("{label} hotkey cannot be empty."));
    }
    #[cfg(target_os = "windows")]
    {
        crate::automation::windows::hotkey::HookBinding::parse(raw)
            .map_err(|err| anyhow!("Invalid {label} hotkey '{raw}': {err}"))?;
    }
    #[cfg(not(target_os = "windows"))]
    {
        if raw.chars().any(char::is_control) {
            return Err(anyhow!(
                "Invalid {label} hotkey '{raw}': contains control characters."
            ));
        }
        if raw.split('+').any(|p| p.trim().is_empty()) {
            return Err(anyhow!("Invalid {label} hotkey '{raw}': empty key token."));
        }
    }
    Ok(())
}

#[cfg(target_os = "windows")]
pub fn set_windows_startup_registration(enabled: bool, exe_path: Option<&Path>) -> Result<()> {
    use winreg::RegKey;
    use winreg::enums::{HKEY_CURRENT_USER, KEY_READ, KEY_WRITE};

    const RUN_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    const VALUE_NAME: &str = "VCA";

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let (key, _) = hkcu
        .create_subkey(RUN_SUBKEY)
        .context("failed to open HKCU Run registry key")?;

    if enabled {
        let exe = match exe_path {
            Some(p) => p.to_path_buf(),
            None => std::env::current_exe().context("failed to resolve current executable path")?,
        };
        let cmd = format!("\"{}\" gui --minimized", exe.display());
        key.set_value(VALUE_NAME, &cmd)
            .context("failed to set HKCU Run VCA startup value")?;
    } else if hkcu
        .open_subkey_with_flags(RUN_SUBKEY, KEY_READ | KEY_WRITE)
        .and_then(|k| k.delete_value(VALUE_NAME))
        .is_err()
    {
        // Ignore NotFound when already disabled.
    }
    Ok(())
}

#[cfg(not(target_os = "windows"))]
pub fn set_windows_startup_registration(_enabled: bool, _exe_path: Option<&Path>) -> Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::SafetyConfig;

    #[test]
    fn settings_draft_validates_bounds_and_never_weakens_safety() {
        let base = VcaConfig {
            safety: SafetyConfig {
                require_confirm_for_close: true,
                require_confirm_for_submit: true,
                allow_unregistered_folder_paths: false,
            },
            ..Default::default()
        };

        let mut draft = SettingsDraft::from_config(&base);
        draft.reasoning_enabled = true;
        draft.reasoning_backend = "ollama".to_string();
        draft.ollama_model = "q35-2b-igpu:latest".to_string();
        draft.ctx_size = "2048".to_string();
        draft.max_tokens = "256".to_string();
        draft.request_timeout_ms = "12000".to_string();
        draft.start_minimized = true;

        let dir = std::env::temp_dir().join(format!("vca-settings-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let cfg_file = dir.join("local.toml");
        let apps_file = dir.join("applications.toml");

        let (saved, _) = draft
            .validate_and_save(&base, Some(&cfg_file), Some(&apps_file))
            .expect("valid settings save");
        assert!(saved.safety.require_confirm_for_close);
        assert!(saved.safety.require_confirm_for_submit);
        assert!(!saved.safety.allow_unregistered_folder_paths);
        assert_eq!(saved.reasoning.ollama_model, "q35-2b-igpu:latest");
        assert!(saved.general.start_minimized);

        let reloaded = crate::config::load_vca_config(Some(&cfg_file)).expect("reload TOML");
        assert_eq!(reloaded.reasoning.ollama_model, "q35-2b-igpu:latest");
        assert_eq!(reloaded.reasoning.ctx_size, 2048);

        let mut bad = draft.clone();
        bad.default_browser = "curl.exe".to_string();
        assert!(bad.apply_to_config(&base).is_err());

        let mut bad_ctx = draft.clone();
        bad_ctx.ctx_size = "100".to_string();
        assert!(bad_ctx.apply_to_config(&base).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn settings_draft_validates_preferences_and_tts_bounds() {
        let base_cfg = VcaConfig {
            safety: SafetyConfig {
                require_confirm_for_close: true,
                require_confirm_for_submit: true,
                allow_unregistered_folder_paths: false,
            },
            ..Default::default()
        };
        let base_prefs = UserPreferences::default();

        let defaults = SettingsDraft::from_config(&base_cfg);
        assert_eq!(defaults.response_style, ResponseStyle::Brief);
        assert!(!defaults.clipboard_history_enabled);
        assert_eq!(defaults.tts_rate, 0);
        assert_eq!(defaults.tts_volume, 100);

        let mut draft = SettingsDraft::from_config_and_preferences(&base_cfg, &base_prefs);
        draft.response_style = ResponseStyle::Detailed;
        draft.clipboard_history_enabled = true;
        draft.tts_rate = -3;
        draft.tts_volume = 75;
        draft.validate().expect("valid draft");

        let updated_cfg = draft.apply_to_config(&base_cfg).expect("apply config");
        assert!(updated_cfg.general.clipboard_history_enabled);
        assert!(updated_cfg.safety.require_confirm_for_close);
        assert!(updated_cfg.safety.require_confirm_for_submit);
        assert!(!updated_cfg.safety.allow_unregistered_folder_paths);

        let updated_prefs = draft
            .apply_to_preferences(&base_prefs)
            .expect("apply preferences");
        assert_eq!(updated_prefs.response_style, ResponseStyle::Detailed);
        assert!(updated_prefs.clipboard_history_enabled);
        assert_eq!(updated_prefs.tts_rate, -3);
        assert_eq!(updated_prefs.tts_volume, 75);

        let mut bad_rate = draft.clone();
        bad_rate.tts_rate = 6;
        assert!(bad_rate.validate().is_err());
        assert!(bad_rate.apply_to_config(&base_cfg).is_err());
        assert!(bad_rate.apply_to_preferences(&base_prefs).is_err());

        let mut bad_rate_low = draft.clone();
        bad_rate_low.tts_rate = -6;
        assert!(bad_rate_low.validate().is_err());

        let mut bad_volume = draft.clone();
        bad_volume.tts_volume = 101;
        assert!(bad_volume.validate().is_err());
        assert!(bad_volume.apply_to_config(&base_cfg).is_err());
        assert!(bad_volume.apply_to_preferences(&base_prefs).is_err());

        let clamped_prefs = UserPreferences {
            tts_rate: 99,
            tts_volume: 250,
            ..UserPreferences::default()
        };
        let clamped_draft = SettingsDraft::from_config_and_preferences(&base_cfg, &clamped_prefs);
        assert_eq!(clamped_draft.tts_rate, MAX_TTS_RATE);
        assert_eq!(clamped_draft.tts_volume, MAX_TTS_VOLUME);

        assert_eq!(
            parse_response_style("silent").unwrap(),
            ResponseStyle::Silent
        );
        assert_eq!(parse_response_style("brief").unwrap(), ResponseStyle::Brief);
        assert_eq!(
            parse_response_style("conversational").unwrap(),
            ResponseStyle::Conversational
        );
        assert_eq!(
            parse_response_style("det").unwrap(),
            ResponseStyle::Detailed
        );
        assert!(parse_response_style("verbose_invalid").is_err());
    }

    #[test]
    fn settings_draft_rejects_invalid_hotkeys_and_tts_engine_or_voice() {
        let base_cfg = VcaConfig::default();
        let base_prefs = UserPreferences::default();

        let mut bad_ptt = SettingsDraft::from_config(&base_cfg);
        bad_ptt.push_to_talk = String::new();
        let err = bad_ptt.apply_to_config(&base_cfg).unwrap_err().to_string();
        assert!(
            err.to_ascii_lowercase().contains("push-to-talk"),
            "unexpected error: {err}"
        );

        #[cfg(target_os = "windows")]
        {
            let mut bad_cancel = SettingsDraft::from_config(&base_cfg);
            bad_cancel.cancel_hotkey = "Ctrl+NotAKey".to_string();
            let err = bad_cancel
                .apply_to_config(&base_cfg)
                .unwrap_err()
                .to_string();
            assert!(err.contains("Cancel"), "unexpected error: {err}");

            let mut bad_finish = SettingsDraft::from_config(&base_cfg);
            bad_finish.finish_dictation = "Ctrl+".to_string();
            let err = bad_finish
                .apply_to_config(&base_cfg)
                .unwrap_err()
                .to_string();
            assert!(err.contains("Finish dictation"), "unexpected error: {err}");
        }

        let mut good_tts = SettingsDraft::from_config_and_preferences(&base_cfg, &base_prefs);
        good_tts.tts_engine = "OneCore".to_string();
        good_tts.tts_voice = "Microsoft Zira".to_string();
        let updated_prefs = good_tts.apply_to_preferences(&base_prefs).unwrap();
        assert_eq!(updated_prefs.tts_engine.as_deref(), Some("onecore"));
        assert_eq!(updated_prefs.tts_voice.as_deref(), Some("Microsoft Zira"));

        let mut bad_engine = good_tts.clone();
        bad_engine.tts_engine = "cloud_tts".to_string();
        assert!(bad_engine.validate().is_err());
        assert!(bad_engine.apply_to_preferences(&base_prefs).is_err());

        let mut bad_voice_len = good_tts.clone();
        bad_voice_len.tts_voice = "v".repeat(161);
        assert!(bad_voice_len.validate().is_err());

        let mut bad_voice_ctrl = good_tts;
        bad_voice_ctrl.tts_voice = "bad\nvoice".to_string();
        assert!(bad_voice_ctrl.validate().is_err());
    }

    #[test]
    fn validate_and_save_preserves_files_on_corrupt_apps_or_partial_folder_pair() {
        let base_cfg = VcaConfig::default();
        let dir =
            std::env::temp_dir().join(format!("vca-settings-preserve-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg_file = dir.join("local.toml");
        let apps_file = dir.join("applications.toml");

        let original_cfg = "# original config\n";
        let corrupt_apps = "[folders.broken\npath = not valid toml";
        std::fs::write(&cfg_file, original_cfg).unwrap();
        std::fs::write(&apps_file, corrupt_apps).unwrap();

        let mut partial_folder = SettingsDraft::from_config(&base_cfg);
        partial_folder.new_folder_name = "OnlyName".to_string();
        assert!(
            partial_folder
                .validate_and_save(&base_cfg, Some(&cfg_file), Some(&apps_file))
                .is_err()
        );
        assert_eq!(std::fs::read_to_string(&cfg_file).unwrap(), original_cfg);
        assert_eq!(std::fs::read_to_string(&apps_file).unwrap(), corrupt_apps);

        let mut corrupt_save = SettingsDraft::from_config(&base_cfg);
        corrupt_save.new_folder_name = "Projects".to_string();
        corrupt_save.new_folder_path = r"D:\Projects".to_string();
        assert!(
            corrupt_save
                .validate_and_save(&base_cfg, Some(&cfg_file), Some(&apps_file))
                .is_err()
        );
        assert_eq!(std::fs::read_to_string(&cfg_file).unwrap(), original_cfg);
        assert_eq!(std::fs::read_to_string(&apps_file).unwrap(), corrupt_apps);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
