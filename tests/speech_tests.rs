mod common;

use common::{MockPlatform, RecordedCall, build_test_registry, default_test_config};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use vca::audio::AudioError;
use vca::audio::capture::{
    ActiveCaptureHandle, AudioCaptureBackend, AudioDeviceInfo, CapturedAudio,
};
use vca::audio::resampler::{
    AudioFormatSpec, MonoResampler, downmix_to_mono_f32, i16_slice_to_f32, i32_slice_to_f32,
    u16_slice_to_f32,
};
use vca::audio::ring_buffer::{BoundedAudioRing, CaptureMetricsSnapshot};
use vca::config::{AudioConfig, SpeechConfig};
use vca::conversation::{ConversationMode, ConversationState};
use vca::diagnostics::{sample_process_cpu, sample_process_memory};
use vca::planner::{VcaSession, VoiceCycleResult, VoicePipelineCoordinator};
use vca::speech::SpeechError;
use vca::speech::engine::{MoonshineOnnxEngine, TranscriptionEngine, TranscriptionOutcome};
use vca::speech::vad::{EnergyVad, SileroVadBackend, VadTrimConfig, VadTrimResult, trim_with_vad};
use vca::speech::worker::{SpeechJobOutcome, SpeechPipelineWorker};

struct MockCaptureBackend {
    mode: Mutex<MockCaptureMode>,
}

#[derive(Clone)]
enum MockCaptureMode {
    Audio(Vec<f32>, AudioFormatSpec),
    NoDevice,
    DisconnectedOnStop,
}

impl MockCaptureBackend {
    fn with_audio(samples: Vec<f32>, format: AudioFormatSpec) -> Arc<Self> {
        Arc::new(Self {
            mode: Mutex::new(MockCaptureMode::Audio(samples, format)),
        })
    }

    fn no_device() -> Arc<Self> {
        Arc::new(Self {
            mode: Mutex::new(MockCaptureMode::NoDevice),
        })
    }

    fn disconnected_on_stop() -> Arc<Self> {
        Arc::new(Self {
            mode: Mutex::new(MockCaptureMode::DisconnectedOnStop),
        })
    }

    fn set_mode(&self, mode: MockCaptureMode) {
        *self.mode.lock().unwrap() = mode;
    }
}

struct MockCaptureHandle {
    mode: MockCaptureMode,
}

impl ActiveCaptureHandle for MockCaptureHandle {
    fn is_healthy(&self) -> bool {
        !matches!(self.mode, MockCaptureMode::DisconnectedOnStop)
    }

    fn last_error(&self) -> Option<String> {
        matches!(self.mode, MockCaptureMode::DisconnectedOnStop)
            .then(|| "simulated USB mic unplug".to_string())
    }

    fn metrics(&self) -> CaptureMetricsSnapshot {
        CaptureMetricsSnapshot::default()
    }

    fn stop_and_drain(self: Box<Self>) -> Result<CapturedAudio, AudioError> {
        match self.mode {
            MockCaptureMode::Audio(samples_interleaved, format) => Ok(CapturedAudio {
                samples_interleaved,
                format,
                metrics: CaptureMetricsSnapshot::default(),
                device_error: None,
            }),
            MockCaptureMode::DisconnectedOnStop => Err(AudioError::DeviceDisconnected(
                "simulated USB mic unplug".to_string(),
            )),
            MockCaptureMode::NoDevice => Err(AudioError::NoInputDevice),
        }
    }
}

impl AudioCaptureBackend for MockCaptureBackend {
    fn list_input_devices(&self) -> Result<Vec<AudioDeviceInfo>, AudioError> {
        Ok(vec![AudioDeviceInfo {
            name: "Mock Mic".to_string(),
            is_default: true,
            default_sample_rate: 16_000,
            default_channels: 1,
        }])
    }

