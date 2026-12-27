use crate::audio::capture::{AudioCaptureBackend, CpalAudioCapture};
use crate::automation::application::ApplicationRegistry;
use crate::automation::platform::PlatformAutomation;
use crate::browser::BrowserController;
use crate::config::{
    ReasoningBackend, VcaConfig, resolve_user_config_save_path, save_vca_config_to,
};
use crate::conversation::ConversationState;
use crate::diagnostics::VoiceSessionTelemetry;
use crate::execution::action::{ActionKind, ExecutionLifecycle};
use crate::execution::cancellation::CancellationController;
use crate::execution::result::TaskReport;
use crate::intent::{DeterministicParser, ParsedIntent};
use crate::native_messaging::{NativeMessagingBridgeClient, native_messaging_manifest_path};
use crate::planner::session::PendingConfirmation;
use crate::planner::{
    PreparedSpeechRelease, VcaSession, VoiceCycleResult, VoicePipelineCoordinator,
};
use crate::reasoning::{
    ReasoningProvider, build_reasoning_provider, inspect_ollama_inventory, unload_ollama_model,
};
use crate::speech::{SpeechError, SpeechJobOutcome, SpeechPipelineWorker, inspect_models};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

pub const COMMAND_CHANNEL_CAPACITY: usize = 64;
pub const EVENT_CHANNEL_CAPACITY: usize = 128;
const MAX_ACTIVITY_ENTRIES: usize = 100;
const MAX_ERROR_ENTRIES: usize = 32;

/// Authoritative high-level state displayed by both CLI status and native Win32 GUI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimePhase {
    Idle,
    Listening,
    Recognizing,
    Interpreting,
    WaitingForApplication,
    Executing,
    WaitingForClarification,
    ConfirmationRequired,
    Blocked,
    Completed,
    Cancelled,
    Failed,
}

impl RuntimePhase {
    pub fn label(self) -> &'static str {
        match self {
            Self::Idle => "Idle",
            Self::Listening => "Listening",
            Self::Recognizing => "Recognizing",
            Self::Interpreting => "Interpreting",
            Self::WaitingForApplication => "Waiting for Application",
            Self::Executing => "Executing",
            Self::WaitingForClarification => "Needs Clarification",
            Self::ConfirmationRequired => "Confirmation Required",
            Self::Blocked => "Blocked",
            Self::Completed => "Completed",
            Self::Cancelled => "Cancelled",
            Self::Failed => "Failed",
        }
    }
}

/// Interactive safety confirmation details bound to an exact workflow & generation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ConfirmationPromptInfo {
    pub workflow_id: u64,
    pub generation: u64,
    pub proposed_action: String,
    pub target_app: String,
    pub target_window: String,
    pub reason: String,
    pub summary: String,
}

impl ConfirmationPromptInfo {
    pub fn from_pending(pending: &PendingConfirmation) -> Self {
        let proposed_action = pending
            .pending_actions
            .iter()
            .map(format_action_brief)
            .collect::<Vec<_>>()
            .join(" -> ");
        let target_app = pending
            .expected_app_id
            .clone()
            .unwrap_or_else(|| "(current / unspecified)".to_string());
        let target_window = pending
            .pinned_target
            .as_ref()
            .map(|p| format!("{} ({})", p.window.title, p.window.process_name))
            .unwrap_or_else(|| "(verified at dispatch)".to_string());
        Self {
            workflow_id: pending.origin_workflow_id.0,
            generation: pending.origin_generation,
            proposed_action: if proposed_action.is_empty() {
                pending.summary.clone()
            } else {
                proposed_action
            },
            target_app,
            target_window,
            reason: pending.summary.clone(),
            summary: pending.summary.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ActivityEntry {
    pub seq: u64,
    pub phase: RuntimePhase,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ErrorEntry {
    pub seq: u64,
    pub source: String,
    pub message: String,
}

/// Category of locally discovered model assets surfaced in Diagnostics and UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManagedModelKind {
    Speech,
    Ollama,
    Gguf,
}

/// Live local model entry discovered on disk or from loopback Ollama.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DiscoveredModelInfo {
    pub id: String,
    pub display_name: String,
    pub kind: ManagedModelKind,
    pub size_label: String,
    pub is_configured: bool,
    pub is_loaded: bool,
    pub is_loading: bool,
    pub detail: String,
}

/// Live readiness & first-run probe across local VCA subsystems (zero automatic downloads).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct FirstRunDiagnostics {
    pub version: String,
    pub audio_devices: Vec<String>,
    pub mic_ready: bool,
    pub mic_status: String,
    pub stt_ready: bool,
    pub stt_status: String,
    pub reasoning_enabled: bool,
    pub reasoning_backend: String,
    pub reasoning_model: String,
    pub reasoning_ready: bool,
    pub reasoning_status: String,
    pub ollama_daemon_running: bool,
    pub models: Vec<DiscoveredModelInfo>,
    pub chrome_manifest_present: bool,
    pub chrome_bridge_connected: bool,
    pub chrome_bridge_status: String,
    pub registered_apps_count: usize,
    pub registered_folders_count: usize,
    pub app_names_sample: Vec<String>,
}

/// Transparent runtime privacy state exposed so users know what context/data is held locally.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Default)]
pub struct PrivacyStatusSummary {
    pub local_only_inference: bool,
    pub screen_capture_on_demand_only: bool,
    pub clipboard_on_demand_only: bool,
    pub browser_incognito: bool,
    pub has_extracted_content: bool,
    pub extracted_source_label: Option<String>,
    pub extracted_chars: usize,
    pub retained_turns: usize,
    pub active_app: Option<String>,
    pub active_browser: Option<String>,
}

/// Authoritative snapshot synchronized to the Win32 GUI and CLI diagnostics.
#[derive(Debug, Clone, Serialize)]
pub struct RuntimeSnapshot {
    pub seq: u64,
    pub phase: RuntimePhase,
    pub listening: bool,
    #[serde(default)]
    pub mic_level: f32,
    pub dictating: bool,
    pub hotkeys_summary: String,
    pub live_transcript: String,
    pub interpreted_command: String,
    pub selected_target: String,
    pub pipeline_stage: String,
    pub current_workflow: String,
    pub current_step: String,
    pub last_error: Option<String>,
    pub pending_confirmation: Option<ConfirmationPromptInfo>,
    pub recent_activity: VecDeque<ActivityEntry>,
    pub recent_errors: VecDeque<ErrorEntry>,
    pub diagnostics: FirstRunDiagnostics,
    pub voice_telemetry: VoiceSessionTelemetry,
    pub privacy: PrivacyStatusSummary,
    pub loading_model_label: Option<String>,
    pub tts_status: crate::speech::TtsStatusSnapshot,
    #[serde(skip)]
    pub active_config: VcaConfig,
    pub accepting_commands: bool,
    pub shutting_down: bool,
    pub shutdown_completed: bool,
}

impl RuntimeSnapshot {
    pub fn new(config: &VcaConfig, diagnostics: FirstRunDiagnostics) -> Self {
        Self {
            seq: 0,
            phase: RuntimePhase::Idle,
            listening: false,
            mic_level: 0.0,
            dictating: false,
            hotkeys_summary: format_hotkey_summary(config),
            live_transcript: String::new(),
            interpreted_command: String::new(),
            selected_target: "None".to_string(),
            pipeline_stage: "Idle".to_string(),
            current_workflow: "None".to_string(),
            current_step: "Idle".to_string(),
            last_error: None,
            pending_confirmation: None,
            recent_activity: VecDeque::with_capacity(MAX_ACTIVITY_ENTRIES),
            recent_errors: VecDeque::with_capacity(MAX_ERROR_ENTRIES),
            diagnostics,
            voice_telemetry: VoiceSessionTelemetry::default(),
            privacy: PrivacyStatusSummary {
                local_only_inference: true,
                screen_capture_on_demand_only: true,
                clipboard_on_demand_only: true,
                ..Default::default()
            },
            loading_model_label: None,
            tts_status: crate::speech::TtsStatusSnapshot::default(),
            active_config: config.clone(),
            accepting_commands: true,
            shutting_down: false,
            shutdown_completed: false,
        }
    }

    fn push_activity(&mut self, phase: RuntimePhase, text: impl Into<String>) {
        self.seq = self.seq.saturating_add(1);
        self.phase = phase;
        if self.recent_activity.len() >= MAX_ACTIVITY_ENTRIES {
            self.recent_activity.pop_front();
        }
        self.recent_activity.push_back(ActivityEntry {
            seq: self.seq,
            phase,
            text: text.into(),
        });
    }

    fn push_error(&mut self, source: impl Into<String>, message: impl Into<String>) {
        let msg = message.into();
        let src = source.into();
        self.seq = self.seq.saturating_add(1);
        self.last_error = Some(msg.clone());
        if self.recent_errors.len() >= MAX_ERROR_ENTRIES {
            self.recent_errors.pop_front();
        }
        self.recent_errors.push_back(ErrorEntry {
            seq: self.seq,
            source: src,
            message: msg,
        });
    }
}

pub type UiWakeSlot = Arc<Mutex<Option<Arc<dyn Fn() + Send + Sync>>>>;
pub type MicLevelCallback = Arc<dyn Fn(f32) + Send + Sync>;
pub type HotkeyReloader = Arc<
    dyn Fn(&crate::config::HotkeyConfig) -> anyhow::Result<Box<dyn std::any::Any + Send>>
        + Send
        + Sync,
>;

/// Commands routed cleanly from Win32 UI / System Tray / Global Hotkeys / CLI to `VcaRuntime`.
#[derive(Debug, Clone)]
pub enum RuntimeCommand {
    StartListening,
    StopListening,
    SubmitUtterance(String),
    RespondConfirmation {
        workflow_id: u64,
        generation: u64,
        approved: bool,
    },
    CancelActive(String),
    ClearTaskContext,
    ClearConversation,
    FinishDictation,
    RefreshDiagnostics,
    PreviewTts {
        text: Option<String>,
    },
    ActivateModel {
        kind: ManagedModelKind,
        id: String,
        persist: bool,
    },
    OffloadModel {
        kind: ManagedModelKind,
        id: String,
        persist: bool,
    },
    ReloadConfig(Box<VcaConfig>),
    Shutdown,
}

/// Non-blocking notifications pushed from `VcaRuntime` toward GUI / CLI listeners.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeEvent {
    StateUpdated(RuntimePhase),
    ConfirmationRequired(ConfirmationPromptInfo),
    ErrorReported { source: String, message: String },
    DiagnosticsUpdated,
    ConfigReloaded,
    ShutdownCompleted,
}

/// Shared runtime handle held by Win32 UI, System Tray, and CLI callers.
#[derive(Clone)]
pub struct VcaRuntimeHandle {
    cmd_tx: mpsc::Sender<RuntimeCommand>,
    snapshot: Arc<Mutex<RuntimeSnapshot>>,
    accepting: Arc<AtomicBool>,
    wake_ui: UiWakeSlot,
    mic_level_cb: Arc<Mutex<Option<MicLevelCallback>>>,
    hotkey_reloader: Arc<Mutex<Option<HotkeyReloader>>>,
    shutdown_notify: Arc<tokio::sync::Notify>,
    cancellation: CancellationController,
    tts: Option<Arc<crate::speech::LocalTtsController>>,
}

