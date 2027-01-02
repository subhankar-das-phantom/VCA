use crate::safety::UntrustedDataGuard;
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

pub const MAX_ROUTINE_STEPS: usize = 12;
const MAX_ROUTINE_FIELD_CHARS: usize = 256;
const MAX_ROUTINE_NOTE_CHARS: usize = 512;

/// Controls verbosity of spoken and status responses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ResponseStyle {
    Silent,
    #[default]
    Brief,
    Conversational,
    Detailed,
}

impl ResponseStyle {
    pub fn label(self) -> &'static str {
        match self {
            Self::Silent => "Silent",
            Self::Brief => "Brief",
            Self::Conversational => "Conversational",
            Self::Detailed => "Detailed",
        }
    }
}

/// Declarative, allowlisted step inside a user-configured routine (no shell or JS execution).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum RoutineStepConfig {
    OpenApp {
        app_id: String,
    },
    FocusApp {
        app_id: String,
    },
    OpenFolder {
        folder: String,
    },
    Navigate {
        url: String,
        #[serde(default)]
        browser_id: Option<String>,
    },
    WindowLayout {
        #[serde(default)]
        app_id: Option<String>,
        layout: String,
    },
    Note {
        text: String,
    },
}

/// Declarative multi-step routine loaded from configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct RoutineConfig {
    pub display_name: String,
    pub aliases: Vec<String>,
    pub description: String,
    pub steps: Vec<RoutineStepConfig>,
}

impl RoutineConfig {
    /// Validates step count, field bounds, allowlisted layout/URL rules, and rejects shell/script markers.
    pub fn validate(&self) -> Result<()> {
        if self.steps.is_empty() {
            bail!("routine must define at least 1 step");
        }
        if self.steps.len() > MAX_ROUTINE_STEPS {
            bail!(
                "routine has {} steps; maximum allowed is {MAX_ROUTINE_STEPS}",
                self.steps.len()
            );
        }
        validate_routine_text(
            "display_name",
            &self.display_name,
            MAX_ROUTINE_FIELD_CHARS,
            false,
        )?;
        validate_routine_text(
            "description",
            &self.description,
            MAX_ROUTINE_NOTE_CHARS,
            true,
        )?;
        for alias in &self.aliases {
            validate_routine_text("alias", alias, MAX_ROUTINE_FIELD_CHARS, false)?;
        }
        for (idx, step) in self.steps.iter().enumerate() {
            match step {
                RoutineStepConfig::OpenApp { app_id } | RoutineStepConfig::FocusApp { app_id } => {
                    validate_routine_text(
                        &format!("steps[{idx}].app_id"),
                        app_id,
                        MAX_ROUTINE_FIELD_CHARS,
                        false,
                    )?;
                    let lower = app_id.trim().to_ascii_lowercase();
                    if is_blocked_shell_runner(&lower) {
                        bail!("steps[{idx}].app_id '{app_id}' is a blocked shell/script runner");
                    }
                }
                RoutineStepConfig::OpenFolder { folder } => {
                    validate_routine_text(
                        &format!("steps[{idx}].folder"),
                        folder,
                        MAX_ROUTINE_FIELD_CHARS,
                        false,
                    )?;
                }
                RoutineStepConfig::Navigate { url, browser_id } => {
                    validate_routine_text(
                        &format!("steps[{idx}].url"),
                        url,
                        MAX_ROUTINE_FIELD_CHARS,
                        false,
                    )?;
                    let trimmed = url.trim();
                    let lower = trimmed.to_ascii_lowercase();
                    let is_http = lower.starts_with("http://") || lower.starts_with("https://");
                    let is_bare_domain = !trimmed.contains(':')
                        && !trimmed.starts_with('/')
                        && !trimmed.starts_with('\\')
                        && !trimmed.contains(char::is_whitespace)
                        && trimmed.split(['/', '?', '#']).next().is_some_and(|h| {
                            h.contains('.') && !h.starts_with('.') && !h.ends_with('.')
                        });
                    if !is_http && !is_bare_domain {
                        bail!(
                            "steps[{idx}].url '{url}' must be an http:// or https:// web URL (or bare domain)"
                        );
                    }
                    if let Some(bid) = browser_id {
                        validate_routine_text(
                            &format!("steps[{idx}].browser_id"),
                            bid,
                            MAX_ROUTINE_FIELD_CHARS,
                            false,
                        )?;
                    }
                }
                RoutineStepConfig::WindowLayout { app_id, layout } => {
                    if let Some(aid) = app_id {
                        validate_routine_text(
                            &format!("steps[{idx}].app_id"),
                            aid,
                            MAX_ROUTINE_FIELD_CHARS,
                            false,
                        )?;
                    }
                    let l = layout.trim().to_ascii_lowercase();
                    if !matches!(
                        l.as_str(),
                        "maximize"
                            | "minimize"
                            | "restore"
                            | "snap_left"
                            | "snap_right"
                            | "minimize_all"
                    ) {
                        bail!("steps[{idx}].layout '{layout}' is not an allowlisted window layout");
                    }
                }
                RoutineStepConfig::Note { text } => {
                    validate_routine_text(
                        &format!("steps[{idx}].text"),
                        text,
                        MAX_ROUTINE_NOTE_CHARS,
                        false,
                    )?;
                }
            }
        }
        Ok(())
    }
}