    fn start_capture(
        &self,
        _config: &AudioConfig,
    ) -> Result<Box<dyn ActiveCaptureHandle>, AudioError> {
        let mode = self.mode.lock().unwrap().clone();
        match mode {
            MockCaptureMode::NoDevice => Err(AudioError::NoInputDevice),
            other => Ok(Box::new(MockCaptureHandle { mode: other })),
        }
    }
}

struct MockSttEngine {
    response: Result<String, String>,
    delay: Duration,
    called: Arc<AtomicBool>,
}

impl MockSttEngine {
    fn ok(text: &str) -> Self {
        Self {
            response: Ok(text.to_string()),
            delay: Duration::ZERO,
            called: Arc::new(AtomicBool::new(false)),
        }
    }

    fn delayed(text: &str, delay: Duration, called: Arc<AtomicBool>) -> Self {
        Self {
            response: Ok(text.to_string()),
            delay,
            called,
        }
    }

    fn failing(msg: &str) -> Self {
        Self {
            response: Err(msg.to_string()),
            delay: Duration::ZERO,
            called: Arc::new(AtomicBool::new(false)),
        }
    }
}

impl TranscriptionEngine for MockSttEngine {
    fn model_name(&self) -> &str {
        "mock-moonshine-tiny"
    }

    fn warm_up(&mut self) -> Result<f64, SpeechError> {
        Ok(0.5)
    }

    fn transcribe(&mut self, samples_16k: &[f32]) -> Result<TranscriptionOutcome, SpeechError> {
        self.called.store(true, Ordering::Release);
        if !self.delay.is_zero() {
            std::thread::sleep(self.delay);
        }
        match &self.response {
            Ok(text) => Ok(TranscriptionOutcome {
                text: text.clone(),
                inference_ms: 1.0,
                audio_duration_ms: (samples_16k.len() as f64 / 16.0),
                rtf: 0.01,
                was_cold: false,
            }),
            Err(e) => Err(SpeechError::InferenceFailure(e.clone())),
        }
    }
}

fn speech_burst_16k(total_samples: usize, active_start: usize, active_end: usize) -> Vec<f32> {
    let mut out = vec![0.0f32; total_samples];
    for (i, sample) in out
        .iter_mut()
        .enumerate()
        .take(active_end.min(total_samples))
        .skip(active_start)
    {
        // Deterministic 440 Hz tone above VAD threshold
        *sample = 0.25 * ((i as f32 * 0.17).sin());
    }
    out
}

#[test]
fn audio_format_conversion_and_resampling_produce_expected_mono_16k() {
    let mut f_out = Vec::new();
    i16_slice_to_f32(&[0, 16384, -32768], &mut f_out);
    assert!((f_out[1] - 0.5).abs() < 1e-4);
    assert!((f_out[2] + 1.0).abs() < 1e-4);

    i32_slice_to_f32(&[0, i32::MAX / 2], &mut f_out);
    assert!((f_out[1] - 0.5).abs() < 1e-3);

    u16_slice_to_f32(&[32768, 49152], &mut f_out);
    assert!(f_out[0].abs() < 1e-4);
    assert!((f_out[1] - 0.5).abs() < 1e-3);

    // Stereo -> mono downmix
    let mono = downmix_to_mono_f32(&[1.0, 0.0, 0.5, 0.5], 2);
    assert_eq!(mono, vec![0.5, 0.5]);

    // 48 kHz stereo (1.0 second) -> 16 kHz mono (~16,000 samples)
    let stereo_48k: Vec<f32> = (0..48_000 * 2)
        .map(|i| ((i / 2) as f32 * 0.05).sin() * 0.2)
        .collect();
    let mut resampler = MonoResampler::new(48_000, 16_000).unwrap();
    let out = resampler.process_interleaved(&stereo_48k, 2).unwrap();
    assert!(
        (15_700..=16_300).contains(&out.len()),
        "unexpected 16k resampled length: {}",
        out.len()
    );

    // 16 kHz pass-through preserves exact samples
    let mut passthrough = MonoResampler::new(16_000, 16_000).unwrap();
    let exact = passthrough
        .process_interleaved(&[0.1, 0.2, 0.3], 1)
        .unwrap();
    assert_eq!(exact, vec![0.1, 0.2, 0.3]);
}

