//! Typed JSON IPC contract bridging the embedded WebView2 UI and `VcaRuntime`.

use crate::build_info::build_identifier;
use crate::config::{
    UserPreferences, VcaConfig, load_or_recover_preferences_from, resolve_user_preferences_path,
    save_preferences_atomically,
};
use crate::intent::parser::built_in_command_catalog;
use crate::runtime::{ManagedModelKind, RuntimeCommand, RuntimeSnapshot, VcaRuntimeHandle};
use crate::speech::TtsVoiceInfo;
use crate::ui::diagnostics::{
    classify_error_category, diagnostics_fingerprint, format_redacted_diagnostics_copy,
};
use crate::ui::settings::{SettingsDraft, set_windows_startup_registration};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Hard ceiling on inbound JSON payloads accepted from the WebView IPC bridge.
pub const MAX_INBOUND_IPC_BYTES: usize = 32_768;

/// Settings field populated by a native Windows file or folder picker dialog.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowseTarget {
    GgufModelPath,
    NewFolderPath,
}

impl BrowseTarget {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::GgufModelPath => "gguf_model_path",
            Self::NewFolderPath => "new_folder_path",
        }
    }
}

/// Filesystem path selected by the user through a native browse dialog.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BrowseResult {
    pub target: String,
    pub path: String,
}

/// Messages sent from the embedded WebView UI to the native Rust host.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum UiInboundMessage {
    Ready,
    ToggleListening,
    StartListening,
    StopListening,
    CancelActive,
    SubmitUtterance {
        text: String,
    },
    ClearTaskContext,
    ClearConversation,
    RefreshDiagnostics,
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
    RespondConfirmation {
        workflow_id: u64,
        generation: u64,
        approved: bool,
    },
    SaveSettings {
        draft: Box<SettingsDraft>,
    },
    PreviewTts {
        #[serde(default)]
        text: Option<String>,
    },
    SaveAliases {
        aliases: BTreeMap<String, String>,
    },
    BrowsePath {
        target: BrowseTarget,
        is_folder: bool,
    },
    CopyDiagnostics,
    SetCompactMode {
        compact: bool,
    },
    MinimizeToTray,
    ExitApp,
}

/// Transient notification banner rendered inside the WebView UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UiToast {
    pub level: &'static str,
    pub message: String,
}

impl UiToast {
    pub fn info(message: impl Into<String>) -> Self {
        Self {
            level: "info",
            message: message.into(),
        }
    }

    pub fn success(message: impl Into<String>) -> Self {
        Self {
            level: "success",
            message: message.into(),
        }
    }

    pub fn warning(message: impl Into<String>) -> Self {
        Self {
            level: "warning",
            message: message.into(),
        }
    }

    pub fn error(message: impl Into<String>) -> Self {
        Self {
            level: "error",
            message: message.into(),
        }
    }
}

/// Single entry from the single-source-of-truth command catalog exposed to the WebView UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CommandCatalogItem {
    pub category: &'static str,
    pub phrase: &'static str,
    pub description: &'static str,
}

/// State payload pushed from the native Rust host into the WebView UI.
/// On incremental updates (`full_sync == false`), unchanged bulky fields are omitted.
#[derive(Debug, Clone, Serialize)]
pub struct UiOutboundPayload {
    pub full_sync: bool,
    pub snapshot: RuntimeSnapshot,
    pub build_id: String,
    pub error_category: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub redacted_diagnostics: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub settings_draft: Option<SettingsDraft>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command_catalog: Option<Vec<CommandCatalogItem>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub available_tts_voices: Option<Vec<TtsVoiceInfo>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command_aliases: Option<BTreeMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub browse_result: Option<BrowseResult>,
    pub compact_mode: bool,
    pub toast: Option<UiToast>,
}

/// Cached slowly-changing IPC payload fields to avoid redundant disk reads and serialization.
#[derive(Debug, Clone, Default)]
pub struct OutboundCache {
    pub prefs: UserPreferences,
    pub command_catalog: Vec<CommandCatalogItem>,
    pub available_tts_voices: Vec<TtsVoiceInfo>,
    pub last_diag_snapshot_key: String,
    pub last_redacted_diagnostics: String,
    initialized: bool,
}

impl OutboundCache {
    pub fn new() -> Self {
        Self::default()
    }
}

/// Host window action requested after dispatching an inbound WebView IPC message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IpcDispatchEffect {
    None,
    PushState {
        toast: Option<UiToast>,
    },
    PushFullState {
        toast: Option<UiToast>,
    },
    BrowsePath {
        target: BrowseTarget,
        is_folder: bool,
    },
    SetCompactMode(bool),
    MinimizeToTray,
    ExitApp,
}

