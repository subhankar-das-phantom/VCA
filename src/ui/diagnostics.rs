//! Shared, cross-platform diagnostics classification and redaction helpers.

use crate::build_info::build_identifier;
use crate::runtime::{RuntimePhase, RuntimeSnapshot};
use crate::speech::TtsPlaybackState;
use std::fmt::Write as _;

/// Returns a distinct human-readable visual state label shared by Win32 GDI,
/// WebView2 diagnostics, and cross-platform unit tests.
pub(crate) fn visual_state_label(snap: &RuntimeSnapshot) -> &'static str {
    if snap.dictating {
        return "Dictating";
    }
    if snap.listening || snap.phase == RuntimePhase::Listening {
        return "Listening";
    }
    match snap.phase {
        RuntimePhase::Failed => "Error",
        RuntimePhase::WaitingForClarification => "Awaiting selection",
        RuntimePhase::ConfirmationRequired => "Confirmation Required",
        RuntimePhase::Recognizing | RuntimePhase::Interpreting => "Processing",
        RuntimePhase::WaitingForApplication | RuntimePhase::Executing => "Executing",
        RuntimePhase::Blocked => "Blocked",
        _ => match snap.tts_status.state {
            TtsPlaybackState::Speaking => "Speaking",
            TtsPlaybackState::Paused => "Paused",
            _ if snap.last_error.is_some() => "Error",
            _ => snap.phase.label(),
        },
    }
}

/// Maps a raw runtime error message into a coarse, non-sensitive category token.
pub(crate) fn classify_error_category(msg: &str) -> &'static str {
    let lower = msg.to_ascii_lowercase();
    if lower.contains("timeout") || lower.contains("timed out") {
        "timeout"
    } else if lower.contains("denied") || lower.contains("permission") || lower.contains("blocked")
    {
        "permission_or_policy"
    } else if lower.contains("cancel") {
        "cancelled"
    } else if lower.contains("not found") || lower.contains("missing") || lower.contains("no such")
    {
        "not_found"
    } else if lower.contains("connect") || lower.contains("refused") || lower.contains("offline") {
        "connection_failed"
    } else if lower.contains("invalid") || lower.contains("parse") || lower.contains("bound") {
        "validation_error"
    } else if lower.contains("audio") || lower.contains("mic") || lower.contains("stt") {
        "audio_or_stt_error"
    } else {
        "runtime_error"
    }
}

fn tts_state_label(state: TtsPlaybackState) -> &'static str {
    match state {
        TtsPlaybackState::Idle => "Idle",
        TtsPlaybackState::Speaking => "Speaking",
        TtsPlaybackState::Paused => "Paused",
        TtsPlaybackState::Unavailable => "Unavailable",
    }
}

/// Computes a lightweight fingerprint covering only the fields emitted by
/// `format_redacted_diagnostics_copy` so delta IPC updates skip unchanged reports.
pub(crate) fn diagnostics_fingerprint(snap: &RuntimeSnapshot) -> String {
    let d = &snap.diagnostics;
    let vt = &snap.voice_telemetry;
    let p = &snap.privacy;

    let mut key = String::with_capacity(256);
    let _ = write!(
        key,
        "{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{:?}|{:?}|{:?}|{}|{}|{}|{}|{}|{}|{}",
        d.version,
        snap.phase.label(),
        visual_state_label(snap),
        snap.listening,
        snap.dictating,
        d.mic_ready,
        d.audio_devices.len(),
        d.stt_ready,
        d.reasoning_enabled,
        d.reasoning_backend,
        d.reasoning_ready,
        d.ollama_daemon_running,
        d.models.len(),
        d.chrome_manifest_present,
        d.chrome_bridge_connected,
        tts_state_label(snap.tts_status.state),
        snap.tts_status.backend_label,
        snap.tts_status.last_error.is_some(),
        d.registered_apps_count,
        d.registered_folders_count,
        vt.turn_seq,
        vt.press_count,
        vt.executed_count,
        vt.unresolved_count,
        vt.no_speech_count,
        vt.missed_activation_count,
        vt.recognition_error_count,
        vt.cancelled_count,
        p.local_only_inference,
        vt.last_press_to_audio_start_ms.map(f64::to_bits),
        vt.last_cancel_latency_ms.map(f64::to_bits),
        vt.last_turn.as_ref().map(|t| t.format_compact()),
        p.screen_capture_on_demand_only,
        p.clipboard_on_demand_only,
        p.browser_incognito,
        p.extracted_chars,
        p.retained_turns,
        snap.last_error
            .as_deref()
            .map(classify_error_category)
            .unwrap_or("none"),
        snap.recent_activity.len(),
    );
    for entry in snap.recent_activity.iter().rev().take(10) {
        let _ = write!(key, "|A:{}", entry.phase.label());
    }
    for entry in snap.recent_errors.iter().rev().take(10) {
        let _ = write!(
            key,
            "|E:{}:{}:{}",
            entry.seq,
            entry.source,
            classify_error_category(&entry.message)
        );
    }
    key
}

