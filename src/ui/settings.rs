use crate::config::{
    ApplicationsConfig, FolderConfigEntry, ReasoningBackend, VcaConfig,
    resolve_user_applications_save_path, resolve_user_config_save_path,
    save_applications_config_to, save_vca_config_to,
};
use anyhow::{Context, Result, anyhow};
use std::path::{Path, PathBuf};

/// Editable settings draft synchronized between the Win32 Settings window and `VcaConfig`.
/// Intentionally exposes NO option to bypass `SafetyPolicy`.
#[derive(Debug, Clone, PartialEq)]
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
            new_folder_name: String::new(),
            new_folder_path: String::new(),
        }
    }

    /// Validates user edits and applies them to a cloned `VcaConfig` without touching `SafetyConfig`.
    pub fn apply_to_config(&self, base: &VcaConfig) -> Result<VcaConfig> {
        let mut next = base.clone();

        let ptt = self.push_to_talk.trim();
        let cancel = self.cancel_hotkey.trim();
        let finish = self.finish_dictation.trim();
        if ptt.is_empty() || cancel.is_empty() || finish.is_empty() {
            return Err(anyhow!(
                "Hotkeys (push-to-talk, cancel, finish dictation) cannot be empty."
            ));
        }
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
        let cfg_path = resolve_user_config_save_path(explicit_config_path);
        save_vca_config_to(&cfg_path, &updated)?;

        let folder_name = self.new_folder_name.trim();
        let folder_path = self.new_folder_path.trim();
        if !folder_name.is_empty() || !folder_path.is_empty() {
            if folder_name.is_empty() || folder_path.is_empty() {
                return Err(anyhow!(
                    "Both Project Folder Name and Folder Path are required to register a folder."
                ));
            }
            let apps_path = resolve_user_applications_save_path(explicit_apps_path);
            let mut apps_cfg = if apps_path.exists() {
                let raw = std::fs::read_to_string(&apps_path)
                    .with_context(|| format!("failed to read {}", apps_path.display()))?;
                toml::from_str::<ApplicationsConfig>(&raw).unwrap_or_default()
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
            save_applications_config_to(&apps_path, &apps_cfg)?;
        }

        Ok((updated, cfg_path))
    }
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
}
