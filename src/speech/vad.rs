use crate::speech::SpeechError;
use crate::speech::engine::init_ort_runtime;
use crate::speech::model_manager::resolve_ort_dll_path;
use std::path::Path;
use std::time::Instant;
use transcribe_rs::vad::{SileroVad, Vad};

pub const TARGET_SAMPLE_RATE_HZ: u32 = 16_000;
pub const SILERO_FRAME_SAMPLES: usize = 480; // 30 ms @ 16 kHz
pub const TINYASR_SILERO_FRAME_SAMPLES: usize = 512; // 32 ms @ 16 kHz (Silero VAD v5/v6)

/// Abstract Voice Activity Detector interface for local speech segmentation.
pub trait SpeechVad: Send {
    fn frame_size(&self) -> usize;
    fn is_speech(&mut self, frame: &[f32]) -> Result<bool, SpeechError>;
    fn reset(&mut self);
}

/// Pure-Rust Silero VAD v5/v6 voice activity detector powered by `tinyasr::Vad`
/// (zero `onnxruntime.dll` dependency).
pub struct TinyAsrSileroVad {
    inner: tinyasr::Vad,
    state: tinyasr::VadState,
    threshold: f32,
}

impl TinyAsrSileroVad {
    pub fn load(model_path: &Path, threshold: f32) -> Result<Self, SpeechError> {
        if !model_path.is_file() {
            return Err(SpeechError::ModelsMissing(format!(
                "Silero VAD v5/v6 model not found at {} (run `vca models download --model tinyasr-en`)",
                model_path.display()
            )));
        }
        let bytes = std::fs::read(model_path).map_err(|e| {
            SpeechError::ModelInit(format!(
                "failed to read Silero VAD v5/v6 at {}: {e}",
                model_path.display()
            ))
        })?;
        let inner = tinyasr::Vad::from_onnx(&bytes).map_err(|e| {
            SpeechError::ModelInit(format!(
                "TinyASR Silero VAD load failed for {}: {e}",
                model_path.display()
            ))
        })?;
        Ok(Self {
            inner,
            state: tinyasr::VadState::new(),
            threshold: threshold.clamp(0.05, 0.95),
        })
    }
}

impl SpeechVad for TinyAsrSileroVad {
    fn frame_size(&self) -> usize {
        TINYASR_SILERO_FRAME_SAMPLES
    }

    fn is_speech(&mut self, frame: &[f32]) -> Result<bool, SpeechError> {
        if frame.len() != TINYASR_SILERO_FRAME_SAMPLES {
            return Err(SpeechError::VadFailure(format!(
                "expected {} samples for Silero VAD v5/v6, got {}",
                TINYASR_SILERO_FRAME_SAMPLES,
                frame.len()
            )));
        }
        let prob = self.inner.chunk(&mut self.state, frame);
        Ok(prob >= self.threshold)
    }

