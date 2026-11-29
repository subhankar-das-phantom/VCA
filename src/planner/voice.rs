use crate::audio::capture::{ActiveCaptureHandle, AudioCaptureBackend};
use crate::audio::resampler::AudioFormatSpec;
use crate::automation::platform::PlatformAutomation;
use crate::conversation::{ConversationMode, ConversationState};
use crate::diagnostics::StageTimestamps;
use crate::execution::cancellation::TaskToken;
use crate::execution::result::TaskReport;
use crate::planner::VcaSession;
use crate::speech::SpeechError;
use crate::speech::worker::{SpeechJobOutcome, SpeechPipelineWorker};
use std::sync::Arc;
use std::time::Instant;

/// Event summary returned after processing one push-to-talk cycle or hotkey signal.
#[derive(Debug, Clone)]
pub enum VoiceCycleResult {
    CaptureStarted {
        press_to_capture_ms: f64,
    },
    Executed {
        transcript: String,
        inference_ms: f64,
        vad_ms: f64,
        resample_ms: f64,
        release_to_transcript_ms: f64,
        report: TaskReport,
        timestamps: StageTimestamps,
    },
    UnresolvedTranscript {
        transcript: String,
        reason: String,
        release_to_transcript_ms: f64,
        timestamps: StageTimestamps,
    },
    NoSpeech {
        reason: String,
    },
    Cancelled {
        reason: String,
    },
    RecoveredError {
        message: String,
    },
}

/// Captured audio and monotonic stage timestamps handed off after push-to-talk release
/// so STT transcription can execute asynchronously without borrowing the coordinator.
#[derive(Debug)]
pub struct PreparedSpeechRelease {
    pub token: TaskToken,
    pub release_at: Instant,
    pub audio_finalized_at: Instant,
    samples_interleaved: Vec<f32>,
    format: AudioFormatSpec,
}

impl PreparedSpeechRelease {
    /// Moves out the captured audio samples and format for background STT dispatch.
    pub fn take_audio(&mut self) -> (Vec<f32>, AudioFormatSpec) {
        (std::mem::take(&mut self.samples_interleaved), self.format)
    }

    /// Clones the cancellation token associated with this release cycle.
    pub fn clone_token(&self) -> TaskToken {
        self.token.clone()
    }
}

struct InFlightCapture {
    handle: Box<dyn ActiveCaptureHandle>,
    token: TaskToken,
}

/// Coordinates push-to-talk audio capture, bounded VAD + Moonshine transcription,
/// cancellation, and handoff of finalized transcripts into `VcaSession`.
pub struct VoicePipelineCoordinator<P: PlatformAutomation, A: AudioCaptureBackend> {
    pub session: VcaSession<P>,
    pub audio: Arc<A>,
    pub worker: Arc<SpeechPipelineWorker>,
    active_capture: Option<InFlightCapture>,
}

impl<P: PlatformAutomation, A: AudioCaptureBackend> VoicePipelineCoordinator<P, A> {
    pub fn new(session: VcaSession<P>, audio: Arc<A>, worker: SpeechPipelineWorker) -> Self {
        Self {
            session,
            audio,
            worker: Arc::new(worker),
            active_capture: None,
        }
    }

    pub fn is_capturing(&self) -> bool {
        self.active_capture.is_some()
    }

    /// Starts microphone capture on push-to-talk key down.
    pub fn on_ptt_pressed(&mut self) -> VoiceCycleResult {
        let t0 = Instant::now();
        // Drop any stale capture if a previous press somehow overlapped.
        self.active_capture.take();

        let token = self.session.cancellation.begin_task(None);
        match self.audio.start_capture(&self.session.config.audio) {
            Ok(handle) => {
                self.session
                    .state_machine
                    .transition(ConversationState::Listening);
                self.active_capture = Some(InFlightCapture { handle, token });
                VoiceCycleResult::CaptureStarted {
                    press_to_capture_ms: t0.elapsed().as_secs_f64() * 1000.0,
                }
            }
            Err(err) => {
                let msg = err.to_string();
                self.session.state_machine.fail(msg.clone());
                VoiceCycleResult::RecoveredError { message: msg }
            }
        }
    }

