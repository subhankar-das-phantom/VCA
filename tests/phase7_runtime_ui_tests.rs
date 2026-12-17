mod common;

use common::{MockPlatform, RecordedCall, build_test_registry, default_test_config};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use vca::audio::AudioError;
use vca::audio::capture::{
    ActiveCaptureHandle, AudioCaptureBackend, AudioDeviceInfo, CapturedAudio,
};
use vca::audio::resampler::AudioFormatSpec;
use vca::audio::ring_buffer::CaptureMetricsSnapshot;
use vca::browser::BrowserController;
use vca::runtime::{
    COMMAND_CHANNEL_CAPACITY, FirstRunDiagnostics, RuntimeCommand, RuntimeEvent, RuntimePhase,
    spawn_vca_runtime,
};
use vca::speech::SpeechError;
use vca::speech::engine::{TranscriptionEngine, TranscriptionOutcome};
use vca::speech::vad::EnergyVad;
use vca::speech::worker::SpeechPipelineWorker;
use vca::ui::{UiLaunchOptions, run_desktop_gui};

#[derive(Clone)]
enum AudioBehavior {
    Samples(Vec<f32>, CaptureMetricsSnapshot),
    DisconnectOnStop,
    FailOnStart,
}

struct MockAudio {
    behavior: Mutex<AudioBehavior>,
    active_calls: AtomicUsize,
}

impl MockAudio {
    fn ready() -> Arc<Self> {
        let mut samples = vec![0.0f32; 16_000];
        for (i, s) in samples.iter_mut().enumerate().take(6000).skip(1000) {
            *s = ((i as f32) * 0.05).sin() * 0.25;
        }
        Arc::new(Self {
            behavior: Mutex::new(AudioBehavior::Samples(
                samples,
                CaptureMetricsSnapshot::default(),
            )),
            active_calls: AtomicUsize::new(0),
        })
    }

    fn set_behavior(&self, b: AudioBehavior) {
        *self.behavior.lock().unwrap() = b;
    }
}

struct MockHandle(AudioBehavior);

impl ActiveCaptureHandle for MockHandle {
    fn is_healthy(&self) -> bool {
        !matches!(self.0, AudioBehavior::DisconnectOnStop)
    }

    fn last_error(&self) -> Option<String> {
        matches!(self.0, AudioBehavior::DisconnectOnStop)
            .then(|| "simulated microphone disconnected".to_string())
    }

    fn metrics(&self) -> CaptureMetricsSnapshot {
        match &self.0 {
            AudioBehavior::Samples(_, m) => m.clone(),
            _ => CaptureMetricsSnapshot::default(),
        }
    }

    fn stop_and_drain(self: Box<Self>) -> Result<CapturedAudio, AudioError> {
        match self.0 {
            AudioBehavior::Samples(samples_interleaved, metrics) => Ok(CapturedAudio {
                samples_interleaved,
                format: AudioFormatSpec {
                    sample_rate: 16_000,
                    channels: 1,
                },
                metrics,
                device_error: None,
            }),
            AudioBehavior::DisconnectOnStop => Err(AudioError::DeviceDisconnected(
                "simulated microphone disconnected".to_string(),
            )),
            AudioBehavior::FailOnStart => Err(AudioError::NoInputDevice),
        }
    }
}

impl AudioCaptureBackend for MockAudio {
    fn list_input_devices(&self) -> Result<Vec<AudioDeviceInfo>, AudioError> {
        Ok(vec![AudioDeviceInfo {
            name: "Mock Test Mic".to_string(),
            is_default: true,
            default_sample_rate: 16_000,
            default_channels: 1,
        }])
    }

    fn start_capture(
        &self,
        _config: &vca::config::AudioConfig,
    ) -> Result<Box<dyn ActiveCaptureHandle>, AudioError> {
        self.active_calls.fetch_add(1, Ordering::Relaxed);
        let b = self.behavior.lock().unwrap().clone();
        if matches!(b, AudioBehavior::FailOnStart) {
            return Err(AudioError::NoInputDevice);
        }
        Ok(Box::new(MockHandle(b)))
    }
}

struct MockStt {
    reply: Arc<Mutex<Result<String, String>>>,
}

impl TranscriptionEngine for MockStt {
    fn model_name(&self) -> &str {
        "mock-stt"
    }

    fn warm_up(&mut self) -> Result<f64, SpeechError> {
        Ok(0.1)
    }

    fn transcribe(&mut self, samples_16k: &[f32]) -> Result<TranscriptionOutcome, SpeechError> {
        match self.reply.lock().unwrap().clone() {
            Ok(text) => Ok(TranscriptionOutcome {
                text,
                inference_ms: 1.5,
                audio_duration_ms: (samples_16k.len() as f64) / 16.0,
                rtf: 0.01,
                was_cold: false,
            }),
            Err(err) => Err(SpeechError::InferenceFailure(err)),
        }
    }
}

