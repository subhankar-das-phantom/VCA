//! Cycle 5 Iteration C:
//! - Priority 4: WaitingForClarification vs ConfirmationRequired vs Blocked vs Failed vs Cancelled distinctions
//! - Priority 5: Crash recovery & runtime fault-injection resilience tests

mod common;

use common::{MockPlatform, build_test_registry, default_test_config};
use serde_json::json;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use vca::audio::AudioError;
use vca::audio::capture::{
    ActiveCaptureHandle, AudioCaptureBackend, AudioDeviceInfo, CapturedAudio,
};
use vca::audio::resampler::AudioFormatSpec;
use vca::audio::ring_buffer::CaptureMetricsSnapshot;
use vca::automation::platform::WindowInfo;
use vca::browser::{
    BrowserController, BrowserError, BrowserKind, BrowserTargetIdentity, CdpTransport,
    MockCdpTransport,
};
use vca::config::{load_or_recover_preferences_from, load_vca_config};
use vca::execution::action::TaskId;
use vca::execution::cancellation::{CancellationController, TaskToken};
use vca::perception::{CapturedFrame, OcrError, OcrLimits};
use vca::planner::VcaSession;
use vca::reasoning::{
    ReasoningError, ReasoningFuture, ReasoningHealth, ReasoningProvider, ReasoningRequest,
    ReasoningResponse,
};
use vca::runtime::{
    FirstRunDiagnostics, ManagedModelKind, RuntimeCommand, RuntimePhase, spawn_vca_runtime,
};
use vca::speech::SpeechError;
use vca::speech::engine::{TranscriptionEngine, TranscriptionOutcome};
use vca::speech::vad::EnergyVad;
use vca::speech::worker::SpeechPipelineWorker;

#[derive(Clone)]
enum FaultAudioBehavior {
    Speech,
    DisconnectOnStop,
    FailOnStart,
}

struct FaultAudio {
    behavior: Mutex<FaultAudioBehavior>,
}

impl FaultAudio {
    fn ready() -> Arc<Self> {
        Arc::new(Self {
            behavior: Mutex::new(FaultAudioBehavior::Speech),
        })
    }

    fn set(&self, b: FaultAudioBehavior) {
        *self.behavior.lock().unwrap() = b;
    }
}

struct FaultHandle(FaultAudioBehavior);

impl ActiveCaptureHandle for FaultHandle {
    fn is_healthy(&self) -> bool {
        !matches!(self.0, FaultAudioBehavior::DisconnectOnStop)
    }

    fn last_error(&self) -> Option<String> {
        matches!(self.0, FaultAudioBehavior::DisconnectOnStop)
            .then(|| "simulated mic disconnect".to_string())
    }

    fn metrics(&self) -> CaptureMetricsSnapshot {
        CaptureMetricsSnapshot::default()
    }

    fn stop_and_drain(self: Box<Self>) -> Result<CapturedAudio, AudioError> {
        match self.0 {
            FaultAudioBehavior::Speech => {
                let mut samples = vec![0.0f32; 16_000];
                for (i, s) in samples.iter_mut().enumerate().take(6_000).skip(1_000) {
                    *s = ((i as f32) * 0.05).sin() * 0.25;
                }
                Ok(CapturedAudio {
                    samples_interleaved: samples,
                    format: AudioFormatSpec {
                        sample_rate: 16_000,
                        channels: 1,
                    },
                    metrics: CaptureMetricsSnapshot::default(),
                    device_error: None,
                })
            }
            FaultAudioBehavior::DisconnectOnStop => Err(AudioError::DeviceDisconnected(
                "microphone unplugged mid-recording".to_string(),
            )),
            FaultAudioBehavior::FailOnStart => unreachable!(),
        }
    }
}

impl AudioCaptureBackend for FaultAudio {
    fn list_input_devices(&self) -> Result<Vec<AudioDeviceInfo>, AudioError> {
        match *self.behavior.lock().unwrap() {
            FaultAudioBehavior::FailOnStart => Ok(Vec::new()),
            _ => Ok(vec![AudioDeviceInfo {
                name: "Cycle 5 Fault Test Mic".to_string(),
                default_sample_rate: 16_000,
                default_channels: 1,
                is_default: true,
            }]),
        }
    }

