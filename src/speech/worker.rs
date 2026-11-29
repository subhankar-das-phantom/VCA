use crate::audio::resampler::{AudioFormatSpec, MonoResampler};
use crate::config::{AudioConfig, SpeechConfig};
use crate::execution::cancellation::TaskToken;
use crate::speech::SpeechError;
use crate::speech::engine::{MoonshineOnnxEngine, TranscriptionEngine, TranscriptionOutcome};
use crate::speech::model_manager::inspect_models;
use crate::speech::vad::{
    SileroVadBackend, SpeechVad, TARGET_SAMPLE_RATE_HZ, VadTrimConfig, VadTrimResult, trim_with_vad,
};
use std::thread::JoinHandle;
use std::time::Instant;
use tokio::sync::{mpsc, oneshot};

/// Bounded request capacity preventing unbounded queued audio jobs on rapid PTT presses.
const MAX_QUEUED_SPEECH_JOBS: usize = 4;

/// Finalized result returned by the dedicated speech worker.
#[derive(Debug, Clone)]
pub enum SpeechJobOutcome {
    /// Recording had too little audio or only silence.
    NoSpeech {
        reason: String,
        resample_ms: f64,
        vad_ms: f64,
    },
    /// Finalized transcript ready for `VcaSession` command or dictation handling.
    Transcript {
        outcome: TranscriptionOutcome,
        resample_ms: f64,
        vad_ms: f64,
        trimmed_samples: usize,
        speech_frames: usize,
        total_frames: usize,
    },
    /// Cancelled due to stale task generation or user Stop before/during processing.
    Cancelled { reason: String },
}

struct SpeechJob {
    samples_interleaved: Vec<f32>,
    format: AudioFormatSpec,
    token: TaskToken,
    reply: oneshot::Sender<Result<SpeechJobOutcome, SpeechError>>,
}

/// Metrics returned after startup preload & warmup on the dedicated worker thread.
#[derive(Debug, Clone, Default)]
pub struct WorkerInitStats {
    pub models_loaded: bool,
    pub model_load_ms: f64,
    pub warmup_ms: f64,
    pub load_error: Option<String>,
}

/// Dedicated bounded worker owning preloaded Silero VAD v4 and Moonshine ONNX models.
/// Inference never runs on the CPAL audio callback thread or the `WH_KEYBOARD_LL` hook thread.
pub struct SpeechPipelineWorker {
    tx: Option<mpsc::Sender<SpeechJob>>,
    join: Option<JoinHandle<()>>,
    init_stats: WorkerInitStats,
}

impl SpeechPipelineWorker {
    /// Spawns the dedicated speech worker using local ONNX models (when present on disk).
    /// Never downloads models silently on startup.
    pub fn spawn_default(audio_cfg: AudioConfig, speech_cfg: SpeechConfig) -> Self {
        let status = inspect_models(&speech_cfg);
        let (init_tx, init_rx) = std::sync::mpsc::channel::<WorkerInitStats>();
        let (tx, mut rx) = mpsc::channel::<SpeechJob>(MAX_QUEUED_SPEECH_JOBS);

        let join = std::thread::Builder::new()
            .name("vca-speech-worker".to_string())
            .spawn(move || {
                let mut stats = WorkerInitStats::default();
                let mut state: Option<(Box<dyn SpeechVad>, Box<dyn TranscriptionEngine>)> = None;

                if speech_cfg.enabled && speech_cfg.preload_on_startup {
                    if status.all_ready() {
                        let t_load = Instant::now();
                        match (
                            SileroVadBackend::load_with_threads(
                                &status.paths.vad_path,
                                speech_cfg.vad_threshold,
                                speech_cfg.ort_intra_threads,
                            ),
                            MoonshineOnnxEngine::load(&status.paths.moonshine_dir, &speech_cfg),
                        ) {
                            (Ok(vad), Ok(mut engine)) => {
                                stats.model_load_ms = t_load.elapsed().as_secs_f64() * 1000.0;
                                match engine.warm_up() {
                                    Ok(w_ms) => stats.warmup_ms = w_ms,
                                    Err(e) => stats.load_error = Some(e.to_string()),
                                }
                                stats.models_loaded = true;
                                state = Some((Box::new(vad), Box::new(engine)));
                            }
                            (Err(e), _) | (_, Err(e)) => {
                                stats.load_error = Some(e.to_string());
                            }
                        }
                    } else {
                        stats.load_error = Some(format!(
                            "models not found in '{}' (run `vca models download` when ready)",
                            speech_cfg.models_dir.display()
                        ));
                    }
                }

                let _ = init_tx.send(stats);

                let vad_cfg = VadTrimConfig {
                    sample_rate: TARGET_SAMPLE_RATE_HZ,
                    pre_pad_ms: speech_cfg.vad_pre_pad_ms,
                    post_pad_ms: speech_cfg.vad_post_pad_ms,
                    onset_frames: speech_cfg.vad_onset_frames,
                    hangover_frames: speech_cfg.vad_hangover_frames,
                    min_speech_ms: audio_cfg.min_speech_ms,
                };

                while let Some(job) = rx.blocking_recv() {
                    let res = match state.as_mut() {
                        Some((vad, engine)) => {
                            process_job(vad.as_mut(), engine.as_mut(), &vad_cfg, &job)
                        }
                        None => Err(SpeechError::ModelsMissing(
                            "speech models are not loaded (run `vca models download`)".to_string(),
                        )),
                    };
                    let _ = job.reply.send(res);
                }
            })
            .expect("failed to spawn vca-speech-worker");

        let init_stats = init_rx.recv().unwrap_or_default();

        Self {
            tx: Some(tx),
            join: Some(join),
            init_stats,
        }
    }

