use crate::speech::SpeechError;
use crate::speech::engine::init_ort_runtime;
use crate::speech::model_manager::resolve_ort_dll_path;
use std::path::Path;
use std::time::Instant;
use transcribe_rs::vad::{SileroVad, Vad};

pub const TARGET_SAMPLE_RATE_HZ: u32 = 16_000;
pub const SILERO_FRAME_SAMPLES: usize = 480; // 30 ms @ 16 kHz

/// Abstract Voice Activity Detector interface for local speech segmentation.
pub trait SpeechVad: Send {
    fn frame_size(&self) -> usize;
    fn is_speech(&mut self, frame: &[f32]) -> Result<bool, SpeechError>;
    fn reset(&mut self);
}

/// Silero VAD v4 neural ONNX voice activity detector (`MIT`).
pub struct SileroVadBackend {
    inner: SileroVad,
}

impl SileroVadBackend {
    pub fn load(model_path: &Path, threshold: f32) -> Result<Self, SpeechError> {
        Self::load_with_threads(model_path, threshold, 4)
    }

    pub fn load_with_threads(
        model_path: &Path,
        threshold: f32,
        ort_intra_threads: usize,
    ) -> Result<Self, SpeechError> {
        if !model_path.is_file() {
            return Err(SpeechError::ModelsMissing(format!(
                "Silero VAD v4 model not found at {}",
                model_path.display()
            )));
        }
        let models_dir = model_path.parent().unwrap_or_else(|| Path::new("models"));
        let ort_dll = resolve_ort_dll_path(models_dir).ok_or_else(|| {
            SpeechError::ModelsMissing(format!(
                "onnxruntime.dll not found in '{}' or executable dir (run `vca models download`)",
                models_dir.display()
            ))
        })?;
        init_ort_runtime(&ort_dll, ort_intra_threads)?;

        let inner = SileroVad::new(model_path, threshold)
            .map_err(|e| SpeechError::ModelInit(format!("SileroVad load failed: {e}")))?;
        Ok(Self { inner })
    }
}

impl SpeechVad for SileroVadBackend {
    fn frame_size(&self) -> usize {
        self.inner.frame_size()
    }

    fn is_speech(&mut self, frame: &[f32]) -> Result<bool, SpeechError> {
        self.inner
            .is_speech(frame)
            .map_err(|e| SpeechError::VadFailure(e.to_string()))
    }

    fn reset(&mut self) {
        self.inner.reset();
    }
}

/// Deterministic RMS-energy VAD used for model-free unit tests.
#[derive(Debug, Clone)]
pub struct EnergyVad {
    frame_samples: usize,
    rms_threshold: f32,
}

impl EnergyVad {
    pub fn new(frame_samples: usize, rms_threshold: f32) -> Self {
        Self {
            frame_samples: frame_samples.max(160),
            rms_threshold,
        }
    }
}

impl SpeechVad for EnergyVad {
    fn frame_size(&self) -> usize {
        self.frame_samples
    }

    fn is_speech(&mut self, frame: &[f32]) -> Result<bool, SpeechError> {
        if frame.len() != self.frame_samples {
            return Err(SpeechError::VadFailure(format!(
                "expected {} samples, got {}",
                self.frame_samples,
                frame.len()
            )));
        }
        let energy: f32 = frame.iter().map(|s| s * s).sum::<f32>() / (frame.len() as f32);
        Ok(energy.sqrt() >= self.rms_threshold)
    }

    fn reset(&mut self) {}
}

#[derive(Debug, Clone)]
pub struct VadTrimConfig {
    pub sample_rate: u32,
    pub pre_pad_ms: u32,
    pub post_pad_ms: u32,
    pub onset_frames: usize,
    pub hangover_frames: usize,
    pub min_speech_ms: u32,
}