    /// Stops and drains active capture on push-to-talk release without awaiting STT,
    /// returning a `PreparedSpeechRelease` whose audio can be processed in a spawned task.
    #[allow(clippy::result_large_err)]
    pub fn begin_ptt_release(&mut self) -> Result<PreparedSpeechRelease, VoiceCycleResult> {
        let release_at = Instant::now();
        let Some(in_flight) = self.active_capture.take() else {
            return Err(VoiceCycleResult::NoSpeech {
                reason: "no active capture on release".to_string(),
            });
        };

        let captured = match in_flight.handle.stop_and_drain() {
            Ok(c) => c,
            Err(err) => {
                let msg = err.to_string();
                self.restore_mode_after_noop_or_error(Some(&msg));
                return Err(VoiceCycleResult::RecoveredError { message: msg });
            }
        };
        let audio_finalized_at = Instant::now();

        if captured.had_overflow() {
            tracing::warn!(
                dropped_samples = captured.metrics.dropped_samples,
                overflow_events = captured.metrics.overflow_events,
                "audio capture ring buffer overflowed during PTT recording"
            );
        }

        if in_flight.token.is_stale() {
            self.session.state_machine.cancel();
            return Err(VoiceCycleResult::Cancelled {
                reason: "cancelled while recording".to_string(),
            });
        }

        if let Some(ref dev_err) = captured.device_error
            && captured.samples_interleaved.is_empty()
        {
            self.restore_mode_after_noop_or_error(Some(dev_err));
            return Err(VoiceCycleResult::RecoveredError {
                message: dev_err.clone(),
            });
        }

        self.session
            .state_machine
            .transition(ConversationState::ProcessingSpeech);

        Ok(PreparedSpeechRelease {
            token: in_flight.token,
            release_at,
            audio_finalized_at,
            samples_interleaved: captured.samples_interleaved,
            format: captured.format,
        })
    }

    /// Completes a push-to-talk cycle after background STT returns, checking cancellation
    /// and dispatching only finalized, non-cancelled transcripts into `VcaSession`.
    pub async fn finish_ptt_release(
        &mut self,
        release: PreparedSpeechRelease,
        job_res: Result<SpeechJobOutcome, SpeechError>,
        transcription_done_at: Instant,
    ) -> VoiceCycleResult {
        let release_to_transcript_ms = transcription_done_at
            .saturating_duration_since(release.release_at)
            .as_secs_f64()
            * 1000.0;

        match job_res {
            Ok(SpeechJobOutcome::Cancelled { reason }) => {
                self.session.state_machine.cancel();
                VoiceCycleResult::Cancelled { reason }
            }
            _ if release.token.is_stale() => {
                self.session.state_machine.cancel();
                VoiceCycleResult::Cancelled {
                    reason: "cancelled before session dispatch".to_string(),
                }
            }
            Ok(SpeechJobOutcome::Transcript {
                outcome,
                resample_ms,
                vad_ms,
                ..
            }) => {
                // Only finalized transcripts reach VcaSession; dictation mode stays strictly isolated.
                let session_res = self.session.handle_utterance(&outcome.text).await;
                let timestamps = StageTimestamps {
                    ptt_release_at: Some(release.release_at),
                    audio_finalized_at: Some(release.audio_finalized_at),
                    transcription_done_at: Some(transcription_done_at),
                    intent_resolved_at: transcription_done_at,
                    validation_done_at: None,
                    tool_dispatched_at: None,
                    native_api_returned_at: None,
                    app_ready_at: None,
                    completed_at: Some(Instant::now()),
                };
                match session_res {
                    Ok(report) => VoiceCycleResult::Executed {
                        transcript: outcome.text,
                        inference_ms: outcome.inference_ms,
                        vad_ms,
                        resample_ms,
                        release_to_transcript_ms,
                        report,
                        timestamps,
                    },
                    Err(reason) => VoiceCycleResult::UnresolvedTranscript {
                        transcript: outcome.text,
                        reason,
                        release_to_transcript_ms,
                        timestamps,
                    },
                }
            }
            Ok(SpeechJobOutcome::NoSpeech { reason, .. }) => {
                self.restore_mode_after_noop_or_error(None);
                VoiceCycleResult::NoSpeech { reason }
            }
            Err(err) => {
                let msg = err.to_string();
                self.restore_mode_after_noop_or_error(Some(&msg));
                VoiceCycleResult::RecoveredError { message: msg }
            }
        }
    }