impl VcaRuntimeHandle {
    pub fn snapshot(&self) -> RuntimeSnapshot {
        self.snapshot
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    pub fn set_wake_callback(&self, cb: Option<Arc<dyn Fn() + Send + Sync>>) {
        *self.wake_ui.lock().unwrap_or_else(|p| p.into_inner()) = cb;
    }

    pub fn set_mic_level_callback(&self, cb: Option<MicLevelCallback>) {
        *self.mic_level_cb.lock().unwrap_or_else(|p| p.into_inner()) = cb;
    }

    pub fn set_hotkey_reloader(&self, reloader: Option<HotkeyReloader>) {
        *self
            .hotkey_reloader
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = reloader;
    }

    pub fn list_tts_voices(&self) -> Vec<crate::speech::TtsVoiceInfo> {
        self.tts
            .as_ref()
            .map(|t| t.list_available_voices())
            .unwrap_or_default()
    }

    /// Immediately invalidates the active `TaskToken` epoch without waiting for the runtime command queue.
    pub fn cancel_active_now(&self, reason: impl Into<String>) -> u64 {
        if let Some(ref tts) = self.tts {
            let _ = tts.stop();
        }
        self.cancellation.cancel_active(reason)
    }

    pub fn try_send(&self, cmd: RuntimeCommand) -> Result<(), String> {
        let is_shutdown = matches!(cmd, RuntimeCommand::Shutdown);
        if !is_shutdown && !self.accepting.load(Ordering::Acquire) {
            return Err("runtime is shutting down and no longer accepting commands".to_string());
        }
        if is_shutdown {
            self.accepting.store(false, Ordering::Release);
            if let Some(ref tts) = self.tts {
                let _ = tts.stop();
            }
            let _ = self.cancellation.cancel_active("runtime shutdown");
            self.shutdown_notify.notify_waiters();
            return Ok(());
        }
        if let RuntimeCommand::CancelActive(ref reason) = cmd {
            if let Some(ref tts) = self.tts {
                let _ = tts.stop();
            }
            let _ = self.cancellation.cancel_active(reason.clone());
        }
        self.cmd_tx.try_send(cmd).map_err(|err| match err {
            mpsc::error::TrySendError::Full(_) => {
                "runtime command queue is full; please wait or cancel current task".to_string()
            }
            mpsc::error::TrySendError::Closed(_) => "runtime command channel is closed".to_string(),
        })
    }

    pub async fn send(&self, cmd: RuntimeCommand) -> Result<(), String> {
        let is_shutdown = matches!(cmd, RuntimeCommand::Shutdown);
        if !is_shutdown && !self.accepting.load(Ordering::Acquire) {
            return Err("runtime is shutting down and no longer accepting commands".to_string());
        }
        if is_shutdown {
            self.request_shutdown().await;
            return Ok(());
        }
        if let RuntimeCommand::CancelActive(ref reason) = cmd {
            if let Some(ref tts) = self.tts {
                let _ = tts.stop();
            }
            let _ = self.cancellation.cancel_active(reason.clone());
        }
        self.cmd_tx
            .send(cmd)
            .await
            .map_err(|_| "runtime command channel is closed".to_string())
    }

    pub async fn request_shutdown(&self) {
        self.accepting.store(false, Ordering::Release);
        if let Some(ref tts) = self.tts {
            let _ = tts.stop();
        }
        let _ = self.cancellation.cancel_active("runtime shutdown");
        self.shutdown_notify.notify_waiters();
        let _ = self.cmd_tx.try_send(RuntimeCommand::Shutdown);
    }
}

pub struct RunningVcaRuntime {
    pub handle: VcaRuntimeHandle,
    pub events_rx: mpsc::Receiver<RuntimeEvent>,
    pub join_handle: tokio::task::JoinHandle<()>,
}

/// Inspects audio, speech ONNX models, optional reasoning provider, Chrome bridge, and app registry.
pub async fn collect_first_run_diagnostics(
    config: &VcaConfig,
    registry: &ApplicationRegistry,
    reasoning_override: Option<Arc<dyn ReasoningProvider>>,
    probe_bridge: bool,
) -> FirstRunDiagnostics {
    let audio_devices = CpalAudioCapture
        .list_input_devices()
        .map(|devs| devs.into_iter().map(|d| d.name).collect::<Vec<_>>())
        .unwrap_or_default();
    let mic_ready = !audio_devices.is_empty();
    let mic_status = if mic_ready {
        format!("Ready ({})", audio_devices[0])
    } else {
        "No microphone detected".to_string()
    };

    let model_status = inspect_models(&config.speech);
    let stt_ready = config.speech.enabled && model_status.all_ready();
    let stt_status = if !config.speech.enabled {
        "Disabled in config".to_string()
    } else if model_status.all_ready() {
        format!("Ready ({})", config.speech.model_display_name())
    } else {
        "Speech models missing (run `vca models download` or use text/CLI mode)".to_string()
    };

    let (reasoning_backend, reasoning_model) = match config.reasoning.backend {
        ReasoningBackend::Ollama => ("ollama".to_string(), config.reasoning.ollama_model.clone()),
        ReasoningBackend::LlamaServer => (
            "llama_server".to_string(),
            config.reasoning.model_path.display().to_string(),
        ),
    };
    let (reasoning_ready, reasoning_status) = if !config.reasoning.enabled {
        (
            false,
            "Disabled (deterministic commands work offline)".to_string(),
        )
    } else if let Some(provider) =
        reasoning_override.or_else(|| Some(build_reasoning_provider(config.reasoning.clone())))
    {
        let health = provider.health().await;
        if health.ready {
            (
                true,
                format!("Ready ({reasoning_backend}: {reasoning_model})"),
            )
        } else if health.available {
            (
                false,
                health
                    .last_error
                    .unwrap_or_else(|| "Backend running; model loading/uninstalled".to_string()),
            )
        } else {
            (
                false,
                health
                    .last_error
                    .unwrap_or_else(|| "Reasoning provider unavailable".to_string()),
            )
        }
    } else {
        (false, "Not configured".to_string())
    };

    let chrome_manifest_present = native_messaging_manifest_path().exists();
    let (chrome_bridge_connected, chrome_bridge_status) = if probe_bridge {
        let cancel = CancellationController::new();
        let tok = cancel.begin_task(None);
        let client = NativeMessagingBridgeClient::default_pipe();
        let req = crate::native_messaging::NmRequest::new(
            "diag-status",
            800,
            crate::native_messaging::NmCommand::GetStatus,
        );
        match client
            .send_request(req, Some(&tok), Duration::from_millis(800))
            .await
        {
            Ok(resp) if resp.ok => (true, "Connected (Chrome extension live)".to_string()),
            Ok(resp) => (
                false,
                resp.error
                    .map(|e| format!("Extension error: {}", e.message))
                    .unwrap_or_else(|| "Extension error".to_string()),
            ),
            Err(_) => (
                false,
                if chrome_manifest_present {
                    "Not connected (load `extension/` in chrome://extensions)".to_string()
                } else {
                    "Manifest not installed (`vca install-chrome-bridge`)".to_string()
                },
            ),
        }
    } else if chrome_manifest_present {
        (
            false,
            "Host manifest registered; pipe idle until probed".to_string(),
        )
    } else {
        (false, "Host manifest not installed".to_string())
    };

    let (ollama_daemon_running, models) = discover_available_models(
        config,
        stt_ready && config.speech.preload_on_startup,
        reasoning_ready,
    )
    .await;

    let apps: Vec<String> = registry.apps().map(|a| a.display_name.clone()).collect();
    let folders_count = registry.folders().count();

    FirstRunDiagnostics {
        version: env!("CARGO_PKG_VERSION").to_string(),
        audio_devices,
        mic_ready,
        mic_status,
        stt_ready,
        stt_status,
        reasoning_enabled: config.reasoning.enabled,
        reasoning_backend,
        reasoning_model,
        reasoning_ready,
        reasoning_status,
        ollama_daemon_running,
        models,
        chrome_manifest_present,
        chrome_bridge_connected,
        chrome_bridge_status,
        registered_apps_count: apps.len(),
        registered_folders_count: folders_count,
        app_names_sample: apps.into_iter().take(12).collect(),
    }
}

fn fmt_bytes_human(bytes: u64) -> String {
    if bytes == 0 {
        return "-".to_string();
    }
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    if bytes as f64 >= GB {
        format!("{:.1} GB", bytes as f64 / GB)
    } else {
        format!("{} MB", ((bytes as f64 / MB).round() as u64).max(1))
    }
}

async fn discover_available_models(
    config: &VcaConfig,
    speech_loaded_hint: bool,
    reasoning_ready: bool,
) -> (bool, Vec<DiscoveredModelInfo>) {
    let mut models = Vec::new();

    // 1. Local Speech ONNX variants (`parakeet-v3`, `moonshine-base`, `moonshine-tiny`)
    for variant in ["parakeet-v3", "base", "tiny"] {
        let mut probe_cfg = config.speech.clone();
        probe_cfg.moonshine_variant = variant.to_string();
        let status = inspect_models(&probe_cfg);
        let weights_present = status.encoder_present
            && status.decoder_present
            && status.tokenizer_present
            && (status.paths.preprocessor_path.is_none() || status.preprocessor_present);
        if weights_present {
            let total_bytes = status.vad_bytes
                + status.encoder_bytes
                + status.decoder_bytes
                + status.tokenizer_bytes
                + status.preprocessor_bytes;
            let is_configured = config.speech.enabled
                && ((probe_cfg.is_parakeet() && config.speech.is_parakeet())
                    || config
                        .speech
                        .moonshine_variant
                        .eq_ignore_ascii_case(variant));
            let is_loaded = is_configured && speech_loaded_hint;
            models.push(DiscoveredModelInfo {
                id: variant.to_string(),
                display_name: probe_cfg.model_display_name(),
                kind: ManagedModelKind::Speech,
                size_label: fmt_bytes_human(total_bytes),
                is_configured,
                is_loaded,
                is_loading: false,
                detail: if !status.ort_dll_present || !status.vad_present {
                    "Missing ORT/VAD".to_string()
                } else if is_loaded {
                    "Active in RAM".to_string()
                } else if is_configured {
                    "Configured (lazy-load)".to_string()
                } else {
                    "On disk".to_string()
                },
            });
        }
    }

    // 2. Installed Ollama models (`/api/tags` + `/api/ps`)
    let (ollama_running, ollama_list) =
        match inspect_ollama_inventory(&config.reasoning.ollama_endpoint).await {
            Ok((running, list)) => (running, list),
            Err(_) => (false, Vec::new()),
        };

    for m in ollama_list {
        let is_configured = config.reasoning.enabled
            && config.reasoning.backend == ReasoningBackend::Ollama
            && config.reasoning.ollama_model == m.name;
        models.push(DiscoveredModelInfo {
            id: m.name.clone(),
            display_name: m.name,
            kind: ManagedModelKind::Ollama,
            size_label: fmt_bytes_human(m.size_bytes),
            is_configured,
            is_loaded: m.loaded,
            is_loading: false,
            detail: if m.loaded && is_configured {
                format!(
                    "Active • Loaded ({})",
                    fmt_bytes_human(m.vram_bytes.max(m.size_bytes))
                )
            } else if m.loaded {
                format!(
                    "Loaded ({})",
                    fmt_bytes_human(m.vram_bytes.max(m.size_bytes))
                )
            } else if is_configured && ollama_running {
                "Configured (standby)".to_string()
            } else if is_configured {
                "Configured (daemon off)".to_string()
            } else if !ollama_running {
                "Installed (click Use to start)".to_string()
            } else {
                "Installed".to_string()
            },
        });
    }

    // 3. Local GGUF model files across models_dir/llm, CWD, exe/repo, and %LOCALAPPDATA%\VCA\models\llm
    let mut scan_dirs = vec![
        config.speech.models_dir.join("llm"),
        config.speech.models_dir.clone(),
        std::path::PathBuf::from("models").join("llm"),
    ];
    if let Some(parent) = config.reasoning.model_path.parent()
        && !parent.as_os_str().is_empty()
    {
        scan_dirs.push(parent.to_path_buf());
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(exe_dir) = exe.parent()
    {
        scan_dirs.push(exe_dir.join("models").join("llm"));
        if let Some(target_dir) = exe_dir.parent()
            && target_dir
                .file_name()
                .is_some_and(|n| n.eq_ignore_ascii_case("target"))
            && let Some(repo_root) = target_dir.parent()
        {
            scan_dirs.push(repo_root.join("models").join("llm"));
        }
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        scan_dirs.push(
            std::path::PathBuf::from(local)
                .join("VCA")
                .join("models")
                .join("llm"),
        );
    }

    let mut seen_gguf = std::collections::HashSet::new();
    for dir in scan_dirs {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            if path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("gguf"))
            {
                let norm = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if norm.is_empty() || !seen_gguf.insert(norm) {
                    continue;
                }
                let key = path.to_string_lossy().to_string();
                let size_bytes = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                let is_configured = config.reasoning.enabled
                    && config.reasoning.backend == ReasoningBackend::LlamaServer
                    && config.reasoning.model_path == path;
                let file_name = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("model.gguf")
                    .to_string();
                let is_loaded = is_configured && reasoning_ready;
                models.push(DiscoveredModelInfo {
                    id: key,
                    display_name: file_name,
                    kind: ManagedModelKind::Gguf,
                    size_label: fmt_bytes_human(size_bytes),
                    is_configured,
                    is_loaded,
                    is_loading: false,
                    detail: if is_loaded {
                        "Active • llama-server".to_string()
                    } else if is_configured {
                        "Configured".to_string()
                    } else {
                        "On disk".to_string()
                    },
                });
            }
        }
    }

    (ollama_running, models)
}