/// Parses and validates a raw JSON string from the WebView IPC bridge.
/// Explicitly checks top-level object keys because `serde`'s internally tagged
/// enums do not reject extra fields on unit variants (e.g. `{"type":"ready","extra":1}`).
pub fn parse_inbound_message(raw: &str) -> Result<UiInboundMessage, String> {
    if raw.len() > MAX_INBOUND_IPC_BYTES {
        return Err(format!(
            "IPC payload exceeds maximum size of {MAX_INBOUND_IPC_BYTES} bytes (got {} bytes)",
            raw.len()
        ));
    }
    let val: serde_json::Value =
        serde_json::from_str(raw).map_err(|err| format!("invalid IPC message: {err}"))?;
    let obj = val
        .as_object()
        .ok_or_else(|| "invalid IPC message: expected JSON object".to_string())?;
    let msg_type = obj
        .get("type")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "invalid IPC message: missing string 'type' field".to_string())?;
    let allowed: &[&str] = match msg_type {
        "ready"
        | "toggle_listening"
        | "start_listening"
        | "stop_listening"
        | "cancel_active"
        | "clear_task_context"
        | "clear_conversation"
        | "refresh_diagnostics"
        | "copy_diagnostics"
        | "minimize_to_tray"
        | "exit_app" => &["type"],
        "submit_utterance" => &["type", "text"],
        "activate_model" | "offload_model" => &["type", "kind", "id", "persist"],
        "respond_confirmation" => &["type", "workflow_id", "generation", "approved"],
        "save_settings" => &["type", "draft"],
        "preview_tts" => &["type", "text"],
        "save_aliases" => &["type", "aliases"],
        "browse_path" => &["type", "target", "is_folder"],
        "set_compact_mode" => &["type", "compact"],
        other => {
            return Err(format!("invalid IPC message: unknown type '{other}'"));
        }
    };
    if let Some(extra) = obj.keys().find(|k| !allowed.contains(&k.as_str())) {
        return Err(format!(
            "invalid IPC message: unknown field '{extra}' for type '{msg_type}'"
        ));
    }
    serde_json::from_value::<UiInboundMessage>(val)
        .map_err(|err| format!("invalid IPC message: {err}"))
}

fn send_runtime_command_effect(
    runtime: &VcaRuntimeHandle,
    cmd: RuntimeCommand,
) -> IpcDispatchEffect {
    match runtime.try_send(cmd) {
        Ok(()) => IpcDispatchEffect::PushState { toast: None },
        Err(err) => IpcDispatchEffect::PushState {
            toast: Some(UiToast::error(err)),
        },
    }
}