    /// Stops capture on push-to-talk key up, runs VAD + Moonshine on the bounded worker,
    /// and passes ONLY finalized, non-cancelled transcripts into `VcaSession`.
    pub async fn on_ptt_released(&mut self) -> VoiceCycleResult {
        let mut release = match self.begin_ptt_release() {
            Ok(r) => r,
            Err(early) => return early,
        };
        let (samples, format) = release.take_audio();
        let token = release.clone_token();
        let job_res = self.worker.process_audio(samples, format, token).await;
        let transcription_done_at = Instant::now();
        self.finish_ptt_release(release, job_res, transcription_done_at)
            .await
    }

    /// Cancels active capture, transcription, or pending action immediately.
    pub fn on_cancel(&mut self, reason: &str) -> VoiceCycleResult {
        self.active_capture.take();
        self.session.cancellation.cancel_active(reason);
        self.session.state_machine.cancel();
        VoiceCycleResult::Cancelled {
            reason: reason.to_string(),
        }
    }

    /// Deterministic Escape / shortcut exit from DictationMode (never auto-submits).
    pub fn on_finish_dictation_hotkey(&mut self) {
        if self.session.state_machine.is_dictating() {
            self.session.state_machine.exit_dictation();
        }
    }

    fn restore_mode_after_noop_or_error(&mut self, err: Option<&str>) {
        if let Some(msg) = err {
            if self.session.state_machine.mode() == ConversationMode::Dictation {
                // Keep dictation mode safe rather than silently dropping out on a transient mic glitch.
                self.session.state_machine.enter_dictation();
            } else {
                self.session.state_machine.fail(msg.to_string());
            }
        } else if self.session.state_machine.mode() == ConversationMode::Dictation {
            self.session.state_machine.enter_dictation();
        } else {
            self.session
                .state_machine
                .transition(ConversationState::Idle);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::AudioError;
    use crate::audio::capture::{AudioDeviceInfo, CapturedAudio};
    use crate::audio::ring_buffer::CaptureMetricsSnapshot;
    use crate::automation::application::ApplicationRegistry;
    use crate::automation::platform::{
        AutomationError, LaunchResult, PlatformCapabilities, WindowInfo, WindowQuery,
    };
    use crate::config::{
        ApplicationsConfig, AudioConfig, SpeechConfig, VcaConfig, built_in_app_defaults,
    };
    use crate::execution::action::KeyChord;
    use crate::speech::engine::{TranscriptionEngine, TranscriptionOutcome};
    use crate::speech::vad::EnergyVad;
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    #[derive(Default)]
    struct CountingMockPlatform {
        action_count: AtomicUsize,
    }

    impl CountingMockPlatform {
        fn new() -> Arc<Self> {
            Arc::new(Self::default())
        }

        fn action_count(&self) -> usize {
            self.action_count.load(Ordering::SeqCst)
        }
    }

    impl PlatformAutomation for CountingMockPlatform {
        fn capabilities(&self) -> PlatformCapabilities {
            PlatformCapabilities {
                platform_name: "unit-mock",
                can_launch_apps: true,
                can_enumerate_windows: true,
                can_focus_windows: true,
                can_inject_input: true,
                can_read_accessibility_tree: false,
                can_capture_global_ptt: false,
                notes: "voice unit test mock",
            }
        }

        fn launch_application(
            &self,
            executable: &Path,
            _args: &[String],
        ) -> Result<LaunchResult, AutomationError> {
            self.action_count.fetch_add(1, Ordering::SeqCst);
            Ok(LaunchResult {
                pid: Some(1234),
                launched_target: executable.to_path_buf(),
            })
        }

        fn open_folder(&self, _path: &Path) -> Result<(), AutomationError> {
            self.action_count.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        fn open_file(&self, _path: &Path) -> Result<(), AutomationError> {
            self.action_count.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        fn enumerate_windows(&self) -> Result<Vec<WindowInfo>, AutomationError> {
            Ok(Vec::new())
        }

        fn foreground_window(&self) -> Result<Option<WindowInfo>, AutomationError> {
            Ok(None)
        }

        fn focus_window(&self, hwnd: isize) -> Result<WindowInfo, AutomationError> {
            self.action_count.fetch_add(1, Ordering::SeqCst);
            Err(AutomationError::WindowNotFound(hwnd.to_string()))
        }

        fn close_window(&self, _hwnd: isize) -> Result<(), AutomationError> {
            self.action_count.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        fn type_text(
            &self,
            _text: &str,
            _expected_target: Option<&WindowQuery>,
        ) -> Result<(), AutomationError> {
            self.action_count.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        fn press_key(
            &self,
            _chord: &KeyChord,
            _expected_target: Option<&WindowQuery>,
        ) -> Result<(), AutomationError> {
            self.action_count.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    struct StaticAudioBackend {
        samples: Vec<f32>,
        format: AudioFormatSpec,
    }

    impl StaticAudioBackend {
        fn speech_burst() -> Arc<Self> {
            let mut samples = vec![0.0f32; 32_000];
            for (i, sample) in samples.iter_mut().enumerate().take(24_000).skip(4_800) {
                *sample = 0.25 * ((i as f32 * 0.17).sin());
            }
            Arc::new(Self {
                samples,
                format: AudioFormatSpec {
                    sample_rate: 16_000,
                    channels: 1,
                },
            })
        }
    }

    struct StaticCaptureHandle {
        samples: Vec<f32>,
        format: AudioFormatSpec,
    }

    impl ActiveCaptureHandle for StaticCaptureHandle {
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
                samples_interleaved: self.samples,
                format: self.format,
                metrics: CaptureMetricsSnapshot::default(),
                device_error: None,
            })
        }
    }

    impl AudioCaptureBackend for StaticAudioBackend {
        fn list_input_devices(&self) -> Result<Vec<AudioDeviceInfo>, AudioError> {
            Ok(Vec::new())
        }

        fn start_capture(
            &self,
            _config: &AudioConfig,
        ) -> Result<Box<dyn ActiveCaptureHandle>, AudioError> {
            Ok(Box::new(StaticCaptureHandle {
                samples: self.samples.clone(),
                format: self.format,
            }))
        }
    }

    struct MockStt {
        text: String,
        delay: Duration,
    }

    impl TranscriptionEngine for MockStt {
        fn model_name(&self) -> &str {
            "unit-mock-stt"
        }

        fn warm_up(&mut self) -> Result<f64, SpeechError> {
            Ok(0.1)
        }

        fn transcribe(&mut self, samples_16k: &[f32]) -> Result<TranscriptionOutcome, SpeechError> {
            if !self.delay.is_zero() {
                std::thread::sleep(self.delay);
            }
            Ok(TranscriptionOutcome {
                text: self.text.clone(),
                inference_ms: 1.0,
                audio_duration_ms: samples_16k.len() as f64 / 16.0,
                rtf: 0.01,
                was_cold: false,
            })
        }
    }

    fn test_registry() -> ApplicationRegistry {
        let cfg = ApplicationsConfig {
            applications: built_in_app_defaults(),
            folders: BTreeMap::new(),
        };
        let mut discovered = BTreeMap::new();
        discovered.insert(
            "chrome".to_string(),
            (PathBuf::from(r"C:\MockApps\chrome.exe"), "mock".to_string()),
        );
        ApplicationRegistry::from_config(&cfg, &discovered)
    }

    #[tokio::test]
    async fn stage_timestamps_are_populated_monotonically_on_executed_cycle() {
        let platform = CountingMockPlatform::new();
        let session = VcaSession::new(platform.clone(), VcaConfig::default(), test_registry());
        let worker = SpeechPipelineWorker::spawn_with_backends(
            AudioConfig::default(),
            SpeechConfig::default(),
            EnergyVad::new(480, 0.05),
            MockStt {
                text: "Open Chrome".to_string(),
                delay: Duration::ZERO,
            },
            true,
        );
        let mut coord =
            VoicePipelineCoordinator::new(session, StaticAudioBackend::speech_burst(), worker);

        assert!(matches!(
            coord.on_ptt_pressed(),
            VoiceCycleResult::CaptureStarted { .. }
        ));

        match coord.on_ptt_released().await {
            VoiceCycleResult::Executed {
                report, timestamps, ..
            } => {
                assert!(report.outcomes[0].is_completed());
                let ptt_rel = timestamps.ptt_release_at.expect("ptt_release_at missing");
                let audio_fin = timestamps
                    .audio_finalized_at
                    .expect("audio_finalized_at missing");
                let stt_done = timestamps
                    .transcription_done_at
                    .expect("transcription_done_at missing");
                let completed = timestamps.completed_at.expect("completed_at missing");

                assert!(ptt_rel <= audio_fin);
                assert!(audio_fin <= stt_done);
                assert_eq!(timestamps.intent_resolved_at, stt_done);
                assert!(stt_done <= completed);
                assert_eq!(platform.action_count(), 1);
            }
            other => panic!("expected Executed, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn split_release_with_concurrent_cancel_discards_stale_transcript_and_executes_zero_actions()
     {
        let platform = CountingMockPlatform::new();
        let session = VcaSession::new(platform.clone(), VcaConfig::default(), test_registry());
        let worker = SpeechPipelineWorker::spawn_with_backends(
            AudioConfig::default(),
            SpeechConfig::default(),
            EnergyVad::new(480, 0.05),
            MockStt {
                text: "Open Chrome".to_string(),
                delay: Duration::from_millis(60),
            },
            true,
        );
        let mut coord =
            VoicePipelineCoordinator::new(session, StaticAudioBackend::speech_burst(), worker);

        assert!(matches!(
            coord.on_ptt_pressed(),
            VoiceCycleResult::CaptureStarted { .. }
        ));

        let mut release = coord
            .begin_ptt_release()
            .expect("begin_ptt_release should succeed");
        let (samples, format) = release.take_audio();
        let token = release.clone_token();
        let worker_arc = Arc::clone(&coord.worker);
        let stt_handle =
            tokio::spawn(async move { worker_arc.process_audio(samples, format, token).await });

        // Cancel concurrently while STT is running in the spawned task.
        let cancel_res = coord.on_cancel("global cancel hotkey");
        assert!(matches!(cancel_res, VoiceCycleResult::Cancelled { .. }));

        let job_res = stt_handle.await.expect("stt task join should succeed");
        let done_at = Instant::now();
        let final_res = coord.finish_ptt_release(release, job_res, done_at).await;

        assert!(matches!(final_res, VoiceCycleResult::Cancelled { .. }));
        assert_eq!(
            coord.session.state_machine.state(),
            ConversationState::Cancelled
        );
        assert_eq!(platform.action_count(), 0);

        // Even if a transcript had already completed right before cancel, finish_ptt_release discards it.
        assert!(matches!(
            coord.on_ptt_pressed(),
            VoiceCycleResult::CaptureStarted { .. }
        ));
        let release2 = coord
            .begin_ptt_release()
            .expect("second begin_ptt_release should succeed");
        let _ = coord.on_cancel("late cancel before dispatch");
        let forged_transcript = Ok(SpeechJobOutcome::Transcript {
            outcome: TranscriptionOutcome {
                text: "Open Chrome".to_string(),
                inference_ms: 1.0,
                audio_duration_ms: 1000.0,
                rtf: 0.01,
                was_cold: false,
            },
            resample_ms: 0.1,
            vad_ms: 0.1,
            trimmed_samples: 16_000,
            speech_frames: 20,
            total_frames: 40,
        });
        let late_res = coord
            .finish_ptt_release(release2, forged_transcript, Instant::now())
            .await;
        assert!(matches!(late_res, VoiceCycleResult::Cancelled { .. }));
        assert_eq!(platform.action_count(), 0);
    }
}