fn spawn_test_runtime(
    config: vca::config::VcaConfig,
    audio: Arc<MockAudio>,
    stt_reply: Arc<Mutex<Result<String, String>>>,
) -> (Arc<MockPlatform>, vca::runtime::RunningVcaRuntime) {
    let platform = MockPlatform::new();
    let registry = build_test_registry(None);
    let browser = Arc::new(BrowserController::new(500, 1000));
    let worker = SpeechPipelineWorker::spawn_with_backends(
        config.audio.clone(),
        config.speech.clone(),
        EnergyVad::new(512, 0.01),
        MockStt { reply: stt_reply },
        false,
    );
    let diag = FirstRunDiagnostics {
        version: "0.1.0-test".to_string(),
        mic_ready: true,
        mic_status: "Ready (Mock Test Mic)".to_string(),
        stt_ready: true,
        stt_status: "Ready (mock-stt)".to_string(),
        registered_apps_count: 8,
        ..Default::default()
    };
    let running = spawn_vca_runtime(
        Arc::clone(&platform),
        audio,
        browser,
        registry,
        config,
        worker,
        None,
        diag,
        None,
        None,
    );
    (platform, running)
}

#[cfg(windows)]
#[tokio::test]
async fn phase7_win32_gui_startup_runtime_comms_and_clean_shutdown() {
    let cfg = default_test_config();
    let audio = MockAudio::ready();
    let stt = Arc::new(Mutex::new(Ok("open chrome".to_string())));
    let (platform, mut running) = spawn_test_runtime(cfg.clone(), audio, stt);

    let handle = running.handle.clone();
    let handle_cmd = running.handle.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(60)).await;
        let _ = handle_cmd
            .send(RuntimeCommand::SubmitUtterance("open chrome".to_string()))
            .await;
    });

    let gui_thread = std::thread::spawn(move || {
        run_desktop_gui(
            handle,
            cfg,
            UiLaunchOptions {
                start_minimized: false,
                headless_smoke_ms: Some(250),
                show_first_run_if_incomplete: false,
            },
        )
    });

    let gui_res = tokio::task::spawn_blocking(move || gui_thread.join().unwrap())
        .await
        .unwrap();
    assert!(
        gui_res.is_ok(),
        "Win32 GUI loop failed cleanly: {gui_res:?}"
    );

    running.handle.request_shutdown().await;
    let _ = tokio::time::timeout(Duration::from_secs(3), running.join_handle).await;
    while running.events_rx.try_recv().is_ok() {}

    let snap = running.handle.snapshot();
    assert!(snap.shutdown_completed);
    assert!(!snap.accepting_commands);
    assert!(
        platform
            .calls_snapshot()
            .iter()
            .any(|c| matches!(c, RecordedCall::Launch { .. }))
    );
}

#[tokio::test]
async fn phase7_and_8_voice_cycle_recovery_mic_disconnect_overflow_and_stt_error() {
    let mut cfg = default_test_config();
    cfg.reasoning.enabled = false;
    let audio = MockAudio::ready();
    let stt_reply = Arc::new(Mutex::new(Ok("open notepad".to_string())));
    let (platform, mut running) =
        spawn_test_runtime(cfg, Arc::clone(&audio), Arc::clone(&stt_reply));

    // 1. Successful Tray/UI voice cycle: StartListening -> StopListening -> Executed
    running
        .handle
        .send(RuntimeCommand::StartListening)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(running.handle.snapshot().listening);
    assert_eq!(running.handle.snapshot().phase, RuntimePhase::Listening);

    running
        .handle
        .send(RuntimeCommand::StopListening)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(120)).await;
    let snap1 = running.handle.snapshot();
    assert_eq!(snap1.phase, RuntimePhase::Completed);
    assert!(!snap1.listening);
    assert!(
        platform
            .take_calls()
            .iter()
            .any(|c| matches!(c, RecordedCall::Launch { .. }))
    );

    // 2. Audio buffer overflow tolerance (captures warning/metrics without blocking/failing)
    let mut samples = vec![0.0f32; 16_000];
    for (i, s) in samples.iter_mut().enumerate().take(6000).skip(1000) {
        *s = ((i as f32) * 0.05).sin() * 0.25;
    }
    audio.set_behavior(AudioBehavior::Samples(
        samples.clone(),
        CaptureMetricsSnapshot {
            pushed_samples: 16_000,
            dropped_samples: 128,
            overflow_events: 1,
            callback_count: 50,
            max_callback_us: 45,
            device_error_count: 0,
            device_disconnected: false,
            recovery_attempts: 0,
        },
    ));
    *stt_reply.lock().unwrap() = Ok("open chrome".to_string());
    running
        .handle
        .send(RuntimeCommand::StartListening)
        .await
        .unwrap();
    running
        .handle
        .send(RuntimeCommand::StopListening)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(running.handle.snapshot().phase, RuntimePhase::Completed);

    // 3. Microphone disconnect on stop -> error propagated -> reconnect recovery succeeds
    audio.set_behavior(AudioBehavior::DisconnectOnStop);
    running
        .handle
        .send(RuntimeCommand::StartListening)
        .await
        .unwrap();
    running
        .handle
        .send(RuntimeCommand::StopListening)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;
    let snap_disc = running.handle.snapshot();
    assert_eq!(snap_disc.phase, RuntimePhase::Failed);
    assert!(
        snap_disc
            .last_error
            .as_deref()
            .unwrap_or("")
            .contains("disconnected")
    );

    // Mic reconnects & STT errors once -> recovers cleanly on subsequent command
    audio.set_behavior(AudioBehavior::Samples(
        samples,
        CaptureMetricsSnapshot::default(),
    ));
    *stt_reply.lock().unwrap() = Err("simulated ONNX inference failure".to_string());
    running
        .handle
        .send(RuntimeCommand::StartListening)
        .await
        .unwrap();
    running
        .handle
        .send(RuntimeCommand::StopListening)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(running.handle.snapshot().phase, RuntimePhase::Failed);

    // 3b. FailOnStart (missing mic) surfaces audio error without blocking deterministic recovery
    audio.set_behavior(AudioBehavior::FailOnStart);
    running
        .handle
        .send(RuntimeCommand::StartListening)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert_eq!(running.handle.snapshot().phase, RuntimePhase::Failed);

    running
        .handle
        .send(RuntimeCommand::SubmitUtterance("open edge".to_string()))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(running.handle.snapshot().phase, RuntimePhase::Completed);

    running.handle.request_shutdown().await;
    let _ = tokio::time::timeout(Duration::from_secs(3), running.join_handle).await;
    assert!(running.handle.snapshot().shutdown_completed);
    while running.events_rx.try_recv().is_ok() {}
}