#[test]
fn ring_buffer_handles_push_drain_and_overflow_without_blocking() {
    let (mut prod, mut cons, metrics) = BoundedAudioRing::with_capacity(256);
    let data = vec![0.25f32; 300];
    let pushed = prod.push_nonblocking(&data);
    assert_eq!(pushed, 256);

    let snap = metrics.snapshot();
    assert_eq!(snap.pushed_samples, 256);
    assert_eq!(snap.dropped_samples, 44);
    assert_eq!(snap.overflow_events, 1);

    let mut drained = Vec::new();
    let count = cons.drain_all(&mut drained);
    assert_eq!(count, 256);
    assert_eq!(cons.available_samples(), 0);
}

#[test]
fn vad_trims_silence_and_rejects_empty_short_and_silent_clips() {
    let mut vad = EnergyVad::new(480, 0.05);
    let cfg = VadTrimConfig::default();

    // Empty & extremely short (<120ms)
    assert!(matches!(
        trim_with_vad(&mut vad, &[], &cfg).unwrap(),
        VadTrimResult::TooShort { .. }
    ));
    assert!(matches!(
        trim_with_vad(&mut vad, &[0.2; 600], &cfg).unwrap(),
        VadTrimResult::TooShort { .. }
    ));

    // Pure silence (2s)
    assert!(matches!(
        trim_with_vad(&mut vad, &vec![0.001f32; 32_000], &cfg).unwrap(),
        VadTrimResult::Silence { .. }
    ));

    // Speech burst from 1.0s to 2.0s inside 3.5s audio
    let clip = speech_burst_16k(56_000, 16_000, 32_000);
    let trimmed = trim_with_vad(&mut vad, &clip, &cfg).unwrap();
    match trimmed {
        VadTrimResult::Speech {
            samples,
            speech_frames,
            ..
        } => {
            assert!(speech_frames >= 30);
            // Trimmed clip should drop leading/trailing silence while retaining pre/post pad (~1.6s total)
            assert!(samples.len() >= 16_000 && samples.len() < 35_000);
        }
        other => panic!("expected speech segment, got {other:?}"),
    }
}

#[test]
fn model_init_returns_explicit_error_when_weights_are_missing() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = SpeechConfig {
        models_dir: tmp.path().to_path_buf(),
        ..Default::default()
    };

    let vad_err = SileroVadBackend::load(Path::new("nonexistent/silero_vad_v4.onnx"), 0.3);
    assert!(matches!(vad_err, Err(SpeechError::ModelsMissing(_))));

    let stt_err = MoonshineOnnxEngine::load(tmp.path(), &cfg);
    assert!(matches!(stt_err, Err(SpeechError::ModelsMissing(_))));
}

#[tokio::test]
async fn worker_handles_empty_short_silence_and_cancellation() {
    let worker = SpeechPipelineWorker::spawn_with_backends(
        AudioConfig::default(),
        SpeechConfig::default(),
        EnergyVad::new(480, 0.05),
        MockSttEngine::delayed(
            "Open Chrome",
            Duration::from_millis(80),
            Arc::new(AtomicBool::new(false)),
        ),
        true,
    );

    let session = VcaSession::new(
        MockPlatform::new(),
        default_test_config(),
        build_test_registry(None),
    );

    // Empty recording
    let tok1 = session.cancellation.begin_task(None);
    let empty_res = worker
        .process_audio(
            vec![],
            AudioFormatSpec {
                sample_rate: 16_000,
                channels: 1,
            },
            tok1,
        )
        .await
        .unwrap();
    assert!(matches!(empty_res, SpeechJobOutcome::NoSpeech { .. }));

    // Cancellation during active worker processing discards transcript cleanly
    let tok2 = session.cancellation.begin_task(None);
    let speech = speech_burst_16k(32_000, 4_800, 24_000);
    let cancel_ctl = session.cancellation.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(15)).await;
        cancel_ctl.cancel_active("test stop");
    });

    let cancelled_res = worker
        .process_audio(
            speech,
            AudioFormatSpec {
                sample_rate: 16_000,
                channels: 1,
            },
            tok2,
        )
        .await
        .unwrap();
    assert!(matches!(cancelled_res, SpeechJobOutcome::Cancelled { .. }));
}

