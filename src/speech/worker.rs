use crate::audio::resampler::{AudioFormatSpec, MonoResampler, normalize_speech_f32};
use crate::config::{AudioConfig, SpeechConfig};
use crate::execution::cancellation::TaskToken;
use crate::speech::SpeechError;
use crate::speech::engine::{
    MoonshineOnnxEngine, ParakeetOnnxEngine, TinyAsrEngine, TranscriptionEngine,
    TranscriptionOutcome,
};
use crate::speech::model_manager::verify_model_files;
use crate::speech::vad::{
    SileroVadBackend, SpeechVad, TARGET_SAMPLE_RATE_HZ, TinyAsrSileroVad, VadTrimConfig,
    VadTrimResult, trim_with_vad,
};
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Instant;
use tokio::sync::{mpsc, oneshot};

/// Bounded request capacity preventing unbounded queued audio jobs on rapid PTT presses.
const MAX_QUEUED_SPEECH_JOBS: usize = 4;
/// Upper bound on cached `(sample_rate, channels)` resamplers inside the speech worker thread.
const MAX_CACHED_RESAMPLERS: usize = 16;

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

enum SpeechJob {
    Process {
        samples_interleaved: Vec<f32>,
        format: AudioFormatSpec,
        token: TaskToken,
        reply: oneshot::Sender<Result<SpeechJobOutcome, SpeechError>>,
    },
    Unload {
        reply: oneshot::Sender<()>,
    },
    SwitchConfig {
        speech_cfg: SpeechConfig,
        warm_now: bool,
        reply: oneshot::Sender<Result<(), SpeechError>>,
    },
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
    loaded_flag: Arc<AtomicBool>,
}