fn is_blocked_shell_runner(lower: &str) -> bool {
    matches!(
        lower,
        "cmd"
            | "cmd.exe"
            | "powershell"
            | "powershell.exe"
            | "pwsh"
            | "pwsh.exe"
            | "wscript"
            | "wscript.exe"
            | "cscript"
            | "cscript.exe"
            | "mshta"
            | "mshta.exe"
    )
}

fn validate_routine_text(
    field: &str,
    value: &str,
    max_chars: usize,
    allow_empty: bool,
) -> Result<()> {
    let trimmed = value.trim();
    if !allow_empty && trimmed.is_empty() {
        bail!("routine {field} must not be empty");
    }
    if trimmed.chars().count() > max_chars {
        bail!("routine {field} exceeds maximum {max_chars} characters");
    }
    if trimmed.chars().any(char::is_control) {
        bail!("routine {field} must not contain control characters");
    }
    if UntrustedDataGuard::is_quarantined_payload(trimmed) {
        bail!("routine {field} must not contain untrusted quarantine markers");
    }
    let lower = trimmed.to_ascii_lowercase();
    for marker in [
        "javascript:",
        "vbscript:",
        "file://",
        "data:",
        "ms-msdt:",
        "powershell",
        "cmd.exe",
        "cmd /c",
        "pwsh",
        "mshta",
        "wscript",
        "cscript",
        "&&",
        "||",
        "$(",
        "${",
        "`",
    ] {
        if lower.contains(marker) {
            bail!("routine {field} contains disallowed shell/script marker '{marker}'");
        }
    }
    Ok(())
}

/// Root configuration loaded from `config/default.toml` (or user override).
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct VcaConfig {
    pub general: GeneralConfig,
    pub hotkeys: HotkeyConfig,
    pub dictation: DictationConfig,
    pub safety: SafetyConfig,
    pub diagnostics: DiagnosticsConfig,
    pub audio: AudioConfig,
    pub speech: SpeechConfig,
    pub reasoning: ReasoningConfig,
    #[serde(default)]
    pub routines: BTreeMap<String, RoutineConfig>,
}

/// Selects which local Phase 6 reasoning backend is used when `reasoning.enabled` is true.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningBackend {
    #[default]
    LlamaServer,
    Ollama,
}

/// Optional local reasoning runtime configuration (Phase 6).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ReasoningConfig {
    pub enabled: bool,
    pub backend: ReasoningBackend,
    pub model_path: PathBuf,
    pub llama_server_path: Option<PathBuf>,
    pub ollama_endpoint: String,
    pub ollama_model: String,
    pub ollama_keep_alive: String,
    pub auto_start_ollama: bool,
    pub parallel_requests: u32,
    pub n_threads: u32,
    pub ctx_size: u32,
    pub max_tokens: u32,
    pub request_timeout_ms: u64,
    pub startup_timeout_ms: u64,
    pub port: u16,
    pub warm_up: bool,
    pub non_thinking_mode: bool,
}

impl Default for ReasoningConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            backend: ReasoningBackend::LlamaServer,
            model_path: PathBuf::new(),
            llama_server_path: None,
            ollama_endpoint: "http://127.0.0.1:11434".to_string(),
            ollama_model: String::new(),
            ollama_keep_alive: "3m".to_string(),
            auto_start_ollama: true,
            parallel_requests: 1,
            n_threads: 4,
            ctx_size: 2048,
            max_tokens: 256,
            request_timeout_ms: 8000,
            startup_timeout_ms: 30_000,
            port: 18080,
            warm_up: true,
            non_thinking_mode: true,
        }
    }
}