#[tokio::test]
async fn voice_coordinator_executes_valid_transcript_and_recovers_from_mic_and_stt_errors() {
    let platform = MockPlatform::new();
    let session = VcaSession::new(
        platform.clone(),
        default_test_config(),
        build_test_registry(None),
    );

    // 1. Missing microphone -> recoverable error
    let worker_ok = SpeechPipelineWorker::spawn_with_backends(
        AudioConfig::default(),
        SpeechConfig::default(),
        EnergyVad::new(480, 0.05),
        MockSttEngine::ok("Open Chrome"),
        true,
    );
    let mut coord_no_mic =
        VoicePipelineCoordinator::new(session, MockCaptureBackend::no_device(), worker_ok);
    assert!(matches!(
        coord_no_mic.on_ptt_pressed(),
        VoiceCycleResult::RecoveredError { .. }
    ));

    // 2. Disconnected microphone on release -> recoverable error
    let session2 = VcaSession::new(
        platform.clone(),
        default_test_config(),
        build_test_registry(None),
    );
    let worker2 = SpeechPipelineWorker::spawn_with_backends(
        AudioConfig::default(),
        SpeechConfig::default(),
        EnergyVad::new(480, 0.05),
        MockSttEngine::ok("Open Chrome"),
        true,
    );
    let mut coord_disc = VoicePipelineCoordinator::new(
        session2,
        MockCaptureBackend::disconnected_on_stop(),
        worker2,
    );
    assert!(matches!(
        coord_disc.on_ptt_pressed(),
        VoiceCycleResult::CaptureStarted { .. }
    ));
    assert!(matches!(
        coord_disc.on_ptt_released().await,
        VoiceCycleResult::RecoveredError { .. }
    ));

    // 3. Inference error -> recoverable error
    let session3 = VcaSession::new(
        platform.clone(),
        default_test_config(),
        build_test_registry(None),
    );
    let worker_err = SpeechPipelineWorker::spawn_with_backends(
        AudioConfig::default(),
        SpeechConfig::default(),
        EnergyVad::new(480, 0.05),
        MockSttEngine::failing("ORT kernel failure"),
        false,
    );
    let audio_ok = MockCaptureBackend::with_audio(
        speech_burst_16k(32_000, 4_800, 24_000),
        AudioFormatSpec {
            sample_rate: 16_000,
            channels: 1,
        },
    );
    let mut coord_err = VoicePipelineCoordinator::new(session3, audio_ok.clone(), worker_err);
    coord_err.on_ptt_pressed();
    assert!(matches!(
        coord_err.on_ptt_released().await,
        VoiceCycleResult::RecoveredError { .. }
    ));

    // 4. Successful PTT -> VAD -> STT -> VcaSession execution ("Open Chrome")
    let session4 = VcaSession::new(
        platform.clone(),
        default_test_config(),
        build_test_registry(None),
    );
    let worker4 = SpeechPipelineWorker::spawn_with_backends(
        AudioConfig::default(),
        SpeechConfig::default(),
        EnergyVad::new(480, 0.05),
        MockSttEngine::ok("Open Chrome"),
        true,
    );
    let mut coord_ok = VoicePipelineCoordinator::new(session4, audio_ok, worker4);
    assert!(matches!(
        coord_ok.on_ptt_pressed(),
        VoiceCycleResult::CaptureStarted { .. }
    ));
    match coord_ok.on_ptt_released().await {
        VoiceCycleResult::Executed {
            transcript, report, ..
        } => {
            assert_eq!(transcript, "Open Chrome");
            assert!(report.outcomes[0].is_completed());
        }
        other => panic!("expected Executed, got {other:?}"),
    }
    let calls = platform.take_calls();
    assert!(matches!(
        &calls[0],
        RecordedCall::Launch { exe, .. } if exe.to_string_lossy().contains("chrome.exe")
    ));
}

