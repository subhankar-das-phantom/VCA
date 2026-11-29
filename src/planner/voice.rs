use crate::audio::capture::{ActiveCaptureHandle, AudioCaptureBackend};
use crate::automation::platform::PlatformAutomation;
use crate::conversation::{ConversationMode, ConversationState};
use crate::execution::cancellation::TaskToken;
use crate::execution::result::TaskReport;
use crate::planner::VcaSession;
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
    },
    UnresolvedTranscript {
        transcript: String,
        reason: String,
        release_to_transcript_ms: f64,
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

struct InFlightCapture {
    handle: Box<dyn ActiveCaptureHandle>,
    token: TaskToken,
}

/// Coordinates push-to-talk audio capture, bounded VAD + Moonshine transcription,
/// cancellation, and handoff of finalized transcripts into `VcaSession`.
pub struct VoicePipelineCoordinator<P: PlatformAutomation, A: AudioCaptureBackend> {
    pub session: VcaSession<P>,
    pub audio: Arc<A>,
    pub worker: SpeechPipelineWorker,
    active_capture: Option<InFlightCapture>,
}

impl<P: PlatformAutomation, A: AudioCaptureBackend> VoicePipelineCoordinator<P, A> {
    pub fn new(session: VcaSession<P>, audio: Arc<A>, worker: SpeechPipelineWorker) -> Self {
        Self {
            session,
            audio,
            worker,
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

    /// Stops capture on push-to-talk key up, runs VAD + Moonshine on the bounded worker,
    /// and passes ONLY finalized, non-cancelled transcripts into `VcaSession`.
    pub async fn on_ptt_released(&mut self) -> VoiceCycleResult {
        let release_at = Instant::now();
        let Some(in_flight) = self.active_capture.take() else {
            return VoiceCycleResult::NoSpeech {
                reason: "no active capture on release".to_string(),
            };
        };

        let captured = match in_flight.handle.stop_and_drain() {
            Ok(c) => c,
            Err(err) => {
                let msg = err.to_string();
                self.restore_mode_after_noop_or_error(Some(&msg));
                return VoiceCycleResult::RecoveredError { message: msg };
            }
        };

        if in_flight.token.is_stale() {
            self.session.state_machine.cancel();
            return VoiceCycleResult::Cancelled {
                reason: "cancelled while recording".to_string(),
            };
        }

        if let Some(ref dev_err) = captured.device_error
            && captured.samples_interleaved.is_empty()
        {
            self.restore_mode_after_noop_or_error(Some(dev_err));
            return VoiceCycleResult::RecoveredError {
                message: dev_err.clone(),
            };
        }

        self.session
            .state_machine
            .transition(ConversationState::ProcessingSpeech);

        let job_res = self
            .worker
            .process_audio(
                captured.samples_interleaved,
                captured.format,
                in_flight.token.clone(),
            )
            .await;

        let release_to_transcript_ms = release_at.elapsed().as_secs_f64() * 1000.0;

        match job_res {
            Ok(SpeechJobOutcome::Transcript {
                outcome,
                resample_ms,
                vad_ms,
                ..
            }) => {
                if in_flight.token.is_stale() {
                    self.session.state_machine.cancel();
                    return VoiceCycleResult::Cancelled {
                        reason: "cancelled before session dispatch".to_string(),
                    };
                }

                // Only finalized transcripts reach VcaSession; dictation mode stays strictly isolated.
                match self.session.handle_utterance(&outcome.text).await {
                    Ok(report) => VoiceCycleResult::Executed {
                        transcript: outcome.text,
                        inference_ms: outcome.inference_ms,
                        vad_ms,
                        resample_ms,
                        release_to_transcript_ms,
                        report,
                    },
                    Err(reason) => VoiceCycleResult::UnresolvedTranscript {
                        transcript: outcome.text,
                        reason,
                        release_to_transcript_ms,
                    },
                }
            }
            Ok(SpeechJobOutcome::NoSpeech { reason, .. }) => {
                self.restore_mode_after_noop_or_error(None);
                VoiceCycleResult::NoSpeech { reason }
            }
            Ok(SpeechJobOutcome::Cancelled { reason }) => {
                self.session.state_machine.cancel();
                VoiceCycleResult::Cancelled { reason }
            }
            Err(err) => {
                let msg = err.to_string();
                self.restore_mode_after_noop_or_error(Some(&msg));
                VoiceCycleResult::RecoveredError { message: msg }
            }
        }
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
