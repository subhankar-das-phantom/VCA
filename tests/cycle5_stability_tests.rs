//! Cycle 5 Iteration F — Priority 10 Sustained Stability, Bounded Growth, and Resource Cleanup Tests

mod common;

use common::{MockPlatform, build_test_registry, default_test_config};
use serde_json::json;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use vca::audio::AudioError;
use vca::audio::capture::{
    ActiveCaptureHandle, AudioCaptureBackend, AudioDeviceInfo, CapturedAudio,
};
use vca::audio::resampler::AudioFormatSpec;
use vca::audio::ring_buffer::CaptureMetricsSnapshot;
use vca::automation::platform::WindowInfo;
use vca::browser::{
    BrowserController, BrowserKind, BrowserTargetIdentity, CdpTransport, MockCdpTransport,
};
use vca::diagnostics::{compute_stats_ms, sample_process_memory};
use vca::planner::VcaSession;
use vca::runtime::{FirstRunDiagnostics, RuntimeCommand, RuntimePhase, spawn_vca_runtime};
use vca::speech::SpeechError;
use vca::speech::engine::{TranscriptionEngine, TranscriptionOutcome};
use vca::speech::vad::EnergyVad;
use vca::speech::worker::SpeechPipelineWorker;

struct SoakAudio {
    fail_capture: AtomicBool,
}

impl SoakAudio {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            fail_capture: AtomicBool::new(false),
        })
    }
}

struct SoakHandle(Vec<f32>);

impl ActiveCaptureHandle for SoakHandle {
    fn is_healthy(&self) -> bool {
        true
    }
    fn last_error(&self) -> Option<String> {
        None
    }
    fn metrics(&self) -> CaptureMetricsSnapshot {
        CaptureMetricsSnapshot::default()
    }
    fn stop_and_drain(self: Box<Self>) -> Result<CapturedAudio, AudioError> {
        Ok(CapturedAudio {
            samples_interleaved: self.0,
            format: AudioFormatSpec {
                sample_rate: 16_000,
                channels: 1,
            },
            metrics: CaptureMetricsSnapshot::default(),
            device_error: None,
        })
    }
}

impl AudioCaptureBackend for SoakAudio {
    fn list_input_devices(&self) -> Result<Vec<AudioDeviceInfo>, AudioError> {
        Ok(vec![AudioDeviceInfo {
            name: "Cycle 5 Soak Mic".into(),
            default_sample_rate: 16_000,
            default_channels: 1,
            is_default: true,
        }])
    }

    fn start_capture(
        &self,
        _config: &vca::config::AudioConfig,
    ) -> Result<Box<dyn ActiveCaptureHandle>, AudioError> {
        if self.fail_capture.load(Ordering::SeqCst) {
            return Err(AudioError::NoInputDevice);
        }
        let mut samples = vec![0.0f32; 16_000];
        for (i, s) in samples.iter_mut().enumerate().take(6_000).skip(1_000) {
            *s = ((i as f32) * 0.05).sin() * 0.25;
        }
        Ok(Box::new(SoakHandle(samples)))
    }
}

struct SoakStt {
    next_phrase: Arc<Mutex<Result<String, String>>>,
}

impl TranscriptionEngine for SoakStt {
    fn model_name(&self) -> &str {
        "cycle5-soak-stt"
    }
    fn warm_up(&mut self) -> Result<f64, SpeechError> {
        Ok(0.1)
    }
    fn transcribe(&mut self, samples_16k: &[f32]) -> Result<TranscriptionOutcome, SpeechError> {
        match self.next_phrase.lock().unwrap().clone() {
            Ok(text) => Ok(TranscriptionOutcome {
                text,
                inference_ms: 0.5,
                audio_duration_ms: (samples_16k.len() as f64) / 16.0,
                rtf: 0.01,
                was_cold: false,
            }),
            Err(e) => Err(SpeechError::InferenceFailure(e)),
        }
    }
}

