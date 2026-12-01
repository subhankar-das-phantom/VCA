mod common;

use common::{MockPlatform, build_test_registry, default_test_config};
use serde_json::json;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use vca::audio::AudioError;
use vca::audio::capture::{ActiveCaptureHandle, AudioCaptureBackend, AudioDeviceInfo};
use vca::browser::BrowserController;
use vca::config::{ApplicationsConfig, VcaConfig};
use vca::conversation::AiDestination;
use vca::execution::action::ActionKind;
use vca::intent::DeterministicParser;
use vca::native_messaging::{NmCommand, NmRequest, is_blocked_cdp_method, redact_nm_summary};
use vca::reasoning::{
    ActionProposal, ProposalStatus, ProposedAction, ProposedActionKind, ProposedArguments,
    validate_proposal_with_registry,
};
use vca::runtime::{FirstRunDiagnostics, RuntimeCommand, spawn_vca_runtime};
use vca::safety::{RiskLevel, SafetyPolicy, SafetyVerdict};
use vca::speech::SpeechError;
use vca::speech::engine::{TranscriptionEngine, TranscriptionOutcome};
use vca::speech::vad::EnergyVad;
use vca::speech::worker::SpeechPipelineWorker;
use vca::ui::SettingsDraft;

struct IdleAudio;
impl AudioCaptureBackend for IdleAudio {
    fn list_input_devices(&self) -> Result<Vec<AudioDeviceInfo>, AudioError> {
        Ok(Vec::new())
    }
    fn start_capture(
        &self,
        _config: &vca::config::AudioConfig,
    ) -> Result<Box<dyn ActiveCaptureHandle>, AudioError> {
        Err(AudioError::NoInputDevice)
    }
}

struct StubStt;
impl TranscriptionEngine for StubStt {
    fn model_name(&self) -> &str {
        "stub"
    }
    fn warm_up(&mut self) -> Result<f64, SpeechError> {
        Ok(0.0)
    }
    fn transcribe(&mut self, _: &[f32]) -> Result<TranscriptionOutcome, SpeechError> {
        Ok(TranscriptionOutcome {
            text: String::new(),
            inference_ms: 0.0,
            audio_duration_ms: 0.0,
            rtf: 0.0,
            was_cold: false,
        })
    }
}