/// Microphone capture and buffering settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioConfig {
    pub preferred_device: Option<String>,
    pub target_sample_rate: u32,
    pub ring_buffer_capacity_ms: u32,
    pub max_recording_secs: u32,
    pub min_speech_ms: u32,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            preferred_device: None,
            target_sample_rate: 16_000,
            ring_buffer_capacity_ms: 4000,
            max_recording_secs: 45,
            min_speech_ms: 120,
        }
    }
}

/// Local VAD and Moonshine ONNX speech-to-text configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SpeechConfig {
    pub enabled: bool,
    pub models_dir: PathBuf,
    pub moonshine_variant: String,
    pub quantization: String,
    pub vad_threshold: f32,
    pub vad_pre_pad_ms: u32,
    pub vad_post_pad_ms: u32,
    pub vad_onset_frames: usize,
    pub vad_hangover_frames: usize,
    pub ort_intra_threads: usize,
    pub preload_on_startup: bool,
    pub language: String,
}

/// Supported local speech-to-text model families.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpeechModelKind {
    ParakeetUltra,
    ParakeetV3,
    TinyAsrEn,
    Moonshine,
}

impl SpeechConfig {
    /// Classifies `moonshine_variant` into its concrete local speech engine family.
    pub fn model_kind(&self) -> SpeechModelKind {
        match self.moonshine_variant.trim().to_ascii_lowercase().as_str() {
            "parakeet-ultra"
            | "parakeet-v3-ultra"
            | "parakeet-tdt-0.6b-v3-ultra"
            | "parakeet-tdt-0.6b-ultra" => SpeechModelKind::ParakeetUltra,
            "parakeet" | "parakeet-v3" | "parakeet-tdt-0.6b-v3" => SpeechModelKind::ParakeetV3,
            "tinyasr" | "tinyasr-en" | "tinyasr-en-us" | "tinyasr-en-gb" | "tinyasr-en-ca"
            | "tinyasr-en-au" => SpeechModelKind::TinyAsrEn,
            _ => SpeechModelKind::Moonshine,
        }
    }

    /// Returns true when the configured local speech engine targets NVIDIA Parakeet TDT ONNX
    /// (either standard `parakeet-v3` or post-trained `parakeet-ultra`).
    pub fn is_parakeet(&self) -> bool {
        matches!(
            self.model_kind(),
            SpeechModelKind::ParakeetV3 | SpeechModelKind::ParakeetUltra
        )
    }

    /// Returns true when the configured local speech engine targets Moondream Parakeet Ultra ONNX.
    pub fn is_parakeet_ultra(&self) -> bool {
        self.model_kind() == SpeechModelKind::ParakeetUltra
    }

    /// Returns true when the configured local speech engine targets pure-Rust Telegram TinyASR.
    pub fn is_tinyasr(&self) -> bool {
        self.model_kind() == SpeechModelKind::TinyAsrEn
    }

    /// Returns true when the selected STT engine requires `onnxruntime.dll`.
    pub fn requires_ort(&self) -> bool {
        !self.is_tinyasr()
    }

    /// Canonical identifier used across model discovery, CLI flags, and UI activation.
    pub fn canonical_variant_id(&self) -> String {
        match self.model_kind() {
            SpeechModelKind::ParakeetUltra => "parakeet-ultra".to_string(),
            SpeechModelKind::ParakeetV3 => "parakeet-v3".to_string(),
            SpeechModelKind::TinyAsrEn => "tinyasr-en".to_string(),
            SpeechModelKind::Moonshine => self.moonshine_variant.trim().to_ascii_lowercase(),
        }
    }

    /// Directory name under `models_dir` for the selected speech model weights.
    pub fn speech_model_dir_name(&self) -> String {
        match self.model_kind() {
            SpeechModelKind::ParakeetUltra => "parakeet-tdt-0.6b-v3-ultra-int8".to_string(),
            SpeechModelKind::ParakeetV3 => "parakeet-tdt-0.6b-v3-int8".to_string(),
            SpeechModelKind::TinyAsrEn => "tinyasr-en".to_string(),
            SpeechModelKind::Moonshine => format!("moonshine-{}", self.moonshine_variant),
        }
    }

    /// Human-readable speech model label shown in diagnostics and the desktop UI.
    pub fn model_display_name(&self) -> String {
        match self.model_kind() {
            SpeechModelKind::ParakeetUltra => {
                format!("Parakeet Ultra 0.6B ({})", self.quantization)
            }
            SpeechModelKind::ParakeetV3 => {
                format!("Parakeet TDT 0.6B v3 ({})", self.quantization)
            }
            SpeechModelKind::TinyAsrEn => "TinyASR English (int4)".to_string(),
            SpeechModelKind::Moonshine => format!(
                "Moonshine {} ({})",
                self.moonshine_variant, self.quantization
            ),
        }
    }
}