impl SpeechPipelineWorker {
    /// Spawns the dedicated speech worker using local ONNX models (when present on disk).
    /// Never downloads models silently on startup.
    pub fn spawn_default(audio_cfg: AudioConfig, mut speech_cfg: SpeechConfig) -> Self {
        let (init_tx, init_rx) = std::sync::mpsc::channel::<WorkerInitStats>();
        let (tx, mut rx) = mpsc::channel::<SpeechJob>(MAX_QUEUED_SPEECH_JOBS);
        let loaded_flag = Arc::new(AtomicBool::new(false));
        let loaded_bg = Arc::clone(&loaded_flag);

        let join = std::thread::Builder::new()
            .name("vca-speech-worker".to_string())
            .spawn(move || {
                let mut stats = WorkerInitStats::default();
                let mut state: Option<LoadedSpeechBackends> = None;

                if speech_cfg.enabled && speech_cfg.preload_on_startup {
                    match load_and_warm_models(&speech_cfg) {
                        Ok(loaded) => {
                            stats.model_load_ms = loaded.model_load_ms;
                            stats.warmup_ms = loaded.warmup_ms;
                            stats.models_loaded = true;
                            loaded_bg.store(true, Ordering::Release);
                            state = Some(loaded.backends);
                        }
                        Err(e) => {
                            stats.load_error = Some(e.to_string());
                        }
                    }
                }

                let _ = init_tx.send(stats);

                let mut vad_cfg = build_vad_trim_config(&audio_cfg, &speech_cfg);
                let mut resamplers: HashMap<(u32, u16), MonoResampler> = HashMap::new();

                while let Some(job) = rx.blocking_recv() {
                    match job {
                        SpeechJob::Unload { reply } => {
                            state = None;
                            loaded_bg.store(false, Ordering::Release);
                            let _ = reply.send(());
                        }
                        SpeechJob::SwitchConfig {
                            speech_cfg: next_cfg,
                            warm_now,
                            reply,
                        } => {
                            state = None;
                            loaded_bg.store(false, Ordering::Release);
                            speech_cfg = next_cfg;
                            vad_cfg = build_vad_trim_config(&audio_cfg, &speech_cfg);
                            let res = if warm_now && speech_cfg.enabled {
                                match load_and_warm_models(&speech_cfg) {
                                    Ok(loaded) => {
                                        state = Some(loaded.backends);
                                        loaded_bg.store(true, Ordering::Release);
                                        Ok(())
                                    }
                                    Err(e) => Err(e),
                                }
                            } else {
                                Ok(())
                            };
                            let _ = reply.send(res);
                        }
                        SpeechJob::Process {
                            samples_interleaved,
                            format,
                            token,
                            reply,
                        } => {
                            if token.is_stale() {
                                let _ = reply.send(Ok(SpeechJobOutcome::Cancelled {
                                    reason: "stale task token before speech processing".to_string(),
                                }));
                                continue;
                            }

                            if state.is_none() {
                                if !speech_cfg.enabled {
                                    let _ = reply.send(Err(SpeechError::ModelInit(
                                        "speech pipeline is disabled (`speech.enabled = false`)"
                                            .to_string(),
                                    )));
                                    continue;
                                }
                                match load_and_warm_models(&speech_cfg) {
                                    Ok(loaded) => {
                                        tracing::info!(
                                            model_load_ms = loaded.model_load_ms,
                                            warmup_ms = loaded.warmup_ms,
                                            "lazy-loaded and warmed speech models"
                                        );
                                        state = Some(loaded.backends);
                                        loaded_bg.store(true, Ordering::Release);
                                    }
                                    Err(e) => {
                                        let _ = reply.send(Err(e));
                                        continue;
                                    }
                                }
                            }

                            let res = match state.as_mut() {
                                Some((vad, engine)) => process_audio_job(
                                    vad.as_mut(),
                                    engine.as_mut(),
                                    &vad_cfg,
                                    &mut resamplers,
                                    &samples_interleaved,
                                    format,
                                    &token,
                                ),
                                None => Err(SpeechError::ModelsMissing(
                                    "speech models are not loaded (run `vca models download`)"
                                        .to_string(),
                                )),
                            };
                            let _ = reply.send(res);
                        }
                    }
                }
            })
            .expect("failed to spawn vca-speech-worker");

        let init_stats = init_rx.recv().unwrap_or_default();

        Self {
            tx: Some(tx),
            join: Some(join),
            init_stats,
            loaded_flag,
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
        let loaded_flag = Arc::new(AtomicBool::new(true));
        let loaded_bg = Arc::clone(&loaded_flag);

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

                let vad_cfg = build_vad_trim_config(&audio_cfg, &speech_cfg);
                let mut resamplers: HashMap<(u32, u16), MonoResampler> = HashMap::new();

                let mut vad = vad;
                while let Some(job) = rx.blocking_recv() {
                    match job {
                        SpeechJob::Unload { reply } => {
                            loaded_bg.store(false, Ordering::Release);
                            let _ = reply.send(());
                        }
                        SpeechJob::SwitchConfig { reply, .. } => {
                            loaded_bg.store(true, Ordering::Release);
                            let _ = reply.send(Ok(()));
                        }
                        SpeechJob::Process {
                            samples_interleaved,
                            format,
                            token,
                            reply,
                        } => {
                            loaded_bg.store(true, Ordering::Release);
                            let res = process_audio_job(
                                &mut vad,
                                &mut engine,
                                &vad_cfg,
                                &mut resamplers,
                                &samples_interleaved,
                                format,
                                &token,
                            );
                            let _ = reply.send(res);
                        }
                    }
                }
            })
            .expect("failed to spawn custom speech worker");