/// Spawns the shared VCA runtime coordinator on the active Tokio runtime.
/// Used cleanly by both CLI (`vca listen`) and Win32 GUI/Tray.
#[allow(clippy::too_many_arguments)]
pub fn spawn_vca_runtime<P, A>(
    platform: Arc<P>,
    audio: Arc<A>,
    browser: Arc<BrowserController>,
    registry: ApplicationRegistry,
    config: VcaConfig,
    worker: SpeechPipelineWorker,
    reasoning_override: Option<Arc<dyn ReasoningProvider>>,
    initial_diagnostics: FirstRunDiagnostics,
    dictation_hook: Option<Arc<dyn Fn(bool) + Send + Sync>>,
    hotkey_hook: Option<Box<dyn std::any::Any + Send>>,
) -> RunningVcaRuntime
where
    P: PlatformAutomation + 'static,
    A: AudioCaptureBackend + 'static,
{
    let mut effective_config = config;
    let mut effective_diag = initial_diagnostics;
    if reasoning_override.is_none()
        && effective_config.reasoning.enabled
        && effective_config.reasoning.backend == ReasoningBackend::LlamaServer
        && effective_config.reasoning.model_path.as_os_str().is_empty()
    {
        let fallback_ollama = if !effective_config.reasoning.ollama_model.trim().is_empty() {
            Some(effective_config.reasoning.ollama_model.clone())
        } else {
            effective_diag
                .models
                .iter()
                .find(|m| m.kind == ManagedModelKind::Ollama && m.is_loaded)
                .map(|m| m.id.clone())
        };
        if let Some(ollama_id) = fallback_ollama {
            effective_config.reasoning.backend = ReasoningBackend::Ollama;
            effective_config.reasoning.ollama_model = ollama_id.clone();
            effective_diag.reasoning_backend = "ollama".to_string();
            effective_diag.reasoning_model = ollama_id.clone();
            for m in &mut effective_diag.models {
                if m.kind == ManagedModelKind::Ollama && m.id == ollama_id {
                    m.is_configured = true;
                    if m.is_loaded {
                        effective_diag.reasoning_ready = true;
                        effective_diag.reasoning_status = format!("Ready (ollama: {ollama_id})");
                    }
                }
            }
        } else {
            effective_config.reasoning.enabled = false;
            effective_diag.reasoning_enabled = false;
            effective_diag.reasoning_ready = false;
            effective_diag.reasoning_status =
                "Disabled (no GGUF/Ollama model selected; click Use below)".to_string();
        }
    }

    let (cmd_tx, mut cmd_rx) = mpsc::channel::<RuntimeCommand>(COMMAND_CHANNEL_CAPACITY);
    let (events_tx, events_rx) = mpsc::channel::<RuntimeEvent>(EVENT_CHANNEL_CAPACITY);
    let snapshot = Arc::new(Mutex::new(RuntimeSnapshot::new(
        &effective_config,
        effective_diag,
    )));
    let accepting = Arc::new(AtomicBool::new(true));
    let wake_ui: UiWakeSlot = Arc::new(Mutex::new(None));
    let mic_level_cb: Arc<Mutex<Option<MicLevelCallback>>> = Arc::new(Mutex::new(None));
    let hotkey_reloader: Arc<Mutex<Option<HotkeyReloader>>> = Arc::new(Mutex::new(None));
    let shutdown_notify = Arc::new(tokio::sync::Notify::new());

    let mut session = VcaSession::new_with_browser(
        platform,
        effective_config.clone(),
        registry.clone(),
        Arc::clone(&browser),
    );
    let tts = Arc::new(
        crate::speech::LocalTtsController::new_system_with_models_dir(
            &effective_config.speech.models_dir,
        ),
    );
    if effective_config.speech.enabled && effective_config.speech.preload_on_startup {
        tts.warm_up_async();
    }
    session.engine.set_tts(Some(Arc::clone(&tts)));
    let _ = session.load_user_preferences(None);
    if let Some(provider) = reasoning_override {
        session.set_reasoning_provider(Some(provider));
    } else if effective_config.reasoning.enabled {
        let provider = build_reasoning_provider(effective_config.reasoning.clone());
        session.set_reasoning_provider(Some(provider));
    }

    let cancellation = session.cancellation.clone();
    let latest_reasoning: Arc<Mutex<Option<Arc<dyn ReasoningProvider>>>> =
        Arc::new(Mutex::new(session.reasoning_provider().cloned()));
    let latest_config = Arc::new(Mutex::new(session.config.clone()));

    let handle = VcaRuntimeHandle {
        cmd_tx,
        snapshot: Arc::clone(&snapshot),
        accepting: Arc::clone(&accepting),
        wake_ui: Arc::clone(&wake_ui),
        mic_level_cb: Arc::clone(&mic_level_cb),
        hotkey_reloader: Arc::clone(&hotkey_reloader),
        shutdown_notify: Arc::clone(&shutdown_notify),
        cancellation: cancellation.clone(),
        tts: Some(Arc::clone(&tts)),
    };

    let snap_ref = Arc::clone(&snapshot);
    let accept_ref = Arc::clone(&accepting);
    let wake_ref = Arc::clone(&wake_ui);
    let mic_cb_ref = Arc::clone(&mic_level_cb);
    let hk_reloader_ref = Arc::clone(&hotkey_reloader);
    let shutdown_ref = Arc::clone(&shutdown_notify);
    let registry_ref = Arc::new(Mutex::new(registry.clone()));

    let join_handle = tokio::spawn(async move {
        type SttJoinHandle = tokio::task::JoinHandle<Result<SpeechJobOutcome, SpeechError>>;
        enum PendingExecOutcome {
            Utterance {
                transcript: String,
                result: Result<TaskReport, String>,
            },
            VoiceCycle(Box<VoiceCycleResult>),
        }
        enum SupersededExecMode {
            Cancel(String),
            InterruptForPtt,
        }
        type ExecJoinHandle<P, A> =
            tokio::task::JoinHandle<(VoicePipelineCoordinator<P, A>, PendingExecOutcome)>;

        fn is_deferred_voice_or_exec_cmd(cmd: &RuntimeCommand) -> bool {
            matches!(
                cmd,
                RuntimeCommand::StartListening
                    | RuntimeCommand::StopListening
                    | RuntimeCommand::SubmitUtterance(_)
                    | RuntimeCommand::RespondConfirmation { .. }
            )
        }

        let mut _hotkey_guard = hotkey_hook;
        let mut coord: Option<VoicePipelineCoordinator<P, A>> =
            Some(VoicePipelineCoordinator::new(session, audio, worker));
        let mut pending_stt: Option<(PreparedSpeechRelease, SttJoinHandle)> = None;
        let mut pending_exec: Option<(u64, ExecJoinHandle<P, A>)> = None;
        let mut exec_epoch: u64 = 0;
        let mut cancelled_until_epoch: u64 = 0;
        let mut superseded_mode: Option<SupersededExecMode> = None;
        let mut pending_cancel_started_at: Option<Instant> = None;
        let mut deferred_cmds: VecDeque<RuntimeCommand> = VecDeque::new();
        let mut active_load_cancel: Option<CancellationController> = None;
        let speech_load_seq = Arc::new(AtomicU64::new(0));
        let mut pending_speech_load: Option<tokio::task::JoinHandle<()>> = None;

        // Warm optional LLM in background if configured; failure never blocks deterministic commands.
        if let Some(ref c) = coord
            && let Some(provider) = c.session.reasoning_provider().cloned()
            && c.session.config.reasoning.warm_up
        {
            active_load_cancel = Some(spawn_reasoning_model_load(
                Arc::clone(&snap_ref),
                events_tx.clone(),
                Arc::clone(&wake_ref),
                provider,
                c.session.config.reasoning.clone(),
                true,
            ));
        }

        let mut active_cmd: Option<RuntimeCommand> = None;
        let mut mic_level_interval = tokio::time::interval(Duration::from_millis(66));
        mic_level_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            if !accept_ref.load(Ordering::Acquire) {
                break;
            }
            if active_cmd.is_none() && coord.is_some() {
                active_cmd = deferred_cmds.pop_front();
            }

            let cmd = if let Some(queued) = active_cmd.take() {
                queued
            } else {
                tokio::select! {
                    biased;

                    _ = shutdown_ref.notified() => {
                        break;
                    }

                    cmd_opt = cmd_rx.recv() => {
                        let Some(cmd) = cmd_opt else {
                            break;
                        };
                        cmd
                    }

                    _ = mic_level_interval.tick(), if coord.as_ref().is_some_and(|c| c.is_capturing()) => {
                        if let Some(ref c) = coord {
                            let next = c.active_audio_level().clamp(0.0, 1.0);
                            let mut changed = false;
                            {
                                let mut s = snap_ref.lock().unwrap_or_else(|p| p.into_inner());
                                if (next - s.mic_level).abs() > 0.01 {
                                    s.mic_level = next;
                                    changed = true;
                                }
                            }
                            if changed {
                                let cb = mic_cb_ref.lock().unwrap_or_else(|p| p.into_inner()).clone();
                                if let Some(f) = cb {
                                    f(next);
                                } else {
                                    notify_ui(&wake_ref);
                                }
                            }
                        }
                        continue;
                    }

                    exec_res = async {
                        match pending_exec.as_mut() {
                            Some((_, handle)) => handle.await,
                            None => std::future::pending().await,
                        }
                    }, if pending_exec.is_some() => {
                        if let Some((finished_epoch, _)) = pending_exec.take() {
                            match exec_res {
                                Ok((mut returned_coord, outcome)) => {
                                    if finished_epoch <= cancelled_until_epoch {
                                        match superseded_mode.take() {
                                            Some(SupersededExecMode::Cancel(reason)) => {
                                                let _ = returned_coord.on_cancel(&reason);
                                                if let Some(cancel_t0) = pending_cancel_started_at.take() {
                                                    let mut s = snap_ref.lock().unwrap_or_else(|p| p.into_inner());
                                                    s.voice_telemetry.last_cancel_latency_ms =
                                                        Some(cancel_t0.elapsed().as_secs_f64() * 1000.0);
                                                }
                                            }
                                            Some(SupersededExecMode::InterruptForPtt) => {
                                                pending_cancel_started_at = None;
                                                let _ = returned_coord
                                                    .session
                                                    .cancellation
                                                    .begin_task(Some("interrupted by push-to-talk"));
                                            }
                                            None => {
                                                pending_cancel_started_at = None;
                                            }
                                        }
                                    } else {
                                        superseded_mode = None;
                                        pending_cancel_started_at = None;
                                        if let Some(cb) = &dictation_hook {
                                            cb(returned_coord.session.state_machine.is_dictating());
                                        }
                                        match outcome {
                                            PendingExecOutcome::Utterance { transcript, result } => {
                                                apply_utterance_result(
                                                    &snap_ref,
                                                    &events_tx,
                                                    &wake_ref,
                                                    &returned_coord.session,
                                                    &transcript,
                                                    result,
                                                );
                                            }
                                            PendingExecOutcome::VoiceCycle(res) => {
                                                apply_voice_cycle_result(
                                                    &snap_ref,
                                                    &events_tx,
                                                    &wake_ref,
                                                    &returned_coord.session,
                                                    *res,
                                                );
                                            }
                                        }
                                    }
                                    coord = Some(returned_coord);
                                }
                                Err(err) => {
                                    let msg = format!(
                                        "runtime execution task terminated unexpectedly: {err}"
                                    );
                                    let mut s = snap_ref.lock().unwrap_or_else(|p| p.into_inner());
                                    s.listening = false;
                                    s.mic_level = 0.0;
                                    s.pending_confirmation = None;
                                    s.push_error("runtime", &msg);
                                    s.push_activity(RuntimePhase::Failed, &msg);
                                    drop(s);
                                    emit_event(
                                        &events_tx,
                                        &wake_ref,
                                        RuntimeEvent::ErrorReported {
                                            source: "runtime".into(),
                                            message: msg,
                                        },
                                    );
                                    break;
                                }
                            }
                        }
                        continue;
                    }

                    join_res = async {
                        match pending_stt.as_mut() {
                            Some((_, handle)) => handle.await,
                            None => std::future::pending().await,
                        }
                    }, if pending_stt.is_some() && pending_exec.is_none() => {
                        let transcription_done_at = Instant::now();
                        if let Some((release, _)) = pending_stt.take()
                            && let Some(mut c) = coord.take()
                        {
                            {
                                let mut s = snap_ref.lock().unwrap_or_else(|p| p.into_inner());
                                s.current_step = "Interpreting recognized transcript".to_string();
                                s.push_activity(RuntimePhase::Interpreting, "Interpreting command...");
                            }
                            emit_event(
                                &events_tx,
                                &wake_ref,
                                RuntimeEvent::StateUpdated(RuntimePhase::Interpreting),
                            );

                            let job_res = match join_res {
                                Ok(res) => res,
                                Err(err) => Err(SpeechError::InferenceFailure(format!(
                                    "speech worker task failed: {err}"
                                ))),
                            };
                            exec_epoch = exec_epoch.saturating_add(1);
                            let epoch = exec_epoch;
                            let handle = tokio::spawn(async move {
                                let res = c
                                    .finish_ptt_release(release, job_res, transcription_done_at)
                                    .await;
                                (
                                    c,
                                    PendingExecOutcome::VoiceCycle(Box::new(res)),
                                )
                            });
                            pending_exec = Some((epoch, handle));
                        }
                        continue;
                    }
                }
            };

            match cmd {
                RuntimeCommand::Shutdown => {
                    break;
                }

                RuntimeCommand::CancelActive(reason) => {
                    let t_cancel = Instant::now();
                    let _ = tts.stop();
                    let _ = cancellation.cancel_active(&reason);
                    if let Some((_, handle)) = pending_stt.take() {
                        handle.abort();
                    }
                    deferred_cmds.retain(|c| !is_deferred_voice_or_exec_cmd(c));
                    if let Some(ref mut c) = coord {
                        let _ = c.on_cancel(&reason);
                        pending_cancel_started_at = None;
                    } else if pending_exec.is_some() {
                        cancelled_until_epoch = exec_epoch;
                        superseded_mode = Some(SupersededExecMode::Cancel(reason.clone()));
                        pending_cancel_started_at = Some(t_cancel);
                    }
                    if let Some(cb) = &dictation_hook {
                        cb(false);
                    }
                    let cancel_ms = t_cancel.elapsed().as_secs_f64() * 1000.0;
                    let mut s = snap_ref.lock().unwrap_or_else(|p| p.into_inner());
                    s.listening = false;
                    s.mic_level = 0.0;
                    s.dictating = false;
                    s.live_transcript.clear();
                    s.interpreted_command.clear();
                    s.pending_confirmation = None;
                    s.voice_telemetry.cancelled_count =
                        s.voice_telemetry.cancelled_count.saturating_add(1);
                    s.voice_telemetry.last_cancel_latency_ms = Some(cancel_ms);
                    s.current_step = format!("Cancelled ({reason})");
                    s.push_activity(RuntimePhase::Cancelled, format!("Cancelled: {reason}"));
                    drop(s);
                    notify_mic_level_reset(&mic_cb_ref);
                    emit_event(
                        &events_tx,
                        &wake_ref,
                        RuntimeEvent::StateUpdated(RuntimePhase::Cancelled),
                    );
                }

                RuntimeCommand::ClearTaskContext => {
                    let _ = tts.stop();
                    let _ = cancellation.cancel_active("user cleared task context");
                    if pending_exec.is_some() && coord.is_none() {
                        cancelled_until_epoch = exec_epoch;
                        superseded_mode = Some(SupersededExecMode::Cancel(
                            "user cleared task context".into(),
                        ));
                        deferred_cmds.retain(|c| {
                            !is_deferred_voice_or_exec_cmd(c)
                                && !matches!(c, RuntimeCommand::ClearTaskContext)
                        });
                        deferred_cmds.push_back(RuntimeCommand::ClearTaskContext);
                    } else if let Some(ref mut c) = coord {
                        if let Some((_, handle)) = pending_stt.take() {
                            handle.abort();
                        }
                        deferred_cmds.retain(|c| !is_deferred_voice_or_exec_cmd(c));
                        c.session.clear_task_context();
                        if let Some(cb) = &dictation_hook {
                            cb(false);
                        }
                        let mut s = snap_ref.lock().unwrap_or_else(|p| p.into_inner());
                        sync_session_metadata(&mut s, &c.session);
                        s.listening = false;
                        s.mic_level = 0.0;
                        s.dictating = false;
                        s.live_transcript.clear();
                        s.interpreted_command.clear();
                        s.pending_confirmation = None;
                        s.last_error = None;
                        s.current_workflow = "None".to_string();
                        s.current_step =
                            "Task context cleared (saved preferences intact)".to_string();
                        s.push_activity(
                            RuntimePhase::Idle,
                            "Cleared task & extracted context (saved preferences preserved)",
                        );
                        drop(s);
                        notify_mic_level_reset(&mic_cb_ref);
                        emit_event(
                            &events_tx,
                            &wake_ref,
                            RuntimeEvent::StateUpdated(RuntimePhase::Idle),
                        );
                    }
                }

                RuntimeCommand::ClearConversation => {
                    let _ = tts.stop();
                    let _ = cancellation.cancel_active("user cleared conversation");
                    if pending_exec.is_some() && coord.is_none() {
                        cancelled_until_epoch = exec_epoch;
                        superseded_mode = Some(SupersededExecMode::Cancel(
                            "user cleared conversation".into(),
                        ));
                        deferred_cmds.retain(|c| {
                            !is_deferred_voice_or_exec_cmd(c)
                                && !matches!(
                                    c,
                                    RuntimeCommand::ClearTaskContext
                                        | RuntimeCommand::ClearConversation
                                )
                        });
                        deferred_cmds.push_back(RuntimeCommand::ClearConversation);
                    } else if let Some(ref mut c) = coord {
                        if let Some((_, handle)) = pending_stt.take() {
                            handle.abort();
                        }
                        deferred_cmds.retain(|c| !is_deferred_voice_or_exec_cmd(c));
                        c.session.clear_conversation_context();
                        if let Some(cb) = &dictation_hook {
                            cb(false);
                        }
                        let mut s = snap_ref.lock().unwrap_or_else(|p| p.into_inner());
                        sync_session_metadata(&mut s, &c.session);
                        s.listening = false;
                        s.mic_level = 0.0;
                        s.dictating = false;
                        s.live_transcript.clear();
                        s.interpreted_command.clear();
                        s.pending_confirmation = None;
                        s.last_error = None;
                        s.recent_activity.clear();
                        s.recent_errors.clear();
                        s.voice_telemetry = VoiceSessionTelemetry::default();
                        s.current_workflow = "None".to_string();
                        s.current_step =
                            "Conversation cleared (saved preferences intact)".to_string();
                        s.push_activity(
                            RuntimePhase::Idle,
                            "Cleared conversation & task history (saved preferences preserved)",
                        );
                        drop(s);
                        notify_mic_level_reset(&mic_cb_ref);
                        emit_event(
                            &events_tx,
                            &wake_ref,
                            RuntimeEvent::StateUpdated(RuntimePhase::Idle),
                        );
                    }
                }

                RuntimeCommand::RefreshDiagnostics => {
                    let (cfg_snapshot, prov_snapshot, worker_loaded) = {
                        let cfg = latest_config
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .clone();
                        let prov = latest_reasoning
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .clone();
                        let loaded = coord.as_ref().is_some_and(|c| c.worker.is_loaded())
                            || snap_ref
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .diagnostics
                                .models
                                .iter()
                                .any(|m| m.kind == ManagedModelKind::Speech && m.is_loaded);
                        (cfg, prov, loaded)
                    };
                    let reg_snapshot = registry_ref
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .clone();
                    let mut diag = collect_first_run_diagnostics(
                        &cfg_snapshot,
                        &reg_snapshot,
                        prov_snapshot,
                        true,
                    )
                    .await;
                    let speech_loading = pending_speech_load
                        .as_ref()
                        .is_some_and(|h| !h.is_finished());
                    if !speech_loading {
                        sync_speech_diagnostics_rows(&mut diag, worker_loaded);
                    }
                    let mut s = snap_ref.lock().unwrap_or_else(|p| p.into_inner());
                    if s.loading_model_label.is_some() && active_load_cancel.is_some() {
                        mark_configured_reasoning_loading(&mut diag, &cfg_snapshot.reasoning);
                    }
                    s.diagnostics = diag;
                    let phase = s.phase;
                    s.push_activity(phase, "Refreshed subsystem & model status");
                    emit_event(&events_tx, &wake_ref, RuntimeEvent::DiagnosticsUpdated);
                }

                RuntimeCommand::PreviewTts { text } => {
                    const DEFAULT_PREVIEW: &str =
                        "Voice control agent audio check. Your local voice engine is ready.";
                    let sample = text
                        .as_deref()
                        .map(str::trim)
                        .filter(|t| !t.is_empty())
                        .unwrap_or(DEFAULT_PREVIEW)
                        .to_string();
                    let tts_preview = Arc::clone(&tts);
                    let snap_preview = Arc::clone(&snap_ref);
                    let events_preview = events_tx.clone();
                    let wake_preview = Arc::clone(&wake_ref);
                    tokio::spawn(async move {
                        let tts_worker = Arc::clone(&tts_preview);
                        let res =
                            tokio::task::spawn_blocking(move || tts_worker.preview_voice(&sample))
                                .await;
                        match res {
                            Ok(Ok(_)) => {
                                let mut s = snap_preview.lock().unwrap_or_else(|p| p.into_inner());
                                s.tts_status = tts_preview.status();
                                let phase = s.phase;
                                s.push_activity(phase, "Played local voice preview");
                                drop(s);
                                emit_event(
                                    &events_preview,
                                    &wake_preview,
                                    RuntimeEvent::StateUpdated(phase),
                                );
                            }
                            Ok(Err(err)) => {
                                let mut s = snap_preview.lock().unwrap_or_else(|p| p.into_inner());
                                s.tts_status = tts_preview.status();
                                let phase = s.phase;
                                s.push_error("tts", &err);
                                s.push_activity(phase, format!("Voice preview failed: {err}"));
                                drop(s);
                                emit_event(
                                    &events_preview,
                                    &wake_preview,
                                    RuntimeEvent::ErrorReported {
                                        source: "tts".into(),
                                        message: err,
                                    },
                                );
                            }
                            Err(join_err) => {
                                let msg = format!("voice preview task failed: {join_err}");
                                let mut s = snap_preview.lock().unwrap_or_else(|p| p.into_inner());
                                s.tts_status = tts_preview.status();
                                let phase = s.phase;
                                s.push_error("tts", &msg);
                                s.push_activity(phase, &msg);
                                drop(s);
                                emit_event(
                                    &events_preview,
                                    &wake_preview,
                                    RuntimeEvent::ErrorReported {
                                        source: "tts".into(),
                                        message: msg,
                                    },
                                );
                            }
                        }
                    });
                }

                other if coord.is_none() => {
                    if matches!(other, RuntimeCommand::StartListening) {
                        let tts_stop = Arc::clone(&tts);
                        drop(tokio::task::spawn_blocking(move || {
                            let _ = tts_stop.stop();
                        }));
                        let _ = cancellation.cancel_active("interrupted by push-to-talk");
                        if let Some((_, handle)) = pending_stt.take() {
                            handle.abort();
                        }
                        if pending_exec.is_some() {
                            cancelled_until_epoch = exec_epoch;
                            if superseded_mode.is_none() {
                                superseded_mode = Some(SupersededExecMode::InterruptForPtt);
                            }
                        }
                        deferred_cmds.retain(|c| !is_deferred_voice_or_exec_cmd(c));
                    }
                    if deferred_cmds.len() < COMMAND_CHANNEL_CAPACITY {
                        deferred_cmds.push_back(other);
                    }
                }

                RuntimeCommand::StartListening => {
                    let tts_stop = Arc::clone(&tts);
                    drop(tokio::task::spawn_blocking(move || {
                        let _ = tts_stop.stop();
                    }));
                    if let Some((_, old)) = pending_stt.take() {
                        old.abort();
                    }
                    let Some(ref mut c) = coord else {
                        continue;
                    };
                    match c.on_ptt_pressed() {
                        VoiceCycleResult::CaptureStarted {
                            press_to_capture_ms,
                        } => {
                            let mut s = snap_ref.lock().unwrap_or_else(|p| p.into_inner());
                            s.listening = true;
                            s.last_error = None;
                            s.live_transcript.clear();
                            s.interpreted_command.clear();
                            s.selected_target = "None".to_string();
                            s.pipeline_stage = "Listening for speech".to_string();
                            s.voice_telemetry.press_count =
                                s.voice_telemetry.press_count.saturating_add(1);
                            s.voice_telemetry.last_press_to_audio_start_ms =
                                Some(press_to_capture_ms);
                            s.current_step = "Recording microphone input".to_string();
                            s.push_activity(RuntimePhase::Listening, "Listening...");
                            emit_event(
                                &events_tx,
                                &wake_ref,
                                RuntimeEvent::StateUpdated(RuntimePhase::Listening),
                            );
                        }
                        VoiceCycleResult::RecoveredError { message } => {
                            let mut s = snap_ref.lock().unwrap_or_else(|p| p.into_inner());
                            s.listening = false;
                            s.mic_level = 0.0;
                            s.live_transcript.clear();
                            s.voice_telemetry.press_count =
                                s.voice_telemetry.press_count.saturating_add(1);
                            s.voice_telemetry.recognition_error_count =
                                s.voice_telemetry.recognition_error_count.saturating_add(1);
                            s.current_step = "Microphone unavailable".to_string();
                            s.push_error("audio", &message);
                            s.push_activity(
                                RuntimePhase::Failed,
                                format!("Audio error: {message}"),
                            );
                            drop(s);
                            notify_mic_level_reset(&mic_cb_ref);
                            emit_event(
                                &events_tx,
                                &wake_ref,
                                RuntimeEvent::ErrorReported {
                                    source: "audio".into(),
                                    message,
                                },
                            );
                        }
                        _ => {}
                    }
                }

                RuntimeCommand::StopListening => {
                    let Some(ref mut c) = coord else {
                        continue;
                    };
                    match c.begin_ptt_release() {
                        Ok(mut prepared) => {
                            {
                                let mut s = snap_ref.lock().unwrap_or_else(|p| p.into_inner());
                                s.listening = false;
                                s.mic_level = 0.0;
                                s.live_transcript.clear();
                                s.pipeline_stage = "Recognizing speech".to_string();
                                s.current_step = "Running VAD & speech recognition".to_string();
                                s.push_activity(RuntimePhase::Recognizing, "Recognizing speech...");
                            }
                            notify_mic_level_reset(&mic_cb_ref);
                            emit_event(
                                &events_tx,
                                &wake_ref,
                                RuntimeEvent::StateUpdated(RuntimePhase::Recognizing),
                            );

                            let (samples, format) = prepared.take_audio();
                            let token = prepared.clone_token();
                            let worker = Arc::clone(&c.worker);
                            let handle = tokio::spawn(async move {
                                worker.process_audio(samples, format, token).await
                            });
                            pending_stt = Some((prepared, handle));
                        }
                        Err(res) => {
                            if let Some(cb) = &dictation_hook {
                                cb(c.session.state_machine.is_dictating());
                            }
                            {
                                let mut s = snap_ref.lock().unwrap_or_else(|p| p.into_inner());
                                s.mic_level = 0.0;
                            }
                            notify_mic_level_reset(&mic_cb_ref);
                            apply_voice_cycle_result(
                                &snap_ref, &events_tx, &wake_ref, &c.session, res,
                            );
                        }
                    }
                }

                RuntimeCommand::SubmitUtterance(text) => {
                    let clean = text.trim().to_string();
                    if clean.is_empty() {
                        continue;
                    }
                    let Some(mut c) = coord.take() else {
                        continue;
                    };
                    let is_dict = c.session.state_machine.is_dictating();
                    let display_transcript = if is_dict {
                        format!(
                            "Dictation input ({} chars, redacted)",
                            clean.chars().count()
                        )
                    } else {
                        clean.clone()
                    };
                    let pre_intent = DeterministicParser::parse_with_dictation(
                        &clean,
                        is_dict,
                        &c.session.config.dictation,
                        &c.session.context,
                        &c.session.registry,
                        &c.session.config.general.default_browser,
                    );
                    {
                        let mut s = snap_ref.lock().unwrap_or_else(|p| p.into_inner());
                        s.live_transcript = display_transcript.clone();
                        s.last_error = None;
                        s.current_step = "Interpreting command".to_string();
                        s.push_activity(
                            RuntimePhase::Interpreting,
                            if is_dict {
                                display_transcript.clone()
                            } else {
                                format!("Command: \"{clean}\"")
                            },
                        );
                        let desc = format_parsed_intent(&pre_intent);
                        let tgt = infer_intent_target(
                            &pre_intent,
                            &c.session.context,
                            &c.session.registry,
                        );
                        s.interpreted_command = desc.clone();
                        s.selected_target = tgt;
                        s.pipeline_stage = if is_dict {
                            "STT OK -> Dictation Mode".to_string()
                        } else {
                            "STT OK -> Intent Parsed -> Executing".to_string()
                        };
                        s.current_step = "Executing actions".to_string();
                        s.push_activity(RuntimePhase::Executing, format!("Executing: {desc}"));
                    }
                    emit_event(
                        &events_tx,
                        &wake_ref,
                        RuntimeEvent::StateUpdated(RuntimePhase::Executing),
                    );

                    exec_epoch = exec_epoch.saturating_add(1);
                    let epoch = exec_epoch;
                    let handle = tokio::spawn(async move {
                        let res = c.session.handle_utterance(&clean).await;
                        (
                            c,
                            PendingExecOutcome::Utterance {
                                transcript: clean,
                                result: res,
                            },
                        )
                    });
                    pending_exec = Some((epoch, handle));
                }

                RuntimeCommand::RespondConfirmation {
                    workflow_id,
                    generation,
                    approved,
                } => {
                    let Some(mut c) = coord.take() else {
                        continue;
                    };
                    let reply = if approved { "yes" } else { "cancel" };
                    let valid_match = c
                        .session
                        .pending_confirmation_generation()
                        .is_some_and(|(wid, wf_gen)| wid.0 == workflow_id && wf_gen == generation);
                    if !valid_match {
                        let msg = format!(
                            "confirmation wf#{workflow_id} gen#{generation} is stale or no longer pending"
                        );
                        let mut s = snap_ref.lock().unwrap_or_else(|p| p.into_inner());
                        s.pending_confirmation = None;
                        s.push_error("confirmation", &msg);
                        s.push_activity(RuntimePhase::Cancelled, &msg);
                        emit_event(
                            &events_tx,
                            &wake_ref,
                            RuntimeEvent::ErrorReported {
                                source: "confirmation".into(),
                                message: msg,
                            },
                        );
                        coord = Some(c);
                        continue;
                    }
                    let Some(tok) = c.session.pending_confirmation_token() else {
                        coord = Some(c);
                        continue;
                    };
                    {
                        let mut s = snap_ref.lock().unwrap_or_else(|p| p.into_inner());
                        s.pending_confirmation = None;
                        s.current_step = if approved {
                            "Executing confirmed step".into()
                        } else {
                            "Cancelling unapproved step".into()
                        };
                        s.push_activity(
                            if approved {
                                RuntimePhase::Executing
                            } else {
                                RuntimePhase::Cancelled
                            },
                            if approved {
                                "User approved confirmation"
                            } else {
                                "User denied confirmation"
                            },
                        );
                    }
                    exec_epoch = exec_epoch.saturating_add(1);
                    let epoch = exec_epoch;
                    let reply_owned = reply.to_string();
                    let handle = tokio::spawn(async move {
                        let res = c
                            .session
                            .authorize_confirmation_with_token(&reply_owned, &tok)
                            .await;
                        (
                            c,
                            PendingExecOutcome::Utterance {
                                transcript: reply_owned,
                                result: res,
                            },
                        )
                    });
                    pending_exec = Some((epoch, handle));
                }

                RuntimeCommand::FinishDictation => {
                    if let Some((_, handle)) = pending_stt.take() {
                        handle.abort();
                        let _ = cancellation.cancel_active("dictation exit aborted pending speech");
                    }
                    let Some(ref mut c) = coord else {
                        continue;
                    };
                    c.on_finish_dictation_hotkey();
                    if let Some(cb) = &dictation_hook {
                        cb(c.session.state_machine.is_dictating());
                    }
                    let mut s = snap_ref.lock().unwrap_or_else(|p| p.into_inner());
                    s.dictating = c.session.state_machine.is_dictating();
                    s.live_transcript.clear();
                    s.push_activity(RuntimePhase::Idle, "Exited dictation mode");
                    emit_event(
                        &events_tx,
                        &wake_ref,
                        RuntimeEvent::StateUpdated(RuntimePhase::Idle),
                    );
                }

                RuntimeCommand::ActivateModel { kind, id, persist } => {
                    let Some(ref mut c) = coord else {
                        continue;
                    };
                    match kind {
                        ManagedModelKind::Speech => {
                            c.session.config.speech.enabled = true;
                            c.session.config.speech.moonshine_variant = id.clone();
                            *latest_config.lock().unwrap_or_else(|p| p.into_inner()) =
                                c.session.config.clone();
                            let my_seq = speech_load_seq.fetch_add(1, Ordering::AcqRel) + 1;
                            if let Some(prev_h) = pending_speech_load.take() {
                                prev_h.abort();
                            }
                            pending_speech_load = Some(spawn_speech_model_load(
                                Arc::clone(&snap_ref),
                                events_tx.clone(),
                                Arc::clone(&wake_ref),
                                Arc::clone(&c.worker),
                                c.session.config.clone(),
                                c.session.registry.clone(),
                                c.session.reasoning_provider().cloned(),
                                Arc::clone(&speech_load_seq),
                                my_seq,
                                persist,
                            ));
                        }
                        ManagedModelKind::Ollama | ManagedModelKind::Gguf => {
                            if let Some(prev) = active_load_cancel.take() {
                                let _ = prev.cancel_active("superseded by new model selection");
                            }
                            if let Some(old_provider) = c.session.reasoning_provider().cloned() {
                                let _ = old_provider.shutdown().await;
                            }
                            c.session.config.reasoning.enabled = true;
                            if kind == ManagedModelKind::Ollama {
                                c.session.config.reasoning.backend = ReasoningBackend::Ollama;
                                c.session.config.reasoning.ollama_model = id.clone();
                            } else {
                                c.session.config.reasoning.backend = ReasoningBackend::LlamaServer;
                                c.session.config.reasoning.model_path =
                                    std::path::PathBuf::from(&id);
                            }
                            if persist {
                                let save_path = resolve_user_config_save_path(None);
                                let _ = save_vca_config_to(&save_path, &c.session.config);
                            }
                            let p = build_reasoning_provider(c.session.config.reasoning.clone());
                            c.session.set_reasoning_provider(Some(Arc::clone(&p)));
                            *latest_config.lock().unwrap_or_else(|p| p.into_inner()) =
                                c.session.config.clone();
                            *latest_reasoning.lock().unwrap_or_else(|p| p.into_inner()) =
                                Some(Arc::clone(&p));
                            {
                                let mut s = snap_ref.lock().unwrap_or_else(|p| p.into_inner());
                                s.active_config = c.session.config.clone();
                            }
                            active_load_cancel = Some(spawn_reasoning_model_load(
                                Arc::clone(&snap_ref),
                                events_tx.clone(),
                                Arc::clone(&wake_ref),
                                p,
                                c.session.config.reasoning.clone(),
                                false,
                            ));
                        }
                    }
                }

                RuntimeCommand::OffloadModel { kind, id, persist } => {
                    let Some(ref mut c) = coord else {
                        continue;
                    };
                    if kind != ManagedModelKind::Speech
                        && let Some(prev) = active_load_cancel.take()
                    {
                        let _ = prev.cancel_active("model offloaded by user");
                    }
                    match kind {
                        ManagedModelKind::Speech => {
                            speech_load_seq.fetch_add(1, Ordering::AcqRel);
                            if let Some(prev_h) = pending_speech_load.take() {
                                prev_h.abort();
                            }
                            c.worker.unload_models().await;
                            let mut s = snap_ref.lock().unwrap_or_else(|p| p.into_inner());
                            s.last_error = None;
                            s.loading_model_label = None;
                            s.push_activity(
                                RuntimePhase::Idle,
                                "Offloaded speech ONNX from RAM (lazy-reloads on voice)",
                            );
                        }
                        ManagedModelKind::Ollama => {
                            let endpoint = c.session.config.reasoning.ollama_endpoint.clone();
                            let _ = unload_ollama_model(&endpoint, &id).await;
                            if c.session.config.reasoning.backend == ReasoningBackend::Ollama
                                && c.session.config.reasoning.ollama_model == id
                            {
                                if let Some(old_p) = c.session.reasoning_provider().cloned() {
                                    let _ = old_p.shutdown().await;
                                }
                                c.session.config.reasoning.enabled = false;
                                c.session.set_reasoning_provider(None);
                                *latest_reasoning.lock().unwrap_or_else(|p| p.into_inner()) = None;
                            }
                            let mut s = snap_ref.lock().unwrap_or_else(|p| p.into_inner());
                            s.last_error = None;
                            s.loading_model_label = None;
                            s.push_activity(
                                RuntimePhase::Idle,
                                format!("Offloaded Ollama model: {id}"),
                            );
                        }
                        ManagedModelKind::Gguf => {
                            if let Some(old_p) = c.session.reasoning_provider().cloned() {
                                let _ = old_p.shutdown().await;
                            }
                            c.session.config.reasoning.enabled = false;
                            c.session.set_reasoning_provider(None);
                            *latest_reasoning.lock().unwrap_or_else(|p| p.into_inner()) = None;
                            let mut s = snap_ref.lock().unwrap_or_else(|p| p.into_inner());
                            s.last_error = None;
                            s.loading_model_label = None;
                            s.push_activity(
                                RuntimePhase::Idle,
                                format!("Offloaded llama-server model: {id}"),
                            );
                        }
                    }
                    *latest_config.lock().unwrap_or_else(|p| p.into_inner()) =
                        c.session.config.clone();
                    if persist {
                        let save_path = resolve_user_config_save_path(None);
                        let _ = save_vca_config_to(&save_path, &c.session.config);
                    }
                    let mut diag = collect_first_run_diagnostics(
                        &c.session.config,
                        &c.session.registry,
                        c.session.reasoning_provider().cloned(),
                        false,
                    )
                    .await;
                    sync_speech_diagnostics_rows(&mut diag, c.worker.is_loaded());
                    {
                        let mut s = snap_ref.lock().unwrap_or_else(|p| p.into_inner());
                        s.diagnostics = diag;
                        s.active_config = c.session.config.clone();
                    }
                    emit_event(&events_tx, &wake_ref, RuntimeEvent::DiagnosticsUpdated);
                }

                RuntimeCommand::ReloadConfig(boxed_cfg) => {
                    let Some(ref mut c) = coord else {
                        continue;
                    };
                    let new_cfg = *boxed_cfg;
                    let prev_reasoning = c.session.config.reasoning.clone();
                    let prev_hotkeys = c.session.config.hotkeys.clone();
                    let reasoning_changed =
                        !reasoning_configs_equal(&new_cfg.reasoning, &prev_reasoning);
                    let hotkeys_changed = !hotkey_configs_equal(&new_cfg.hotkeys, &prev_hotkeys);

                    c.session.config = new_cfg.clone();
                    let _ = c.session.load_user_preferences(None);

                    // Reload applications.toml while preserving dynamically discovered system apps.
                    if let Ok(apps_cfg) = crate::config::load_applications_config(None) {
                        let discovered: std::collections::BTreeMap<
                            String,
                            (std::path::PathBuf, String),
                        > = c
                            .session
                            .registry
                            .apps()
                            .filter_map(|app| {
                                let exe = app.executable.clone()?;
                                let src = app.discovery_source.clone().filter(|s| s != "config")?;
                                Some((app.id.clone(), (exe, src)))
                            })
                            .collect();
                        let rebuilt = ApplicationRegistry::from_config(&apps_cfg, &discovered);
                        *registry_ref.lock().unwrap_or_else(|p| p.into_inner()) = rebuilt.clone();
                        c.session.registry = rebuilt;
                    }

                    if reasoning_changed {
                        if let Some(prev) = active_load_cancel.take() {
                            let _ = prev.cancel_active("configuration reloaded");
                        }
                        if let Some(old_provider) = c.session.reasoning_provider().cloned() {
                            let _ = old_provider.shutdown().await;
                        }
                        if new_cfg.reasoning.enabled {
                            let p = build_reasoning_provider(new_cfg.reasoning.clone());
                            c.session.set_reasoning_provider(Some(Arc::clone(&p)));
                            *latest_reasoning.lock().unwrap_or_else(|p| p.into_inner()) = Some(p);
                        } else {
                            c.session.set_reasoning_provider(None);
                            *latest_reasoning.lock().unwrap_or_else(|p| p.into_inner()) = None;
                        }
                    }

                    let mut hotkey_err: Option<String> = None;
                    if hotkeys_changed
                        && let Some(reloader) = hk_reloader_ref
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .clone()
                    {
                        // Release the previous global hook first so re-binding overlapping combos cannot conflict.
                        drop(_hotkey_guard.take());
                        match reloader(&new_cfg.hotkeys) {
                            Ok(new_guard) => {
                                _hotkey_guard = Some(new_guard);
                            }
                            Err(err) => {
                                let msg = format!("Failed to re-register global hotkeys: {err}");
                                tracing::warn!(error = %err, "hotkey reload failed");
                                hotkey_err = Some(msg);
                            }
                        }
                    }

                    *latest_config.lock().unwrap_or_else(|p| p.into_inner()) = new_cfg.clone();
                    let mut diag = collect_first_run_diagnostics(
                        &c.session.config,
                        &c.session.registry,
                        c.session.reasoning_provider().cloned(),
                        false,
                    )
                    .await;
                    sync_speech_diagnostics_rows(&mut diag, c.worker.is_loaded());
                    {
                        let mut s = snap_ref.lock().unwrap_or_else(|p| p.into_inner());
                        if !reasoning_changed
                            && s.loading_model_label.is_some()
                            && active_load_cancel.is_some()
                        {
                            mark_configured_reasoning_loading(&mut diag, &new_cfg.reasoning);
                        } else if reasoning_changed {
                            s.loading_model_label = None;
                        }
                        s.hotkeys_summary = format_hotkey_summary(&new_cfg);
                        s.diagnostics = diag;
                        s.active_config = new_cfg.clone();
                        if let Some(tts_ctrl) = c.session.engine.tts() {
                            s.tts_status = tts_ctrl.status();
                        }
                        if let Some(ref msg) = hotkey_err {
                            s.push_error("hotkeys", msg);
                            let phase = s.phase;
                            s.push_activity(phase, msg.clone());
                        } else {
                            s.last_error = None;
                            let phase = s.phase;
                            s.push_activity(phase, "Settings saved & applied");
                        }
                    }
                    if let Some(msg) = hotkey_err {
                        emit_event(
                            &events_tx,
                            &wake_ref,
                            RuntimeEvent::ErrorReported {
                                source: "hotkeys".into(),
                                message: msg,
                            },
                        );
                    }
                    emit_event(&events_tx, &wake_ref, RuntimeEvent::ConfigReloaded);
                    if reasoning_changed
                        && let Some(p) = c.session.reasoning_provider().cloned()
                        && new_cfg.reasoning.warm_up
                    {
                        active_load_cancel = Some(spawn_reasoning_model_load(
                            Arc::clone(&snap_ref),
                            events_tx.clone(),
                            Arc::clone(&wake_ref),
                            p,
                            new_cfg.reasoning,
                            false,
                        ));
                    }
                }
            }
        }

        // Execute complete ordered shutdown cleanly even if Shutdown bypassed queued commands
        accept_ref.store(false, Ordering::Release);
        let _ = tts.stop();
        let _ = cancellation.cancel_active("runtime shutdown");
        speech_load_seq.fetch_add(1, Ordering::AcqRel);
        if let Some(prev) = active_load_cancel.take() {
            let _ = prev.cancel_active("runtime shutdown");
        }
        {
            let mut s = snap_ref.lock().unwrap_or_else(|p| p.into_inner());
            s.accepting_commands = false;
            s.shutting_down = true;
            s.listening = false;
            s.mic_level = 0.0;
            s.pending_confirmation = None;
            s.push_activity(RuntimePhase::Cancelled, "Shutting down VCA runtime...");
        }
        notify_mic_level_reset(&mic_cb_ref);
        emit_event(
            &events_tx,
            &wake_ref,
            RuntimeEvent::StateUpdated(RuntimePhase::Cancelled),
        );

        if let Some((_, handle)) = pending_stt.take() {
            handle.abort();
            let _ = handle.await;
        }
        if let Some(mut speech_handle) = pending_speech_load.take() {
            tokio::select! {
                _ = &mut speech_handle => {}
                _ = tokio::time::sleep(Duration::from_millis(400)) => {
                    speech_handle.abort();
                }
            }
        }
        if let Some((_, mut exec_handle)) = pending_exec.take() {
            tokio::select! {
                joined = &mut exec_handle => {
                    if let Ok((mut c, _)) = joined {
                        let _ = c.on_cancel("runtime shutdown");
                        coord = Some(c);
                    }
                }
                _ = tokio::time::sleep(Duration::from_millis(800)) => {
                    exec_handle.abort();
                }
            }
        }
        if let Some(ref mut c) = coord {
            let _ = c.on_cancel("runtime shutdown");
        }
        drop(_hotkey_guard.take());
        browser.shutdown().await;
        let shutdown_provider = coord
            .as_ref()
            .and_then(|c| c.session.reasoning_provider().cloned())
            .or_else(|| {
                latest_reasoning
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clone()
            });
        if let Some(provider) = shutdown_provider {
            let _ = provider.shutdown().await;
        }

        // Release remaining runtime state cleanly (Steps 4b, 5, 9)
        drop(coord);
        {
            let mut s = snap_ref.lock().unwrap_or_else(|p| p.into_inner());
            s.shutting_down = false;
            s.shutdown_completed = true;
            s.push_activity(RuntimePhase::Idle, "Clean shutdown complete");
        }
        let _ = events_tx.try_send(RuntimeEvent::ShutdownCompleted);
        notify_ui(&wake_ref);
    });

    RunningVcaRuntime {
        handle,
        events_rx,
        join_handle,
    }
}