    fn start_capture(
        &self,
        _config: &vca::config::AudioConfig,
    ) -> Result<Box<dyn ActiveCaptureHandle>, AudioError> {
        let b = self.behavior.lock().unwrap().clone();
        match b {
            FaultAudioBehavior::FailOnStart => Err(AudioError::NoInputDevice),
            other => Ok(Box::new(FaultHandle(other))),
        }
    }
}

struct ControlledStt {
    reply: Arc<Mutex<Result<String, String>>>,
    delay: Duration,
}

impl TranscriptionEngine for ControlledStt {
    fn model_name(&self) -> &str {
        "cycle5-fault-stt"
    }

    fn warm_up(&mut self) -> Result<f64, SpeechError> {
        Ok(0.1)
    }

    fn transcribe(&mut self, samples_16k: &[f32]) -> Result<TranscriptionOutcome, SpeechError> {
        if !self.delay.is_zero() {
            std::thread::sleep(self.delay);
        }
        match self.reply.lock().unwrap().clone() {
            Ok(text) => Ok(TranscriptionOutcome {
                text,
                inference_ms: 1.0,
                audio_duration_ms: (samples_16k.len() as f64) / 16.0,
                rtf: 0.01,
                was_cold: false,
            }),
            Err(e) => Err(SpeechError::InferenceFailure(e)),
        }
    }
}

struct FailingMidInferenceReasoning {
    cfg: vca::config::ReasoningConfig,
    alive: AtomicBool,
}

impl ReasoningProvider for FailingMidInferenceReasoning {
    fn config(&self) -> &vca::config::ReasoningConfig {
        &self.cfg
    }

    fn health(&self) -> ReasoningFuture<'_, ReasoningHealth> {
        let ready = self.alive.load(Ordering::SeqCst);
        Box::pin(async move {
            ReasoningHealth {
                available: ready,
                ready,
                endpoint: None,
                model_path: None,
                pid: None,
                last_error: (!ready).then(|| "Ollama daemon crashed mid-request".into()),
            }
        })
    }

    fn warm_up<'a>(
        &'a self,
        _token: &'a TaskToken,
    ) -> ReasoningFuture<'a, Result<(), ReasoningError>> {
        Box::pin(async { Err(ReasoningError::Timeout { timeout_ms: 25 }) })
    }

    fn propose_actions(
        &self,
        _request: ReasoningRequest,
    ) -> ReasoningFuture<'_, Result<ReasoningResponse, ReasoningError>> {
        Box::pin(async move {
            tokio::time::sleep(Duration::from_millis(25)).await;
            self.alive.store(false, Ordering::SeqCst);
            Err(ReasoningError::Timeout { timeout_ms: 25 })
        })
    }

    fn shutdown(&self) -> ReasoningFuture<'_, Result<(), ReasoningError>> {
        Box::pin(async { Ok(()) })
    }
}

#[tokio::test]
async fn priority4_runtime_distinguishes_waiting_for_clarification_from_confirmation_and_failure() {
    let mut cfg = default_test_config();
    cfg.reasoning.enabled = false;
    let platform = MockPlatform::new();
    let registry = build_test_registry(None);
    let browser = Arc::new(BrowserController::new(400, 800));
    let worker = SpeechPipelineWorker::spawn_with_backends(
        cfg.audio.clone(),
        cfg.speech.clone(),
        EnergyVad::new(512, 0.01),
        ControlledStt {
            reply: Arc::new(Mutex::new(Ok("Open Notepad".into()))),
            delay: Duration::ZERO,
        },
        false,
    );
    let diag = FirstRunDiagnostics {
        version: "0.1.0-test".into(),
        mic_ready: true,
        mic_status: "Ready".into(),
        stt_ready: true,
        stt_status: "Ready".into(),
        registered_apps_count: 8,
        ..Default::default()
    };

    let running = spawn_vca_runtime(
        Arc::clone(&platform),
        FaultAudio::ready(),
        browser,
        registry,
        cfg,
        worker,
        None,
        diag,
        None,
        None,
    );

    // "Not that button." -> WaitingForClarification (NEVER red Failed and NEVER ConfirmationRequired).
    running
        .handle
        .send(RuntimeCommand::SubmitUtterance("Not that button.".into()))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(60)).await;
    let clar_snap = running.handle.snapshot();
    assert_eq!(clar_snap.phase, RuntimePhase::WaitingForClarification);
    assert_eq!(clar_snap.phase.label(), "Needs Clarification");
    assert!(clar_snap.pending_confirmation.is_none());
    assert!(clar_snap.last_error.is_none());

    // Subsequent valid command transitions cleanly to Completed!
    running
        .handle
        .send(RuntimeCommand::SubmitUtterance("Open Notepad.".into()))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(running.handle.snapshot().phase, RuntimePhase::Completed);

    running.handle.request_shutdown().await;
    let _ = tokio::time::timeout(Duration::from_secs(3), running.join_handle).await;
}

