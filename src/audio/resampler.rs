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

/// Removes DC offset via mean subtraction, conservatively boosts quiet speech toward a `0.70`
/// peak (when post-DC peak is in `[0.005, 0.35]`, capped at `6.0x` gain so near-silence noise
/// floors `< 0.005` are not amplified), and clamps all samples strictly to `[-1.0, 1.0]`.
pub fn normalize_speech_f32(samples: &mut [f32]) {
    if samples.is_empty() {
        return;
    }

    let mut sum = 0.0_f64;
    let mut finite_count = 0usize;
    for s in samples.iter_mut() {
        if s.is_finite() {
            sum += f64::from(*s);
            finite_count += 1;
        } else {
            *s = 0.0;
        }
    }
    if finite_count == 0 {
        return;
    }

    let mean = (sum / (finite_count as f64)) as f32;
    let mut peak = 0.0_f32;
    for s in samples.iter_mut() {
        *s -= mean;
        let abs = s.abs();
        if abs > peak {
            peak = abs;
        }
    }

    const NOISE_FLOOR_PEAK: f32 = 0.005;
    const QUIET_PEAK_UPPER: f32 = 0.35;
    const TARGET_PEAK: f32 = 0.70;
    const MAX_GAIN: f32 = 6.0;

    let gain = if (NOISE_FLOOR_PEAK..=QUIET_PEAK_UPPER).contains(&peak) {
        (TARGET_PEAK / peak).min(MAX_GAIN)
    } else {
        1.0
    };

    for s in samples.iter_mut() {
        *s = (*s * gain).clamp(-1.0, 1.0);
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
    ///
    /// `MonoResampler` is safe to reuse across multiple independent utterances: `rubato::Fft`
    /// calls `Resampler::reset()` at the start of every `process_all` invocation, clearing
    /// internal overlap and scratch buffers so prior audio cannot bleed into subsequent calls.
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

#[cfg(test)]
mod tests {
    use super::*;

    fn sine_wave(len: usize, freq_hz: f32, sample_rate: u32, amp: f32, dc_offset: f32) -> Vec<f32> {
        let two_pi = std::f32::consts::TAU;
        (0..len)
            .map(|i| dc_offset + amp * (two_pi * freq_hz * (i as f32) / (sample_rate as f32)).sin())
            .collect()
    }

    #[test]
    fn normalize_speech_removes_dc_offset() {
        let mut samples = sine_wave(1600, 440.0, 16_000, 0.45, 0.35);
        normalize_speech_f32(&mut samples);

        let mean = samples.iter().copied().map(f64::from).sum::<f64>() / (samples.len() as f64);
        assert!(mean.abs() < 1e-4, "expected near-zero DC mean, got {mean}");
        let peak = samples.iter().fold(0.0_f32, |acc, &s| acc.max(s.abs()));
        assert!(
            (peak - 0.45).abs() < 0.01,
            "expected preserved 0.45 peak, got {peak}"
        );

        // Pure DC signal collapses to silence.
        let mut dc_only = vec![0.4_f32; 512];
        normalize_speech_f32(&mut dc_only);
        assert!(dc_only.iter().all(|&s| s.abs() < 1e-6));
    }

    #[test]
    fn normalize_speech_boosts_quiet_speech_conservatively_with_gain_cap() {
        // Peak 0.14 -> 0.70 / 0.14 = 5.0x gain -> 0.70 peak.
        let mut quiet = sine_wave(1600, 300.0, 16_000, 0.14, 0.0);
        normalize_speech_f32(&mut quiet);
        let peak = quiet.iter().fold(0.0_f32, |acc, &s| acc.max(s.abs()));
        assert!(
            (peak - 0.70).abs() < 0.01,
            "expected ~0.70 peak, got {peak}"
        );

        // Peak 0.05 -> 0.70 / 0.05 = 14.0x, capped at 6.0x -> ~0.30 peak.
        let mut very_quiet = sine_wave(1600, 300.0, 16_000, 0.05, 0.25);
        normalize_speech_f32(&mut very_quiet);
        let peak_capped = very_quiet.iter().fold(0.0_f32, |acc, &s| acc.max(s.abs()));
        assert!(
            (peak_capped - 0.30).abs() < 0.01,
            "expected ~0.30 peak (6.0x cap), got {peak_capped}"
        );
    }

    #[test]
    fn normalize_speech_preserves_noise_floor_without_amplification() {
        let mut noise = sine_wave(1600, 200.0, 16_000, 0.003, 0.0);
        let before = noise.clone();
        normalize_speech_f32(&mut noise);

        let peak = noise.iter().fold(0.0_f32, |acc, &s| acc.max(s.abs()));
        assert!(
            peak < 0.005,
            "near-silence noise floor should not be amplified, got peak {peak}"
        );
        for (a, b) in noise.iter().zip(before.iter()) {
            assert!((a - b).abs() < 1e-5);
        }
    }

    #[test]
    fn normalize_speech_clamps_to_unit_bounds_and_handles_empty() {
        let mut empty: Vec<f32> = Vec::new();
        normalize_speech_f32(&mut empty);
        assert!(empty.is_empty());

        let mut hot = vec![-1.8_f32, 1.8, -1.2, 1.2, 0.5, -0.5, f32::NAN, f32::INFINITY];
        normalize_speech_f32(&mut hot);
        for &s in &hot {
            assert!(
                s.is_finite() && (-1.0..=1.0).contains(&s),
                "sample out of [-1.0, 1.0]: {s}"
            );
        }
    }

    #[test]
    fn mono_resampler_reuses_cleanly_across_multiple_utterances() {
        let mut resampler = MonoResampler::new(48_000, 16_000).unwrap();

        // 1. Loud stereo 48 kHz clip
        let mono_loud = sine_wave(24_000, 440.0, 48_000, 0.8, 0.0);
        let stereo_loud: Vec<f32> = mono_loud.iter().flat_map(|&s| [s, s]).collect();
        let out1 = resampler.process_interleaved(&stereo_loud, 2).unwrap();
        assert!((7_800..=8_200).contains(&out1.len()));

        // 2. Pure silence clip: must have zero bleed-through from previous loud clip
        let stereo_silence = vec![0.0_f32; 4_800 * 2];
        let out_silence = resampler.process_interleaved(&stereo_silence, 2).unwrap();
        let silence_peak = out_silence.iter().fold(0.0_f32, |acc, &s| acc.max(s.abs()));
        assert!(
            silence_peak < 1e-6,
            "expected zero bleed-through on reused resampler, got peak {silence_peak}"
        );

        // 3. Different-length utterance must match a freshly constructed resampler identically
        let mono_second = sine_wave(14_400, 660.0, 48_000, 0.35, 0.0);
        let stereo_second: Vec<f32> = mono_second.iter().flat_map(|&s| [s, s * 0.5]).collect();
        let out_reused = resampler.process_interleaved(&stereo_second, 2).unwrap();

        let mut fresh = MonoResampler::new(48_000, 16_000).unwrap();
        let out_fresh = fresh.process_interleaved(&stereo_second, 2).unwrap();
        assert_eq!(out_reused.len(), out_fresh.len());
        for (idx, (a, b)) in out_reused.iter().zip(out_fresh.iter()).enumerate() {
            assert!(
                (a - b).abs() < 1e-6,
                "mismatch at sample {idx}: reused={a}, fresh={b}"
            );
        }
    }
}