/// Dispatches a validated inbound IPC message to `VcaRuntime` and local settings persistence.
pub fn dispatch_inbound_message(
    msg: UiInboundMessage,
    runtime: &VcaRuntimeHandle,
    current_config: &mut VcaConfig,
) -> IpcDispatchEffect {
    match msg {
        UiInboundMessage::Ready => IpcDispatchEffect::PushFullState { toast: None },
        UiInboundMessage::ToggleListening => {
            let cmd = if runtime.snapshot().listening {
                RuntimeCommand::StopListening
            } else {
                RuntimeCommand::StartListening
            };
            send_runtime_command_effect(runtime, cmd)
        }
        UiInboundMessage::StartListening => {
            send_runtime_command_effect(runtime, RuntimeCommand::StartListening)
        }
        UiInboundMessage::StopListening => {
            send_runtime_command_effect(runtime, RuntimeCommand::StopListening)
        }
        UiInboundMessage::CancelActive => {
            runtime.cancel_active_now("user clicked Cancel");
            send_runtime_command_effect(
                runtime,
                RuntimeCommand::CancelActive("user clicked Cancel".into()),
            )
        }
        UiInboundMessage::SubmitUtterance { text } => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return IpcDispatchEffect::None;
            }
            send_runtime_command_effect(
                runtime,
                RuntimeCommand::SubmitUtterance(trimmed.to_string()),
            )
        }
        UiInboundMessage::ClearTaskContext => {
            send_runtime_command_effect(runtime, RuntimeCommand::ClearTaskContext)
        }
        UiInboundMessage::ClearConversation => {
            send_runtime_command_effect(runtime, RuntimeCommand::ClearConversation)
        }
        UiInboundMessage::RefreshDiagnostics => {
            send_runtime_command_effect(runtime, RuntimeCommand::RefreshDiagnostics)
        }
        UiInboundMessage::ActivateModel { kind, id, persist } => send_runtime_command_effect(
            runtime,
            RuntimeCommand::ActivateModel { kind, id, persist },
        ),
        UiInboundMessage::OffloadModel { kind, id, persist } => {
            send_runtime_command_effect(runtime, RuntimeCommand::OffloadModel { kind, id, persist })
        }
        UiInboundMessage::RespondConfirmation {
            workflow_id,
            generation,
            approved,
        } => send_runtime_command_effect(
            runtime,
            RuntimeCommand::RespondConfirmation {
                workflow_id,
                generation,
                approved,
            },
        ),
        UiInboundMessage::SaveSettings { draft } => {
            let prefs_path = resolve_user_preferences_path(None);
            let base_prefs = load_or_recover_preferences_from(&prefs_path).preferences;
            let updated_prefs = match draft.apply_to_preferences(&base_prefs) {
                Ok(prefs) => prefs,
                Err(err) => {
                    return IpcDispatchEffect::PushState {
                        toast: Some(UiToast::error(err.to_string())),
                    };
                }
            };
            if let Err(err) = draft.apply_to_config(current_config) {
                return IpcDispatchEffect::PushState {
                    toast: Some(UiToast::error(err.to_string())),
                };
            }
            let (updated, _saved_path) = match draft.validate_and_save(current_config, None, None) {
                Ok(saved) => saved,
                Err(err) => {
                    return IpcDispatchEffect::PushState {
                        toast: Some(UiToast::error(err.to_string())),
                    };
                }
            };
            if let Err(err) = save_preferences_atomically(&prefs_path, &updated_prefs) {
                return IpcDispatchEffect::PushState {
                    toast: Some(UiToast::error(format!("Failed to save preferences: {err}"))),
                };
            }
            let startup_warning =
                set_windows_startup_registration(updated.general.launch_on_windows_startup, None)
                    .err()
                    .map(|err| format!("Settings saved, but startup registration failed: {err}"));

            *current_config = updated.clone();
            if let Err(err) = runtime.try_send(RuntimeCommand::ReloadConfig(Box::new(updated))) {
                return IpcDispatchEffect::PushFullState {
                    toast: Some(UiToast::error(format!(
                        "Settings saved, but runtime reload failed: {err}"
                    ))),
                };
            }

            let toast = match startup_warning {
                Some(msg) => UiToast::warning(msg),
                None => UiToast::success("Settings saved."),
            };
            IpcDispatchEffect::PushFullState { toast: Some(toast) }
        }
        UiInboundMessage::PreviewTts { text } => {
            send_runtime_command_effect(runtime, RuntimeCommand::PreviewTts { text })
        }
        UiInboundMessage::SaveAliases { aliases } => {
            let prefs_path = resolve_user_preferences_path(None);
            let mut prefs = load_or_recover_preferences_from(&prefs_path).preferences;
            prefs.command_aliases = aliases;
            let normalized = match prefs.normalized() {
                Ok(p) => p,
                Err(err) => {
                    return IpcDispatchEffect::PushState {
                        toast: Some(UiToast::error(format!("Invalid command aliases: {err}"))),
                    };
                }
            };
            if let Err(err) = save_preferences_atomically(&prefs_path, &normalized) {
                return IpcDispatchEffect::PushState {
                    toast: Some(UiToast::error(format!("Failed to save aliases: {err}"))),
                };
            }
            if let Err(err) = runtime.try_send(RuntimeCommand::ReloadConfig(Box::new(
                current_config.clone(),
            ))) {
                return IpcDispatchEffect::PushFullState {
                    toast: Some(UiToast::error(format!(
                        "Aliases saved, but runtime reload failed: {err}"
                    ))),
                };
            }
            IpcDispatchEffect::PushFullState {
                toast: Some(UiToast::success("Command aliases saved.")),
            }
        }
        UiInboundMessage::BrowsePath { target, is_folder } => {
            IpcDispatchEffect::BrowsePath { target, is_folder }
        }
        UiInboundMessage::CopyDiagnostics => {
            let snapshot = runtime.snapshot();
            let text = format_redacted_diagnostics_copy(&snapshot);
            #[cfg(target_os = "windows")]
            {
                match crate::automation::windows::input::write_clipboard_text(&text) {
                    Ok(()) => IpcDispatchEffect::PushState {
                        toast: Some(UiToast::success(
                            "Copied redacted diagnostics to clipboard.",
                        )),
                    },
                    Err(err) => IpcDispatchEffect::PushState {
                        toast: Some(UiToast::error(format!("Failed to copy diagnostics: {err}"))),
                    },
                }
            }
            #[cfg(not(target_os = "windows"))]
            {
                let _ = text;
                IpcDispatchEffect::PushState {
                    toast: Some(UiToast::error(
                        "Clipboard copy is only supported on Windows.",
                    )),
                }
            }
        }
        UiInboundMessage::SetCompactMode { compact } => IpcDispatchEffect::SetCompactMode(compact),
        UiInboundMessage::MinimizeToTray => IpcDispatchEffect::MinimizeToTray,
        UiInboundMessage::ExitApp => IpcDispatchEffect::ExitApp,
    }
}