#[test]
fn phase8_security_audit_blocks_shell_js_and_path_escapes_across_all_layers() {
    let registry = build_test_registry(None);
    let safety = VcaConfig::default().safety;

    // 1. Parser must never synthesize arbitrary shell/file-delete execution actions
    for dangerous in [
        "run powershell rm -rf C:\\",
        "execute cmd.exe /c del /f *.*",
        "delete C:\\Windows\\System32",
    ] {
        let intent =
            DeterministicParser::parse(dangerous, false, &Default::default(), &registry, "chrome");
        if let vca::intent::ParsedIntent::Actions { actions, .. } = intent {
            let report = SafetyPolicy::evaluate_plan(&actions, &safety, &registry);
            assert!(
                report.blocked_count > 0 || report.confirmation_count > 0 || actions.is_empty(),
                "dangerous input '{dangerous}' must not execute freely: {actions:?}"
            );
        }
    }

    // 2. Validator & Chrome bridge hard-block arbitrary JS and untrusted paths
    for method in [
        "Runtime.evaluate",
        "Runtime.callFunctionOn",
        "Runtime.compileScript",
        "Runtime.runScript",
        "Page.addScriptToEvaluateOnNewDocument",
    ] {
        assert!(
            is_blocked_cdp_method(method),
            "CDP method {method} must stay permanently blocked"
        );
    }

    let js_url_prop = ActionProposal {
        status: ProposalStatus::Resolved,
        actions: vec![ProposedAction {
            kind: ProposedActionKind::NavigateBrowser,
            target: None,
            arguments: ProposedArguments {
                url: Some("javascript:alert(document.cookie)".to_string()),
                browser_id: Some("chrome".to_string()),
                ..Default::default()
            },
        }],
        clarification: None,
    };
    assert!(validate_proposal_with_registry(&js_url_prop, &registry, "chrome").is_err());

    // 3. Unregistered path / folder cannot be opened when allow_unregistered_folder_paths = false
    let mut strict_safety = safety.clone();
    strict_safety.allow_unregistered_folder_paths = false;
    let folder_verdict = SafetyPolicy::evaluate(
        &ActionKind::OpenFolder {
            target: r"C:\Windows\System32".to_string(),
        },
        &strict_safety,
        &registry,
    );
    assert!(matches!(folder_verdict, SafetyVerdict::Blocked { .. }));

    // 4. Elevated UIPI / high-risk actions require confirmation or block
    let shell_verdict = SafetyPolicy::evaluate(
        &ActionKind::RunShellCommand {
            command: "whoami".to_string(),
        },
        &safety,
        &registry,
    );
    assert!(shell_verdict.risk_level() >= RiskLevel::Confirm);

    // 5. Native messaging log redaction strips cookie/auth secrets
    let secret_req = NmRequest::new(
        "audit-1",
        1000,
        NmCommand::SendCdpCommand {
            tab_id: "1".to_string(),
            method: "Network.setCookie".to_string(),
            params: json!({ "value": "TOP_SECRET_SESSION_TOKEN_999" }),
        },
    );
    assert!(!redact_nm_summary(&secret_req).contains("TOP_SECRET_SESSION_TOKEN_999"));

    // 6. SettingsDraft exposes no safety bypass and preserves locked-down safety settings
    let mut base = VcaConfig::default();
    base.safety.require_confirm_for_close = true;
    base.safety.require_confirm_for_submit = true;
    base.safety.allow_unregistered_folder_paths = false;
    let draft = SettingsDraft::from_config(&base);
    let applied = draft.apply_to_config(&base).unwrap();
    assert!(applied.safety.require_confirm_for_close);
    assert!(applied.safety.require_confirm_for_submit);
    assert!(!applied.safety.allow_unregistered_folder_paths);
    let _ = (ApplicationsConfig::default(), AiDestination::Gemini);
}

#[tokio::test]
async fn phase8_dictation_secrets_are_redacted_from_runtime_activity_and_snapshot() {
    let platform = MockPlatform::new();
    let cfg = default_test_config();
    let registry = build_test_registry(None);
    let browser = Arc::new(BrowserController::new(500, 1000));
    let worker = SpeechPipelineWorker::spawn_with_backends(
        cfg.audio.clone(),
        cfg.speech.clone(),
        EnergyVad::new(512, 0.01),
        StubStt,
        false,
    );
    let running = spawn_vca_runtime(
        Arc::clone(&platform),
        Arc::new(IdleAudio),
        browser,
        registry,
        cfg,
        worker,
        None,
        FirstRunDiagnostics::default(),
        None,
        None,
    );

    running
        .handle
        .send(RuntimeCommand::SubmitUtterance("open notepad".to_string()))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;
    running
        .handle
        .send(RuntimeCommand::SubmitUtterance(
            "start dictation".to_string(),
        ))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;

    let secret_phrase = "MY_BANK_PASSWORD_4291_DO_NOT_LOG";
    running
        .handle
        .send(RuntimeCommand::SubmitUtterance(secret_phrase.to_string()))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(60)).await;

    let snap = running.handle.snapshot();
    assert!(!snap.live_transcript.contains(secret_phrase));
    assert!(
        snap.recent_activity
            .iter()
            .all(|e| !e.text.contains(secret_phrase)),
        "dictated sensitive text must never appear in GUI activity logs"
    );

    running.handle.request_shutdown().await;
    let _ = tokio::time::timeout(Duration::from_secs(2), running.join_handle).await;
    let _ = Mutex::new(());
}