        let init_stats = init_rx.recv().unwrap_or_default();
        Self {
            tx: Some(tx),
            join: Some(join),
            init_stats,
            loaded_flag,
        }
    }

    pub fn init_stats(&self) -> &WorkerInitStats {
        &self.init_stats
    }

    pub fn is_loaded(&self) -> bool {
        self.loaded_flag.load(Ordering::Acquire)
    }

    /// Releases loaded Silero VAD & Moonshine ONNX sessions from memory (lazy-reloads on next PTT).
    pub async fn unload_models(&self) {
        if let Some(ref tx) = self.tx {
            let (reply_tx, reply_rx) = oneshot::channel();
            if tx.send(SpeechJob::Unload { reply: reply_tx }).await.is_ok() {
                let _ = reply_rx.await;
            }
        }
    }

    /// Switches speech model configuration and optionally reloads/warms immediately.
    pub async fn switch_config(
        &self,
        speech_cfg: SpeechConfig,
        warm_now: bool,
    ) -> Result<(), SpeechError> {
        let Some(ref tx) = self.tx else {
            return Err(SpeechError::InferenceFailure(
                "speech worker is shutting down".to_string(),
            ));
        };
        let (reply_tx, reply_rx) = oneshot::channel();
        tx.send(SpeechJob::SwitchConfig {
            speech_cfg,
            warm_now,
            reply: reply_tx,
        })
        .await
        .map_err(|_| SpeechError::InferenceFailure("speech worker channel closed".to_string()))?;
        reply_rx
            .await
            .map_err(|_| SpeechError::InferenceFailure("speech worker dropped reply".to_string()))?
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
        let job = SpeechJob::Process {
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

type LoadedSpeechBackends = (Box<dyn SpeechVad>, Box<dyn TranscriptionEngine>);

struct ModelLoadResult {
    backends: LoadedSpeechBackends,
    model_load_ms: f64,
    warmup_ms: f64,
}

fn build_vad_trim_config(audio_cfg: &AudioConfig, speech_cfg: &SpeechConfig) -> VadTrimConfig {
    VadTrimConfig {
        sample_rate: TARGET_SAMPLE_RATE_HZ,
        pre_pad_ms: speech_cfg.vad_pre_pad_ms,
        post_pad_ms: speech_cfg.vad_post_pad_ms,
        onset_frames: speech_cfg.vad_onset_frames,
        hangover_frames: speech_cfg.vad_hangover_frames,
        min_speech_ms: audio_cfg.min_speech_ms,
    }
}

fn load_and_warm_models(speech_cfg: &SpeechConfig) -> Result<ModelLoadResult, SpeechError> {
    let verification = verify_model_files(speech_cfg)?;
    let paths = &verification.status.paths;
    let t_load = Instant::now();
    let (vad, mut engine): (Box<dyn SpeechVad>, Box<dyn TranscriptionEngine>) =
        if speech_cfg.is_tinyasr() {
            let vad = TinyAsrSileroVad::load(&paths.vad_path, speech_cfg.vad_threshold)?;
            let engine = TinyAsrEngine::load(&paths.moonshine_dir, &paths.vad_path, speech_cfg)?;
            (Box::new(vad), Box::new(engine))
        } else {
            let vad = SileroVadBackend::load_with_threads(
                &paths.vad_path,
                speech_cfg.vad_threshold,
                speech_cfg.ort_intra_threads,
            )?;
            let engine: Box<dyn TranscriptionEngine> = if speech_cfg.is_parakeet() {
                Box::new(ParakeetOnnxEngine::load(&paths.moonshine_dir, speech_cfg)?)
            } else {
                Box::new(MoonshineOnnxEngine::load(&paths.moonshine_dir, speech_cfg)?)
            };
            (Box::new(vad), engine)
        };
    let model_load_ms = t_load.elapsed().as_secs_f64() * 1000.0;
    let warmup_ms = engine.warm_up()?;
    Ok(ModelLoadResult {
        backends: (vad, engine),
        model_load_ms,
        warmup_ms,
    })
}

fn resample_cached(
    resamplers: &mut HashMap<(u32, u16), MonoResampler>,
    format: AudioFormatSpec,
    samples_interleaved: &[f32],
) -> Result<Vec<f32>, SpeechError> {
    let key = (format.sample_rate, format.channels);
    if resamplers.len() >= MAX_CACHED_RESAMPLERS && !resamplers.contains_key(&key) {
        resamplers.clear();
    }
    let resampler = match resamplers.entry(key) {
        Entry::Occupied(entry) => entry.into_mut(),
        Entry::Vacant(entry) => {
            let created = MonoResampler::new(format.sample_rate, TARGET_SAMPLE_RATE_HZ)
                .map_err(|e| SpeechError::VadFailure(e.to_string()))?;
            entry.insert(created)
        }
    };
    resampler
        .process_interleaved(samples_interleaved, format.channels)
        .map_err(|e| SpeechError::VadFailure(e.to_string()))
}

fn process_audio_job<V: SpeechVad + ?Sized, E: TranscriptionEngine + ?Sized>(
    vad: &mut V,
    engine: &mut E,
    vad_cfg: &VadTrimConfig,
    resamplers: &mut HashMap<(u32, u16), MonoResampler>,
    samples_interleaved: &[f32],
    format: AudioFormatSpec,
    token: &TaskToken,
) -> Result<SpeechJobOutcome, SpeechError> {
    if token.is_stale() {
        return Ok(SpeechJobOutcome::Cancelled {
            reason: "stale task token before resampling".to_string(),
        });
    }
    if samples_interleaved.is_empty() {
        return Ok(SpeechJobOutcome::NoSpeech {
            reason: "empty recording".to_string(),
            resample_ms: 0.0,
            vad_ms: 0.0,
        });
    }

    let t_resamp = Instant::now();
    let mut mono_16k = resample_cached(resamplers, format, samples_interleaved)?;
    normalize_speech_f32(&mut mono_16k);
    let resample_ms = t_resamp.elapsed().as_secs_f64() * 1000.0;

    if token.is_stale() {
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

    if token.is_stale() {
        return Ok(SpeechJobOutcome::Cancelled {
            reason: "cancelled before STT inference".to_string(),
        });
    }

    let trimmed_len = trimmed.len();
    let outcome = engine.transcribe(&trimmed)?;

    if token.is_stale() {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::cancellation::CancellationController;
    use crate::speech::model_manager::inspect_models;

    #[tokio::test]
    async fn worker_lazy_load_returns_explicit_errors_when_models_missing_or_corrupt() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = SpeechConfig {
            enabled: true,
            preload_on_startup: false,
            models_dir: tmp.path().to_path_buf(),
            ..Default::default()
        };

        let worker = SpeechPipelineWorker::spawn_default(AudioConfig::default(), cfg.clone());
        assert!(!worker.init_stats().models_loaded);
        assert!(worker.init_stats().load_error.is_none());

        let cancel = CancellationController::default();
        let tok1 = cancel.begin_task(None);
        let err_missing = worker
            .process_audio(
                vec![0.1; 16_000],
                AudioFormatSpec {
                    sample_rate: 16_000,
                    channels: 1,
                },
                tok1,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err_missing, SpeechError::ModelsMissing(_)),
            "expected ModelsMissing on lazy load with empty dir, got {err_missing:?}"
        );

        // Populate files with corrupt tokenizer.json -> lazy load must return ModelInit
        let status = inspect_models(&cfg);
        std::fs::create_dir_all(&status.paths.moonshine_dir).unwrap();
        std::fs::write(&status.paths.ort_dll_path, b"MZ-dummy").unwrap();
        std::fs::write(&status.paths.vad_path, [0x08, 0x08, 0x12, 0x02, 0x08, 0x01]).unwrap();
        std::fs::write(
            &status.paths.encoder_path,
            [0x08, 0x07, 0x12, 0x02, 0x08, 0x01],
        )
        .unwrap();
        std::fs::write(
            &status.paths.decoder_path,
            [0x08, 0x09, 0x12, 0x02, 0x08, 0x01],
        )
        .unwrap();
        std::fs::write(&status.paths.tokenizer_path, b"{broken").unwrap();

        let tok2 = cancel.begin_task(None);
        let err_corrupt = worker
            .process_audio(
                vec![0.1; 16_000],
                AudioFormatSpec {
                    sample_rate: 16_000,
                    channels: 1,
                },
                tok2,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err_corrupt, SpeechError::ModelInit(_)),
            "expected ModelInit on lazy load with corrupt tokenizer, got {err_corrupt:?}"
        );
    }

    #[tokio::test]
    async fn worker_disabled_speech_returns_explicit_error() {
        let cfg = SpeechConfig {
            enabled: false,
            preload_on_startup: false,
            ..Default::default()
        };
        let worker = SpeechPipelineWorker::spawn_default(AudioConfig::default(), cfg);
        let cancel = CancellationController::default();
        let tok = cancel.begin_task(None);
        let err = worker
            .process_audio(
                vec![0.1; 16_000],
                AudioFormatSpec {
                    sample_rate: 16_000,
                    channels: 1,
                },
                tok,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, SpeechError::ModelInit(_)));
    }

    #[test]
    fn resampler_cache_reuses_same_format_and_separates_distinct_formats() {
        let mut cache = HashMap::new();
        let stereo_48k: Vec<f32> = (0..48_000 * 2)
            .map(|i| ((i / 2) as f32 * 0.05).sin() * 0.2)
            .collect();

        let first = resample_cached(
            &mut cache,
            AudioFormatSpec {
                sample_rate: 48_000,
                channels: 2,
            },
            &stereo_48k,
        )
        .unwrap();
        let second = resample_cached(
            &mut cache,
            AudioFormatSpec {
                sample_rate: 48_000,
                channels: 2,
            },
            &stereo_48k,
        )
        .unwrap();
        assert_eq!(cache.len(), 1);
        assert_eq!(first, second);

        let mono_44k: Vec<f32> = (0..44_100).map(|i| (i as f32 * 0.05).sin() * 0.2).collect();
        let _ = resample_cached(
            &mut cache,
            AudioFormatSpec {
                sample_rate: 44_100,
                channels: 1,
            },
            &mono_44k,
        )
        .unwrap();
        assert_eq!(cache.len(), 2);
    }
}