impl Default for SpeechConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            models_dir: PathBuf::from("models"),
            moonshine_variant: "tiny".to_string(),
            quantization: "int8".to_string(),
            vad_threshold: 0.3,
            vad_pre_pad_ms: 300,
            vad_post_pad_ms: 300,
            vad_onset_frames: 2,
            vad_hangover_frames: 10,
            ort_intra_threads: 4,
            preload_on_startup: true,
            language: "en".to_string(),
        }
    }
}

/// Dictation isolation and exit behavior configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DictationConfig {
    pub allow_spoken_exit: bool,
    pub spoken_exit_phrases: Vec<String>,
}

impl Default for DictationConfig {
    fn default() -> Self {
        Self {
            allow_spoken_exit: true,
            spoken_exit_phrases: vec![
                "finish dictation".to_string(),
                "stop dictation".to_string(),
                "end dictation".to_string(),
                "done dictating".to_string(),
                "exit dictation".to_string(),
            ],
        }
    }
}

/// General runtime and automation defaults.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct GeneralConfig {
    pub app_name: String,
    pub default_browser: String,
    pub window_wait_timeout_ms: u64,
    pub poll_interval_ms: u64,
    pub verify_foreground_before_typing: bool,
    pub restore_clipboard_after_paste: bool,
    #[serde(default)]
    pub start_minimized: bool,
    #[serde(default)]
    pub launch_on_windows_startup: bool,
    #[serde(default)]
    pub clipboard_history_enabled: bool,
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            app_name: "VCA".to_string(),
            default_browser: "chrome".to_string(),
            window_wait_timeout_ms: 5000,
            poll_interval_ms: 25,
            verify_foreground_before_typing: true,
            restore_clipboard_after_paste: true,
            start_minimized: false,
            launch_on_windows_startup: false,
            clipboard_history_enabled: false,
        }
    }
}

/// Configurable global keyboard shortcuts.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct HotkeyConfig {
    pub push_to_talk: String,
    pub cancel: String,
    pub finish_dictation: String,
}

impl Default for HotkeyConfig {
    fn default() -> Self {
        Self {
            push_to_talk: "Ctrl+Space".to_string(),
            cancel: "Ctrl+Shift+Escape".to_string(),
            finish_dictation: "Escape".to_string(),
        }
    }
}

/// Authoritative safety configuration enforced by the Rust safety layer.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SafetyConfig {
    pub require_confirm_for_close: bool,
    pub require_confirm_for_submit: bool,
    pub allow_unregistered_folder_paths: bool,
}

impl Default for SafetyConfig {
    fn default() -> Self {
        Self {
            require_confirm_for_close: false,
            require_confirm_for_submit: false,
            allow_unregistered_folder_paths: true,
        }
    }
}

/// Diagnostics and telemetry settings (strictly local).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DiagnosticsConfig {
    pub log_level: String,
    pub record_stage_timings: bool,
}

impl Default for DiagnosticsConfig {
    fn default() -> Self {
        Self {
            log_level: "info".to_string(),
            record_stage_timings: true,
        }
    }
}

/// Application and project folder registrations loaded from TOML.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ApplicationsConfig {
    pub applications: BTreeMap<String, AppConfigEntry>,
    pub folders: BTreeMap<String, FolderConfigEntry>,
}

/// User-configurable or built-in application metadata (paths discovered dynamically when omitted).
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct AppConfigEntry {
    pub display_name: String,
    pub aliases: Vec<String>,
    pub executable: Option<PathBuf>,
    pub process_names: Vec<String>,
    pub window_title_contains: Vec<String>,
    pub default_args: Vec<String>,
}

/// Registered local project or workspace folder.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct FolderConfigEntry {
    pub display_name: String,
    pub aliases: Vec<String>,
    pub path: PathBuf,
}