#[tokio::test]
async fn voice_coordinator_dictation_mode_isolates_commands_and_never_auto_submits() {
    let platform = MockPlatform::new();
    let mut session = VcaSession::new(
        platform.clone(),
        default_test_config(),
        build_test_registry(None),
    );
    session.handle_utterance("Open Antigravity.").await.unwrap();
    session.handle_utterance("Type the prompt.").await.unwrap();
    assert!(session.state_machine.is_dictating());
    let _ = platform.take_calls();

    // Even when STT returns command-like text in DictationMode, it must be typed literally and NOT executed/submitted!
    let audio = MockCaptureBackend::with_audio(
        speech_burst_16k(32_000, 4_800, 24_000),
        AudioFormatSpec {
            sample_rate: 16_000,
            channels: 1,
        },
    );
    let worker = SpeechPipelineWorker::spawn_with_backends(
        AudioConfig::default(),
        SpeechConfig::default(),
        EnergyVad::new(480, 0.05),
        MockSttEngine::ok("Open Chrome and delete my project folder"),
        true,
    );
    let mut coord = VoicePipelineCoordinator::new(session, audio, worker);

    coord.on_ptt_pressed();
    match coord.on_ptt_released().await {
        VoiceCycleResult::Executed { report, .. } => {
            assert!(report.outcomes[0].is_completed());
        }
        other => panic!("expected Executed dictation typing, got {other:?}"),
    }
    assert!(coord.session.state_machine.is_dictating());

    // Exit dictation via deterministic Escape hotkey handler -> never submits!
    coord.on_finish_dictation_hotkey();
    assert_eq!(coord.session.state_machine.state(), ConversationState::Idle);

    let calls = platform.take_calls();
    assert_eq!(
        calls,
        vec![RecordedCall::TypeText(
            "Open Chrome and delete my project folder".to_string()
        )]
    );
}