    /// Spawns a speech worker with caller-supplied VAD and transcription engines (ideal for unit tests).
    pub fn spawn_with_backends<V, E>(
        audio_cfg: AudioConfig,
        speech_cfg: SpeechConfig,
        vad: V,
        mut engine: E,
        warm_on_start: bool,
    ) -> Self
    where
        V: SpeechVad + 'static,
        E: TranscriptionEngine + 'static,
    {
        let (init_tx, init_rx) = std::sync::mpsc::channel::<WorkerInitStats>();
        let (tx, mut rx) = mpsc::channel::<SpeechJob>(MAX_QUEUED_SPEECH_JOBS);

        let join = std::thread::Builder::new()
            .name("vca-speech-worker-custom".to_string())
            .spawn(move || {
                let mut stats = WorkerInitStats {
                    models_loaded: true,
                    ..Default::default()
                };
                if warm_on_start {
                    match engine.warm_up() {
                        Ok(ms) => stats.warmup_ms = ms,
                        Err(e) => stats.load_error = Some(e.to_string()),
                    }
                }
                let _ = init_tx.send(stats);

                let vad_cfg = VadTrimConfig {
                    sample_rate: TARGET_SAMPLE_RATE_HZ,
                    pre_pad_ms: speech_cfg.vad_pre_pad_ms,
                    post_pad_ms: speech_cfg.vad_post_pad_ms,
                    onset_frames: speech_cfg.vad_onset_frames,
                    hangover_frames: speech_cfg.vad_hangover_frames,
                    min_speech_ms: audio_cfg.min_speech_ms,
                };

                let mut vad = vad;
                while let Some(job) = rx.blocking_recv() {
                    let res = process_job(&mut vad, &mut engine, &vad_cfg, &job);
                    let _ = job.reply.send(res);
                }
            })
            .expect("failed to spawn custom speech worker");

        let init_stats = init_rx.recv().unwrap_or_default();
        Self {
            tx: Some(tx),
            join: Some(join),
            init_stats,
        }
    }

    pub fn init_stats(&self) -> &WorkerInitStats {
        &self.init_stats
    }