#[tokio::test]
async fn priority10_sustained_multi_turn_workflow_context_remains_bounded_across_60_turns() {
    let mem_before = sample_process_memory();
    let platform = MockPlatform::new();
    platform.add_window(WindowInfo {
        hwnd: 3001,
        pid: 4001,
        process_name: "chrome.exe".into(),
        exe_path: None,
        title: "Docs - Google Chrome".into(),
        class_name: "Chrome_WidgetWin_1".into(),
        is_visible: true,
        is_minimized: false,
        is_elevated: false,
    });
    let transport = Arc::new(MockCdpTransport::new());
    transport.set_handler(|_sid, method, _params| match method {
        "Target.getTargets" => Ok(json!({
            "targetInfos": [{
                "targetId": "soak-t1", "type": "page", "title": "Rust Stability Guide", "url": "https://example.org", "attached": true
            }]
        })),
        "DOM.enable" | "Accessibility.enable" | "Runtime.enable" | "Page.enable" => Ok(json!({})),
        "DOM.getDocument" => Ok(json!({"root": {"nodeId": 1, "childNodeCount": 1}})),
        "Accessibility.getFullAXTree" => Ok(json!({
            "nodes": [
                { "nodeId": 1, "role": { "value": "RootWebArea" }, "name": { "value": "Guide" }, "childIds": [2] },
                { "nodeId": 2, "role": { "value": "paragraph" }, "name": { "value": "Rust prevents data races at compile time and keeps memory usage deterministic." }, "childIds": [] }
            ]
        })),
        _ => Ok(json!({})),
    });
    let browser = Arc::new(BrowserController::for_transport(
        BrowserKind::Chrome,
        transport as Arc<dyn CdpTransport>,
        BrowserTargetIdentity {
            target_id: "soak-t1".into(),
            session_id: Some("s-soak".into()),
            origin: "https://example.org".into(),
            url: "https://example.org".into(),
            title: "Rust Stability Guide".into(),
        },
        Some("s-soak".into()),
        Duration::from_millis(500),
    ));
    let mut cfg = default_test_config();
    cfg.reasoning.enabled = false;
    let mut session =
        VcaSession::new_with_browser(platform.clone(), cfg, build_test_registry(None), browser);

    let mut cycle_ms = Vec::with_capacity(60);
    let phrases = [
        "Open Chrome.",
        "Read this page.",
        "Summarize it.",
        "Make it shorter.",
        "Copy that.",
        "Open Notepad.",
        "Paste it.",
        "Clear context.",
    ];

    for i in 0..64 {
        let p = phrases[i % phrases.len()];
        let t0 = Instant::now();
        let rep = session.handle_utterance(p).await.unwrap();
        assert!(
            rep.outcomes.iter().all(|o| o.is_completed()),
            "soak step #{i} ('{p}') failed: {:?}",
            rep.outcomes
        );
        cycle_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        let _ = platform.take_calls();
    }

    assert!(
        session.context.history().len() <= 20,
        "TaskContext history exceeded bound: {}",
        session.context.history().len()
    );
    assert!(
        session.context.turns().len() <= 20,
        "TaskContext turns exceeded bound: {}",
        session.context.turns().len()
    );
    let stats = compute_stats_ms(&cycle_ms).unwrap();
    let mem_after = sample_process_memory();
    let delta_ws = (mem_after.working_set_mb - mem_before.working_set_mb).max(0.0);
    println!(
        "[SOAK:64-turn Session] p50={:.2}ms p95={:.2}ms max={:.2}ms | WS before={:.1}MB after={:.1}MB delta=+{:.1}MB",
        stats.p50_ms,
        stats.p95_ms,
        stats.max_ms,
        mem_before.working_set_mb,
        mem_after.working_set_mb,
        delta_ws
    );
    assert!(
        stats.p95_ms < 50.0,
        "session p95 regressed: {:.2}ms",
        stats.p95_ms
    );
    assert!(delta_ws < 40.0, "unexpected WS growth +{delta_ws:.1}MB");
}