fn notify_ui(wake_ref: &UiWakeSlot) {
    let cb = wake_ref.lock().unwrap_or_else(|p| p.into_inner()).clone();
    if let Some(f) = cb {
        f();
    }
}

fn notify_mic_level_reset(mic_cb_ref: &Arc<Mutex<Option<MicLevelCallback>>>) {
    let cb = mic_cb_ref.lock().unwrap_or_else(|p| p.into_inner()).clone();
    if let Some(f) = cb {
        f(0.0);
    }
}

fn hotkey_configs_equal(a: &crate::config::HotkeyConfig, b: &crate::config::HotkeyConfig) -> bool {
    a.push_to_talk == b.push_to_talk
        && a.cancel == b.cancel
        && a.finish_dictation == b.finish_dictation
}

fn reasoning_configs_equal(
    a: &crate::config::ReasoningConfig,
    b: &crate::config::ReasoningConfig,
) -> bool {
    a.enabled == b.enabled
        && a.backend == b.backend
        && a.model_path == b.model_path
        && a.llama_server_path == b.llama_server_path
        && a.ollama_endpoint == b.ollama_endpoint
        && a.ollama_model == b.ollama_model
        && a.ollama_keep_alive == b.ollama_keep_alive
        && a.auto_start_ollama == b.auto_start_ollama
        && a.parallel_requests == b.parallel_requests
        && a.n_threads == b.n_threads
        && a.ctx_size == b.ctx_size
        && a.max_tokens == b.max_tokens
        && a.request_timeout_ms == b.request_timeout_ms
        && a.startup_timeout_ms == b.startup_timeout_ms
        && a.port == b.port
        && a.warm_up == b.warm_up
        && a.non_thinking_mode == b.non_thinking_mode
}