    /// Submits finalized captured audio for background resampling, VAD, and transcription.
    /// Returns immediately with `Cancelled` if `token` is already stale.
    pub async fn process_audio(
        &self,
        samples_interleaved: Vec<f32>,
        format: AudioFormatSpec,
        token: TaskToken,
    ) -> Result<SpeechJobOutcome, SpeechError> {
        if token.is_stale() {
            return Ok(SpeechJobOutcome::Cancelled {
                reason: "cancelled before speech worker submission".to_string(),
            });
        }

        let Some(ref tx) = self.tx else {
            return Err(SpeechError::InferenceFailure(
                "speech worker is shutting down".to_string(),
            ));
        };

        let (reply_tx, reply_rx) = oneshot::channel();
        let job = SpeechJob {
            samples_interleaved,
            format,
            token: token.clone(),
            reply: reply_tx,
        };

        tx.try_send(job).map_err(|e| match e {
            mpsc::error::TrySendError::Full(_) => {
                SpeechError::InferenceFailure("speech worker queue full (bounded at 4)".to_string())
            }
            mpsc::error::TrySendError::Closed(_) => {
                SpeechError::InferenceFailure("speech worker channel closed".to_string())
            }
        })?;

        tokio::select! {
            _ = token.cancelled() => {
                Ok(SpeechJobOutcome::Cancelled {
                    reason: "cancelled while awaiting speech transcription".to_string(),
                })
            }
            res = reply_rx => {
                let outcome = res.map_err(|_| SpeechError::InferenceFailure("speech worker dropped reply".to_string()))??;
                if token.is_stale() {
                    return Ok(SpeechJobOutcome::Cancelled {
                        reason: "discarded stale transcript after cancellation".to_string(),
                    });
                }
                Ok(outcome)
            }
        }
    }
}

impl Drop for SpeechPipelineWorker {
    fn drop(&mut self) {
        self.tx.take();
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
    }
}

fn process_job<V: SpeechVad + ?Sized, E: TranscriptionEngine + ?Sized>(
    vad: &mut V,
    engine: &mut E,
    vad_cfg: &VadTrimConfig,
    job: &SpeechJob,
) -> Result<SpeechJobOutcome, SpeechError> {
    if job.token.is_stale() {
        return Ok(SpeechJobOutcome::Cancelled {
            reason: "stale task token before resampling".to_string(),
        });
    }
    if job.samples_interleaved.is_empty() {
        return Ok(SpeechJobOutcome::NoSpeech {
            reason: "empty recording".to_string(),
            resample_ms: 0.0,
            vad_ms: 0.0,
        });
    }

    let t_resamp = Instant::now();
    let mut resampler = MonoResampler::new(job.format.sample_rate, TARGET_SAMPLE_RATE_HZ)
        .map_err(|e| SpeechError::VadFailure(e.to_string()))?;
    let mono_16k = resampler
        .process_interleaved(&job.samples_interleaved, job.format.channels)
        .map_err(|e| SpeechError::VadFailure(e.to_string()))?;
    let resample_ms = t_resamp.elapsed().as_secs_f64() * 1000.0;

    if job.token.is_stale() {
        return Ok(SpeechJobOutcome::Cancelled {
            reason: "cancelled before VAD".to_string(),
        });
    }

    let vad_out = trim_with_vad(vad, &mono_16k, vad_cfg)?;
    let (trimmed, speech_frames, total_frames, vad_ms) = match vad_out {
        VadTrimResult::TooShort { vad_ms } => {
            return Ok(SpeechJobOutcome::NoSpeech {
                reason: "recording shorter than minimum speech duration".to_string(),
                resample_ms,
                vad_ms,
            });
        }
        VadTrimResult::Silence { vad_ms, .. } => {
            return Ok(SpeechJobOutcome::NoSpeech {
                reason: "only silence/noise detected by VAD".to_string(),
                resample_ms,
                vad_ms,
            });
        }
        VadTrimResult::Speech {
            samples,
            speech_frames,
            total_frames,
            vad_ms,
        } => (samples, speech_frames, total_frames, vad_ms),
    };

    if job.token.is_stale() {
        return Ok(SpeechJobOutcome::Cancelled {
            reason: "cancelled before STT inference".to_string(),
        });
    }

    let trimmed_len = trimmed.len();
    let outcome = engine.transcribe(&trimmed)?;

    if job.token.is_stale() {
        return Ok(SpeechJobOutcome::Cancelled {
            reason: "cancelled after STT inference; transcript discarded".to_string(),
        });
    }

    if outcome.text.trim().is_empty() {
        return Ok(SpeechJobOutcome::NoSpeech {
            reason: "empty transcript from speech engine".to_string(),
            resample_ms,
            vad_ms,
        });
    }

    Ok(SpeechJobOutcome::Transcript {
        outcome,
        resample_ms,
        vad_ms,
        trimmed_samples: trimmed_len,
        speech_frames,
        total_frames,
    })
}