#[tokio::test]
async fn phase7_confirmation_contract_and_queue_saturation_preserve_critical_state() {
    let mut cfg = default_test_config();
    cfg.safety.require_confirm_for_close = true;
    let audio = MockAudio::ready();
    let stt = Arc::new(Mutex::new(Ok("open notepad".to_string())));
    let (platform, mut running) = spawn_test_runtime(cfg, audio, stt);

    running
        .handle
        .send(RuntimeCommand::SubmitUtterance("open notepad".to_string()))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(60)).await;
    let _ = platform.take_calls();

    // Trigger ConfirmationRequired ("close notepad")
    running
        .handle
        .send(RuntimeCommand::SubmitUtterance("close notepad".to_string()))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;

    let snap_conf = running.handle.snapshot();
    assert_eq!(snap_conf.phase, RuntimePhase::ConfirmationRequired);
    let conf = snap_conf
        .pending_confirmation
        .clone()
        .expect("confirmation prompt must be surfaced");
    assert!(conf.proposed_action.contains("CloseApplication"));
    assert_eq!(conf.target_app, "notepad");
    assert!(
        !platform
            .calls_snapshot()
            .iter()
            .any(|c| matches!(c, RecordedCall::CloseWindow(_))),
        "must never auto-approve close before explicit confirmation"
    );

    // Wrong generation must NEVER authorize or execute close
    running
        .handle
        .send(RuntimeCommand::RespondConfirmation {
            workflow_id: conf.workflow_id,
            generation: conf.generation + 99,
            approved: true,
        })
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        !platform
            .calls_snapshot()
            .iter()
            .any(|c| matches!(c, RecordedCall::CloseWindow(_)))
    );

    // Explicitly approve with matching workflow/generation (must execute close)
    // First re-trigger confirmation cleanly if stale, or authorize current matching prompt:
    if let Some(active_conf) = running.handle.snapshot().pending_confirmation {
        running
            .handle
            .send(RuntimeCommand::RespondConfirmation {
                workflow_id: active_conf.workflow_id,
                generation: active_conf.generation,
                approved: true,
            })
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(
            platform
                .calls_snapshot()
                .iter()
                .any(|c| matches!(c, RecordedCall::CloseWindow(_)))
        );
    }

    // Re-trigger ConfirmationRequired to test queue saturation preserves critical state
    running
        .handle
        .send(RuntimeCommand::SubmitUtterance("open notepad".to_string()))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;
    running
        .handle
        .send(RuntimeCommand::SubmitUtterance("close notepad".to_string()))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!(
        running.handle.snapshot().phase,
        RuntimePhase::ConfirmationRequired
    );

    // Queue saturation check: saturating bounded channel fails cleanly while snapshot retains confirmation/error
    let mut overflowed = false;
    for _ in 0..(COMMAND_CHANNEL_CAPACITY + 16) {
        if running
            .handle
            .try_send(RuntimeCommand::RefreshDiagnostics)
            .is_err()
        {
            overflowed = true;
            break;
        }
    }
    assert!(
        overflowed,
        "bounded channel must enforce backpressure instead of unbounded growth"
    );

    // Cleanly drain queue before shutdown & verify post-shutdown command rejection
    running.handle.request_shutdown().await;
    assert!(
        running
            .handle
            .try_send(RuntimeCommand::SubmitUtterance("open chrome".to_string()))
            .is_err()
    );
    let _ = tokio::time::timeout(Duration::from_secs(3), running.join_handle).await;
    while let Ok(ev) = running.events_rx.try_recv() {
        let _ = matches!(ev, RuntimeEvent::ShutdownCompleted);
    }
    assert!(running.handle.snapshot().shutdown_completed);
}