fn build_command_catalog_items() -> Vec<CommandCatalogItem> {
    built_in_command_catalog()
        .iter()
        .map(|entry| CommandCatalogItem {
            category: entry.category,
            phrase: entry.phrase,
            description: entry.description,
        })
        .collect()
}

/// Builds a full or incremental outbound state payload using `cache` to avoid
/// rereading `preferences.toml` and resending static catalogs on delta updates.
#[allow(clippy::too_many_arguments)]
pub fn build_outbound_payload_cached(
    snapshot: &RuntimeSnapshot,
    current_config: &VcaConfig,
    runtime: &VcaRuntimeHandle,
    compact_mode: bool,
    toast: Option<UiToast>,
    browse_result: Option<BrowseResult>,
    full_sync: bool,
    cache: &mut OutboundCache,
) -> UiOutboundPayload {
    let effective_full_sync = full_sync || !cache.initialized;
    let error_category = snapshot.last_error.as_deref().map(classify_error_category);
    let diag_key = diagnostics_fingerprint(snapshot);
    let redacted_diagnostics = if effective_full_sync || diag_key != cache.last_diag_snapshot_key {
        let formatted = format_redacted_diagnostics_copy(snapshot);
        cache.last_diag_snapshot_key = diag_key;
        cache.last_redacted_diagnostics = formatted.clone();
        Some(formatted)
    } else {
        None
    };

    let (settings_draft, command_catalog, available_tts_voices, command_aliases) =
        if effective_full_sync {
            let prefs_path = resolve_user_preferences_path(None);
            let prefs = load_or_recover_preferences_from(&prefs_path).preferences;
            if cache.command_catalog.is_empty() {
                cache.command_catalog = build_command_catalog_items();
            }
            let voices = runtime.list_tts_voices();
            let draft = SettingsDraft::from_config_and_preferences(current_config, &prefs);
            let aliases = prefs.command_aliases.clone();
            cache.prefs = prefs;
            cache.available_tts_voices = voices.clone();
            cache.initialized = true;
            (
                Some(draft),
                Some(cache.command_catalog.clone()),
                Some(voices),
                Some(aliases),
            )
        } else {
            (None, None, None, None)
        };

    UiOutboundPayload {
        full_sync: effective_full_sync,
        snapshot: snapshot.clone(),
        build_id: build_identifier(),
        error_category,
        redacted_diagnostics,
        settings_draft,
        command_catalog,
        available_tts_voices,
        command_aliases,
        browse_result,
        compact_mode,
        toast,
    }
}

/// Builds the full outbound state snapshot delivered to the WebView UI.
pub fn build_outbound_payload(
    runtime: &VcaRuntimeHandle,
    current_config: &VcaConfig,
    compact_mode: bool,
    toast: Option<UiToast>,
) -> UiOutboundPayload {
    let snapshot = runtime.snapshot();
    let mut cache = OutboundCache::new();
    build_outbound_payload_cached(
        &snapshot,
        current_config,
        runtime,
        compact_mode,
        toast,
        None,
        true,
        &mut cache,
    )
}

/// Serializes an outbound payload into a safe inline JavaScript push invocation.
pub fn build_push_script(payload: &UiOutboundPayload) -> Result<String, String> {
    let json = serde_json::to_string(payload)
        .map_err(|err| format!("failed to serialize IPC payload: {err}"))?;
    let escaped = escape_json_for_inline_js(&json);
    Ok(format!(
        "window.__vcaReceiveState && window.__vcaReceiveState({escaped});"
    ))
}

/// Serializes a live microphone RMS level into a zero-JSON fast-path JS invocation.
pub fn build_mic_level_script(level: f32) -> String {
    let clamped = if level.is_finite() {
        level.clamp(0.0, 1.0)
    } else {
        0.0
    };
    format!("window.__vcaReceiveMicLevel && window.__vcaReceiveMicLevel({clamped:.3});")
}