impl Default for VadTrimConfig {
    fn default() -> Self {
        Self {
            sample_rate: TARGET_SAMPLE_RATE_HZ,
            pre_pad_ms: 300,
            post_pad_ms: 300,
            onset_frames: 2,
            hangover_frames: 10,
            min_speech_ms: 120,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum VadTrimResult {
    /// Recording had zero samples or shorter than `min_speech_ms`.
    TooShort { vad_ms: f64 },
    /// VAD detected only background silence/noise.
    Silence { total_frames: usize, vad_ms: f64 },
    /// Trimmed audio spanning first speech onset (with pre-pad) to last speech tail (with post-pad).
    Speech {
        samples: Vec<f32>,
        speech_frames: usize,
        total_frames: usize,
        vad_ms: f64,
    },
}

/// Evaluates `samples_16k` with `vad`, trims leading/trailing silence while preserving
/// configurable `pre_pad_ms` / `post_pad_ms`, and handles short/silent clips cleanly.
pub fn trim_with_vad<V: SpeechVad + ?Sized>(
    vad: &mut V,
    samples_16k: &[f32],
    cfg: &VadTrimConfig,
) -> Result<VadTrimResult, SpeechError> {
    let t0 = Instant::now();
    let min_samples = ((u64::from(cfg.sample_rate) * u64::from(cfg.min_speech_ms)) / 1000) as usize;
    if samples_16k.len() < min_samples.max(vad.frame_size()) {
        return Ok(VadTrimResult::TooShort {
            vad_ms: t0.elapsed().as_secs_f64() * 1000.0,
        });
    }

    vad.reset();
    let frame_size = vad.frame_size();
    let total_frames = samples_16k.len() / frame_size;
    if total_frames == 0 {
        return Ok(VadTrimResult::TooShort {
            vad_ms: t0.elapsed().as_secs_f64() * 1000.0,
        });
    }

    let mut frame_flags = Vec::with_capacity(total_frames);
    let mut consecutive_speech = 0usize;
    let mut active_hangover = 0usize;
    let mut speech_frames = 0usize;
    let mut first_active_frame: Option<usize> = None;
    let mut last_active_frame: Option<usize> = None;

    for (idx, frame) in samples_16k.chunks_exact(frame_size).enumerate() {
        let raw_speech = vad.is_speech(frame)?;
        if raw_speech {
            speech_frames += 1;
            consecutive_speech += 1;
            if consecutive_speech >= cfg.onset_frames.max(1) {
                active_hangover = cfg.hangover_frames;
                let onset_start = idx + 1 - cfg.onset_frames.max(1);
                if first_active_frame.is_none() {
                    first_active_frame = Some(onset_start);
                }
                last_active_frame = Some(idx);
            }
        } else {
            consecutive_speech = 0;
            if active_hangover > 0 {
                active_hangover -= 1;
                last_active_frame = Some(idx);
            }
        }
        frame_flags.push(raw_speech);
    }

    let vad_ms = t0.elapsed().as_secs_f64() * 1000.0;

    let (Some(first_f), Some(last_f)) = (first_active_frame, last_active_frame) else {
        return Ok(VadTrimResult::Silence {
            total_frames,
            vad_ms,
        });
    };

    let pre_samples = ((u64::from(cfg.sample_rate) * u64::from(cfg.pre_pad_ms)) / 1000) as usize;
    let post_samples = ((u64::from(cfg.sample_rate) * u64::from(cfg.post_pad_ms)) / 1000) as usize;

    let start_sample = (first_f * frame_size).saturating_sub(pre_samples);
    let end_sample = (((last_f + 1) * frame_size) + post_samples).min(samples_16k.len());

    let trimmed = samples_16k[start_sample..end_sample].to_vec();
    if trimmed.len() < min_samples {
        return Ok(VadTrimResult::TooShort { vad_ms });
    }

    Ok(VadTrimResult::Speech {
        samples: trimmed,
        speech_frames,
        total_frames,
        vad_ms,
    })
}