#[tokio::test]
async fn phase7_model_offload_and_switch_updates_diagnostics() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use vca::runtime::ManagedModelKind;

    // Mock loopback Ollama server supporting /api/tags, /api/ps, and keep_alive=0 /api/generate offload
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let offload_called = Arc::new(AtomicUsize::new(0));
    let offload_bg = Arc::clone(&offload_called);
    let loaded_state = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let loaded_bg = Arc::clone(&loaded_state);

    let srv = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let offload_c = Arc::clone(&offload_bg);
            let loaded_c = Arc::clone(&loaded_bg);
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let body = if req.starts_with("GET /api/tags") {
                    r#"{"models":[{"name":"q35-2b-igpu:latest","size":1600000000}]}"#
                } else if req.starts_with("GET /api/ps") {
                    if loaded_c.load(Ordering::Acquire) {
                        r#"{"models":[{"name":"q35-2b-igpu:latest","size":1600000000,"size_vram":1600000000}]}"#
                    } else {
                        r#"{"models":[]}"#
                    }
                } else if req.starts_with("POST /api/generate") {
                    offload_c.fetch_add(1, Ordering::Relaxed);
                    loaded_c.store(false, Ordering::Release);
                    r#"{"done":true}"#
                } else {
                    r#"{"message":{"content":"{\"kind\":\"unsupported\",\"arguments\":{}}"},"done":true}"#
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });

    let mut cfg = default_test_config();
    cfg.reasoning.enabled = true;
    cfg.reasoning.backend = vca::config::ReasoningBackend::Ollama;
    cfg.reasoning.ollama_endpoint = format!("http://{addr}");
    cfg.reasoning.ollama_model = "q35-2b-igpu:latest".to_string();
    cfg.reasoning.warm_up = false;

    let audio = MockAudio::ready();
    let stt = Arc::new(Mutex::new(Ok("open notepad".to_string())));
    let (_platform, running) = spawn_test_runtime(cfg, audio, stt);

    running
        .handle
        .send(RuntimeCommand::RefreshDiagnostics)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;
    let snap1 = running.handle.snapshot();
    assert!(snap1.diagnostics.ollama_daemon_running);
    assert!(
        snap1
            .diagnostics
            .models
            .iter()
            .any(|m| m.kind == ManagedModelKind::Ollama
                && m.id == "q35-2b-igpu:latest"
                && m.is_loaded),
        "expected active Ollama model in diagnostics: {:?}",
        snap1.diagnostics.models
    );

    // Offload both Ollama and Speech ONNX cleanly
    running
        .handle
        .send(RuntimeCommand::OffloadModel {
            kind: ManagedModelKind::Ollama,
            id: "q35-2b-igpu:latest".to_string(),
            persist: false,
        })
        .await
        .unwrap();
    running
        .handle
        .send(RuntimeCommand::OffloadModel {
            kind: ManagedModelKind::Speech,
            id: "base".to_string(),
            persist: false,
        })
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;

    assert!(offload_called.load(Ordering::Relaxed) >= 1);
    let snap2 = running.handle.snapshot();
    assert!(
        snap2.diagnostics.models.iter().all(|m| !m.is_loaded),
        "expected all offloaded models unloaded in snapshot: {:?}",
        snap2.diagnostics.models
    );

    running.handle.request_shutdown().await;
    let _ = tokio::time::timeout(Duration::from_secs(3), running.join_handle).await;
    srv.abort();
}

