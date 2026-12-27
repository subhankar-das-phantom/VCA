use crate::audio::capture::{ActiveCaptureHandle, AudioCaptureBackend};
use crate::audio::resampler::AudioFormatSpec;
use crate::automation::platform::PlatformAutomation;
use crate::conversation::dictation::DEFAULT_DICTATION_DEDUP_WINDOW;
use crate::conversation::{
    ConversationMode, ConversationState, DictationSessionManager, DictationTarget,
};
use crate::diagnostics::{StageTimestamps, VoiceTurnTelemetry};
use crate::execution::action::ActionKind;
use crate::execution::cancellation::TaskToken;
use crate::execution::result::TaskReport;
use crate::intent::{DeterministicParser, ParsedIntent};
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
        telemetry: VoiceTurnTelemetry,
    },
    UnresolvedTranscript {
        transcript: String,
        reason: String,
        release_to_transcript_ms: f64,
        timestamps: StageTimestamps,
        telemetry: VoiceTurnTelemetry,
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

impl VoiceCycleResult {
    pub fn telemetry(&self) -> Option<&VoiceTurnTelemetry> {
        match self {
            Self::Executed { telemetry, .. } | Self::UnresolvedTranscript { telemetry, .. } => {
                Some(telemetry)
            }
            _ => None,
        }
    }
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

const DICTATION_PAUSED_MESSAGE: &str = "Dictation paused: target window changed or closed. Refocus or select a target before resuming.";

fn normalize_dictation_transcript(raw: &str) -> String {
    raw.trim()
        .to_ascii_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Coordinates push-to-talk audio capture, bounded VAD + Moonshine transcription,
/// cancellation, and handoff of finalized transcripts into `VcaSession`.
pub struct VoicePipelineCoordinator<P: PlatformAutomation, A: AudioCaptureBackend> {
    pub session: VcaSession<P>,
    pub audio: Arc<A>,
    pub worker: Arc<SpeechPipelineWorker>,
    pub dictation: DictationSessionManager,
    active_capture: Option<InFlightCapture>,
    last_press_to_capture_ms: Option<f64>,
}

impl<P: PlatformAutomation, A: AudioCaptureBackend> VoicePipelineCoordinator<P, A> {
    pub fn new(session: VcaSession<P>, audio: Arc<A>, worker: SpeechPipelineWorker) -> Self {
        let mut dictation = DictationSessionManager::new();
        if session.state_machine.is_dictating() {
            dictation.begin(Self::capture_dictation_target(&session));
        }
        Self {
            session,
            audio,
            worker: Arc::new(worker),
            dictation,
            active_capture: None,
            last_press_to_capture_ms: None,
        }
    }

    pub fn is_capturing(&self) -> bool {
        self.active_capture.is_some()
    }

    /// Returns the current smoothed microphone RMS level (`0.0..=1.0`) while capturing.
    pub fn active_audio_level(&self) -> f32 {
        self.active_capture
            .as_ref()
            .and_then(|c| c.handle.audio_level())
            .unwrap_or(0.0)
            .clamp(0.0, 1.0)
    }

    /// Starts microphone capture on push-to-talk key down.
    pub fn on_ptt_pressed(&mut self) -> VoiceCycleResult {
        let t0 = Instant::now();
        // Drop any stale capture if a previous press somehow overlapped.
        self.active_capture.take();
        self.last_press_to_capture_ms = None;

        let token = self.session.cancellation.begin_task(None);
        match self.audio.start_capture(&self.session.config.audio) {
            Ok(handle) => {
                let press_to_capture_ms = t0.elapsed().as_secs_f64() * 1000.0;
                self.session
                    .state_machine
                    .transition(ConversationState::Listening);
                self.active_capture = Some(InFlightCapture { handle, token });
                self.last_press_to_capture_ms = Some(press_to_capture_ms);
                VoiceCycleResult::CaptureStarted {
                    press_to_capture_ms,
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
            self.dictation.cancel();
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
                self.dictation.cancel();
                VoiceCycleResult::Cancelled { reason }
            }
            _ if release.token.is_stale() => {
                self.session.state_machine.cancel();
                self.dictation.cancel();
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
                let was_dictating = self.session.state_machine.is_dictating();
                if was_dictating && !self.dictation.is_active() && !self.dictation.is_paused() {
                    self.dictation
                        .begin(Self::capture_dictation_target(&self.session));
                }

                if was_dictating {
                    let parsed = DeterministicParser::parse_with_dictation(
                        &outcome.text,
                        true,
                        &self.session.config.dictation,
                        &self.session.context,
                        &self.session.registry,
                        &self.session.config.general.default_browser,
                    );
                    if matches!(parsed, ParsedIntent::DictationText(_)) {
                        if self.dictation.is_paused() {
                            self.restore_mode_after_noop_or_error(None);
                            return VoiceCycleResult::RecoveredError {
                                message: DICTATION_PAUSED_MESSAGE.to_string(),
                            };
                        }
                        if let Some(msg) = self.check_dictation_target_drift() {
                            self.restore_mode_after_noop_or_error(None);
                            return VoiceCycleResult::RecoveredError { message: msg };
                        }
                        let normalized = normalize_dictation_transcript(&outcome.text);
                        if self
                            .dictation
                            .should_suppress_duplicate(&normalized, DEFAULT_DICTATION_DEDUP_WINDOW)
                        {
                            self.restore_mode_after_noop_or_error(None);
                            return VoiceCycleResult::NoSpeech {
                                reason: "suppressed duplicate dictation transcript".to_string(),
                            };
                        }
                    }
                }

                // Only finalized transcripts reach VcaSession; dictation mode stays strictly isolated.
                let session_res = self.session.handle_utterance(&outcome.text).await;
                self.sync_dictation_after_utterance(was_dictating, &outcome.text, &session_res);
                let completed_at = Instant::now();
                let audio_drain_ms = release
                    .audio_finalized_at
                    .saturating_duration_since(release.release_at)
                    .as_secs_f64()
                    * 1000.0;
                let transcript_to_action_ms = completed_at
                    .saturating_duration_since(transcription_done_at)
                    .as_secs_f64()
                    * 1000.0;
                let speech_end_to_first_response_ms = completed_at
                    .saturating_duration_since(release.release_at)
                    .as_secs_f64()
                    * 1000.0;
                let timestamps = StageTimestamps {
                    ptt_release_at: Some(release.release_at),
                    audio_finalized_at: Some(release.audio_finalized_at),
                    transcription_done_at: Some(transcription_done_at),
                    intent_resolved_at: transcription_done_at,
                    validation_done_at: None,
                    tool_dispatched_at: None,
                    native_api_returned_at: None,
                    app_ready_at: None,
                    completed_at: Some(completed_at),
                };
                let telemetry = VoiceTurnTelemetry {
                    ptt_to_audio_start_ms: self.last_press_to_capture_ms.take(),
                    audio_drain_ms,
                    resample_ms,
                    vad_ms,
                    stt_inference_ms: outcome.inference_ms,
                    speech_end_to_transcript_ms: release_to_transcript_ms,
                    transcript_to_action_ms,
                    speech_end_to_first_response_ms,
                    unresolved: session_res.is_err(),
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
                        telemetry,
                    },
                    Err(reason) => VoiceCycleResult::UnresolvedTranscript {
                        transcript: outcome.text,
                        reason,
                        release_to_transcript_ms,
                        timestamps,
                        telemetry,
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
        self.last_press_to_capture_ms = None;
        self.session.cancellation.cancel_active(reason);
        self.session.state_machine.cancel();
        self.dictation.cancel();
        VoiceCycleResult::Cancelled {
            reason: reason.to_string(),
        }
    }

    /// Deterministic Escape / shortcut exit from DictationMode (never auto-submits).
    pub fn on_finish_dictation_hotkey(&mut self) {
        if self.session.state_machine.is_dictating() {
            self.session.state_machine.exit_dictation();
            self.dictation.exit_via_hotkey();
        } else if self.dictation.is_active() || self.dictation.is_paused() {
            self.dictation.exit_via_hotkey();
        }
    }

    /// Explicitly resumes a paused dictation session only after verifying the target window.
    pub fn resume_dictation(&mut self) -> Result<(), String> {
        if !self.dictation.is_paused() {
            return Err("dictation session is not paused".to_string());
        }
        if let Some(msg) = self.check_dictation_target_drift() {
            return Err(msg);
        }
        self.dictation.resume();
        self.dictation.reset_dedup();
        self.session.state_machine.enter_dictation();
        Ok(())
    }

    fn capture_dictation_target(session: &VcaSession<P>) -> Option<DictationTarget> {
        let mut app_id = session
            .context
            .active_input_target
            .as_ref()
            .map(|t| t.app_id.clone())
            .or_else(|| session.context.active_app.clone());
        let mut hwnd = session
            .context
            .active_input_target
            .as_ref()
            .and_then(|t| t.hwnd_raw);

        if hwnd.is_none()
            && let Ok(Some(win)) = session.engine.platform().foreground_window()
        {
            let fg_app = session
                .registry
                .apps()
                .find(|app| app.to_window_query(None).matches(&win))
                .map(|app| app.id.clone());
            if app_id.is_none() || app_id.as_deref() == fg_app.as_deref() {
                hwnd = Some(win.hwnd);
                if app_id.is_none() {
                    app_id = fg_app;
                }
            }
        }

        if app_id.is_none() && hwnd.is_none() {
            None
        } else {
            Some(DictationTarget {
                app_id,
                hwnd,
                control_name: None,
            })
        }
    }

    fn check_dictation_target_drift(&mut self) -> Option<String> {
        if !self.session.config.general.verify_foreground_before_typing {
            return None;
        }
        let locked = self.dictation.target()?;
        let locked_app_id = locked.app_id.clone();
        let locked_hwnd = locked.hwnd;

        let fg_opt = match self.session.engine.platform().foreground_window() {
            Ok(win) => win,
            Err(err) => {
                if self.dictation.is_active() {
                    self.dictation.pause();
                }
                tracing::warn!(
                    expected_app = ?locked_app_id,
                    expected_hwnd = ?locked_hwnd,
                    error = %err,
                    "dictation auto-paused: failed to verify foreground window"
                );
                return Some(DICTATION_PAUSED_MESSAGE.to_string());
            }
        };

        if fg_opt.is_none() && locked_hwnd.is_none() && locked_app_id.is_none() {
            return None;
        }

        let (fg_app_id, fg_hwnd, fg_desc, is_invalid_window) = match fg_opt {
            Some(ref win) => {
                let resolved_app = self
                    .session
                    .registry
                    .apps()
                    .find(|app| app.to_window_query(None).matches(win))
                    .map(|app| app.id.clone());
                let invalid = !win.is_visible || win.is_minimized;
                (
                    resolved_app,
                    Some(win.hwnd),
                    format!("'{}' (hwnd {})", win.process_name, win.hwnd),
                    invalid,
                )
            }
            None => (None, None, "<no foreground window>".to_string(), false),
        };

        if !is_invalid_window && self.dictation.matches_target(fg_app_id.as_deref(), fg_hwnd) {
            None
        } else {
            if self.dictation.is_active() {
                self.dictation.pause();
            }
            tracing::warn!(
                expected_app = ?locked_app_id,
                expected_hwnd = ?locked_hwnd,
                found = %fg_desc,
                invalid_window = is_invalid_window,
                "dictation auto-paused: target window changed or closed"
            );
            Some(DICTATION_PAUSED_MESSAGE.to_string())
        }
    }

    fn sync_dictation_after_utterance(
        &mut self,
        was_dictating: bool,
        transcript: &str,
        session_res: &Result<TaskReport, String>,
    ) {
        let now_dictating = self.session.state_machine.is_dictating();
        let cancelled = self.session.state_machine.state() == ConversationState::Cancelled
            || matches!(session_res, Ok(report) if report.cancelled);

        if cancelled {
            self.dictation.cancel();
            return;
        }

        if !was_dictating && now_dictating {
            self.dictation
                .begin(Self::capture_dictation_target(&self.session));
            return;
        }

        if was_dictating && now_dictating {
            if let Ok(report) = session_res
                && report.blocked_reason.is_none()
                && report.confirmation_prompt.is_none()
                && report.outcomes.iter().all(|o| o.is_completed())
            {
                self.dictation.record_literal_segment(transcript);
            } else {
                self.dictation.reset_dedup();
            }
            return;
        }

        if was_dictating && !now_dictating {
            if !self
                .dictation
                .exit_via_spoken_phrase_with_config(transcript, &self.session.config.dictation)
            {
                self.dictation.finish();
            }
            return;
        }

        if self.dictation.can_submit_explicitly()
            && let Ok(report) = session_res
            && report.blocked_reason.is_none()
            && report.confirmation_prompt.is_none()
            && report.outcomes.iter().any(|o| {
                o.is_completed() && matches!(o.record.kind, ActionKind::SubmitPrompt { .. })
            })
        {
            self.dictation.mark_submitted();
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
    use crate::conversation::DictationSessionState;
    use crate::execution::action::KeyChord;
    use crate::speech::engine::{TranscriptionEngine, TranscriptionOutcome};
    use crate::speech::vad::EnergyVad;
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    #[derive(Default)]
    struct CountingMockPlatform {
        action_count: AtomicUsize,
        foreground: Mutex<Option<WindowInfo>>,
        typed_texts: Mutex<Vec<String>>,
        pressed_keys: Mutex<Vec<String>>,
    }

    impl CountingMockPlatform {
        fn new() -> Arc<Self> {
            Arc::new(Self::default())
        }

        fn action_count(&self) -> usize {
            self.action_count.load(Ordering::SeqCst)
        }

        fn set_foreground(&self, win: Option<WindowInfo>) {
            *self.foreground.lock().unwrap() = win;
        }

        fn take_typed_texts(&self) -> Vec<String> {
            std::mem::take(&mut *self.typed_texts.lock().unwrap())
        }

        fn take_pressed_keys(&self) -> Vec<String> {
            std::mem::take(&mut *self.pressed_keys.lock().unwrap())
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
            Ok(self.foreground.lock().unwrap().clone())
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
            text: &str,
            expected_target: Option<&WindowQuery>,
        ) -> Result<(), AutomationError> {
            if let Some(query) = expected_target {
                let fg = self.foreground.lock().unwrap().clone();
                if let Some(ref win) = fg
                    && !query.matches(win)
                {
                    return Err(AutomationError::WrongForegroundWindow {
                        expected: query.app_id.clone(),
                        actual: win.process_name.clone(),
                    });
                }
            }
            self.action_count.fetch_add(1, Ordering::SeqCst);
            self.typed_texts.lock().unwrap().push(text.to_string());
            Ok(())
        }

        fn press_key(
            &self,
            chord: &KeyChord,
            expected_target: Option<&WindowQuery>,
        ) -> Result<(), AutomationError> {
            if let Some(query) = expected_target {
                let fg = self.foreground.lock().unwrap().clone();
                if let Some(ref win) = fg
                    && !query.matches(win)
                {
                    return Err(AutomationError::WrongForegroundWindow {
                        expected: query.app_id.clone(),
                        actual: win.process_name.clone(),
                    });
                }
            }
            self.action_count.fetch_add(1, Ordering::SeqCst);
            self.pressed_keys.lock().unwrap().push(chord.to_string());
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
        discovered.insert(
            "notepad".to_string(),
            (
                PathBuf::from(r"C:\MockApps\notepad.exe"),
                "mock".to_string(),
            ),
        );
        ApplicationRegistry::from_config(&cfg, &discovered)
    }

    fn make_window(hwnd: isize, process_name: &str, title: &str) -> WindowInfo {
        WindowInfo {
            hwnd,
            pid: 4200,
            process_name: process_name.to_string(),
            exe_path: None,
            title: title.to_string(),
            class_name: "MockWin".to_string(),
            is_visible: true,
            is_minimized: false,
            is_elevated: false,
        }
    }

    fn forged_transcript_outcome(text: &str) -> Result<SpeechJobOutcome, SpeechError> {
        Ok(SpeechJobOutcome::Transcript {
            outcome: TranscriptionOutcome {
                text: text.to_string(),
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
        })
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
                report,
                timestamps,
                telemetry,
                ..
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
                assert!(telemetry.ptt_to_audio_start_ms.is_some());
                assert!(
                    telemetry.speech_end_to_first_response_ms
                        >= telemetry.speech_end_to_transcript_ms
                );
                assert!(telemetry.transcript_to_action_ms >= 0.0);
                assert!(!telemetry.unresolved);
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

    #[tokio::test]
    async fn voice_coordinator_dictation_lifecycle_locks_target_blocks_drift_and_requires_explicit_submit()
     {
        let platform = CountingMockPlatform::new();
        let notepad_win = make_window(1001, "notepad.exe", "Untitled - Notepad");
        let chrome_win = make_window(2002, "chrome.exe", "Google Chrome");
        platform.set_foreground(Some(notepad_win.clone()));

        let mut session = VcaSession::new(platform.clone(), VcaConfig::default(), test_registry());
        session.handle_utterance("Open Notepad.").await.unwrap();
        let _ = platform.action_count();

        let worker = SpeechPipelineWorker::spawn_with_backends(
            AudioConfig::default(),
            SpeechConfig::default(),
            EnergyVad::new(480, 0.05),
            MockStt {
                text: "unused".to_string(),
                delay: Duration::ZERO,
            },
            true,
        );
        let mut coord =
            VoicePipelineCoordinator::new(session, StaticAudioBackend::speech_burst(), worker);

        // 1. Enter dictation via voice release -> locks target to notepad + hwnd 1001.
        coord.on_ptt_pressed();
        let rel_enter = coord.begin_ptt_release().unwrap();
        let enter_res = coord
            .finish_ptt_release(
                rel_enter,
                forged_transcript_outcome("Type the prompt."),
                Instant::now(),
            )
            .await;
        assert!(matches!(enter_res, VoiceCycleResult::Executed { .. }));
        assert!(coord.dictation.is_active());
        assert_eq!(
            coord.dictation.target(),
            Some(&DictationTarget {
                app_id: Some("notepad".to_string()),
                hwnd: Some(1001),
                control_name: None,
            })
        );

        // 2. Command-like utterances are typed literally with zero execution or auto-submission.
        for phrase in ["Open Chrome", "Run command calc", "Submit the prompt"] {
            coord.on_ptt_pressed();
            let rel = coord.begin_ptt_release().unwrap();
            let res = coord
                .finish_ptt_release(rel, forged_transcript_outcome(phrase), Instant::now())
                .await;
            assert!(matches!(res, VoiceCycleResult::Executed { .. }));
            assert!(coord.dictation.is_active());
        }
        assert_eq!(coord.dictation.segments_count(), 3);
        assert_eq!(
            platform.take_typed_texts(),
            vec![
                "Open Chrome".to_string(),
                "Run command calc".to_string(),
                "Submit the prompt".to_string(),
            ]
        );
        assert!(platform.take_pressed_keys().is_empty());

        // 3. Foreground drift (to Chrome or another Notepad hwnd) auto-pauses dictation and blocks typing.
        platform.set_foreground(Some(chrome_win));
        coord.on_ptt_pressed();
        let rel_drift = coord.begin_ptt_release().unwrap();
        let drift_res = coord
            .finish_ptt_release(
                rel_drift,
                forged_transcript_outcome("Should not leak to Chrome"),
                Instant::now(),
            )
            .await;
        assert!(matches!(
            drift_res,
            VoiceCycleResult::RecoveredError { ref message } if message == DICTATION_PAUSED_MESSAGE
        ));
        assert!(platform.take_typed_texts().is_empty());
        assert!(coord.session.state_machine.is_dictating());
        assert!(coord.dictation.is_paused());
        assert_eq!(coord.dictation.segments_count(), 3);

        // Same-app different hwnd drift stays paused and refuses both typing and resume!
        platform.set_foreground(Some(make_window(1002, "notepad.exe", "Other Notepad")));
        assert!(coord.resume_dictation().is_err());
        assert!(coord.dictation.is_paused());
        coord.on_ptt_pressed();
        let rel_hwnd_drift = coord.begin_ptt_release().unwrap();
        let hwnd_drift_res = coord
            .finish_ptt_release(
                rel_hwnd_drift,
                forged_transcript_outcome("Should not leak to wrong hwnd"),
                Instant::now(),
            )
            .await;
        assert!(matches!(
            hwnd_drift_res,
            VoiceCycleResult::RecoveredError { ref message } if message == DICTATION_PAUSED_MESSAGE
        ));
        assert!(platform.take_typed_texts().is_empty());
        assert!(coord.dictation.is_paused());

        // 4. Restore target window -> still blocks typing until explicitly resumed; then spoken exit transitions to ReadyForExplicitSubmit without pressing Enter.
        platform.set_foreground(Some(notepad_win));
        coord.on_ptt_pressed();
        let rel_still_paused = coord.begin_ptt_release().unwrap();
        let still_paused_res = coord
            .finish_ptt_release(
                rel_still_paused,
                forged_transcript_outcome("Must wait for explicit resume"),
                Instant::now(),
            )
            .await;
        assert!(matches!(
            still_paused_res,
            VoiceCycleResult::RecoveredError { ref message } if message == DICTATION_PAUSED_MESSAGE
        ));
        assert!(platform.take_typed_texts().is_empty());
        assert!(coord.dictation.is_paused());

        coord
            .resume_dictation()
            .expect("resume should succeed once locked target is refocused");
        assert!(coord.dictation.is_active());

        coord.on_ptt_pressed();
        let rel_exit = coord.begin_ptt_release().unwrap();
        let exit_res = coord
            .finish_ptt_release(
                rel_exit,
                forged_transcript_outcome("Finish dictation."),
                Instant::now(),
            )
            .await;
        assert!(matches!(exit_res, VoiceCycleResult::Executed { .. }));
        assert!(!coord.session.state_machine.is_dictating());
        assert_eq!(
            coord.dictation.state(),
            DictationSessionState::ReadyForExplicitSubmit
        );
        assert!(coord.dictation.can_submit_explicitly());
        assert!(platform.take_pressed_keys().is_empty());

        // 5. Explicit SubmitPrompt sends Enter and transitions DictationSessionManager to Inactive.
        coord.on_ptt_pressed();
        let rel_submit = coord.begin_ptt_release().unwrap();
        let submit_res = coord
            .finish_ptt_release(
                rel_submit,
                forged_transcript_outcome("Submit the prompt."),
                Instant::now(),
            )
            .await;
        assert!(matches!(submit_res, VoiceCycleResult::Executed { .. }));
        assert_eq!(coord.dictation.state(), DictationSessionState::Inactive);
        assert!(!coord.dictation.can_submit_explicitly());
        assert_eq!(platform.take_pressed_keys(), vec!["Enter".to_string()]);
    }

    #[tokio::test]
    async fn voice_coordinator_dictation_hotkey_exit_cancel_and_noop_preservation() {
        let platform = CountingMockPlatform::new();
        let mut session = VcaSession::new(platform.clone(), VcaConfig::default(), test_registry());
        session.handle_utterance("Type the prompt.").await.unwrap();

        let worker = SpeechPipelineWorker::spawn_with_backends(
            AudioConfig::default(),
            SpeechConfig::default(),
            EnergyVad::new(480, 0.05),
            MockStt {
                text: "unused".to_string(),
                delay: Duration::ZERO,
            },
            true,
        );
        let mut coord =
            VoicePipelineCoordinator::new(session, StaticAudioBackend::speech_burst(), worker);
        assert!(coord.dictation.is_active());

        // Transient NoSpeech keeps both state_machine and DictationSessionManager active.
        coord.on_ptt_pressed();
        let rel_noop = coord.begin_ptt_release().unwrap();
        let noop_res = coord
            .finish_ptt_release(
                rel_noop,
                Ok(SpeechJobOutcome::NoSpeech {
                    reason: "silence".to_string(),
                    vad_ms: 0.1,
                    resample_ms: 0.1,
                }),
                Instant::now(),
            )
            .await;
        assert!(matches!(noop_res, VoiceCycleResult::NoSpeech { .. }));
        assert!(coord.session.state_machine.is_dictating());
        assert!(coord.dictation.is_active());

        // Record a segment, then exit via hotkey -> ReadyForExplicitSubmit (zero Enter keys).
        coord.on_ptt_pressed();
        let rel_seg = coord.begin_ptt_release().unwrap();
        let seg_res = coord
            .finish_ptt_release(
                rel_seg,
                forged_transcript_outcome("Hello world"),
                Instant::now(),
            )
            .await;
        assert!(matches!(seg_res, VoiceCycleResult::Executed { .. }));
        assert_eq!(coord.dictation.segments_count(), 1);

        coord.on_finish_dictation_hotkey();
        assert_eq!(coord.session.state_machine.state(), ConversationState::Idle);
        assert_eq!(
            coord.dictation.state(),
            DictationSessionState::ReadyForExplicitSubmit
        );
        assert!(platform.take_pressed_keys().is_empty());

        // Re-enter dictation, record text, then cancel -> Inactive and discarded.
        coord
            .session
            .handle_utterance("Type the prompt.")
            .await
            .unwrap();
        coord.on_ptt_pressed();
        let rel_seg2 = coord.begin_ptt_release().unwrap();
        let _ = coord
            .finish_ptt_release(
                rel_seg2,
                forged_transcript_outcome("Discard me"),
                Instant::now(),
            )
            .await;
        assert!(coord.dictation.is_active());
        assert_eq!(coord.dictation.segments_count(), 1);

        let cancel_res = coord.on_cancel("user pressed cancel");
        assert!(matches!(cancel_res, VoiceCycleResult::Cancelled { .. }));
        assert_eq!(
            coord.session.state_machine.state(),
            ConversationState::Cancelled
        );
        assert_eq!(coord.dictation.state(), DictationSessionState::Inactive);
        assert!(!coord.dictation.can_submit_explicitly());
        assert_eq!(coord.dictation.segments_count(), 0);
    }

    #[tokio::test]
    async fn dictation_suppresses_duplicate_final_transcripts_without_suppressing_repeated_commands()
     {
        let platform = CountingMockPlatform::new();
        let notepad_win = make_window(1001, "notepad.exe", "Untitled - Notepad");
        let chrome_win = make_window(2002, "chrome.exe", "Google Chrome");
        let session = VcaSession::new(platform.clone(), VcaConfig::default(), test_registry());
        let worker = SpeechPipelineWorker::spawn_with_backends(
            AudioConfig::default(),
            SpeechConfig::default(),
            EnergyVad::new(480, 0.05),
            MockStt {
                text: "unused".to_string(),
                delay: Duration::ZERO,
            },
            true,
        );
        let mut coord =
            VoicePipelineCoordinator::new(session, StaticAudioBackend::speech_burst(), worker);

        // Repeated commands in command mode must never be suppressed.
        for _ in 0..2 {
            coord.on_ptt_pressed();
            let rel = coord.begin_ptt_release().unwrap();
            let res = coord
                .finish_ptt_release(
                    rel,
                    forged_transcript_outcome("Open Chrome"),
                    Instant::now(),
                )
                .await;
            assert!(matches!(res, VoiceCycleResult::Executed { .. }));
        }
        assert_eq!(platform.action_count(), 2);

        // Focus Notepad and enter dictation mode.
        platform.set_foreground(Some(notepad_win));
        coord
            .session
            .handle_utterance("Open Notepad.")
            .await
            .unwrap();
        coord.on_ptt_pressed();
        let rel_enter = coord.begin_ptt_release().unwrap();
        let enter_res = coord
            .finish_ptt_release(
                rel_enter,
                forged_transcript_outcome("Type the prompt."),
                Instant::now(),
            )
            .await;
        assert!(matches!(enter_res, VoiceCycleResult::Executed { .. }));
        assert!(coord.dictation.is_active());

        // First dictation transcript inserts normally.
        coord.on_ptt_pressed();
        let rel_first = coord.begin_ptt_release().unwrap();
        let first_res = coord
            .finish_ptt_release(
                rel_first,
                forged_transcript_outcome("Hello world"),
                Instant::now(),
            )
            .await;
        assert!(matches!(first_res, VoiceCycleResult::Executed { .. }));
        assert_eq!(platform.take_typed_texts(), vec!["Hello world".to_string()]);
        assert_eq!(coord.dictation.segments_count(), 1);

        // Duplicate transcript within dedup window (even with casing/whitespace jitter) is suppressed cleanly.
        coord.on_ptt_pressed();
        let rel_dup = coord.begin_ptt_release().unwrap();
        let dup_res = coord
            .finish_ptt_release(
                rel_dup,
                forged_transcript_outcome("  hello   world  "),
                Instant::now(),
            )
            .await;
        assert!(matches!(
            dup_res,
            VoiceCycleResult::NoSpeech { ref reason }
                if reason == "suppressed duplicate dictation transcript"
        ));
        assert!(platform.take_typed_texts().is_empty());
        assert_eq!(coord.dictation.segments_count(), 1);
        assert!(coord.dictation.is_active());

        // A different utterance inserts normally and updates dedup state.
        coord.on_ptt_pressed();
        let rel_next = coord.begin_ptt_release().unwrap();
        let next_res = coord
            .finish_ptt_release(
                rel_next,
                forged_transcript_outcome("Second sentence"),
                Instant::now(),
            )
            .await;
        assert!(matches!(next_res, VoiceCycleResult::Executed { .. }));
        assert_eq!(
            platform.take_typed_texts(),
            vec!["Second sentence".to_string()]
        );
        assert_eq!(coord.dictation.segments_count(), 2);

        // Repeating the latest utterance while focus has drifted must auto-pause, not silently suppress.
        platform.set_foreground(Some(chrome_win));
        coord.on_ptt_pressed();
        let rel_drift_same = coord.begin_ptt_release().unwrap();
        let drift_res = coord
            .finish_ptt_release(
                rel_drift_same,
                forged_transcript_outcome("Second sentence"),
                Instant::now(),
            )
            .await;
        assert!(matches!(
            drift_res,
            VoiceCycleResult::RecoveredError { ref message } if message == DICTATION_PAUSED_MESSAGE
        ));
        assert!(platform.take_typed_texts().is_empty());
        assert!(coord.dictation.is_paused());
    }

    #[tokio::test]
    async fn dictation_auto_pauses_on_target_closure_or_minimize_and_blocks_wrong_app_typing() {
        let platform = CountingMockPlatform::new();
        let notepad_win = make_window(1001, "notepad.exe", "Untitled - Notepad");
        let chrome_win = make_window(2002, "chrome.exe", "Google Chrome");
        platform.set_foreground(Some(notepad_win.clone()));

        let mut session = VcaSession::new(platform.clone(), VcaConfig::default(), test_registry());
        session.handle_utterance("Open Notepad.").await.unwrap();

        let worker = SpeechPipelineWorker::spawn_with_backends(
            AudioConfig::default(),
            SpeechConfig::default(),
            EnergyVad::new(480, 0.05),
            MockStt {
                text: "unused".to_string(),
                delay: Duration::ZERO,
            },
            true,
        );
        let mut coord =
            VoicePipelineCoordinator::new(session, StaticAudioBackend::speech_burst(), worker);

        // Enter dictation locked to Notepad hwnd 1001 and dictate one segment.
        coord.on_ptt_pressed();
        let rel_enter = coord.begin_ptt_release().unwrap();
        let _ = coord
            .finish_ptt_release(
                rel_enter,
                forged_transcript_outcome("Type the prompt."),
                Instant::now(),
            )
            .await;
        coord.on_ptt_pressed();
        let rel_seg1 = coord.begin_ptt_release().unwrap();
        let seg1_res = coord
            .finish_ptt_release(
                rel_seg1,
                forged_transcript_outcome("First line"),
                Instant::now(),
            )
            .await;
        assert!(matches!(seg1_res, VoiceCycleResult::Executed { .. }));
        assert_eq!(platform.take_typed_texts(), vec!["First line".to_string()]);
        assert_eq!(coord.dictation.segments_count(), 1);

        // Target closes (no foreground window) -> auto-pause without typing.
        platform.set_foreground(None);
        coord.on_ptt_pressed();
        let rel_closed = coord.begin_ptt_release().unwrap();
        let closed_res = coord
            .finish_ptt_release(
                rel_closed,
                forged_transcript_outcome("Lost target text"),
                Instant::now(),
            )
            .await;
        assert!(matches!(
            closed_res,
            VoiceCycleResult::RecoveredError { ref message } if message == DICTATION_PAUSED_MESSAGE
        ));
        assert!(platform.take_typed_texts().is_empty());
        assert!(coord.dictation.is_paused());
        assert_eq!(coord.dictation.segments_count(), 1);

        // Unrelated app in foreground cannot receive dictated text or resume dictation.
        platform.set_foreground(Some(chrome_win));
        assert!(coord.resume_dictation().is_err());
        coord.on_ptt_pressed();
        let rel_chrome = coord.begin_ptt_release().unwrap();
        let chrome_res = coord
            .finish_ptt_release(
                rel_chrome,
                forged_transcript_outcome("Must not type into Chrome"),
                Instant::now(),
            )
            .await;
        assert!(matches!(
            chrome_res,
            VoiceCycleResult::RecoveredError { ref message } if message == DICTATION_PAUSED_MESSAGE
        ));
        assert!(platform.take_typed_texts().is_empty());
        assert!(coord.dictation.is_paused());

        // Refocus Notepad -> typing remains blocked until explicit resume.
        platform.set_foreground(Some(notepad_win.clone()));
        coord.on_ptt_pressed();
        let rel_blocked = coord.begin_ptt_release().unwrap();
        let blocked_res = coord
            .finish_ptt_release(
                rel_blocked,
                forged_transcript_outcome("Still paused"),
                Instant::now(),
            )
            .await;
        assert!(matches!(
            blocked_res,
            VoiceCycleResult::RecoveredError { ref message } if message == DICTATION_PAUSED_MESSAGE
        ));
        assert!(platform.take_typed_texts().is_empty());
        assert!(coord.dictation.is_paused());

        // Explicit resume succeeds on verified target and allows typing again.
        coord
            .resume_dictation()
            .expect("resume should succeed on verified Notepad target");
        assert!(coord.dictation.is_active());
        coord.on_ptt_pressed();
        let rel_seg2 = coord.begin_ptt_release().unwrap();
        let seg2_res = coord
            .finish_ptt_release(
                rel_seg2,
                forged_transcript_outcome("Resumed line"),
                Instant::now(),
            )
            .await;
        assert!(matches!(seg2_res, VoiceCycleResult::Executed { .. }));
        assert_eq!(
            platform.take_typed_texts(),
            vec!["Resumed line".to_string()]
        );
        assert_eq!(coord.dictation.segments_count(), 2);

        // Minimized target window auto-pauses and blocks typing.
        let mut minimized = notepad_win;
        minimized.is_minimized = true;
        platform.set_foreground(Some(minimized));
        coord.on_ptt_pressed();
        let rel_min = coord.begin_ptt_release().unwrap();
        let min_res = coord
            .finish_ptt_release(
                rel_min,
                forged_transcript_outcome("Minimized target text"),
                Instant::now(),
            )
            .await;
        assert!(matches!(
            min_res,
            VoiceCycleResult::RecoveredError { ref message } if message == DICTATION_PAUSED_MESSAGE
        ));
        assert!(platform.take_typed_texts().is_empty());
        assert!(coord.dictation.is_paused());
    }
}