fn emit_event(tx: &mpsc::Sender<RuntimeEvent>, wake_ref: &UiWakeSlot, event: RuntimeEvent) {
    // Critical state changes are already mirrored atomically into `RuntimeSnapshot`.
    let _ = tx.try_send(event);
    notify_ui(wake_ref);
}

fn sync_session_metadata<P: PlatformAutomation>(s: &mut RuntimeSnapshot, session: &VcaSession<P>) {
    s.dictating = session.state_machine.is_dictating();
    let incog_now = session.browser_active_tab_incognito();
    if let Some(tts) = session.engine.tts() {
        s.tts_status = tts.status();
    }
    if incog_now {
        s.selected_target = "Browser (Incognito)".to_string();
    } else if let Some(ref active_app) = session.context.active_app {
        let label = session
            .registry
            .get_app(active_app)
            .map(|a| a.display_name.clone())
            .unwrap_or_else(|| active_app.clone());
        s.selected_target = label;
    } else if let Some(ref live_win) = session.context.live_foreground_window
        && !session.context.live_foreground_is_vca
        && !live_win.app_id.trim().is_empty()
    {
        let label = session
            .registry
            .get_app(&live_win.app_id)
            .map(|a| a.display_name.clone())
            .unwrap_or_else(|| live_win.app_id.clone());
        s.selected_target = label;
    }
    s.pending_confirmation = session
        .pending_confirmation_details()
        .map(ConfirmationPromptInfo::from_pending);

    let (has_ext, ext_src, ext_chars) = if incog_now {
        (false, None, 0)
    } else if let Some(ref ext) = session.context.last_extracted_content {
        (
            true,
            Some(ext.source_label.clone()),
            ext.sanitized_body.chars().count(),
        )
    } else {
        (false, None, 0)
    };
    s.privacy = PrivacyStatusSummary {
        local_only_inference: true,
        screen_capture_on_demand_only: true,
        clipboard_on_demand_only: true,
        browser_incognito: incog_now,
        has_extracted_content: has_ext,
        extracted_source_label: ext_src,
        extracted_chars: ext_chars,
        retained_turns: session.context.turns().len(),
        active_app: session.context.active_app.clone(),
        active_browser: session.context.active_browser.clone(),
    };

    if let Some(active_id) = session.workflows.active_workflow_id() {
        if let Some(entry) = session
            .workflows
            .history()
            .iter()
            .rev()
            .find(|e| e.workflow_id == active_id)
        {
            s.current_workflow = format!(
                "{} ({}/{} steps)",
                entry.utterance, entry.completed_steps, entry.total_steps
            );
        } else {
            s.current_workflow = format!("Active workflow #{}", active_id.0);
        }
    } else if let Some(resumable) = session.workflows.resumable_plan() {
        s.current_workflow = format!(
            "{} [Resumable {}/{}]",
            resumable.utterance,
            resumable.completed_steps(),
            resumable.steps.len()
        );
    } else if let Some(last) = session.workflows.history().back() {
        s.current_workflow = format!(
            "{} [{:?} {}/{}]",
            last.utterance, last.state, last.completed_steps, last.total_steps
        );
    } else {
        s.current_workflow = "None".to_string();
    }
}