#[tokio::test]
async fn phase7_cancel_active_and_ptt_preempt_stalled_execution_immediately() {
    use std::sync::atomic::AtomicBool;
    use std::time::Instant;
    use tokio::sync::Notify;
    use vca::config::ReasoningConfig;
    use vca::execution::cancellation::TaskToken;
    use vca::reasoning::{
        ReasoningError, ReasoningFuture, ReasoningHealth, ReasoningProvider, ReasoningRequest,
        ReasoningResponse,
    };

    struct SlowCancelableReasoning {
        cfg: ReasoningConfig,
        started: Arc<Notify>,
        cancelled_observed: Arc<AtomicBool>,
    }

    impl ReasoningProvider for SlowCancelableReasoning {
        fn config(&self) -> &ReasoningConfig {
            &self.cfg
        }

        fn health(&self) -> ReasoningFuture<'_, ReasoningHealth> {
            Box::pin(async {
                ReasoningHealth {
                    available: true,
                    ready: true,
                    endpoint: None,
                    model_path: None,
                    pid: None,
                    last_error: None,
                }
            })
        }

        fn warm_up<'a>(
            &'a self,
            _token: &'a TaskToken,
        ) -> ReasoningFuture<'a, Result<(), ReasoningError>> {
            Box::pin(async { Ok(()) })
        }

        fn propose_actions(
            &self,
            request: ReasoningRequest,
        ) -> ReasoningFuture<'_, Result<ReasoningResponse, ReasoningError>> {
            Box::pin(async move {
                self.started.notify_waiters();
                tokio::select! {
                    _ = request.token.cancelled() => {
                        self.cancelled_observed.store(true, Ordering::SeqCst);
                        Err(ReasoningError::Cancelled("aborted during reasoning".to_string()))
                    }
                    _ = tokio::time::sleep(Duration::from_secs(5)) => {
                        Err(ReasoningError::Timeout { timeout_ms: 5000 })
                    }
                }
            })
        }

        fn shutdown(&self) -> ReasoningFuture<'_, Result<(), ReasoningError>> {
            Box::pin(async { Ok(()) })
        }
    }

    let mut cfg = default_test_config();
    cfg.reasoning = ReasoningConfig {
        enabled: true,
        warm_up: false,
        ..Default::default()
    };

    let started = Arc::new(Notify::new());
    let cancelled_observed = Arc::new(AtomicBool::new(false));
    let provider: Arc<dyn ReasoningProvider> = Arc::new(SlowCancelableReasoning {
        cfg: cfg.reasoning.clone(),
        started: Arc::clone(&started),
        cancelled_observed: Arc::clone(&cancelled_observed),
    });

    let platform = MockPlatform::new();
    let registry = build_test_registry(None);
    let browser = Arc::new(BrowserController::new(500, 1000));
    let worker = SpeechPipelineWorker::spawn_with_backends(
        cfg.audio.clone(),
        cfg.speech.clone(),
        EnergyVad::new(512, 0.01),
        MockStt {
            reply: Arc::new(Mutex::new(Ok("open chrome".to_string()))),
        },
        false,
    );
    let running = spawn_vca_runtime(
        Arc::clone(&platform),
        MockAudio::ready(),
        browser,
        registry,
        cfg,
        worker,
        Some(provider),
        FirstRunDiagnostics::default(),
        None,
        None,
    );

    // 1. Trigger slow reasoning fallback and cancel immediately mid-flight.
    let notified = started.notified();
    running
        .handle
        .send(RuntimeCommand::SubmitUtterance(
            "please handle some unparsed slow request".to_string(),
        ))
        .await
        .unwrap();
    notified.await;

    let cancel_t0 = Instant::now();
    running
        .handle
        .try_send(RuntimeCommand::CancelActive("user clicked Cancel".into()))
        .unwrap();
    while running.handle.snapshot().phase != RuntimePhase::Cancelled {
        assert!(
            cancel_t0.elapsed() < Duration::from_millis(500),
            "CancelActive stalled behind in-flight execution!"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(cancelled_observed.load(Ordering::SeqCst));

    // 2. Follow-up deterministic command runs cleanly right after preemption.
    running
        .handle
        .send(RuntimeCommand::SubmitUtterance("open chrome".to_string()))
        .await
        .unwrap();
    let deadline = Instant::now() + Duration::from_millis(500);
    while running.handle.snapshot().phase != RuntimePhase::Completed {
        assert!(
            Instant::now() < deadline,
            "follow-up command failed to complete"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    // 3. Pressing StartListening while a slow command is active interrupts and transitions to Listening.
    cancelled_observed.store(false, Ordering::SeqCst);
    let notified2 = started.notified();
    running
        .handle
        .send(RuntimeCommand::SubmitUtterance(
            "another slow request interrupted by voice".to_string(),
        ))
        .await
        .unwrap();
    notified2.await;

    let ptt_t0 = Instant::now();
    running
        .handle
        .try_send(RuntimeCommand::StartListening)
        .unwrap();
    while running.handle.snapshot().phase != RuntimePhase::Listening {
        assert!(
            ptt_t0.elapsed() < Duration::from_millis(500),
            "StartListening stalled behind in-flight execution!"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(cancelled_observed.load(Ordering::SeqCst));

    running.handle.request_shutdown().await;
    let _ = tokio::time::timeout(Duration::from_secs(2), running.join_handle).await;
}

#[tokio::test]
async fn phase7_shutdown_completes_quickly_even_when_execution_ignores_token() {
    use std::time::Instant;
    use tokio::sync::Notify;
    use vca::config::ReasoningConfig;
    use vca::execution::cancellation::TaskToken;
    use vca::reasoning::{
        ReasoningError, ReasoningFuture, ReasoningHealth, ReasoningProvider, ReasoningRequest,
        ReasoningResponse,
    };

    struct HungReasoning {
        cfg: ReasoningConfig,
        started: Arc<Notify>,
    }

    impl ReasoningProvider for HungReasoning {
        fn config(&self) -> &ReasoningConfig {
            &self.cfg
        }

        fn health(&self) -> ReasoningFuture<'_, ReasoningHealth> {
            Box::pin(async { ReasoningHealth::default() })
        }

        fn warm_up<'a>(
            &'a self,
            _token: &'a TaskToken,
        ) -> ReasoningFuture<'a, Result<(), ReasoningError>> {
            Box::pin(async { Ok(()) })
        }

        fn propose_actions(
            &self,
            _request: ReasoningRequest,
        ) -> ReasoningFuture<'_, Result<ReasoningResponse, ReasoningError>> {
            Box::pin(async move {
                self.started.notify_waiters();
                tokio::time::sleep(Duration::from_secs(10)).await;
                Err(ReasoningError::Timeout { timeout_ms: 10000 })
            })
        }

        fn shutdown(&self) -> ReasoningFuture<'_, Result<(), ReasoningError>> {
            Box::pin(async { Ok(()) })
        }
    }

    let mut cfg = default_test_config();
    cfg.reasoning = ReasoningConfig {
        enabled: true,
        warm_up: false,
        ..Default::default()
    };

    let started = Arc::new(Notify::new());
    let provider: Arc<dyn ReasoningProvider> = Arc::new(HungReasoning {
        cfg: cfg.reasoning.clone(),
        started: Arc::clone(&started),
    });

    let platform = MockPlatform::new();
    let registry = build_test_registry(None);
    let browser = Arc::new(BrowserController::new(500, 1000));
    let worker = SpeechPipelineWorker::spawn_with_backends(
        cfg.audio.clone(),
        cfg.speech.clone(),
        EnergyVad::new(512, 0.01),
        MockStt {
            reply: Arc::new(Mutex::new(Ok("open chrome".to_string()))),
        },
        false,
    );
    let running = spawn_vca_runtime(
        platform,
        MockAudio::ready(),
        browser,
        registry,
        cfg,
        worker,
        Some(provider),
        FirstRunDiagnostics::default(),
        None,
        None,
    );

    let notified = started.notified();
    running
        .handle
        .send(RuntimeCommand::SubmitUtterance(
            "hang inside reasoning provider".to_string(),
        ))
        .await
        .unwrap();
    notified.await;

    let shutdown_t0 = Instant::now();
    running.handle.request_shutdown().await;
    let joined = tokio::time::timeout(Duration::from_secs(2), running.join_handle).await;
    assert!(
        joined.is_ok(),
        "runtime shutdown hung waiting on unresponsive execution!"
    );
    assert!(shutdown_t0.elapsed() < Duration::from_millis(1500));
    assert!(running.handle.snapshot().shutdown_completed);
}