#[tokio::test]
async fn priority5_resilience_ollama_crash_mic_disconnect_speech_load_failure_and_active_shutdown()
{
    let mut cfg = default_test_config();
    cfg.reasoning.enabled = true;
    cfg.reasoning.warm_up = false;
    let platform = MockPlatform::new();
    let audio = FaultAudio::ready();
    let stt_reply = Arc::new(Mutex::new(Ok("Open Notepad".into())));
    let worker = SpeechPipelineWorker::spawn_with_backends(
        cfg.audio.clone(),
        cfg.speech.clone(),
        EnergyVad::new(512, 0.01),
        ControlledStt {
            reply: Arc::clone(&stt_reply),
            delay: Duration::from_millis(20),
        },
        true,
    );
    let reasoning: Arc<dyn ReasoningProvider> = Arc::new(FailingMidInferenceReasoning {
        cfg: cfg.reasoning.clone(),
        alive: AtomicBool::new(true),
    });

    let running = spawn_vca_runtime(
        Arc::clone(&platform),
        Arc::clone(&audio),
        Arc::new(BrowserController::new(400, 800)),
        build_test_registry(None),
        cfg,
        worker,
        Some(reasoning),
        FirstRunDiagnostics {
            version: "0.1.0-test".into(),
            mic_ready: true,
            stt_ready: true,
            registered_apps_count: 8,
            ..Default::default()
        },
        None,
        None,
    );

    // 1. Ollama crashes mid-inference -> settles cleanly to Failed; deterministic fast path survives!
    running
        .handle
        .send(RuntimeCommand::SubmitUtterance(
            "please handle my complex nonexistent thought cleanly".into(),
        ))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(running.handle.snapshot().phase, RuntimePhase::Failed);

    running
        .handle
        .send(RuntimeCommand::SubmitUtterance("Open Chrome.".into()))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(running.handle.snapshot().phase, RuntimePhase::Completed);

    // 2. Microphone disconnects mid-recording and on start -> Failed cleanly, then recovers!
    audio.set(FaultAudioBehavior::DisconnectOnStop);
    running
        .handle
        .send(RuntimeCommand::StartListening)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    running
        .handle
        .send(RuntimeCommand::StopListening)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;
    let mic_err = running.handle.snapshot();
    assert_eq!(mic_err.phase, RuntimePhase::Failed);
    assert!(!mic_err.listening);

    audio.set(FaultAudioBehavior::FailOnStart);
    running
        .handle
        .send(RuntimeCommand::StartListening)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(running.handle.snapshot().phase, RuntimePhase::Failed);
    assert!(!running.handle.snapshot().listening);

    audio.set(FaultAudioBehavior::Speech);
    running
        .handle
        .send(RuntimeCommand::StartListening)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    running
        .handle
        .send(RuntimeCommand::StopListening)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(running.handle.snapshot().phase, RuntimePhase::Completed);

    // 3. Shutdown while PTT listening/capturing completes fast with shutdown_completed == true.
    running
        .handle
        .send(RuntimeCommand::StartListening)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    running.handle.request_shutdown().await;
    tokio::time::timeout(Duration::from_secs(2), running.join_handle)
        .await
        .expect("runtime must shut down promptly while listening")
        .expect("runtime join handle must not panic");
    assert!(running.handle.snapshot().shutdown_completed);

    // 4. Real SpeechPipelineWorker::spawn_default with missing/corrupt model dir fails SwitchConfig explicitly.
    let tmp_models = tempfile::tempdir().unwrap();
    let mut bad_cfg = default_test_config();
    bad_cfg.speech.enabled = false; // starts disabled cleanly without blocking
    bad_cfg.speech.models_dir = tmp_models.path().to_path_buf();
    bad_cfg.reasoning.enabled = false;
    let worker_real =
        SpeechPipelineWorker::spawn_default(bad_cfg.audio.clone(), bad_cfg.speech.clone());
    let running2 = spawn_vca_runtime(
        Arc::clone(&platform),
        Arc::clone(&audio),
        Arc::new(BrowserController::new(400, 800)),
        build_test_registry(None),
        bad_cfg,
        worker_real,
        None,
        FirstRunDiagnostics {
            version: "0.1.0-test".into(),
            mic_ready: true,
            stt_ready: false,
            registered_apps_count: 8,
            ..Default::default()
        },
        None,
        None,
    );
    running2
        .handle
        .send(RuntimeCommand::ActivateModel {
            kind: ManagedModelKind::Speech,
            id: "missing-corrupt-model-xyz".into(),
            persist: false,
        })
        .await
        .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let s = running2.handle.snapshot();
        if s.loading_model_label.is_none() && s.last_error.is_some() {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for failed speech model load cleanup: loading={:?}, err={:?}",
            s.loading_model_label,
            s.last_error
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let model_fail = running2.handle.snapshot();
    assert!(model_fail.loading_model_label.is_none());
    assert!(!model_fail.diagnostics.stt_ready);
    assert!(model_fail.last_error.is_some());
    running2.handle.request_shutdown().await;
    let _ = tokio::time::timeout(Duration::from_secs(2), running2.join_handle).await;
}

#[tokio::test]
async fn priority5_resilience_browser_disconnect_window_close_malformed_configs_and_ocr_failures() {
    // 1. Browser & NM transport disconnects mid-session then reconnects without hanging.
    let drop_flag = Arc::new(AtomicBool::new(false));
    let drop_ref = Arc::clone(&drop_flag);
    let transport = Arc::new(MockCdpTransport::new());
    transport.set_handler(move |_sid, method, _params| {
        if drop_ref.load(Ordering::SeqCst) {
            return Err(BrowserError::Disconnected(
                "simulated browser exit / NM pipe EOF".into(),
            ));
        }
        match method {
            "Target.getTargets" => Ok(json!({
                "targetInfos": [{
                    "targetId": "t-1", "type": "page", "title": "Doc", "url": "https://example.com", "attached": true
                }]
            })),
            "DOM.enable" | "Accessibility.enable" | "Runtime.enable" | "Page.enable" => {
                Ok(json!({}))
            }
            "DOM.getDocument" => Ok(json!({"root": {"nodeId": 1, "childNodeCount": 0}})),
            "Accessibility.getFullAXTree" => Ok(json!({
                "nodes": [{ "nodeId": 1, "role": { "value": "RootWebArea" }, "name": { "value": "Recovered Page" }, "childIds": [] }]
            })),
            _ => Ok(json!({})),
        }
    });
    let browser = Arc::new(BrowserController::for_transport(
        BrowserKind::Chrome,
        transport as Arc<dyn CdpTransport>,
        BrowserTargetIdentity {
            target_id: "t-1".into(),
            session_id: Some("s-1".into()),
            origin: "https://example.com".into(),
            url: "https://example.com".into(),
            title: "Doc".into(),
        },
        Some("s-1".into()),
        Duration::from_millis(500),
    ));

    let platform = MockPlatform::new();
    let mut session = VcaSession::new_with_browser(
        platform.clone(),
        default_test_config(),
        build_test_registry(None),
        browser,
    );
    drop_flag.store(true, Ordering::SeqCst);
    let disc_rep = session.handle_utterance("Read this page.").await.unwrap();
    assert!(!disc_rep.outcomes[0].is_completed());
    drop_flag.store(false, Ordering::SeqCst);
    let rec_rep = session.handle_utterance("Read this page.").await.unwrap();
    assert!(rec_rep.outcomes[0].is_completed());

    // 2. Target window closed mid-interaction -> Focus/TypeText must fail rather than typing blind!
    let np_win = WindowInfo {
        hwnd: 777,
        pid: 888,
        process_name: "notepad.exe".into(),
        exe_path: None,
        title: "Untitled - Notepad".into(),
        class_name: "Notepad".into(),
        is_visible: true,
        is_minimized: false,
        is_elevated: false,
    };
    platform.add_window(np_win);
    session.handle_utterance("Focus Notepad.").await.unwrap();
    let _ = platform.take_calls();
    platform.windows.lock().unwrap().clear();
    *platform.foreground.lock().unwrap() = None;
    let rep_closed = session
        .handle_utterance("Focus Notepad and type should not land")
        .await
        .unwrap();
    assert!(
        !rep_closed.outcomes.iter().all(|o| o.is_completed()),
        "closing target window must fail Focus instead of typing blind: {:?}",
        rep_closed.outcomes
    );
    assert!(
        !platform
            .take_calls()
            .iter()
            .any(|c| matches!(c, common::RecordedCall::TypeText(_))),
        "TypeText must never execute after target window vanished"
    );

    // 3. OCR empty / corrupt / truncated buffers rejected cleanly without panic.
    let empty_frame = CapturedFrame {
        width: 0,
        height: 0,
        stride_bytes: 0,
        bgra_pixels: Vec::new(),
        origin_x: 0,
        origin_y: 0,
        dpi_scale_pct: 100,
        captured_at_epoch_ms: 0,
        window_hwnd: None,
        window_title: String::new(),
        process_name: String::new(),
    };
    assert_eq!(
        empty_frame.validate(&OcrLimits::default()),
        Err(OcrError::EmptyImage)
    );
    let truncated_frame = CapturedFrame {
        width: 100,
        height: 100,
        stride_bytes: 400,
        bgra_pixels: vec![0u8; 64],
        origin_x: 0,
        origin_y: 0,
        dpi_scale_pct: 100,
        captured_at_epoch_ms: 0,
        window_hwnd: None,
        window_title: String::new(),
        process_name: String::new(),
    };
    assert!(matches!(
        truncated_frame.validate(&OcrLimits::default()),
        Err(OcrError::InvalidImageData(_))
    ));

    // 4. Malformed config.toml returns explicit error; corrupt preferences.toml backs up safely!
    let tmp = tempfile::tempdir().unwrap();
    let bad_cfg = tmp.path().join("bad_config.toml");
    std::fs::write(&bad_cfg, "this is = [not valid toml").unwrap();
    assert!(load_vca_config(Some(&bad_cfg)).is_err());

    let bad_prefs = tmp.path().join("preferences.toml");
    std::fs::write(&bad_prefs, "schema_version = 999\nbroken == true").unwrap();
    let loaded = load_or_recover_preferences_from(&bad_prefs);
    assert!(loaded.recovered_corrupt_backup.is_some());
    assert!(loaded.recovered_corrupt_backup.unwrap().exists());
    assert_eq!(loaded.preferences.schema_version, 1);

    // 5. Mid-workflow TaskToken cancellation aborts immediately cleanly.
    let cancel = CancellationController::new();
    let tok = cancel.begin_task(None);
    let _ = cancel.cancel_active("fault-injection cancel");
    assert!(tok.is_stale());
    let _ = TaskId(1);
}

#[tokio::test]
async fn priority9_privacy_summary_tracks_extracted_content_incognito_and_clears_on_command() {
    let transport = Arc::new(MockCdpTransport::new());
    let incog_flag = Arc::new(AtomicBool::new(false));
    let incog_ref = Arc::clone(&incog_flag);
    transport.set_handler(move |_sid, method, _params| {
        let incog = incog_ref.load(Ordering::SeqCst);
        match method {
            "Target.getTargets" => {
                let mut targets = vec![json!({
                    "targetId": "t-p9",
                    "type": "page",
                    "title": "Public Docs",
                    "url": "https://docs.example",
                    "attached": !incog,
                    "active": !incog,
                    "incognito": false
                })];
                if incog {
                    targets.push(json!({
                        "targetId": "t-p9-incog",
                        "type": "page",
                        "title": "Private Page",
                        "url": "https://private.example",
                        "attached": true,
                        "active": true,
                        "incognito": true
                    }));
                }
                Ok(json!({ "targetInfos": targets }))
            }
            "Target.attachToTarget" => Ok(json!({
                "sessionId": if incog { "s-p9-incog" } else { "s-p9" }
            })),
            "DOM.enable" | "Accessibility.enable" | "Runtime.enable" | "Page.enable" => Ok(json!({})),
            "DOM.getDocument" => Ok(json!({"root": {"nodeId": 1, "childNodeCount": 1}})),
            "Accessibility.getFullAXTree" => Ok(json!({
                "nodes": [
                    { "nodeId": 1, "role": { "value": "RootWebArea" }, "name": { "value": "Docs" }, "childIds": [2] },
                    { "nodeId": 2, "role": { "value": "paragraph" }, "name": { "value": "Rust local privacy documentation content." }, "childIds": [] }
                ]
            })),
            _ => Ok(json!({})),
        }
    });
    let browser = Arc::new(BrowserController::for_transport(
        BrowserKind::Chrome,
        transport as Arc<dyn CdpTransport>,
        BrowserTargetIdentity {
            target_id: "t-p9".into(),
            session_id: Some("s-p9".into()),
            origin: "https://docs.example".into(),
            url: "https://docs.example".into(),
            title: "Public Docs".into(),
        },
        Some("s-p9".into()),
        Duration::from_millis(500),
    ));
    let mut cfg = default_test_config();
    cfg.reasoning.enabled = false;
    let running = spawn_vca_runtime(
        MockPlatform::new(),
        FaultAudio::ready(),
        browser,
        build_test_registry(None),
        cfg.clone(),
        SpeechPipelineWorker::spawn_with_backends(
            cfg.audio.clone(),
            cfg.speech.clone(),
            EnergyVad::new(512, 0.01),
            ControlledStt {
                reply: Arc::new(Mutex::new(Ok("Status".into()))),
                delay: Duration::ZERO,
            },
            false,
        ),
        None,
        FirstRunDiagnostics::default(),
        None,
        None,
    );

    async fn wait_snap<F: Fn(&vca::runtime::RuntimeSnapshot) -> bool>(
        handle: &vca::runtime::VcaRuntimeHandle,
        pred: F,
    ) -> vca::runtime::RuntimeSnapshot {
        for _ in 0..80 {
            let s = handle.snapshot();
            if pred(&s) {
                return s;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        handle.snapshot()
    }

    // 1. Standard read exposes transparent extracted summary metadata cleanly, local-only always true.
    running
        .handle
        .send(RuntimeCommand::SubmitUtterance("Read this page.".into()))
        .await
        .unwrap();
    let snap1 = wait_snap(&running.handle, |s| s.privacy.has_extracted_content).await;
    assert!(snap1.privacy.local_only_inference);
    assert!(snap1.privacy.screen_capture_on_demand_only);
    assert!(snap1.privacy.clipboard_on_demand_only);
    assert!(!snap1.privacy.browser_incognito);
    assert!(snap1.privacy.has_extracted_content);
    assert!(snap1.privacy.extracted_chars > 0);

    // 2. Clear Task Context drops extracted text immediately cleanly.
    running
        .handle
        .send(RuntimeCommand::ClearTaskContext)
        .await
        .unwrap();
    let snap2 = wait_snap(&running.handle, |s| {
        !s.privacy.has_extracted_content && s.privacy.extracted_chars == 0
    })
    .await;
    assert!(!snap2.privacy.has_extracted_content);
    assert_eq!(snap2.privacy.extracted_chars, 0);

    // 3. Switching to & reading an incognito tab marks incognito=true and retains ZERO extracted text!
    incog_flag.store(true, Ordering::SeqCst);
    running
        .handle
        .send(RuntimeCommand::SubmitUtterance(
            "Switch tab to Private Page.".into(),
        ))
        .await
        .unwrap();
    let _ = wait_snap(&running.handle, |s| s.privacy.browser_incognito).await;
    running
        .handle
        .send(RuntimeCommand::SubmitUtterance("Read this page.".into()))
        .await
        .unwrap();
    let snap3 = wait_snap(&running.handle, |s| {
        s.recent_activity
            .iter()
            .any(|a| a.text.contains("-> Read ") && a.text.contains("Private Page"))
    })
    .await;
    assert!(
        snap3.privacy.browser_incognito,
        "expected incognito=true in snap3: phase={:?}, last_error={:?}, activity={:?}",
        snap3.phase, snap3.last_error, snap3.recent_activity,
    );
    assert!(!snap3.privacy.has_extracted_content);
    assert_eq!(snap3.privacy.extracted_chars, 0);

    running.handle.request_shutdown().await;
    let _ = tokio::time::timeout(Duration::from_secs(2), running.join_handle).await;
}