fn apply_voice_cycle_result<P: PlatformAutomation>(
    snap_ref: &Arc<Mutex<RuntimeSnapshot>>,
    events_tx: &mpsc::Sender<RuntimeEvent>,
    wake_ref: &UiWakeSlot,
    session: &VcaSession<P>,
    res: VoiceCycleResult,
) {
    match res {
        VoiceCycleResult::Executed {
            transcript,
            report,
            telemetry,
            ..
        } => {
            {
                let mut s = snap_ref.lock().unwrap_or_else(|p| p.into_inner());
                s.voice_telemetry.record_turn(telemetry);
            }
            apply_utterance_result(
                snap_ref,
                events_tx,
                wake_ref,
                session,
                &transcript,
                Ok(report),
            );
        }
        VoiceCycleResult::UnresolvedTranscript {
            transcript,
            reason,
            telemetry,
            ..
        } => {
            {
                let mut s = snap_ref.lock().unwrap_or_else(|p| p.into_inner());
                s.voice_telemetry.record_turn(telemetry);
            }
            apply_utterance_result(
                snap_ref,
                events_tx,
                wake_ref,
                session,
                &transcript,
                Err(reason),
            );
        }
        VoiceCycleResult::NoSpeech { reason } => {
            let mut s = snap_ref.lock().unwrap_or_else(|p| p.into_inner());
            s.listening = false;
            s.mic_level = 0.0;
            s.live_transcript.clear();
            if reason.contains("no active capture") {
                s.voice_telemetry.missed_activation_count =
                    s.voice_telemetry.missed_activation_count.saturating_add(1);
            } else {
                s.voice_telemetry.no_speech_count =
                    s.voice_telemetry.no_speech_count.saturating_add(1);
            }
            sync_session_metadata(&mut s, session);
            s.pipeline_stage = "No Speech Detected".to_string();
            s.current_step = reason.clone();
            s.push_activity(RuntimePhase::Idle, format!("No speech: {reason}"));
            emit_event(
                events_tx,
                wake_ref,
                RuntimeEvent::StateUpdated(RuntimePhase::Idle),
            );
        }
        VoiceCycleResult::Cancelled { reason } => {
            let mut s = snap_ref.lock().unwrap_or_else(|p| p.into_inner());
            s.listening = false;
            s.mic_level = 0.0;
            s.live_transcript.clear();
            s.voice_telemetry.cancelled_count = s.voice_telemetry.cancelled_count.saturating_add(1);
            sync_session_metadata(&mut s, session);
            s.pipeline_stage = "Cancelled".to_string();
            s.current_step = format!("Cancelled ({reason})");
            s.push_activity(RuntimePhase::Cancelled, format!("Cancelled: {reason}"));
            emit_event(
                events_tx,
                wake_ref,
                RuntimeEvent::StateUpdated(RuntimePhase::Cancelled),
            );
        }
        VoiceCycleResult::RecoveredError { message } => {
            let mut s = snap_ref.lock().unwrap_or_else(|p| p.into_inner());
            s.listening = false;
            s.mic_level = 0.0;
            s.live_transcript.clear();
            s.voice_telemetry.recognition_error_count =
                s.voice_telemetry.recognition_error_count.saturating_add(1);
            sync_session_metadata(&mut s, session);
            s.pipeline_stage = "Speech/Mic Unavailable".to_string();
            s.current_step = "Recovered from error".to_string();
            s.push_error("voice", &message);
            s.push_activity(RuntimePhase::Failed, format!("Error: {message}"));
            emit_event(
                events_tx,
                wake_ref,
                RuntimeEvent::ErrorReported {
                    source: "voice".into(),
                    message,
                },
            );
        }
        VoiceCycleResult::CaptureStarted { .. } => {}
    }
}

fn apply_utterance_result<P: PlatformAutomation>(
    snap_ref: &Arc<Mutex<RuntimeSnapshot>>,
    events_tx: &mpsc::Sender<RuntimeEvent>,
    wake_ref: &UiWakeSlot,
    session: &VcaSession<P>,
    transcript: &str,
    result: Result<TaskReport, String>,
) {
    let mut s = snap_ref.lock().unwrap_or_else(|p| p.into_inner());
    s.listening = false;
    s.mic_level = 0.0;
    let prev_dict = s.dictating;
    sync_session_metadata(&mut s, session);
    s.live_transcript = if prev_dict && s.dictating {
        format!(
            "Dictation input ({} chars, redacted)",
            transcript.chars().count()
        )
    } else {
        transcript.to_string()
    };

    if let Some(conf) = s.pending_confirmation.clone() {
        s.pipeline_stage = "STT OK -> Intent OK -> Confirmation Required".to_string();
        s.current_step = "Awaiting user approval".to_string();
        s.push_activity(
            RuntimePhase::ConfirmationRequired,
            format!("Confirmation required: {}", conf.summary),
        );
        drop(s);
        emit_event(
            events_tx,
            wake_ref,
            RuntimeEvent::ConfirmationRequired(conf.clone()),
        );
        speak_runtime_feedback(
            session,
            &format!(
                "Confirmation needed: {}. Approve or cancel.",
                conf.proposed_action
            ),
        );
        return;
    }

    match result {
        Ok(report) if report.cancelled || report.outcomes.iter().any(|o| o.is_cancelled()) => {
            s.pipeline_stage = "STT OK -> Intent OK -> Cancelled".to_string();
            s.current_step = "Cancelled".to_string();
            s.push_activity(
                RuntimePhase::Cancelled,
                format!("Cancelled \"{transcript}\""),
            );
            drop(s);
            emit_event(
                events_tx,
                wake_ref,
                RuntimeEvent::StateUpdated(RuntimePhase::Cancelled),
            );
        }
        Ok(report) if report.blocked_reason.is_some() || report.is_blocked() => {
            let reason = report
                .blocked_reason
                .clone()
                .or_else(|| {
                    report
                        .outcomes
                        .iter()
                        .find(|o| o.is_blocked())
                        .map(|o| o.message.clone())
                })
                .unwrap_or_else(|| "Action blocked by safety policy".to_string());
            s.pipeline_stage = "STT OK -> Intent OK -> SafetyPolicy Blocked".to_string();
            s.current_step = format!("Blocked: {reason}");
            s.push_error("safety", &reason);
            s.push_activity(RuntimePhase::Blocked, format!("Blocked: {reason}"));
            drop(s);
            emit_event(
                events_tx,
                wake_ref,
                RuntimeEvent::StateUpdated(RuntimePhase::Blocked),
            );
            emit_event(
                events_tx,
                wake_ref,
                RuntimeEvent::ErrorReported {
                    source: "safety".into(),
                    message: reason.clone(),
                },
            );
            speak_runtime_feedback(session, &format!("Blocked: {reason}"));
        }
        Ok(report) if report.is_timed_out() => {
            let err = report
                .outcomes
                .iter()
                .find(|o| o.is_timed_out())
                .map(|o| o.message.clone())
                .unwrap_or_else(|| "Execution timed out".to_string());
            s.pipeline_stage = "STT OK -> Intent OK -> Timed Out".to_string();
            s.current_step = format!("Timed out: {err}");
            s.push_error("execution", &err);
            let heard = s.live_transcript.clone();
            s.push_activity(
                RuntimePhase::Failed,
                format!("Heard \"{heard}\" -> Timed out: {err}"),
            );
            drop(s);
            emit_event(
                events_tx,
                wake_ref,
                RuntimeEvent::ErrorReported {
                    source: "execution".into(),
                    message: err.clone(),
                },
            );
            speak_runtime_feedback(session, &format!("Timed out: {err}"));
        }
        Ok(report) => {
            let failed_outcome = report
                .outcomes
                .iter()
                .find(|o| !o.is_completed() && !o.is_skipped());
            let failed_msg = failed_outcome.map(|o| match &o.record.lifecycle {
                ExecutionLifecycle::Failed { error } => error.clone(),
                _ => o.message.clone(),
            });
            if matches!(
                session.state_machine.state(),
                ConversationState::WaitingForUser
            ) {
                let prompt_detail = failed_msg
                    .unwrap_or_else(|| "Clarification needed to choose target".to_string());
                s.last_error = None;
                s.pipeline_stage = "STT OK -> Clarification Needed".to_string();
                s.current_step = prompt_detail.clone();
                s.push_activity(
                    RuntimePhase::WaitingForClarification,
                    format!("Clarification needed: {prompt_detail}"),
                );
                drop(s);
                emit_event(
                    events_tx,
                    wake_ref,
                    RuntimeEvent::StateUpdated(RuntimePhase::WaitingForClarification),
                );
                speak_runtime_feedback(session, &prompt_detail);
            } else if let Some(err) = failed_msg {
                let stage = failed_outcome
                    .map(|o| classify_failed_pipeline_stage(o, &err))
                    .unwrap_or("STT OK -> Intent OK -> Execution Failed");
                s.pipeline_stage = stage.to_string();
                s.current_step = "Execution failed".to_string();
                s.push_error("execution", &err);
                let heard = s.live_transcript.clone();
                s.push_activity(
                    RuntimePhase::Failed,
                    format!("Heard \"{heard}\" -> Failed: {err}"),
                );
                drop(s);
                emit_event(
                    events_tx,
                    wake_ref,
                    RuntimeEvent::ErrorReported {
                        source: "execution".into(),
                        message: err.clone(),
                    },
                );
                speak_runtime_feedback(session, &err);
            } else {
                let last_outcome = report.outcomes.last();
                let summary = last_outcome
                    .map(|o| o.message.clone())
                    .unwrap_or_else(|| "Completed".to_string());
                let verified_ok = last_outcome.is_some_and(|o| {
                    matches!(
                        o.record.verification,
                        crate::execution::VerificationStatus::Verified { .. }
                    )
                });
                let already_spoke = last_outcome.is_some_and(|o| {
                    matches!(
                        o.record.kind,
                        ActionKind::ReadActiveWindow { .. }
                            | ActionKind::ReadAloud { .. }
                            | ActionKind::InspectOpenContext
                            | ActionKind::ReportContextSummary { .. }
                            | ActionKind::ControlReadAloud { .. }
                            | ActionKind::CancelTask { .. }
                            | ActionKind::EnterDictation { .. }
                            | ActionKind::DictationEdit { .. }
                            | ActionKind::TypeText { .. }
                    ) || match &o.record.verification {
                        crate::execution::VerificationStatus::Verified { detail } => {
                            detail.contains("spoke ") || detail.contains("speaking ")
                        }
                        _ => false,
                    }
                });
                s.pipeline_stage = if verified_ok {
                    "STT OK -> Intent OK -> Executed -> Verified".to_string()
                } else {
                    "STT OK -> Intent OK -> Dispatched".to_string()
                };
                s.current_step = summary.clone();
                let heard = s.live_transcript.clone();
                s.push_activity(
                    RuntimePhase::Completed,
                    format!("Heard \"{heard}\" -> {summary}"),
                );
                drop(s);
                emit_event(
                    events_tx,
                    wake_ref,
                    RuntimeEvent::StateUpdated(RuntimePhase::Completed),
                );
                if !already_spoke {
                    speak_runtime_feedback(session, &summary);
                }
            }
        }
        Err(err) => {
            if matches!(
                session.state_machine.state(),
                ConversationState::WaitingForUser
            ) {
                s.last_error = None;
                s.pipeline_stage = "STT OK -> Clarification Needed".to_string();
                s.current_step = err.clone();
                s.push_activity(
                    RuntimePhase::WaitingForClarification,
                    format!("Clarification needed: {err}"),
                );
                drop(s);
                emit_event(
                    events_tx,
                    wake_ref,
                    RuntimeEvent::StateUpdated(RuntimePhase::WaitingForClarification),
                );
                speak_runtime_feedback(session, &err);
                return;
            }
            s.pipeline_stage = "STT OK -> Intent/Target Resolution Failed".to_string();
            s.current_step = "Resolution failed".to_string();
            s.push_error("session", &err);
            let heard = s.live_transcript.clone();
            s.push_activity(
                RuntimePhase::Failed,
                format!("Heard \"{heard}\" -> Error: {err}"),
            );
            drop(s);
            emit_event(
                events_tx,
                wake_ref,
                RuntimeEvent::ErrorReported {
                    source: "session".into(),
                    message: err.clone(),
                },
            );
            speak_runtime_feedback(session, &err);
        }
    }
}

