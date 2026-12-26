//! Typed JSON IPC contract bridging the embedded WebView2 UI and `VcaRuntime`.

use crate::build_info::build_identifier;
use crate::config::{
    VcaConfig, load_or_recover_preferences_from, resolve_user_preferences_path,
    save_preferences_atomically,
};
use crate::intent::parser::built_in_command_catalog;
use crate::runtime::{ManagedModelKind, RuntimeCommand, RuntimeSnapshot, VcaRuntimeHandle};
use crate::ui::settings::{SettingsDraft, set_windows_startup_registration};
use serde::{Deserialize, Serialize};

/// Hard ceiling on inbound JSON payloads accepted from the WebView IPC bridge.
pub const MAX_INBOUND_IPC_BYTES: usize = 32_768;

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

/// Complete state payload pushed from the native Rust host into the WebView UI.
#[derive(Debug, Clone, Serialize)]
pub struct UiOutboundPayload {
    pub snapshot: RuntimeSnapshot,
    pub build_id: String,
    pub error_category: Option<&'static str>,
    pub redacted_diagnostics: String,
    pub settings_draft: SettingsDraft,
    pub command_catalog: Vec<CommandCatalogItem>,
    pub compact_mode: bool,
    pub toast: Option<UiToast>,
}

/// Host window action requested after dispatching an inbound WebView IPC message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IpcDispatchEffect {
    None,
    PushState { toast: Option<UiToast> },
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
        UiInboundMessage::Ready => IpcDispatchEffect::PushState { toast: None },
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
                return IpcDispatchEffect::PushState {
                    toast: Some(UiToast::error(format!(
                        "Settings saved, but runtime reload failed: {err}"
                    ))),
                };
            }

            let toast = match startup_warning {
                Some(msg) => UiToast::warning(msg),
                None => UiToast::success("Settings saved."),
            };
            IpcDispatchEffect::PushState { toast: Some(toast) }
        }
        UiInboundMessage::CopyDiagnostics => {
            let snapshot = runtime.snapshot();
            let text = format_redacted_diagnostics(&snapshot);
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

/// Builds the full outbound state snapshot delivered to the WebView UI.
pub fn build_outbound_payload(
    runtime: &VcaRuntimeHandle,
    current_config: &VcaConfig,
    compact_mode: bool,
    toast: Option<UiToast>,
) -> UiOutboundPayload {
    let snapshot = runtime.snapshot();
    let error_category = classify_error_opt(snapshot.last_error.as_deref());
    let redacted_diagnostics = format_redacted_diagnostics(&snapshot);
    let prefs_path = resolve_user_preferences_path(None);
    let prefs = load_or_recover_preferences_from(&prefs_path).preferences;
    let settings_draft = SettingsDraft::from_config_and_preferences(current_config, &prefs);
    let command_catalog = built_in_command_catalog()
        .iter()
        .map(|entry| CommandCatalogItem {
            category: entry.category,
            phrase: entry.phrase,
            description: entry.description,
        })
        .collect();

    UiOutboundPayload {
        snapshot,
        build_id: build_identifier(),
        error_category,
        redacted_diagnostics,
        settings_draft,
        command_catalog,
        compact_mode,
        toast,
    }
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

#[cfg(target_os = "windows")]
fn classify_error_opt(last_error: Option<&str>) -> Option<&'static str> {
    last_error.map(crate::ui::win32_gui::classify_error_category)
}

#[cfg(not(target_os = "windows"))]
fn classify_error_opt(_last_error: Option<&str>) -> Option<&'static str> {
    None
}

#[cfg(target_os = "windows")]
fn format_redacted_diagnostics(snapshot: &RuntimeSnapshot) -> String {
    crate::ui::win32_gui::format_redacted_diagnostics_copy(snapshot)
}

#[cfg(not(target_os = "windows"))]
fn format_redacted_diagnostics(snapshot: &RuntimeSnapshot) -> String {
    format!(
        "VCA Diagnostics\nBuild: {}\nPhase: {}\nMic Ready: {}\nSTT Ready: {}\nReasoning Ready: {}\n",
        build_identifier(),
        snapshot.phase.label(),
        snapshot.diagnostics.mic_ready,
        snapshot.diagnostics.stt_ready,
        snapshot.diagnostics.reasoning_ready,
    )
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
    use crate::runtime::{FirstRunDiagnostics, RunningVcaRuntime, spawn_vca_runtime};
    use crate::speech::SpeechPipelineWorker;
    use std::collections::BTreeMap;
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

        assert!(!payload.build_id.is_empty());
        assert_eq!(payload.build_id, build_identifier());
        assert!(payload.compact_mode);
        assert_eq!(payload.command_catalog.len(), 34);
        assert_eq!(
            payload.command_catalog.len(),
            built_in_command_catalog().len()
        );

        running.handle.request_shutdown().await;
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