#[tokio::test]
async fn concurrent_mid_transcription_cancellation_discards_without_executing_actions() {
    let platform = MockPlatform::new();

    // 1. Direct worker.process_audio cancellation mid-transcription
    let stt_called = Arc::new(AtomicBool::new(false));
    let worker = SpeechPipelineWorker::spawn_with_backends(
        AudioConfig::default(),
        SpeechConfig::default(),
        EnergyVad::new(480, 0.05),
        MockSttEngine::delayed(
            "Open Chrome",
            Duration::from_millis(120),
            stt_called.clone(),
        ),
        true,
    );
    let session = VcaSession::new(
        platform.clone(),
        default_test_config(),
        build_test_registry(None),
    );
    let token = session.cancellation.begin_task(None);
    let cancel_ctl = session.cancellation.clone();
    let stt_called_waiter = stt_called.clone();
    let cancel_task = tokio::spawn(async move {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while !stt_called_waiter.load(Ordering::Acquire) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for mock STT to start"
            );
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        cancel_ctl.cancel_active("mid-transcription worker stop");
    });

    let speech = speech_burst_16k(32_000, 4_800, 24_000);
    let worker_res = worker
        .process_audio(
            speech,
            AudioFormatSpec {
                sample_rate: 16_000,
                channels: 1,
            },
            token,
        )
        .await
        .unwrap();
    cancel_task.await.unwrap();

    assert!(stt_called.load(Ordering::Acquire));
    assert!(matches!(worker_res, SpeechJobOutcome::Cancelled { .. }));
    assert!(platform.take_calls().is_empty());

    // 2. VoicePipelineCoordinator cancellation mid-transcription
    let coord_stt_called = Arc::new(AtomicBool::new(false));
    let coord_worker = SpeechPipelineWorker::spawn_with_backends(
        AudioConfig::default(),
        SpeechConfig::default(),
        EnergyVad::new(480, 0.05),
        MockSttEngine::delayed(
            "Open Chrome",
            Duration::from_millis(120),
            coord_stt_called.clone(),
        ),
        true,
    );
    let coord_session = VcaSession::new(
        platform.clone(),
        default_test_config(),
        build_test_registry(None),
    );
    let audio = MockCaptureBackend::with_audio(
        speech_burst_16k(32_000, 4_800, 24_000),
        AudioFormatSpec {
            sample_rate: 16_000,
            channels: 1,
        },
    );
    let mut coord = VoicePipelineCoordinator::new(coord_session, audio, coord_worker);
    assert!(matches!(
        coord.on_ptt_pressed(),
        VoiceCycleResult::CaptureStarted { .. }
    ));

    let coord_cancel_ctl = coord.session.cancellation.clone();
    let coord_called_waiter = coord_stt_called.clone();
    let coord_cancel_task = tokio::spawn(async move {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while !coord_called_waiter.load(Ordering::Acquire) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for coordinator mock STT to start"
            );
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        coord_cancel_ctl.cancel_active("mid-transcription coordinator stop");
    });

    let cycle_res = coord.on_ptt_released().await;
    coord_cancel_task.await.unwrap();

    assert!(coord_stt_called.load(Ordering::Acquire));
    assert!(matches!(cycle_res, VoiceCycleResult::Cancelled { .. }));
    assert_eq!(
        coord.session.state_machine.state(),
        ConversationState::Cancelled
    );
    drop(coord);
    assert!(platform.take_calls().is_empty());
}

