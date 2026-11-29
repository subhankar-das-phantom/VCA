use crate::audio::AudioError;
use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Fft, FixedSync, Resampler};

/// Audio stream sample rate and channel count metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioFormatSpec {
    pub sample_rate: u32,
    pub channels: u16,
}

/// Converts interleaved multi-channel `f32` samples into mono `f32` by averaging channels.
pub fn downmix_to_mono_f32(interleaved: &[f32], channels: u16) -> Vec<f32> {
    match channels {
        0 => Vec::new(),
        1 => interleaved.to_vec(),
        ch => {
            let ch_usize = ch as usize;
            let frames = interleaved.len() / ch_usize;
            let inv = 1.0 / (ch as f32);
            let mut mono = Vec::with_capacity(frames);
            for frame in interleaved.chunks_exact(ch_usize) {
                let sum: f32 = frame.iter().copied().sum();
                mono.push(sum * inv);
            }
            mono
        }
    }
}

/// Converts signed 16-bit PCM samples to normalized `[-1.0, 1.0]` `f32`.
pub fn i16_slice_to_f32(samples: &[i16], out: &mut Vec<f32>) {
    out.clear();
    out.reserve(samples.len());
    const SCALE: f32 = 1.0 / 32768.0;
    for &s in samples {
        out.push(f32::from(s) * SCALE);
    }
}

/// Converts signed 32-bit PCM samples to normalized `[-1.0, 1.0]` `f32`.
pub fn i32_slice_to_f32(samples: &[i32], out: &mut Vec<f32>) {
    out.clear();
    out.reserve(samples.len());
    const SCALE: f32 = 1.0 / 2_147_483_648.0;
    for &s in samples {
        out.push((s as f64 * f64::from(SCALE)) as f32);
    }
}

/// Converts unsigned 16-bit PCM samples to normalized `[-1.0, 1.0]` `f32`.
pub fn u16_slice_to_f32(samples: &[u16], out: &mut Vec<f32>) {
    out.clear();
    out.reserve(samples.len());
    for &s in samples {
        out.push((f32::from(s) - 32768.0) / 32768.0);
    }
}

/// Pure-Rust FFT resampler converting arbitrary device sample rates (e.g. 48 kHz / 44.1 kHz)
/// and channel counts to 16 kHz mono `f32` expected by Silero VAD and Moonshine ONNX.
pub struct MonoResampler {
    source_rate: u32,
    target_rate: u32,
    resampler: Option<Fft<f32>>,
}

impl MonoResampler {
    pub fn new(source_rate: u32, target_rate: u32) -> Result<Self, AudioError> {
        if source_rate == 0 || target_rate == 0 {
            return Err(AudioError::UnsupportedFormat(format!(
                "invalid sample rate {source_rate} -> {target_rate}"
            )));
        }
        let resampler = if source_rate == target_rate {
            None
        } else {
            let fft = Fft::<f32>::new(
                source_rate as usize,
                target_rate as usize,
                1024,
                1,
                FixedSync::Both,
            )
            .map_err(|e| AudioError::Resample(e.to_string()))?;
            Some(fft)
        };

        Ok(Self {
            source_rate,
            target_rate,
            resampler,
        })
    }

    pub fn source_rate(&self) -> u32 {
        self.source_rate
    }

    pub fn target_rate(&self) -> u32 {
        self.target_rate
    }

    /// Downmixes interleaved audio and resamples the complete utterance to `target_rate` mono.
    pub fn process_interleaved(
        &mut self,
        interleaved: &[f32],
        channels: u16,
    ) -> Result<Vec<f32>, AudioError> {
        if interleaved.is_empty() || channels == 0 {
            return Ok(Vec::new());
        }
        let mono = downmix_to_mono_f32(interleaved, channels);
        if mono.is_empty() {
            return Ok(Vec::new());
        }

        let Some(ref mut fft) = self.resampler else {
            return Ok(mono);
        };

        let frames = mono.len();
        let adapter = InterleavedSlice::new(&mono, 1, frames)
            .map_err(|e| AudioError::Resample(format!("adapter error: {e}")))?;
        let out = fft
            .process_all(&adapter, frames, None)
            .map_err(|e| AudioError::Resample(format!("FFT resample failed: {e}")))?;
        Ok(out.take_data())
    }
}