fn escape_json_for_inline_js(json: &str) -> String {
    let mut out = String::with_capacity(json.len());
    for ch in json.chars() {
        match ch {
            '<' => out.push_str("\\u003c"),
            '>' => out.push_str("\\u003e"),
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            _ => out.push(ch),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::AudioError;
    use crate::audio::capture::{ActiveCaptureHandle, AudioCaptureBackend, AudioDeviceInfo};
    use crate::automation::application::ApplicationRegistry;
    use crate::automation::platform::{
        AutomationError, LaunchResult, PlatformAutomation, PlatformCapabilities, WindowInfo,
        WindowQuery,
    };
    use crate::browser::BrowserController;
    use crate::config::{ApplicationsConfig, AudioConfig};
    use crate::execution::action::KeyChord;
    use crate::runtime::{FirstRunDiagnostics, RunningVcaRuntime, RuntimePhase, spawn_vca_runtime};
    use crate::speech::SpeechPipelineWorker;
    use std::path::Path;
    use std::sync::Arc;

    struct NoopPlatform;

    impl PlatformAutomation for NoopPlatform {
        fn capabilities(&self) -> PlatformCapabilities {
            PlatformCapabilities {
                platform_name: "noop-test",
                can_launch_apps: false,
                can_enumerate_windows: false,
                can_focus_windows: false,
                can_inject_input: false,
                can_read_accessibility_tree: false,
                can_capture_global_ptt: false,
                notes: "unit test stub",
            }
        }

        fn launch_application(
            &self,
            _executable: &Path,
            _args: &[String],
        ) -> Result<LaunchResult, AutomationError> {
            Err(AutomationError::NativeFailure {
                op: "launch_application",
                detail: "noop".to_string(),
            })
        }

        fn open_folder(&self, _path: &Path) -> Result<(), AutomationError> {
            Ok(())
        }

        fn open_file(&self, _path: &Path) -> Result<(), AutomationError> {
            Ok(())
        }

        fn enumerate_windows(&self) -> Result<Vec<WindowInfo>, AutomationError> {
            Ok(Vec::new())
        }

        fn foreground_window(&self) -> Result<Option<WindowInfo>, AutomationError> {
            Ok(None)
        }

        fn focus_window(&self, _hwnd: isize) -> Result<WindowInfo, AutomationError> {
            Err(AutomationError::WindowNotFound("noop".to_string()))
        }

        fn close_window(&self, _hwnd: isize) -> Result<(), AutomationError> {
            Ok(())
        }

        fn type_text(
            &self,
            _text: &str,
            _expected_target: Option<&WindowQuery>,
        ) -> Result<(), AutomationError> {
            Ok(())
        }

        fn press_key(
            &self,
            _chord: &KeyChord,
            _expected_target: Option<&WindowQuery>,
        ) -> Result<(), AutomationError> {
            Ok(())
        }
    }

    struct NoopAudio;

    impl AudioCaptureBackend for NoopAudio {
        fn list_input_devices(&self) -> Result<Vec<AudioDeviceInfo>, AudioError> {
            Ok(Vec::new())
        }

        fn start_capture(
            &self,
            _config: &AudioConfig,
        ) -> Result<Box<dyn ActiveCaptureHandle>, AudioError> {
            Err(AudioError::NoInputDevice)
        }
    }

    fn spawn_test_runtime(config: VcaConfig) -> RunningVcaRuntime {
        let mut speech_cfg = config.speech.clone();
        speech_cfg.enabled = false;
        let worker = SpeechPipelineWorker::spawn_default(config.audio.clone(), speech_cfg);
        let browser = Arc::new(BrowserController::new(1_000, 1_000));
        let registry =
            ApplicationRegistry::from_config(&ApplicationsConfig::default(), &BTreeMap::new());
        spawn_vca_runtime(
            Arc::new(NoopPlatform),
            Arc::new(NoopAudio),
            browser,
            registry,
            config,
            worker,
            None,
            FirstRunDiagnostics::default(),
            None,
            None,
        )
    }

    #[test]
    fn parse_inbound_message_accepts_valid_variants() {
        assert_eq!(
            parse_inbound_message(r#"{"type":"ready"}"#).unwrap(),
            UiInboundMessage::Ready
        );
        assert_eq!(
            parse_inbound_message(r#"{"type":"submit_utterance","text":"open notepad"}"#).unwrap(),
            UiInboundMessage::SubmitUtterance {
                text: "open notepad".to_string()
            }
        );
        assert_eq!(
            parse_inbound_message(
                r#"{"type":"activate_model","kind":"ollama","id":"qwen:latest","persist":true}"#
            )
            .unwrap(),
            UiInboundMessage::ActivateModel {
                kind: ManagedModelKind::Ollama,
                id: "qwen:latest".to_string(),
                persist: true,
            }
        );
        assert_eq!(
            parse_inbound_message(r#"{"type":"set_compact_mode","compact":true}"#).unwrap(),
            UiInboundMessage::SetCompactMode { compact: true }
        );
        assert_eq!(
            parse_inbound_message(
                r#"{"type":"respond_confirmation","workflow_id":7,"generation":2,"approved":false}"#
            )
            .unwrap(),
            UiInboundMessage::RespondConfirmation {
                workflow_id: 7,
                generation: 2,
                approved: false,
            }
        );
        assert_eq!(
            parse_inbound_message(r#"{"type":"preview_tts"}"#).unwrap(),
            UiInboundMessage::PreviewTts { text: None }
        );
        assert_eq!(
            parse_inbound_message(r#"{"type":"preview_tts","text":null}"#).unwrap(),
            UiInboundMessage::PreviewTts { text: None }
        );
        assert_eq!(
            parse_inbound_message(r#"{"type":"preview_tts","text":"hello voice"}"#).unwrap(),
            UiInboundMessage::PreviewTts {
                text: Some("hello voice".to_string())
            }
        );
        let mut expected_aliases = BTreeMap::new();
        expected_aliases.insert("notes".to_string(), "open notepad".to_string());
        assert_eq!(
            parse_inbound_message(r#"{"type":"save_aliases","aliases":{"notes":"open notepad"}}"#)
                .unwrap(),
            UiInboundMessage::SaveAliases {
                aliases: expected_aliases
            }
        );
        assert_eq!(
            parse_inbound_message(
                r#"{"type":"browse_path","target":"gguf_model_path","is_folder":false}"#
            )
            .unwrap(),
            UiInboundMessage::BrowsePath {
                target: BrowseTarget::GgufModelPath,
                is_folder: false,
            }
        );
        assert_eq!(
            parse_inbound_message(
                r#"{"type":"browse_path","target":"new_folder_path","is_folder":true}"#
            )
            .unwrap(),
            UiInboundMessage::BrowsePath {
                target: BrowseTarget::NewFolderPath,
                is_folder: true,
            }
        );

        let draft = SettingsDraft::from_config(&VcaConfig::default());
        let save_json = serde_json::json!({
            "type": "save_settings",
            "draft": draft,
        })
        .to_string();
        assert_eq!(
            parse_inbound_message(&save_json).unwrap(),
            UiInboundMessage::SaveSettings {
                draft: Box::new(draft),
            }
        );
    }

    #[test]
    fn parse_inbound_message_rejects_unknown_fields_malformed_and_oversized() {
        assert!(parse_inbound_message(r#"{"type":"ready","extra":1}"#).is_err());
        assert!(
            parse_inbound_message(r#"{"type":"submit_utterance","text":"hi","shell":true}"#)
                .is_err()
        );
        assert!(parse_inbound_message(r#"{"type":"preview_tts","extra":true}"#).is_err());
        assert!(
            parse_inbound_message(r#"{"type":"save_aliases","aliases":{},"force":true}"#).is_err()
        );
        assert!(
            parse_inbound_message(
                r#"{"type":"browse_path","target":"gguf_model_path","is_folder":false,"root":"C:"}"#
            )
            .is_err()
        );
        assert!(
            parse_inbound_message(
                r#"{"type":"browse_path","target":"arbitrary","is_folder":true}"#
            )
            .is_err()
        );
        assert!(parse_inbound_message(r#"{"type":"not_a_real_message"}"#).is_err());
        assert!(parse_inbound_message("{malformed json").is_err());

        let oversized = format!(
            r#"{{"type":"submit_utterance","text":"{}"}}"#,
            "a".repeat(MAX_INBOUND_IPC_BYTES)
        );
        assert!(oversized.len() > MAX_INBOUND_IPC_BYTES);
        let err = parse_inbound_message(&oversized).unwrap_err();
        assert!(err.contains("exceeds maximum size"));
    }

    #[tokio::test]
    async fn build_push_script_escapes_script_breakers_and_line_separators() {
        let cfg = VcaConfig::default();
        let running = spawn_test_runtime(cfg.clone());
        let payload = build_outbound_payload(
            &running.handle,
            &cfg,
            false,
            Some(UiToast::info("bad </script><tag>\u{2028}line\u{2029}sep")),
        );
        let script = build_push_script(&payload).unwrap();

        assert!(script.starts_with("window.__vcaReceiveState && window.__vcaReceiveState("));
        assert!(script.ends_with(");"));
        assert!(!script.contains("</script>"));
        assert!(!script.contains('<'));
        assert!(!script.contains('>'));
        assert!(!script.contains('\u{2028}'));
        assert!(!script.contains('\u{2029}'));
        assert!(script.contains("\\u003c/script\\u003e\\u003ctag\\u003e\\u2028line\\u2029sep"));

        running.handle.request_shutdown().await;
    }

    #[tokio::test]
    async fn build_outbound_payload_populates_build_id_and_full_command_catalog() {
        let cfg = VcaConfig::default();
        let running = spawn_test_runtime(cfg.clone());
        let payload = build_outbound_payload(&running.handle, &cfg, true, None);

        assert!(payload.full_sync);
        assert!(!payload.build_id.is_empty());
        assert_eq!(payload.build_id, build_identifier());
        assert!(payload.compact_mode);
        let catalog = payload
            .command_catalog
            .as_ref()
            .expect("full_sync includes command_catalog");
        assert_eq!(catalog.len(), 34);
        assert_eq!(catalog.len(), built_in_command_catalog().len());
        assert!(payload.settings_draft.is_some());
        assert!(payload.available_tts_voices.is_some());
        assert!(payload.command_aliases.is_some());
        assert!(payload.redacted_diagnostics.is_some());

        running.handle.request_shutdown().await;
    }

    #[tokio::test]
    async fn build_outbound_payload_cached_omits_unchanged_fields_on_delta() {
        let cfg = VcaConfig::default();
        let running = spawn_test_runtime(cfg.clone());
        let mut cache = OutboundCache::new();
        let mut snap = running.handle.snapshot();

        // First call with full_sync=false promotes to full sync because cache is cold.
        let initial = build_outbound_payload_cached(
            &snap,
            &cfg,
            &running.handle,
            false,
            None,
            None,
            false,
            &mut cache,
        );
        assert!(initial.full_sync);
        assert!(initial.settings_draft.is_some());
        assert!(initial.command_catalog.is_some());
        assert!(initial.redacted_diagnostics.is_some());

        // Second delta with unchanged diagnostics omits bulky keys completely from JSON.
        snap.live_transcript = "partial transcript".to_string();
        let delta = build_outbound_payload_cached(
            &snap,
            &cfg,
            &running.handle,
            false,
            None,
            Some(BrowseResult {
                target: "new_folder_path".to_string(),
                path: r"D:\Projects".to_string(),
            }),
            false,
            &mut cache,
        );
        assert!(!delta.full_sync);
        assert!(delta.redacted_diagnostics.is_none());
        assert!(delta.settings_draft.is_none());
        assert!(delta.command_catalog.is_none());
        assert!(delta.available_tts_voices.is_none());
        assert!(delta.command_aliases.is_none());
        let json = serde_json::to_value(&delta).unwrap();
        assert!(json.get("redacted_diagnostics").is_none());
        assert!(json.get("settings_draft").is_none());
        assert!(json.get("command_catalog").is_none());
        assert!(json.get("available_tts_voices").is_none());
        assert!(json.get("command_aliases").is_none());
        assert_eq!(json["browse_result"]["target"], "new_folder_path");

        // Changing phase updates diagnostics only, still omitting static catalogs/draft.
        snap.phase = RuntimePhase::Executing;
        let diag_delta = build_outbound_payload_cached(
            &snap,
            &cfg,
            &running.handle,
            false,
            None,
            None,
            false,
            &mut cache,
        );
        assert!(!diag_delta.full_sync);
        assert!(diag_delta.redacted_diagnostics.is_some());
        assert!(diag_delta.settings_draft.is_none());
        assert!(diag_delta.command_catalog.is_none());

        running.handle.request_shutdown().await;
    }

    #[test]
    fn build_mic_level_script_clamps_and_sanitizes() {
        assert_eq!(
            build_mic_level_script(0.4267),
            "window.__vcaReceiveMicLevel && window.__vcaReceiveMicLevel(0.427);"
        );
        assert_eq!(
            build_mic_level_script(-0.5),
            "window.__vcaReceiveMicLevel && window.__vcaReceiveMicLevel(0.000);"
        );
        assert_eq!(
            build_mic_level_script(1.8),
            "window.__vcaReceiveMicLevel && window.__vcaReceiveMicLevel(1.000);"
        );
        assert_eq!(
            build_mic_level_script(f32::NAN),
            "window.__vcaReceiveMicLevel && window.__vcaReceiveMicLevel(0.000);"
        );
        assert_eq!(
            build_mic_level_script(f32::INFINITY),
            "window.__vcaReceiveMicLevel && window.__vcaReceiveMicLevel(0.000);"
        );
    }

    #[tokio::test]
    async fn dispatch_invalid_save_settings_returns_error_toast_without_mutating_config() {
        let original = VcaConfig::default();
        let mut current = original.clone();
        let running = spawn_test_runtime(original.clone());

        let mut bad_draft = SettingsDraft::from_config(&original);
        bad_draft.default_browser = "invalid-browser".to_string();

        let effect = dispatch_inbound_message(
            UiInboundMessage::SaveSettings {
                draft: Box::new(bad_draft),
            },
            &running.handle,
            &mut current,
        );
        match effect {
            IpcDispatchEffect::PushState { toast: Some(toast) } => {
                assert_eq!(toast.level, "error");
                assert!(toast.message.contains("Default browser"));
            }
            other => panic!("expected error PushState toast, got {other:?}"),
        }
        assert_eq!(
            current.general.default_browser,
            original.general.default_browser
        );
        assert_eq!(current.hotkeys.push_to_talk, original.hotkeys.push_to_talk);

        let mut bad_tts_draft = SettingsDraft::from_config(&original);
        bad_tts_draft.tts_volume = 999;
        let tts_effect = dispatch_inbound_message(
            UiInboundMessage::SaveSettings {
                draft: Box::new(bad_tts_draft),
            },
            &running.handle,
            &mut current,
        );
        match tts_effect {
            IpcDispatchEffect::PushState { toast: Some(toast) } => {
                assert_eq!(toast.level, "error");
                assert!(toast.message.contains("TTS volume"));
            }
            other => panic!("expected TTS error PushState toast, got {other:?}"),
        }
        assert_eq!(
            current.general.default_browser,
            original.general.default_browser
        );

        running.handle.request_shutdown().await;
    }

    #[tokio::test]
    async fn dispatch_ready_browse_and_invalid_aliases() {
        let cfg = VcaConfig::default();
        let mut current = cfg.clone();
        let running = spawn_test_runtime(cfg);

        assert_eq!(
            dispatch_inbound_message(UiInboundMessage::Ready, &running.handle, &mut current),
            IpcDispatchEffect::PushFullState { toast: None }
        );
        assert_eq!(
            dispatch_inbound_message(
                UiInboundMessage::BrowsePath {
                    target: BrowseTarget::GgufModelPath,
                    is_folder: false,
                },
                &running.handle,
                &mut current,
            ),
            IpcDispatchEffect::BrowsePath {
                target: BrowseTarget::GgufModelPath,
                is_folder: false,
            }
        );

        let mut bad_aliases = BTreeMap::new();
        bad_aliases.insert("   ".to_string(), "open notepad".to_string());
        match dispatch_inbound_message(
            UiInboundMessage::SaveAliases {
                aliases: bad_aliases,
            },
            &running.handle,
            &mut current,
        ) {
            IpcDispatchEffect::PushState { toast: Some(toast) } => {
                assert_eq!(toast.level, "error");
            }
            other => panic!("expected error PushState toast, got {other:?}"),
        }

        running.handle.request_shutdown().await;
    }

    #[tokio::test]
    async fn dispatch_empty_utterance_is_noop_and_window_effects_pass_through() {
        let cfg = VcaConfig::default();
        let mut current = cfg.clone();
        let running = spawn_test_runtime(cfg);

        assert_eq!(
            dispatch_inbound_message(
                UiInboundMessage::SubmitUtterance {
                    text: "   \t\n ".to_string()
                },
                &running.handle,
                &mut current,
            ),
            IpcDispatchEffect::None
        );
        assert_eq!(
            dispatch_inbound_message(
                UiInboundMessage::SetCompactMode { compact: true },
                &running.handle,
                &mut current,
            ),
            IpcDispatchEffect::SetCompactMode(true)
        );
        assert_eq!(
            dispatch_inbound_message(
                UiInboundMessage::MinimizeToTray,
                &running.handle,
                &mut current,
            ),
            IpcDispatchEffect::MinimizeToTray
        );
        assert_eq!(
            dispatch_inbound_message(UiInboundMessage::ExitApp, &running.handle, &mut current),
            IpcDispatchEffect::ExitApp
        );

        running.handle.request_shutdown().await;
    }
}