#[tokio::test]
async fn voice_coordinator_preserves_dictation_mode_across_nospeech_and_recovered_errors() {
    let platform = MockPlatform::new();
    let mut session = VcaSession::new(
        platform.clone(),
        default_test_config(),
        build_test_registry(None),
    );
    session.handle_utterance("Open Antigravity.").await.unwrap();
    session.handle_utterance("Type the prompt.").await.unwrap();
    assert!(session.state_machine.is_dictating());
    let _ = platform.take_calls();

    let fmt_16k = AudioFormatSpec {
        sample_rate: 16_000,
        channels: 1,
    };
    let audio = MockCaptureBackend::with_audio(vec![0.0f32; 32_000], fmt_16k);
    let worker = SpeechPipelineWorker::spawn_with_backends(
        AudioConfig::default(),
        SpeechConfig::default(),
        EnergyVad::new(480, 0.05),
        MockSttEngine::ok("Open Chrome"),
        true,
    );
    let mut coord = VoicePipelineCoordinator::new(session, audio.clone(), worker);

    // 1. Transient NoSpeech (silence) must preserve DictationMode without auto-submitting.
    assert!(matches!(
        coord.on_ptt_pressed(),
        VoiceCycleResult::CaptureStarted { .. }
    ));
    assert!(matches!(
        coord.on_ptt_released().await,
        VoiceCycleResult::NoSpeech { .. }
    ));
    assert!(coord.session.state_machine.is_dictating());
    assert_eq!(
        coord.session.state_machine.mode(),
        ConversationMode::Dictation
    );
    assert_eq!(
        coord.session.state_machine.state(),
        ConversationState::DictationMode
    );
    assert!(platform.take_calls().is_empty());

    // 2. Transient NoSpeech (empty capture) must also preserve DictationMode.
    audio.set_mode(MockCaptureMode::Audio(vec![], fmt_16k));
    assert!(matches!(
        coord.on_ptt_pressed(),
        VoiceCycleResult::CaptureStarted { .. }
    ));
    assert!(matches!(
        coord.on_ptt_released().await,
        VoiceCycleResult::NoSpeech { .. }
    ));
    assert!(coord.session.state_machine.is_dictating());
    assert_eq!(
        coord.session.state_machine.state(),
        ConversationState::DictationMode
    );
    assert!(platform.take_calls().is_empty());

    // 3. Transient RecoveredError (microphone disconnect on stop) must preserve DictationMode.
    audio.set_mode(MockCaptureMode::DisconnectedOnStop);
    assert!(matches!(
        coord.on_ptt_pressed(),
        VoiceCycleResult::CaptureStarted { .. }
    ));
    assert!(matches!(
        coord.on_ptt_released().await,
        VoiceCycleResult::RecoveredError { .. }
    ));
    assert!(coord.session.state_machine.is_dictating());
    assert_eq!(
        coord.session.state_machine.mode(),
        ConversationMode::Dictation
    );
    assert_eq!(
        coord.session.state_machine.state(),
        ConversationState::DictationMode
    );
    assert!(platform.take_calls().is_empty());

    // 4. Subsequent speech still routes strictly as literal dictation (never command execution).
    audio.set_mode(MockCaptureMode::Audio(
        speech_burst_16k(32_000, 4_800, 24_000),
        fmt_16k,
    ));
    assert!(matches!(
        coord.on_ptt_pressed(),
        VoiceCycleResult::CaptureStarted { .. }
    ));
    assert!(matches!(
        coord.on_ptt_released().await,
        VoiceCycleResult::Executed { .. }
    ));
    assert!(coord.session.state_machine.is_dictating());
    assert_eq!(
        platform.take_calls(),
        vec![RecordedCall::TypeText("Open Chrome".to_string())]
    );

    // 5. Transient RecoveredError from STT inference failure must also preserve DictationMode.
    // Use a fresh MockPlatform so launching Antigravity does not create a second ambiguous window.
    let err_platform = MockPlatform::new();
    let mut err_session = VcaSession::new(
        err_platform.clone(),
        default_test_config(),
        build_test_registry(None),
    );
    err_session
        .handle_utterance("Open Antigravity.")
        .await
        .unwrap();
    err_session
        .handle_utterance("Type the prompt.")
        .await
        .unwrap();
    let _ = err_platform.take_calls();

    let err_worker = SpeechPipelineWorker::spawn_with_backends(
        AudioConfig::default(),
        SpeechConfig::default(),
        EnergyVad::new(480, 0.05),
        MockSttEngine::failing("transient ORT failure"),
        false,
    );
    let err_audio =
        MockCaptureBackend::with_audio(speech_burst_16k(32_000, 4_800, 24_000), fmt_16k);
    let mut err_coord = VoicePipelineCoordinator::new(err_session, err_audio, err_worker);
    assert!(matches!(
        err_coord.on_ptt_pressed(),
        VoiceCycleResult::CaptureStarted { .. }
    ));
    assert!(matches!(
        err_coord.on_ptt_released().await,
        VoiceCycleResult::RecoveredError { .. }
    ));
    assert!(err_coord.session.state_machine.is_dictating());
    assert_eq!(
        err_coord.session.state_machine.mode(),
        ConversationMode::Dictation
    );
    assert_eq!(
        err_coord.session.state_machine.state(),
        ConversationState::DictationMode
    );
    assert!(err_platform.take_calls().is_empty());
}

#[test]
fn process_memory_and_cpu_telemetry_smoke_assertions() {
    let mem = sample_process_memory();
    let cpu = sample_process_cpu();

    #[cfg(target_os = "windows")]
    {
        assert!(
            mem.working_set_mb > 0.0,
            "expected positive working_set_mb, got {}",
            mem.working_set_mb
        );
        assert!(
            mem.private_bytes_mb > 0.0,
            "expected positive private_bytes_mb, got {}",
            mem.private_bytes_mb
        );
    }

    assert!(cpu.kernel_ms >= 0.0);
    assert!(cpu.user_ms >= 0.0);
    assert!(cpu.total_cpu_ms >= 0.0);
    assert!((cpu.total_cpu_ms - (cpu.kernel_ms + cpu.user_ms)).abs() < 1e-6);
}