fn speak_runtime_feedback<P: PlatformAutomation>(session: &VcaSession<P>, raw_text: &str) {
    if session.state_machine.is_dictating()
        || session.preferences.response_style == crate::config::ResponseStyle::Silent
    {
        return;
    }
    let Some(tts) = session.engine.tts().cloned() else {
        return;
    };
    let cleaned = raw_text
        .trim()
        .trim_start_matches("Error: ")
        .trim_start_matches("Failed: ")
        .trim_start_matches("Clarification needed: ")
        .trim();
    if cleaned.is_empty() {
        return;
    }
    let max_chars = match session.preferences.response_style {
        crate::config::ResponseStyle::Silent => return,
        crate::config::ResponseStyle::Brief => 160,
        crate::config::ResponseStyle::Conversational | crate::config::ResponseStyle::Detailed => {
            260
        }
    };
    let speech_clean = crate::speech::tts::sanitize_for_speech(cleaned);
    let bounded: String = speech_clean.chars().take(max_chars).collect();
    let bounded = bounded.trim().to_string();
    if bounded.is_empty()
        || crate::safety::UntrustedDataGuard::reject_if_untrusted_or_injected(&bounded).is_err()
    {
        return;
    }
    // Offload SAPI COM speak dispatch so the async runtime loop never stalls on audio init.
    drop(tokio::task::spawn_blocking(move || {
        let _ = tts.speak_feedback(&bounded);
    }));
}

fn format_hotkey_summary(cfg: &VcaConfig) -> String {
    format!(
        "PTT: {} | Cancel: {} | End Dictation: {}",
        cfg.hotkeys.push_to_talk, cfg.hotkeys.cancel, cfg.hotkeys.finish_dictation
    )
}

fn format_parsed_intent(intent: &ParsedIntent) -> String {
    match intent {
        ParsedIntent::Actions { actions, .. } => actions
            .iter()
            .map(format_action_brief)
            .collect::<Vec<_>>()
            .join(" -> "),
        ParsedIntent::SwitchBrowser { new_browser } => {
            format!("SwitchBrowser({new_browser})")
        }
        ParsedIntent::SwitchDestination { new_destination } => {
            format!("SwitchDestination({})", new_destination.display_name())
        }
        ParsedIntent::ReferenceRequest { kind, raw } => {
            format!("Reference({kind:?}): {raw}")
        }
        ParsedIntent::NeedsClarification { message } => format!("Clarify: {message}"),
        ParsedIntent::ContinueLastTask => "ContinueLastTask".to_string(),
        ParsedIntent::ClearContext { include_history } => {
            if *include_history {
                "ClearContext(all)".to_string()
            } else {
                "ClearContext(task)".to_string()
            }
        }
        ParsedIntent::DictationText(t) => {
            format!("Dictation literal ({} chars)", t.chars().count())
        }
        ParsedIntent::Unresolved { raw } => format!("Unresolved / LLM fallback: {raw}"),
    }
}

fn reasoning_target_label(reasoning: &crate::config::ReasoningConfig) -> String {
    match reasoning.backend {
        ReasoningBackend::Ollama => reasoning.ollama_model.trim().to_string(),
        ReasoningBackend::LlamaServer => reasoning
            .model_path
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_string)
            .unwrap_or_else(|| reasoning.model_path.display().to_string()),
    }
}

fn mark_configured_reasoning_loading(
    diag: &mut FirstRunDiagnostics,
    reasoning: &crate::config::ReasoningConfig,
) {
    let target_kind = match reasoning.backend {
        ReasoningBackend::Ollama => ManagedModelKind::Ollama,
        ReasoningBackend::LlamaServer => ManagedModelKind::Gguf,
    };
    let backend_name = match reasoning.backend {
        ReasoningBackend::Ollama => "ollama",
        ReasoningBackend::LlamaServer => "llama_server",
    };
    let target_id = match reasoning.backend {
        ReasoningBackend::Ollama => reasoning.ollama_model.trim().to_string(),
        ReasoningBackend::LlamaServer => reasoning.model_path.to_string_lossy().to_string(),
    };
    let target_label = reasoning_target_label(reasoning);
    diag.reasoning_enabled = true;
    diag.reasoning_ready = false;
    diag.reasoning_backend = backend_name.to_string();
    diag.reasoning_model = target_id.clone();
    diag.reasoning_status = format!("Loading ({backend_name}: {target_label})...");

    for m in &mut diag.models {
        if m.kind != ManagedModelKind::Speech {
            let is_target = m.kind == target_kind && m.id == target_id;
            m.is_configured = is_target;
            m.is_loading = is_target;
            if is_target {
                m.is_loaded = false;
                m.detail = "Loading into RAM/iGPU...".to_string();
            } else if m.is_loaded {
                // Non-selected models might unload during load; clear stale Active label cleanly.
                m.detail = "Installed".to_string();
            }
        }
    }
}