#[tokio::test]
async fn priority10_sustained_runtime_cancel_recovery_and_window_soak_clean_shutdown() {
    let mem_before = sample_process_memory();
    let audio = SoakAudio::new();
    let stt_phrase = Arc::new(Mutex::new(Ok("Open Notepad".to_string())));
    let mut cfg = default_test_config();
    cfg.reasoning.enabled = false;
    let worker = SpeechPipelineWorker::spawn_with_backends(
        cfg.audio.clone(),
        cfg.speech.clone(),
        EnergyVad::new(512, 0.01),
        SoakStt {
            next_phrase: Arc::clone(&stt_phrase),
        },
        true,
    );
    let platform = MockPlatform::new();
    let running = spawn_vca_runtime(
        Arc::clone(&platform),
        Arc::clone(&audio),
        Arc::new(BrowserController::new(300, 600)),
        build_test_registry(None),
        cfg,
        worker,
        None,
        FirstRunDiagnostics {
            version: "0.1.0-soak".into(),
            mic_ready: true,
            stt_ready: true,
            registered_apps_count: 8,
            ..Default::default()
        },
        None,
        None,
    );

    for i in 0..30 {
        match i % 3 {
            0 => {
                // Full PTT -> STT -> execution turn
                audio.fail_capture.store(false, Ordering::SeqCst);
                *stt_phrase.lock().unwrap() = Ok("Open Notepad.".into());
                running
                    .handle
                    .send(RuntimeCommand::StartListening)
                    .await
                    .unwrap();
                tokio::time::sleep(Duration::from_millis(8)).await;
                running
                    .handle
                    .send(RuntimeCommand::StopListening)
                    .await
                    .unwrap();
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            1 => {
                // Mid-PTT cancel cycle
                running
                    .handle
                    .send(RuntimeCommand::StartListening)
                    .await
                    .unwrap();
                tokio::time::sleep(Duration::from_millis(6)).await;
                running
                    .handle
                    .send(RuntimeCommand::CancelActive(format!("soak cancel #{i}")))
                    .await
                    .unwrap();
                tokio::time::sleep(Duration::from_millis(12)).await;
            }
            _ => {
                // Faulted capture failure followed by immediate recovery via text command
                audio.fail_capture.store(true, Ordering::SeqCst);
                running
                    .handle
                    .send(RuntimeCommand::StartListening)
                    .await
                    .unwrap();
                tokio::time::sleep(Duration::from_millis(12)).await;
                running
                    .handle
                    .send(RuntimeCommand::SubmitUtterance("Open Chrome.".into()))
                    .await
                    .unwrap();
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }
        let _ = platform.take_calls();
    }

    let snap = running.handle.snapshot();
    assert!(snap.recent_activity.len() <= 100);
    assert!(snap.recent_errors.len() <= 32);
    assert!(!snap.listening);
    assert_ne!(snap.phase, RuntimePhase::Listening);
    assert!(snap.voice_telemetry.cancelled_count >= 10);

    let t_shutdown = Instant::now();
    running.handle.request_shutdown().await;
    tokio::time::timeout(Duration::from_secs(2), running.join_handle)
        .await
        .expect("runtime soak must shut down within 2s")
        .expect("soak runtime join clean");
    assert!(running.handle.snapshot().shutdown_completed);
    let mem_after = sample_process_memory();
    println!(
        "[SOAK:30-cycle Runtime] shutdown={:.2}ms | activity_len={} errs_len={} cancels={} | WS before={:.1}MB after={:.1}MB",
        t_shutdown.elapsed().as_secs_f64() * 1000.0,
        snap.recent_activity.len(),
        snap.recent_errors.len(),
        snap.voice_telemetry.cancelled_count,
        mem_before.working_set_mb,
        mem_after.working_set_mb
    );
}