#[tokio::test]
async fn cycle5_voice_pipeline_tracks_telemetry_false_activations_and_error_recovery() {
    let platform = MockPlatform::new();
    let fmt_16k = AudioFormatSpec {
        sample_rate: 16_000,
        channels: 1,
    };

    // 1. Missed activation (release with no active capture).
    let session = VcaSession::new(
        platform.clone(),
        default_test_config(),
        build_test_registry(None),
    );
    let silence = MockCaptureBackend::with_audio(vec![0.0f32; 8_000], fmt_16k);
    let worker_silence = SpeechPipelineWorker::spawn_with_backends(
        AudioConfig::default(),
        SpeechConfig::default(),
        EnergyVad::new(480, 0.05),
        MockSttEngine::ok("Open Chrome"),
        true,
    );
    let mut coord = VoicePipelineCoordinator::new(session, silence, worker_silence);
    assert!(matches!(
        coord.on_ptt_released().await,
        VoiceCycleResult::NoSpeech { ref reason } if reason.contains("no active capture")
    ));

    // 2. False activation (near-silence burst rejected by VAD before STT).
    assert!(matches!(
        coord.on_ptt_pressed(),
        VoiceCycleResult::CaptureStarted { .. }
    ));
    assert!(matches!(
        coord.on_ptt_released().await,
        VoiceCycleResult::NoSpeech { .. }
    ));
    assert!(platform.take_calls().is_empty());

    // 3. Recovery after transient STT failure -> subsequent command succeeds cleanly.
    let session3 = VcaSession::new(
        platform.clone(),
        default_test_config(),
        build_test_registry(None),
    );
    let audio_ok = MockCaptureBackend::with_audio(speech_burst_16k(32_000, 4_800, 24_000), fmt_16k);
    let worker_err = SpeechPipelineWorker::spawn_with_backends(
        AudioConfig::default(),
        SpeechConfig::default(),
        EnergyVad::new(480, 0.05),
        MockSttEngine::failing("transient STT crash"),
        false,
    );
    let mut coord_err = VoicePipelineCoordinator::new(session3, audio_ok.clone(), worker_err);
    assert!(matches!(
        coord_err.on_ptt_pressed(),
        VoiceCycleResult::CaptureStarted { .. }
    ));
    assert!(matches!(
        coord_err.on_ptt_released().await,
        VoiceCycleResult::RecoveredError { .. }
    ));
    assert_eq!(
        coord_err.session.state_machine.state(),
        ConversationState::Error
    );

    let worker_ok = SpeechPipelineWorker::spawn_with_backends(
        AudioConfig::default(),
        SpeechConfig::default(),
        EnergyVad::new(480, 0.05),
        MockSttEngine::ok("Open Chrome"),
        true,
    );
    let mut coord_recovered = VoicePipelineCoordinator::new(coord_err.session, audio_ok, worker_ok);
    assert!(matches!(
        coord_recovered.on_ptt_pressed(),
        VoiceCycleResult::CaptureStarted { .. }
    ));
    match coord_recovered.on_ptt_released().await {
        VoiceCycleResult::Executed {
            transcript,
            telemetry,
            ..
        } => {
            assert_eq!(transcript, "Open Chrome");
            assert!(telemetry.ptt_to_audio_start_ms.is_some());
            assert!(telemetry.speech_end_to_transcript_ms >= 0.0);
            assert!(telemetry.transcript_to_action_ms >= 0.0);
            assert!(
                telemetry.speech_end_to_first_response_ms >= telemetry.speech_end_to_transcript_ms
            );
            assert!(!telemetry.unresolved);
        }
        other => panic!("expected Executed after STT recovery, got {other:?}"),
    }
}