fn sync_speech_diagnostics_rows(diag: &mut FirstRunDiagnostics, speech_loaded: bool) {
    for m in &mut diag.models {
        if m.kind == ManagedModelKind::Speech {
            m.is_loading = false;
            m.is_loaded = m.is_configured && speech_loaded;
            m.detail = if m.is_loaded {
                "Active in RAM".to_string()
            } else if m.is_configured {
                "Offloaded (lazy-reload on PTT)".to_string()
            } else {
                "On disk".to_string()
            };
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_speech_model_load(
    snap_ref: Arc<Mutex<RuntimeSnapshot>>,
    events_tx: mpsc::Sender<RuntimeEvent>,
    wake_ref: UiWakeSlot,
    worker: Arc<SpeechPipelineWorker>,
    cfg: VcaConfig,
    registry: ApplicationRegistry,
    reasoning_provider: Option<Arc<dyn ReasoningProvider>>,
    seq_ref: Arc<AtomicU64>,
    my_seq: u64,
    persist: bool,
) -> tokio::task::JoinHandle<()> {
    let speech_label = cfg.speech.model_display_name();
    let target_id = cfg.speech.moonshine_variant.clone();
    {
        let mut s = snap_ref.lock().unwrap_or_else(|p| p.into_inner());
        s.last_error = None;
        s.loading_model_label = Some(format!("Loading {speech_label}..."));
        s.diagnostics.stt_status = format!("Loading {speech_label}...");
        for m in &mut s.diagnostics.models {
            if m.kind == ManagedModelKind::Speech {
                let match_row = m.id.eq_ignore_ascii_case(&target_id);
                m.is_configured = match_row;
                m.is_loading = match_row;
                m.is_loaded = false;
                m.detail = if match_row {
                    "Loading ONNX into RAM...".to_string()
                } else {
                    "On disk".to_string()
                };
            }
        }
        let phase = s.phase;
        s.push_activity(phase, format!("Loading speech model: {speech_label}..."));
    }
    emit_event(&events_tx, &wake_ref, RuntimeEvent::DiagnosticsUpdated);

    tokio::spawn(async move {
        let switch_res = worker.switch_config(cfg.speech.clone(), true).await;
        if seq_ref.load(Ordering::Acquire) != my_seq {
            return;
        }
        match switch_res {
            Ok(()) => {
                if persist {
                    let save_path = resolve_user_config_save_path(None);
                    let _ = save_vca_config_to(&save_path, &cfg);
                }
                let mut diag =
                    collect_first_run_diagnostics(&cfg, &registry, reasoning_provider, false).await;
                if seq_ref.load(Ordering::Acquire) != my_seq {
                    return;
                }
                sync_speech_diagnostics_rows(&mut diag, worker.is_loaded());
                let mut s = snap_ref.lock().unwrap_or_else(|p| p.into_inner());
                let reasoning_still_loading = s
                    .diagnostics
                    .models
                    .iter()
                    .any(|m| m.kind != ManagedModelKind::Speech && m.is_loading);
                if reasoning_still_loading {
                    mark_configured_reasoning_loading(&mut diag, &cfg.reasoning);
                } else {
                    s.loading_model_label = None;
                }
                s.diagnostics = diag;
                s.active_config = cfg;
                s.last_error = None;
                s.push_activity(
                    RuntimePhase::Idle,
                    format!("Activated speech model: {speech_label}"),
                );
                drop(s);
                emit_event(&events_tx, &wake_ref, RuntimeEvent::DiagnosticsUpdated);
            }
            Err(e) => {
                let mut s = snap_ref.lock().unwrap_or_else(|p| p.into_inner());
                s.loading_model_label = None;
                s.diagnostics.stt_ready = worker.is_loaded();
                s.diagnostics.stt_status = if worker.is_loaded() {
                    format!("Switch failed ({e}); previous speech engine active")
                } else {
                    format!("Unavailable ({e})")
                };
                for m in &mut s.diagnostics.models {
                    if m.kind == ManagedModelKind::Speech {
                        m.is_loading = false;
                        m.is_loaded = false;
                    }
                }
                s.push_error("speech", e.to_string());
                s.push_activity(
                    RuntimePhase::Failed,
                    format!("Speech model load failed: {e}"),
                );
                drop(s);
                emit_event(&events_tx, &wake_ref, RuntimeEvent::DiagnosticsUpdated);
            }
        }
    })
}

fn spawn_reasoning_model_load(
    snap_ref: Arc<Mutex<RuntimeSnapshot>>,
    events_tx: mpsc::Sender<RuntimeEvent>,
    wake_ref: UiWakeSlot,
    provider: Arc<dyn ReasoningProvider>,
    reasoning_cfg: crate::config::ReasoningConfig,
    is_startup: bool,
) -> CancellationController {
    let warm_cancel = CancellationController::new();
    let warm_tok = warm_cancel.begin_task(None);
    let warm_backend = reasoning_cfg.backend;
    let warm_ollama = reasoning_cfg.ollama_model.clone();
    let warm_path = reasoning_cfg.model_path.clone();
    let warm_endpoint = reasoning_cfg.ollama_endpoint.clone();
    let target_label = reasoning_target_label(&reasoning_cfg);
    let backend_name = match warm_backend {
        ReasoningBackend::Ollama => "ollama",
        ReasoningBackend::LlamaServer => "llama_server",
    };

    {
        let mut s = snap_ref.lock().unwrap_or_else(|p| p.into_inner());
        mark_configured_reasoning_loading(&mut s.diagnostics, &reasoning_cfg);
        s.loading_model_label = Some(format!("Loading {target_label}..."));
        if !is_startup {
            s.last_error = None;
            let phase = s.phase;
            s.push_activity(
                phase,
                format!("Loading {backend_name} model: {target_label}..."),
            );
        }
    }
    emit_event(&events_tx, &wake_ref, RuntimeEvent::DiagnosticsUpdated);

    tokio::spawn(async move {
        let warm_res = provider.warm_up(&warm_tok).await;
        let ollama_inventory = if warm_res.is_ok() && warm_backend == ReasoningBackend::Ollama {
            inspect_ollama_inventory(&warm_endpoint).await.ok()
        } else {
            None
        };

        let mut s = snap_ref.lock().unwrap_or_else(|p| p.into_inner());
        let still_same_target = !warm_tok.is_stale()
            && s.active_config.reasoning.enabled
            && s.active_config.reasoning.backend == warm_backend
            && s.active_config.reasoning.ollama_model == warm_ollama
            && s.active_config.reasoning.model_path == warm_path;
        if !still_same_target {
            return;
        }

        s.loading_model_label = None;
        let target_kind = match warm_backend {
            ReasoningBackend::Ollama => ManagedModelKind::Ollama,
            ReasoningBackend::LlamaServer => ManagedModelKind::Gguf,
        };
        let target_id = match warm_backend {
            ReasoningBackend::Ollama => warm_ollama.clone(),
            ReasoningBackend::LlamaServer => warm_path.to_string_lossy().to_string(),
        };

        match warm_res {
            Ok(()) => {
                s.diagnostics.reasoning_ready = true;
                s.diagnostics.reasoning_backend = backend_name.to_string();
                s.diagnostics.reasoning_model = target_id.clone();
                s.diagnostics.reasoning_status = format!("Ready ({backend_name}: {target_label})");
                if warm_backend == ReasoningBackend::Ollama {
                    s.diagnostics.ollama_daemon_running = true;
                }
                for m in &mut s.diagnostics.models {
                    if m.kind != ManagedModelKind::Speech {
                        m.is_loading = false;
                        let is_target = m.kind == target_kind && m.id == target_id;
                        m.is_configured = is_target;
                        if let Some((running, ref list)) = ollama_inventory
                            && m.kind == ManagedModelKind::Ollama
                            && let Some(live) = list.iter().find(|entry| entry.name == m.id)
                        {
                            m.is_loaded = live.loaded || is_target;
                            m.detail = if m.is_loaded && is_target {
                                format!(
                                    "Active • Loaded ({})",
                                    fmt_bytes_human(live.vram_bytes.max(live.size_bytes))
                                )
                            } else if m.is_loaded {
                                format!(
                                    "Loaded ({})",
                                    fmt_bytes_human(live.vram_bytes.max(live.size_bytes))
                                )
                            } else if running {
                                "Installed".to_string()
                            } else {
                                "Installed (click Use to start)".to_string()
                            };
                            continue;
                        }
                        m.is_loaded = is_target;
                        m.detail = if is_target {
                            format!("Active • Loaded ({backend_name})")
                        } else if m.kind == ManagedModelKind::Ollama {
                            "Installed".to_string()
                        } else {
                            "On disk".to_string()
                        };
                    }
                }
                let phase = s.phase;
                let msg = if is_startup {
                    format!("Reasoning model ready ({target_label})")
                } else {
                    format!("Activated & loaded {backend_name} model: {target_label}")
                };
                s.push_activity(phase, msg);
                let _ = events_tx.try_send(RuntimeEvent::DiagnosticsUpdated);
                notify_ui(&wake_ref);
            }
            Err(err) => {
                s.diagnostics.reasoning_ready = false;
                s.diagnostics.reasoning_status = format!("Unavailable: {err}");
                for m in &mut s.diagnostics.models {
                    if m.kind != ManagedModelKind::Speech {
                        m.is_loading = false;
                        let is_target = m.kind == target_kind && m.id == target_id;
                        if is_target {
                            m.is_loaded = false;
                            m.detail = "Load failed".to_string();
                        }
                    }
                }
                let phase = s.phase;
                s.push_activity(
                    phase,
                    format!("Optional reasoning offline ({err}); deterministic mode ready"),
                );
                let _ = events_tx.try_send(RuntimeEvent::DiagnosticsUpdated);
                notify_ui(&wake_ref);
            }
        }
    });

    warm_cancel
}

pub fn format_action_brief(action: &ActionKind) -> String {
    match action {
        ActionKind::OpenApplication { app_id, .. } => format!("OpenApplication({app_id})"),
        ActionKind::CloseApplication { app_id } => format!("CloseApplication({app_id})"),
        ActionKind::FocusApplication { app_id } => format!("FocusApplication({app_id})"),
        ActionKind::WaitForWindow { app_id, .. } => format!("WaitForWindow({app_id})"),
        ActionKind::OpenFolder { target } => format!("OpenFolder({target})"),
        ActionKind::OpenFile { path } => format!("OpenFile({})", path.display()),
        ActionKind::VerifyFileSaved { path, .. } => {
            format!(
                "VerifyFileSaved({})",
                path.file_name().and_then(|n| n.to_str()).unwrap_or("file")
            )
        }
        ActionKind::SearchWeb { query, browser_id } => {
            format!("SearchWeb({browser_id}: \"{query}\")")
        }
        ActionKind::NavigateBrowser { url, browser_id } => format!("Navigate({browser_id}: {url})"),
        ActionKind::BrowserNewTab { browser_id, .. } => format!("NewTab({browser_id})"),
        ActionKind::BrowserSwitchTab { browser_id, query } => {
            format!("SwitchTab({browser_id}: \"{query}\")")
        }
        ActionKind::BrowserNavigateBack { browser_id } => format!("GoBack({browser_id})"),
        ActionKind::BrowserNavigateForward { browser_id } => format!("GoForward({browser_id})"),
        ActionKind::BrowserReload { browser_id } => format!("Reload({browser_id})"),
        ActionKind::ReadActiveWindow { focus_query, .. } => match focus_query {
            Some(q) => format!("ReadActiveWindow(query: \"{q}\")"),
            None => "ReadActiveWindow".to_string(),
        },
        ActionKind::ReadPage { .. } => "ReadPage".to_string(),
        ActionKind::ReadSelectedText { .. } => "ReadSelectedText".to_string(),
        ActionKind::ReadClipboard { .. } => "ReadClipboard".to_string(),
        ActionKind::WriteClipboard { .. } => "WriteClipboard(redacted)".to_string(),
        ActionKind::ReadAloud { .. } => "ReadAloud".to_string(),
        ActionKind::ControlReadAloud { op } => format!("ControlReadAloud({op:?})"),
        ActionKind::InspectOpenContext => "InspectOpenContext".to_string(),
        ActionKind::TypeText {
            text,
            expected_app_id,
        } => match expected_app_id {
            Some(app) => format!("TypeText({app}, {} chars)", text.chars().count()),
            None => format!("TypeText({} chars)", text.chars().count()),
        },
        ActionKind::PressKey { chord, .. } => format!("PressKey({chord:?})"),
        ActionKind::SubmitPrompt { .. } => "SubmitPrompt".to_string(),
        ActionKind::CancelTask { reason } => format!("CancelTask({reason})"),
        ActionKind::SelectNumberedTarget { index } => format!("SelectNumberedTarget({index})"),
        ActionKind::CancelSelection => "CancelSelection".to_string(),
        ActionKind::ShowSelectionOptions => "ShowSelectionOptions".to_string(),
        ActionKind::BrowserCycleTab { browser_id, delta } => {
            format!("BrowserCycleTab({browser_id}, delta={delta})")
        }
        ActionKind::BrowserSwitchTabIndex { browser_id, index } => {
            format!("BrowserSwitchTabIndex({browser_id}, index={index})")
        }
        ActionKind::BrowserListTabs { browser_id } => format!("BrowserListTabs({browser_id})"),
        ActionKind::BrowserReopenClosedTab { browser_id } => {
            format!("BrowserReopenClosedTab({browser_id})")
        }
        ActionKind::BrowserScrollEdge {
            browser_id,
            to_bottom,
        } => {
            let edge = if *to_bottom { "bottom" } else { "top" };
            format!("BrowserScrollEdge({browser_id}, {edge})")
        }
        ActionKind::BrowserStopScrolling { browser_id } => {
            format!("BrowserStopScrolling({browser_id})")
        }
        ActionKind::ReadNextSection => "ReadNextSection".to_string(),
        ActionKind::CycleWindow { forward } => {
            let dir = if *forward { "next" } else { "prev" };
            format!("CycleWindow({dir})")
        }
        ActionKind::MoveWindowToMonitor { app_id, direction } => match app_id {
            Some(app) => format!("MoveWindowToMonitor({app}, {direction:?})"),
            None => format!("MoveWindowToMonitor(active, {direction:?})"),
        },
        ActionKind::RestoreWorkspace => "RestoreWorkspace".to_string(),
        ActionKind::ClipboardHistory { op } => format!("ClipboardHistory({op:?})"),
        ActionKind::DictationEdit { op } => format!("DictationEdit({op:?})"),
        ActionKind::QueryHistory => "QueryHistory".to_string(),
        ActionKind::RetryLastFailed => "RetryLastFailed".to_string(),
        ActionKind::UndoLastAction => "UndoLastAction".to_string(),
        ActionKind::ShowHelp { category } => match category {
            Some(cat) => format!("ShowHelp({cat})"),
            None => "ShowHelp(all)".to_string(),
        },
        ActionKind::ListRoutines => "ListRoutines".to_string(),
        ActionKind::ShowRoutineSteps { name } => format!("ShowRoutineSteps({name})"),
        ActionKind::RunRoutine { name } => format!("RunRoutine({name})"),
        ActionKind::SetResponseStyle { style } => format!("SetResponseStyle({style:?})"),
        ActionKind::ReportContextSummary { source_label, .. } => {
            format!("ReportContextSummary({source_label})")
        }
        other => format!("{other:?}"),
    }
}

fn infer_intent_target(
    intent: &ParsedIntent,
    ctx: &crate::conversation::TaskContext,
    registry: &ApplicationRegistry,
) -> String {
    let app_name = |id: &str| {
        registry
            .get_app(id)
            .map(|a| a.display_name.clone())
            .unwrap_or_else(|| id.to_string())
    };
    if let ParsedIntent::Actions { actions, .. } = intent {
        for act in actions {
            match act {
                ActionKind::OpenApplication { app_id, .. }
                | ActionKind::CloseApplication { app_id }
                | ActionKind::FocusApplication { app_id }
                | ActionKind::WaitForWindow { app_id, .. } => return app_name(app_id),
                ActionKind::SearchWeb { browser_id, .. }
                | ActionKind::NavigateBrowser { browser_id, .. }
                | ActionKind::BrowserNewTab { browser_id, .. }
                | ActionKind::BrowserSwitchTab { browser_id, .. }
                | ActionKind::BrowserSwitchOtherTab { browser_id }
                | ActionKind::BrowserNavigateBack { browser_id }
                | ActionKind::BrowserNavigateForward { browser_id }
                | ActionKind::BrowserReload { browser_id } => return app_name(browser_id),
                ActionKind::TypeText {
                    expected_app_id: Some(app_id),
                    ..
                }
                | ActionKind::PressKey {
                    expected_app_id: Some(app_id),
                    ..
                }
                | ActionKind::SubmitPrompt {
                    expected_app_id: Some(app_id),
                } => return app_name(app_id),
                ActionKind::OpenFolder { target } => return format!("Folder: {target}"),
                _ => {}
            }
        }
    }
    if let Some(ref app) = ctx.active_app {
        return app_name(app);
    }
    if let Some(ref win) = ctx.live_foreground_window
        && !ctx.live_foreground_is_vca
        && !win.app_id.trim().is_empty()
    {
        return app_name(&win.app_id);
    }
    "Active Window".to_string()
}

fn classify_failed_pipeline_stage(
    outcome: &crate::execution::ActionOutcome,
    err: &str,
) -> &'static str {
    let low = err.to_ascii_lowercase();
    if low.contains("blocked") || low.contains("policy") {
        "STT OK -> Intent OK -> SafetyPolicy Blocked"
    } else if matches!(
        outcome.record.lifecycle,
        ExecutionLifecycle::Planned | ExecutionLifecycle::Validated
    ) || low.contains("not found")
        || low.contains("not registered")
        || low.contains("ambiguous")
        || low.contains("no matching")
        || low.contains("executable")
    {
        "STT OK -> Intent OK -> Target Resolution Failed"
    } else if matches!(
        outcome.record.verification,
        crate::execution::action::VerificationStatus::Failed { .. }
    ) && outcome.record.timestamps.native_api_returned_at.is_some()
    {
        "STT OK -> Intent OK -> Executed -> Verification Failed"
    } else {
        "STT OK -> Intent OK -> Action Execution Failed"
    }
}

#[cfg(test)]
mod stage_e_runtime_tests {
    use super::*;
    use crate::automation::platform::{
        AutomationError, LaunchResult, PlatformCapabilities, WindowInfo, WindowQuery,
    };
    use crate::execution::action::{
        ActionId, ActionKind, ActionRecord, ExecutionLifecycle, TaskId,
    };
    use crate::execution::result::{ActionOutcome, TaskReport};

    struct DummyPlat;
    impl PlatformAutomation for DummyPlat {
        fn capabilities(&self) -> PlatformCapabilities {
            PlatformCapabilities {
                platform_name: "dummy",
                can_launch_apps: false,
                can_enumerate_windows: false,
                can_focus_windows: false,
                can_inject_input: false,
                can_read_accessibility_tree: false,
                can_capture_global_ptt: false,
                notes: "",
            }
        }
        fn launch_application(
            &self,
            p: &std::path::Path,
            _args: &[String],
        ) -> Result<LaunchResult, AutomationError> {
            Ok(LaunchResult {
                pid: None,
                launched_target: p.to_path_buf(),
            })
        }
        fn open_folder(&self, _p: &std::path::Path) -> Result<(), AutomationError> {
            Ok(())
        }
        fn open_file(&self, _p: &std::path::Path) -> Result<(), AutomationError> {
            Ok(())
        }
        fn enumerate_windows(&self) -> Result<Vec<WindowInfo>, AutomationError> {
            Ok(Vec::new())
        }
        fn foreground_window(&self) -> Result<Option<WindowInfo>, AutomationError> {
            Ok(None)
        }
        fn focus_window(&self, _h: isize) -> Result<WindowInfo, AutomationError> {
            Err(AutomationError::WindowNotFound("none".into()))
        }
        fn close_window(&self, _h: isize) -> Result<(), AutomationError> {
            Ok(())
        }
        fn type_text(&self, _t: &str, _e: Option<&WindowQuery>) -> Result<(), AutomationError> {
            Ok(())
        }
        fn press_key(
            &self,
            _k: &crate::execution::action::KeyChord,
            _e: Option<&WindowQuery>,
        ) -> Result<(), AutomationError> {
            Ok(())
        }
    }

    #[test]
    fn apply_utterance_separates_stt_intent_target_and_failure_stages() {
        let cfg = VcaConfig::default();
        let reg = ApplicationRegistry::default();
        let session = VcaSession::new(Arc::new(DummyPlat), cfg.clone(), reg);
        let snap = Arc::new(Mutex::new(RuntimeSnapshot::new(
            &cfg,
            FirstRunDiagnostics::default(),
        )));
        let (tx, _rx) = mpsc::channel(4);
        let wake = Arc::new(Mutex::new(None));

        {
            let mut s = snap.lock().unwrap();
            s.interpreted_command = "OpenApplication(calculator)".to_string();
            s.selected_target = "Calculator".to_string();
        }
        let mut rec = ActionRecord::new(
            ActionId(1),
            TaskId(1),
            1,
            ActionKind::OpenApplication {
                app_id: "calculator".to_string(),
                args: Vec::new(),
            },
        );
        rec.transition(ExecutionLifecycle::Failed {
            error: "no matching visible window found for 'Calculator'".to_string(),
        });
        let report = TaskReport {
            task_id: TaskId(1),
            generation: 1,
            outcomes: vec![ActionOutcome {
                record: rec,
                message: "no matching visible window found for 'Calculator'".to_string(),
                latencies: Default::default(),
            }],
            cancelled: false,
            blocked_reason: None,
            confirmation_prompt: None,
        };
        apply_utterance_result(&snap, &tx, &wake, &session, "Open Calculator", Ok(report));
        let final_snap = snap.lock().unwrap().clone();
        assert_eq!(final_snap.live_transcript, "Open Calculator");
        assert_eq!(
            final_snap.interpreted_command,
            "OpenApplication(calculator)"
        );
        assert_eq!(final_snap.selected_target, "Calculator");
        assert_eq!(
            final_snap.pipeline_stage,
            "STT OK -> Intent OK -> Target Resolution Failed"
        );
        assert!(final_snap.last_error.is_some());
    }
}