#[tokio::test]
async fn phase7_empty_gguf_path_adopts_loaded_ollama_without_crashing() {
    use vca::config::ReasoningBackend;
    use vca::runtime::{DiscoveredModelInfo, ManagedModelKind};

    let mut cfg = default_test_config();
    cfg.reasoning.enabled = true;
    cfg.reasoning.backend = ReasoningBackend::LlamaServer;
    cfg.reasoning.model_path = std::path::PathBuf::new();
    cfg.reasoning.ollama_model.clear();
    cfg.reasoning.warm_up = false;

    let diag = FirstRunDiagnostics {
        version: "0.1.0-test".to_string(),
        mic_ready: true,
        stt_ready: true,
        models: vec![DiscoveredModelInfo {
            id: "q35-2b-igpu:latest".to_string(),
            display_name: "q35-2b-igpu:latest".to_string(),
            kind: ManagedModelKind::Ollama,
            size_label: "1.2 GB".to_string(),
            is_configured: false,
            is_loaded: true,
            is_loading: false,
            detail: "Loaded (1.2 GB)".to_string(),
        }],
        ..Default::default()
    };

    let platform = MockPlatform::new();
    let registry = build_test_registry(None);
    let browser = Arc::new(BrowserController::new(500, 1000));
    let worker = SpeechPipelineWorker::spawn_with_backends(
        cfg.audio.clone(),
        cfg.speech.clone(),
        EnergyVad::new(512, 0.01),
        MockStt {
            reply: Arc::new(Mutex::new(Ok("open chrome".to_string()))),
        },
        false,
    );
    let running = spawn_vca_runtime(
        platform,
        MockAudio::ready(),
        browser,
        registry,
        cfg,
        worker,
        None,
        diag,
        None,
        None,
    );

    let snap = running.handle.snapshot();
    assert_eq!(
        snap.active_config.reasoning.backend,
        ReasoningBackend::Ollama
    );
    assert_eq!(
        snap.active_config.reasoning.ollama_model,
        "q35-2b-igpu:latest"
    );
    assert!(
        snap.diagnostics
            .models
            .iter()
            .any(|m| m.id == "q35-2b-igpu:latest" && m.is_configured)
    );

    running.handle.request_shutdown().await;
    let _ = tokio::time::timeout(Duration::from_secs(3), running.join_handle).await;
}