/// Built-in cross-machine metadata for standard applications (zero hardcoded machine-specific paths).
pub fn built_in_app_defaults() -> BTreeMap<String, AppConfigEntry> {
    let mut map = BTreeMap::new();
    map.insert(
        "chrome".to_string(),
        AppConfigEntry {
            display_name: "Google Chrome".to_string(),
            aliases: vec![
                "chrome".to_string(),
                "google chrome".to_string(),
                "browser".to_string(),
            ],
            executable: None,
            process_names: vec!["chrome.exe".to_string()],
            window_title_contains: vec!["Google Chrome".to_string()],
            default_args: Vec::new(),
        },
    );
    map.insert(
        "edge".to_string(),
        AppConfigEntry {
            display_name: "Microsoft Edge".to_string(),
            aliases: vec![
                "edge".to_string(),
                "microsoft edge".to_string(),
                "msedge".to_string(),
            ],
            executable: None,
            process_names: vec!["msedge.exe".to_string()],
            window_title_contains: vec!["Edge".to_string()],
            default_args: Vec::new(),
        },
    );
    map.insert(
        "firefox".to_string(),
        AppConfigEntry {
            display_name: "Mozilla Firefox".to_string(),
            aliases: vec!["firefox".to_string(), "mozilla firefox".to_string()],
            executable: None,
            process_names: vec!["firefox.exe".to_string()],
            window_title_contains: vec!["Mozilla Firefox".to_string()],
            default_args: Vec::new(),
        },
    );
    map.insert(
        "vscode".to_string(),
        AppConfigEntry {
            display_name: "Visual Studio Code".to_string(),
            aliases: vec![
                "vscode".to_string(),
                "vs code".to_string(),
                "visual studio code".to_string(),
                "code".to_string(),
            ],
            executable: None,
            process_names: vec!["Code.exe".to_string()],
            window_title_contains: vec!["Visual Studio Code".to_string()],
            default_args: Vec::new(),
        },
    );
    map.insert(
        "antigravity".to_string(),
        AppConfigEntry {
            display_name: "Antigravity IDE".to_string(),
            aliases: vec![
                "antigravity".to_string(),
                "antigravity ide".to_string(),
                "anti-gravity".to_string(),
                "anti gravity".to_string(),
                "anti-gravity ide".to_string(),
                "anti gravity ide".to_string(),
            ],
            executable: None,
            process_names: vec![
                "Antigravity IDE.exe".to_string(),
                "Antigravity.exe".to_string(),
            ],
            window_title_contains: vec!["Antigravity".to_string()],
            default_args: Vec::new(),
        },
    );
    map.insert(
        "terminal".to_string(),
        AppConfigEntry {
            display_name: "Windows Terminal".to_string(),
            aliases: vec![
                "terminal".to_string(),
                "windows terminal".to_string(),
                "wt".to_string(),
            ],
            executable: None,
            process_names: vec!["WindowsTerminal.exe".to_string()],
            window_title_contains: vec![
                "Terminal".to_string(),
                "Windows PowerShell".to_string(),
                "Command Prompt".to_string(),
            ],
            default_args: Vec::new(),
        },
    );
    map.insert(
        "explorer".to_string(),
        AppConfigEntry {
            display_name: "File Explorer".to_string(),
            aliases: vec![
                "explorer".to_string(),
                "file explorer".to_string(),
                "files".to_string(),
            ],
            executable: Some(PathBuf::from("explorer.exe")),
            process_names: vec!["explorer.exe".to_string()],
            window_title_contains: vec!["File Explorer".to_string()],
            default_args: Vec::new(),
        },
    );
    map.insert(
        "notepad".to_string(),
        AppConfigEntry {
            display_name: "Notepad".to_string(),
            aliases: vec!["notepad".to_string()],
            executable: Some(PathBuf::from("notepad.exe")),
            process_names: vec!["notepad.exe".to_string()],
            window_title_contains: vec!["Notepad".to_string()],
            default_args: Vec::new(),
        },
    );
    map.insert(
        "calculator".to_string(),
        AppConfigEntry {
            display_name: "Calculator".to_string(),
            aliases: vec![
                "calculator".to_string(),
                "calc".to_string(),
                "windows calculator".to_string(),
            ],
            executable: Some(PathBuf::from("calc.exe")),
            process_names: vec![
                "CalculatorApp.exe".to_string(),
                "calc.exe".to_string(),
                "win32calc.exe".to_string(),
            ],
            window_title_contains: vec!["Calculator".to_string()],
            default_args: Vec::new(),
        },
    );
    map.insert(
        "settings".to_string(),
        AppConfigEntry {
            display_name: "Windows Settings".to_string(),
            aliases: vec![
                "settings".to_string(),
                "windows settings".to_string(),
                "system settings".to_string(),
                "pc settings".to_string(),
            ],
            executable: Some(PathBuf::from("ms-settings:")),
            process_names: vec!["SystemSettings.exe".to_string()],
            window_title_contains: vec!["Settings".to_string()],
            default_args: Vec::new(),
        },
    );
    map
}