    fn reset(&mut self) {
        self.state = tinyasr::VadState::new();
    }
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
/// configurable `pre_pad_ms` / `post_pad_ms`, evaluates any trailing partial frame cleanly,
/// and enforces `min_speech_ms` on both the input and trimmed output.
pub fn trim_with_vad<V: SpeechVad + ?Sized>(
    vad: &mut V,
    samples_16k: &[f32],
    cfg: &VadTrimConfig,
) -> Result<VadTrimResult, SpeechError> {
    let t0 = Instant::now();
    let frame_size = vad.frame_size();
    if frame_size == 0 {
        return Err(SpeechError::VadFailure(
            "VAD frame_size must be non-zero".to_string(),
        ));
    }

    let min_samples = ((u64::from(cfg.sample_rate) * u64::from(cfg.min_speech_ms)) / 1000) as usize;
    if samples_16k.len() < min_samples.max(frame_size) {
        return Ok(VadTrimResult::TooShort {
            vad_ms: t0.elapsed().as_secs_f64() * 1000.0,
        });
    }

    vad.reset();
    let onset_required = cfg.onset_frames.max(1);
    let mut consecutive_speech = 0usize;
    let mut active_hangover = 0usize;
    let mut speech_frames = 0usize;
    let mut first_active_frame: Option<usize> = None;
    let mut last_active_frame: Option<usize> = None;

    let mut update_frame = |idx: usize, frame: &[f32]| -> Result<(), SpeechError> {
        if vad.is_speech(frame)? {
            speech_frames += 1;
            consecutive_speech += 1;
            if consecutive_speech >= onset_required {
                active_hangover = cfg.hangover_frames;
                let onset_start = idx + 1 - onset_required;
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
        Ok(())
    };

    let mut chunks = samples_16k.chunks_exact(frame_size);
    let mut total_frames = 0usize;
    for frame in &mut chunks {
        update_frame(total_frames, frame)?;
        total_frames += 1;
    }

    let remainder = chunks.remainder();
    if !remainder.is_empty() {
        let mut padded_tail = vec![0.0_f32; frame_size];
        padded_tail[..remainder.len()].copy_from_slice(remainder);
        update_frame(total_frames, &padded_tail)?;
        total_frames += 1;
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
    let end_sample = ((last_f + 1) * frame_size)
        .saturating_add(post_samples)
        .min(samples_16k.len());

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

#[cfg(test)]
mod tests {
    use super::*;

    fn tone_samples(len: usize, amp: f32) -> Vec<f32> {
        (0..len).map(|i| amp * ((i as f32) * 0.25).sin()).collect()
    }

    #[test]
    fn trim_with_vad_trims_trailing_silence_and_preserves_post_pad() {
        let mut vad = EnergyVad::new(SILERO_FRAME_SAMPLES, 0.05);
        let cfg = VadTrimConfig {
            sample_rate: TARGET_SAMPLE_RATE_HZ,
            pre_pad_ms: 60,  // 2 frames (960 samples)
            post_pad_ms: 90, // 3 frames (1440 samples)
            onset_frames: 2,
            hangover_frames: 1,
            min_speech_ms: 120,
        };

        // 10 silent frames + 6 speech frames + 20 silent frames + 200 trailing silent samples
        let mut clip = vec![0.0_f32; 10 * SILERO_FRAME_SAMPLES];
        clip.extend(tone_samples(6 * SILERO_FRAME_SAMPLES, 0.3));
        clip.extend(vec![0.0_f32; 20 * SILERO_FRAME_SAMPLES + 200]);

        match trim_with_vad(&mut vad, &clip, &cfg).unwrap() {
            VadTrimResult::Speech {
                samples,
                speech_frames,
                total_frames,
                ..
            } => {
                assert_eq!(speech_frames, 6);
                assert_eq!(total_frames, 37);
                // Active range: frames 10..16, plus 1 hangover frame (frame 16) -> 7 frames.
                // Pre-pad: 2 frames (960), Post-pad: 3 frames (1440) -> 12 frames = 5760 samples.
                assert_eq!(samples.len(), 12 * SILERO_FRAME_SAMPLES);
            }
            other => panic!("expected Speech, got {other:?}"),
        }
    }

    #[test]
    fn trim_with_vad_handles_trailing_partial_speech_and_respects_min_speech_ms() {
        let mut vad = EnergyVad::new(SILERO_FRAME_SAMPLES, 0.05);
        let cfg = VadTrimConfig {
            sample_rate: TARGET_SAMPLE_RATE_HZ,
            pre_pad_ms: 0,
            post_pad_ms: 0,
            onset_frames: 2,
            hangover_frames: 0,
            min_speech_ms: 120, // 1920 samples = 4 frames
        };

        // 4 silent frames + 1 full speech frame + 300 trailing speech samples -> 780 samples (< 1920)
        // Must detect the trailing partial frame yet reject via min_speech_ms -> TooShort.
        let mut short_tail_speech = vec![0.0_f32; 4 * SILERO_FRAME_SAMPLES];
        short_tail_speech.extend(tone_samples(SILERO_FRAME_SAMPLES + 300, 0.35));
        assert!(matches!(
            trim_with_vad(&mut vad, &short_tail_speech, &cfg).unwrap(),
            VadTrimResult::TooShort { .. }
        ));

        // 4 silent frames + 4 full speech frames + 300 trailing speech samples -> 2220 samples (>= 1920)
        // Must include the trailing 300 speech samples cleanly without truncation.
        let mut long_tail_speech = vec![0.0_f32; 4 * SILERO_FRAME_SAMPLES];
        long_tail_speech.extend(tone_samples(4 * SILERO_FRAME_SAMPLES + 300, 0.35));
        match trim_with_vad(&mut vad, &long_tail_speech, &cfg).unwrap() {
            VadTrimResult::Speech {
                samples,
                speech_frames,
                total_frames,
                ..
            } => {
                assert_eq!(speech_frames, 5);
                assert_eq!(total_frames, 9);
                assert_eq!(samples.len(), 4 * SILERO_FRAME_SAMPLES + 300);
            }
            other => panic!("expected Speech, got {other:?}"),
        }
    }
}