/// Formats strictly technical diagnostics safe for clipboard sharing.
/// NEVER includes raw dictated text, transcripts, clipboard contents, credentials, or page text.
pub(crate) fn format_redacted_diagnostics_copy(snap: &RuntimeSnapshot) -> String {
    let d = &snap.diagnostics;
    let vt = &snap.voice_telemetry;
    let p = &snap.privacy;
    let state_label = visual_state_label(snap);

    let last_ptt_ms = vt
        .last_press_to_audio_start_ms
        .map(|ms| format!("{ms:.1}ms"))
        .unwrap_or_else(|| "n/a".to_string());
    let last_cancel_ms = vt
        .last_cancel_latency_ms
        .map(|ms| format!("{ms:.1}ms"))
        .unwrap_or_else(|| "n/a".to_string());
    let last_turn = vt
        .last_turn
        .as_ref()
        .map(|t| t.format_compact())
        .unwrap_or_else(|| "none".to_string());

    let recent_phases: Vec<&'static str> = snap
        .recent_activity
        .iter()
        .rev()
        .take(10)
        .map(|e| e.phase.label())
        .collect();
    let recent_err_cats: Vec<String> = snap
        .recent_errors
        .iter()
        .rev()
        .take(10)
        .map(|e| {
            format!(
                "#{} {}: {}",
                e.seq,
                e.source,
                classify_error_category(&e.message)
            )
        })
        .collect();

    let tts_state = tts_state_label(snap.tts_status.state);

    format!(
        "VCA Diagnostics (Redacted — no transcript, clipboard, credentials, or page contents)\n\
        Build: {}\n\
        Version: {}\n\
        Phase: {} | VisualState: {} | Listening: {} | Dictating: {}\n\
        Components:\n\
          - Mic: ready={} (audio_devices={})\n\
          - STT: ready={}\n\
          - Reasoning: enabled={} backend={} ready={} ollama_running={} models={}\n\
          - Chrome Bridge: manifest={} connected={}\n\
          - TTS: state={} backend={} has_error={}\n\
          - Registry: apps={} folders={}\n\
        Timing Stats:\n\
          - Turns: {} | Presses: {} | Executed: {} | Unresolved: {} | NoSpeech: {} | Missed: {} | RecErrors: {} | Cancelled: {}\n\
          - Last PTT->Audio: {} | Last Cancel: {}\n\
          - Last Turn: {}\n\
        Privacy Flags:\n\
          - local_only={} on_demand_capture={} on_demand_clipboard={} incognito={} extracted_chars={} retained_turns={}\n\
        Recent Activity Phases: {}\n\
        Recent Error Categories: {}\n\
        Last Error Category: {}\n",
        build_identifier(),
        d.version,
        snap.phase.label(),
        state_label,
        snap.listening,
        snap.dictating,
        d.mic_ready,
        d.audio_devices.len(),
        d.stt_ready,
        d.reasoning_enabled,
        d.reasoning_backend,
        d.reasoning_ready,
        d.ollama_daemon_running,
        d.models.len(),
        d.chrome_manifest_present,
        d.chrome_bridge_connected,
        tts_state,
        snap.tts_status.backend_label,
        snap.tts_status.last_error.is_some(),
        d.registered_apps_count,
        d.registered_folders_count,
        vt.turn_seq,
        vt.press_count,
        vt.executed_count,
        vt.unresolved_count,
        vt.no_speech_count,
        vt.missed_activation_count,
        vt.recognition_error_count,
        vt.cancelled_count,
        last_ptt_ms,
        last_cancel_ms,
        last_turn,
        p.local_only_inference,
        p.screen_capture_on_demand_only,
        p.clipboard_on_demand_only,
        p.browser_incognito,
        p.extracted_chars,
        p.retained_turns,
        if recent_phases.is_empty() {
            "none".to_string()
        } else {
            recent_phases.join(", ")
        },
        if recent_err_cats.is_empty() {
            "none".to_string()
        } else {
            recent_err_cats.join("; ")
        },
        snap.last_error
            .as_deref()
            .map(classify_error_category)
            .unwrap_or("none"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::VcaConfig;
    use crate::runtime::{ActivityEntry, ErrorEntry, FirstRunDiagnostics};

    #[test]
    fn classify_error_category_maps_all_categories() {
        assert_eq!(classify_error_category("Request timed out"), "timeout");
        assert_eq!(classify_error_category("TIMEOUT waiting"), "timeout");
        assert_eq!(
            classify_error_category("Permission denied by policy"),
            "permission_or_policy"
        );
        assert_eq!(
            classify_error_category("action blocked"),
            "permission_or_policy"
        );
        assert_eq!(classify_error_category("user cancelled task"), "cancelled");
        assert_eq!(classify_error_category("window not found"), "not_found");
        assert_eq!(classify_error_category("missing executable"), "not_found");
        assert_eq!(
            classify_error_category("connection refused"),
            "connection_failed"
        );
        assert_eq!(
            classify_error_category("service offline"),
            "connection_failed"
        );
        assert_eq!(
            classify_error_category("invalid TOML parse"),
            "validation_error"
        );
        assert_eq!(
            classify_error_category("value out of bounds"),
            "validation_error"
        );
        assert_eq!(
            classify_error_category("mic device unavailable"),
            "audio_or_stt_error"
        );
        assert_eq!(
            classify_error_category("STT worker exited"),
            "audio_or_stt_error"
        );
        assert_eq!(
            classify_error_category("unexpected failure"),
            "runtime_error"
        );
    }

    #[test]
    fn visual_state_label_covers_priority_states() {
        let mut snap = RuntimeSnapshot::new(&VcaConfig::default(), FirstRunDiagnostics::default());
        assert_eq!(visual_state_label(&snap), "Idle");

        snap.dictating = true;
        assert_eq!(visual_state_label(&snap), "Dictating");
        snap.dictating = false;

        snap.listening = true;
        assert_eq!(visual_state_label(&snap), "Listening");
        snap.listening = false;

        snap.phase = RuntimePhase::WaitingForClarification;
        assert_eq!(visual_state_label(&snap), "Awaiting selection");

        snap.phase = RuntimePhase::Idle;
        snap.tts_status.state = TtsPlaybackState::Speaking;
        assert_eq!(visual_state_label(&snap), "Speaking");

        snap.tts_status.state = TtsPlaybackState::Paused;
        assert_eq!(visual_state_label(&snap), "Paused");

        snap.tts_status.state = TtsPlaybackState::Idle;
        snap.last_error = Some("boom".to_string());
        assert_eq!(visual_state_label(&snap), "Error");
    }

    #[test]
    fn format_redacted_diagnostics_copy_omits_sensitive_canaries() {
        let diag = FirstRunDiagnostics {
            version: "0.1.0".to_string(),
            audio_devices: vec!["Mic Array".to_string()],
            mic_ready: true,
            stt_ready: true,
            chrome_manifest_present: true,
            chrome_bridge_connected: true,
            ..Default::default()
        };
        let mut snap = RuntimeSnapshot::new(&VcaConfig::default(), diag);
        snap.live_transcript = "CANARY_DICTATED_SECRET_TEXT".to_string();
        snap.interpreted_command = "CANARY_API_KEY_VALUE".to_string();
        snap.selected_target = "CANARY_WINDOW_TITLE_SECRET".to_string();
        snap.current_step = "CANARY_PAGE_CONTENT_BODY".to_string();
        snap.last_error = Some("timeout while typing CANARY_PASSWORD_123".to_string());
        snap.privacy.extracted_source_label = Some("https://secret.example/CANARY_URL".to_string());
        snap.recent_activity.push_back(ActivityEntry {
            seq: 1,
            phase: RuntimePhase::Completed,
            text: "Dictated CANARY_CLIPBOARD_SECRET".to_string(),
        });
        snap.recent_errors.push_back(ErrorEntry {
            seq: 2,
            source: "clipboard".to_string(),
            message: "permission denied for CANARY_CREDENTIAL".to_string(),
        });

        let copied = format_redacted_diagnostics_copy(&snap);
        assert!(copied.contains(&build_identifier()));
        assert!(copied.contains("Mic: ready=true"));
        assert!(copied.contains("STT: ready=true"));
        assert!(copied.contains("Chrome Bridge: manifest=true connected=true"));
        assert!(copied.contains("TTS: state=Idle"));
        assert!(copied.contains("permission_or_policy"));
        assert!(copied.contains("Last Error Category: timeout"));

        for canary in [
            "CANARY_DICTATED_SECRET_TEXT",
            "CANARY_API_KEY_VALUE",
            "CANARY_WINDOW_TITLE_SECRET",
            "CANARY_PAGE_CONTENT_BODY",
            "CANARY_PASSWORD_123",
            "CANARY_URL",
            "CANARY_CLIPBOARD_SECRET",
            "CANARY_CREDENTIAL",
        ] {
            assert!(
                !copied.contains(canary),
                "redacted diagnostics leaked sensitive canary: {canary}"
            );
        }
    }

    #[test]
    fn diagnostics_fingerprint_ignores_transcript_but_tracks_changes() {
        let mut snap = RuntimeSnapshot::new(&VcaConfig::default(), FirstRunDiagnostics::default());
        let base = diagnostics_fingerprint(&snap);

        snap.live_transcript = "hello world".to_string();
        snap.current_step = "typing".to_string();
        assert_eq!(diagnostics_fingerprint(&snap), base);

        snap.phase = RuntimePhase::Executing;
        let after_phase = diagnostics_fingerprint(&snap);
        assert_ne!(after_phase, base);

        snap.last_error = Some("request timed out".to_string());
        assert_ne!(diagnostics_fingerprint(&snap), after_phase);
    }
}