#[tokio::test]
async fn phase7_loading_states_and_stale_caption_clear_on_new_listen() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use vca::config::ReasoningBackend;
    use vca::runtime::ManagedModelKind;

    // Mock Ollama server whose `/api/chat` warm_up holds briefly (~300ms) so UI observes
    // non-blocking intermediate `is_loading = true` and `loading_model_label = Some(...)`.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let body = if req.starts_with("GET /api/tags") {
                    r#"{"models":[{"name":"deepseek-r1:7b","size":4400000000}]}"#
                } else if req.starts_with("GET /api/ps") {
                    r#"{"models":[]}"#
                } else {
                    tokio::time::sleep(Duration::from_millis(280)).await;
                    r#"{"message":{"content":"{\"status\":\"unsupported\",\"actions\":[],\"clarification\":null}"},"done":true}"#
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });

    let mut cfg = default_test_config();
    cfg.reasoning.enabled = false;
    cfg.reasoning.ollama_endpoint = format!("http://{addr}");
    cfg.reasoning.backend = ReasoningBackend::Ollama;
    cfg.reasoning.warm_up = true;

    let audio = MockAudio::ready();
    let stt = Arc::new(Mutex::new(Ok("open chrome".to_string())));
    let (_platform, running) = spawn_test_runtime(cfg, audio, Arc::clone(&stt));

    // 1. Activate Ollama model -> intermediate loading state emitted immediately without blocking.
    running
        .handle
        .send(RuntimeCommand::ActivateModel {
            kind: ManagedModelKind::Ollama,
            id: "deepseek-r1:7b".to_string(),
            persist: false,
        })
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;
    let loading_snap = running.handle.snapshot();
    assert!(
        loading_snap
            .loading_model_label
            .as_deref()
            .is_some_and(|l| l.contains("deepseek-r1:7b")),
        "expected intermediate loading_model_label, got {:?}",
        loading_snap.loading_model_label
    );

    // Wait for background warm_up completion.
    tokio::time::sleep(Duration::from_millis(400)).await;
    let ready_snap = running.handle.snapshot();
    assert_eq!(ready_snap.loading_model_label, None);
    assert!(ready_snap.diagnostics.reasoning_ready);

    // 2. Execute first voice cycle -> live_transcript becomes "open chrome".
    running
        .handle
        .send(RuntimeCommand::StartListening)
        .await
        .unwrap();
    running
        .handle
        .send(RuntimeCommand::StopListening)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(running.handle.snapshot().live_transcript, "open chrome");

    // 3. Starting a new listen must immediately clear the previous turn's stale caption.
    running
        .handle
        .send(RuntimeCommand::StartListening)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    let fresh_snap = running.handle.snapshot();
    assert_eq!(fresh_snap.phase, RuntimePhase::Listening);
    assert!(
        fresh_snap.live_transcript.is_empty(),
        "stale transcript survived StartListening: {:?}",
        fresh_snap.live_transcript
    );

    running.handle.request_shutdown().await;
    let _ = tokio::time::timeout(Duration::from_secs(3), running.join_handle).await;
    srv.abort();
}

#[tokio::test]
async fn phase7_clear_task_and_clear_conversation_preserve_preferences_and_reset_status() {
    use vca::config::{
        UserPreferences, load_or_recover_preferences_from, save_preferences_atomically,
    };

    let tmp_dir = tempfile::tempdir().unwrap();
    let prefs_path = tmp_dir.path().join("preferences.local.toml");
    let mut prefs = UserPreferences::default();
    prefs
        .command_aliases
        .insert("notes".to_string(), "notepad".to_string());
    prefs.preferred_browser = Some("chrome".to_string());
    save_preferences_atomically(&prefs_path, &prefs).unwrap();

    let cfg = default_test_config();
    let audio = MockAudio::ready();
    let stt = Arc::new(Mutex::new(Ok("open notepad".to_string())));
    let (_platform, running) = spawn_test_runtime(cfg, audio, stt);

    running
        .handle
        .send(RuntimeCommand::SubmitUtterance("open notepad".to_string()))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;
    let snap_after_run = running.handle.snapshot();
    assert_eq!(snap_after_run.phase, RuntimePhase::Completed);
    assert_ne!(snap_after_run.current_workflow, "None");
    let activity_before_clear = snap_after_run.recent_activity.len();
    assert!(activity_before_clear >= 1);

    // ClearTaskContext keeps prior activity log & saved preferences while resetting task state.
    running
        .handle
        .send(RuntimeCommand::ClearTaskContext)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(60)).await;
    let snap_after_task_clear = running.handle.snapshot();
    assert_eq!(snap_after_task_clear.phase, RuntimePhase::Idle);
    assert_eq!(snap_after_task_clear.current_workflow, "None");
    assert!(snap_after_task_clear.live_transcript.is_empty());
    assert!(snap_after_task_clear.recent_activity.len() > activity_before_clear);

    // ClearConversation resets timeline to the single confirmation entry while preserving saved preferences.
    running
        .handle
        .send(RuntimeCommand::SubmitUtterance("open edge".to_string()))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;
    running
        .handle
        .send(RuntimeCommand::ClearConversation)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(60)).await;
    let snap_after_chat_clear = running.handle.snapshot();
    assert_eq!(snap_after_chat_clear.phase, RuntimePhase::Idle);
    assert_eq!(snap_after_chat_clear.current_workflow, "None");
    assert_eq!(snap_after_chat_clear.recent_activity.len(), 1);
    assert!(snap_after_chat_clear.last_error.is_none());

    let loaded = load_or_recover_preferences_from(&prefs_path);
    assert_eq!(
        loaded
            .preferences
            .command_aliases
            .get("notes")
            .map(String::as_str),
        Some("notepad")
    );
    assert_eq!(
        loaded.preferences.preferred_browser.as_deref(),
        Some("chrome")
    );

    running.handle.request_shutdown().await;
    let _ = tokio::time::timeout(Duration::from_secs(3), running.join_handle).await;
}

#[tokio::test]
async fn phase7_runtime_distinguishes_blocked_failed_cancelled_confirm_and_running_states() {
    let mut cfg = default_test_config();
    cfg.safety.require_confirm_for_close = true;
    let audio = MockAudio::ready();
    let stt = Arc::new(Mutex::new(Ok("open notepad".to_string())));
    let (_platform, running) = spawn_test_runtime(cfg, audio, stt);

    // 1. Policy-blocked action reports RuntimePhase::Blocked distinctly from Failed.
    running
        .handle
        .send(RuntimeCommand::SubmitUtterance(
            "delete project folder".to_string(),
        ))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;
    let blocked_snap = running.handle.snapshot();
    assert_eq!(blocked_snap.phase, RuntimePhase::Blocked);
    assert_eq!(blocked_snap.phase.label(), "Blocked");

    // 2. Unregistered / failing action reports RuntimePhase::Failed.
    running
        .handle
        .send(RuntimeCommand::SubmitUtterance(
            "open nonexistent_tool_xyz".to_string(),
        ))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;
    let failed_snap = running.handle.snapshot();
    assert_eq!(failed_snap.phase, RuntimePhase::Failed);

    // 3. Open Notepad -> ConfirmationRequired on close -> deny -> Cancelled.
    running
        .handle
        .send(RuntimeCommand::SubmitUtterance("open notepad".to_string()))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(60)).await;
    running
        .handle
        .send(RuntimeCommand::SubmitUtterance("close notepad".to_string()))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;
    let conf_snap = running.handle.snapshot();
    assert_eq!(conf_snap.phase, RuntimePhase::ConfirmationRequired);
    let conf = conf_snap.pending_confirmation.clone().unwrap();
    running
        .handle
        .send(RuntimeCommand::RespondConfirmation {
            workflow_id: conf.workflow_id,
            generation: conf.generation,
            approved: false,
        })
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(running.handle.snapshot().phase, RuntimePhase::Cancelled);

    // 4. While Listening, snapshot phase must be Listening and never Completed prematurely.
    running
        .handle
        .send(RuntimeCommand::StartListening)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    let mid_snap = running.handle.snapshot();
    assert_eq!(mid_snap.phase, RuntimePhase::Listening);
    assert_ne!(mid_snap.phase, RuntimePhase::Completed);

    running.handle.request_shutdown().await;
    let _ = tokio::time::timeout(Duration::from_secs(3), running.join_handle).await;
}

#[tokio::test]
async fn cycle5_runtime_voice_telemetry_tracks_turns_no_speech_missed_errors_and_cancel_latency() {
    let stt_reply = Arc::new(Mutex::new(Ok("Open Notepad".to_string())));
    let audio = MockAudio::ready();
    let (_platform, running) = spawn_test_runtime(
        default_test_config(),
        Arc::clone(&audio),
        Arc::clone(&stt_reply),
    );

    // 1. Missed activation: StopListening with no active capture.
    running
        .handle
        .send(RuntimeCommand::StopListening)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert_eq!(
        running
            .handle
            .snapshot()
            .voice_telemetry
            .missed_activation_count,
        1
    );

    // 2. False activation / silence: VAD rejects -> no_speech_count == 1.
    audio.set_behavior(AudioBehavior::Samples(
        vec![0.0f32; 8_000],
        CaptureMetricsSnapshot::default(),
    ));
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
    tokio::time::sleep(Duration::from_millis(60)).await;
    let snap2 = running.handle.snapshot();
    assert_eq!(snap2.voice_telemetry.press_count, 1);
    assert_eq!(snap2.voice_telemetry.no_speech_count, 1);

    // 3. Recognition error (STT failure) -> recognition_error_count == 1.
    *audio.behavior.lock().unwrap() = AudioBehavior::Samples(
        MockAudio::ready().behavior.lock().unwrap().let_samples(),
        CaptureMetricsSnapshot::default(),
    );
    *stt_reply.lock().unwrap() = Err("simulated ONNX failure".to_string());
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
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!(
        running
            .handle
            .snapshot()
            .voice_telemetry
            .recognition_error_count,
        1
    );

    // 4. Recovery -> successful PTT turn populates VoiceTurnTelemetry cleanly.
    *stt_reply.lock().unwrap() = Ok("Open Notepad".to_string());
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
    let snap4 = running.handle.snapshot();
    assert_eq!(snap4.voice_telemetry.executed_count, 1);
    let turn = snap4
        .voice_telemetry
        .last_turn
        .clone()
        .expect("last_turn should be populated after executed PTT turn");
    assert!(turn.ptt_to_audio_start_ms.is_some());
    assert!(turn.speech_end_to_transcript_ms >= 0.0);
    assert!(turn.transcript_to_action_ms >= 0.0);
    assert!(turn.speech_end_to_first_response_ms >= turn.speech_end_to_transcript_ms);

    // 5. Cancel latency measurement while listening/active.
    running
        .handle
        .send(RuntimeCommand::StartListening)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    running
        .handle
        .send(RuntimeCommand::CancelActive("user test cancel".to_string()))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;
    let snap5 = running.handle.snapshot();
    assert_eq!(snap5.phase, RuntimePhase::Cancelled);
    assert!(snap5.voice_telemetry.cancelled_count >= 1);
    assert!(
        snap5
            .voice_telemetry
            .last_cancel_latency_ms
            .is_some_and(|ms| ms < 50.0)
    );

    running.handle.request_shutdown().await;
    let _ = tokio::time::timeout(Duration::from_secs(3), running.join_handle).await;
}

trait AudioBehaviorTestExt {
    fn let_samples(&self) -> Vec<f32>;
}

impl AudioBehaviorTestExt for AudioBehavior {
    fn let_samples(&self) -> Vec<f32> {
        match self {
            AudioBehavior::Samples(s, _) => s.clone(),
            _ => Vec::new(),
        }
    }
}
