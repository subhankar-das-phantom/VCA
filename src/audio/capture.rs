use crate::audio::AudioError;
use crate::audio::resampler::{
    AudioFormatSpec, i16_slice_to_f32, i32_slice_to_f32, u16_slice_to_f32,
};
use crate::audio::ring_buffer::{BoundedAudioRing, CaptureMetricsSnapshot, RingProducer};
use crate::config::AudioConfig;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Device, SampleFormat, Stream, StreamConfig};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Metadata describing an available audio input device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioDeviceInfo {
    pub name: String,
    pub is_default: bool,
    pub default_sample_rate: u32,
    pub default_channels: u16,
}

/// Complete raw audio captured during one push-to-talk hold.
#[derive(Debug, Clone)]
pub struct CapturedAudio {
    pub samples_interleaved: Vec<f32>,
    pub format: AudioFormatSpec,
    pub metrics: CaptureMetricsSnapshot,
    pub device_error: Option<String>,
}

impl CapturedAudio {
    /// Returns `true` if the real-time capture ring buffer dropped any samples due to overflow.
    pub fn had_overflow(&self) -> bool {
        self.metrics.had_overflow()
    }
}

/// Handle to a live recording session; dropping or calling `stop_and_drain` halts capture cleanly.
pub trait ActiveCaptureHandle: Send {
    fn is_healthy(&self) -> bool;
    fn last_error(&self) -> Option<String>;
    fn metrics(&self) -> CaptureMetricsSnapshot;
    /// Returns the smoothed microphone RMS level in `0.0..=1.0`, if supported by the backend.
    fn audio_level(&self) -> Option<f32> {
        None
    }
    fn stop_and_drain(self: Box<Self>) -> Result<CapturedAudio, AudioError>;
}

/// Abstract audio capture backend enabling deterministic testing alongside live CPAL WASAPI capture.
pub trait AudioCaptureBackend: Send + Sync {
    fn list_input_devices(&self) -> Result<Vec<AudioDeviceInfo>, AudioError>;
    fn start_capture(
        &self,
        config: &AudioConfig,
    ) -> Result<Box<dyn ActiveCaptureHandle>, AudioError>;

    /// Attempts to recover audio capture after a device disconnection or audio route change.
    fn recover_capture(
        &self,
        config: &AudioConfig,
    ) -> Result<Box<dyn ActiveCaptureHandle>, AudioError> {
        self.start_capture(config)
    }
}

#[derive(Debug)]
enum OpenCaptureAttemptError {
    Recoverable(AudioError),
    Fatal(AudioError),
}

impl OpenCaptureAttemptError {
    fn from_cpal(err: cpal::Error) -> Self {
        let recoverable = is_recoverable_cpal_error(&err);
        let mapped = map_cpal_error(err);
        if recoverable {
            Self::Recoverable(mapped)
        } else {
            Self::Fatal(mapped)
        }
    }
}

fn attempt_open_with_retries<T, F>(
    initial_recovery_attempts: u64,
    retry_delays: &[Duration],
    mut open_fn: F,
) -> Result<T, AudioError>
where
    F: FnMut(u64) -> Result<T, OpenCaptureAttemptError>,
{
    let mut attempt = initial_recovery_attempts;
    let mut idx = 0usize;
    loop {
        match open_fn(attempt) {
            Ok(handle) => return Ok(handle),
            Err(OpenCaptureAttemptError::Fatal(err)) => return Err(err),
            Err(OpenCaptureAttemptError::Recoverable(err)) => {
                let Some(&delay) = retry_delays.get(idx) else {
                    return Err(err);
                };
                if !delay.is_zero() {
                    std::thread::sleep(delay);
                }
                attempt += 1;
                idx += 1;
            }
        }
    }
}

#[cfg(test)]
fn attempt_open_with_single_retry<T, F>(
    initial_recovery_attempts: u64,
    retry_delay: Duration,
    open_fn: F,
) -> Result<T, AudioError>
where
    F: FnMut(u64) -> Result<T, OpenCaptureAttemptError>,
{
    attempt_open_with_retries(initial_recovery_attempts, &[retry_delay], open_fn)
}

/// Native CPAL / Windows WASAPI audio capture backend.
#[derive(Debug, Default, Clone)]
pub struct CpalAudioCapture;

impl CpalAudioCapture {
    pub fn new() -> Self {
        Self
    }

    fn select_input_device(
        host: &cpal::Host,
        preferred: Option<&str>,
    ) -> Result<Device, OpenCaptureAttemptError> {
        let default_name = host
            .default_input_device()
            .and_then(|d| d.description().ok().map(|desc| desc.name().to_string()));

        if let Some(pref) = preferred {
            let pref_lower = pref.to_ascii_lowercase();
            let devices = host
                .input_devices()
                .map_err(OpenCaptureAttemptError::from_cpal)?;
            for dev in devices {
                if let Ok(desc) = dev.description()
                    && desc.name().to_ascii_lowercase().contains(&pref_lower)
                {
                    return Ok(dev);
                }
            }
            return Err(OpenCaptureAttemptError::Fatal(AudioError::DeviceNotFound(
                pref.to_string(),
            )));
        }

        if let Some(dev) = host.default_input_device() {
            return Ok(dev);
        }

        // Fallback: pick first enumerating input device if default query returned None.
        let mut devices = host
            .input_devices()
            .map_err(OpenCaptureAttemptError::from_cpal)?;
        if let Some(first) = devices.next() {
            return Ok(first);
        }

        let _ = default_name;
        Err(OpenCaptureAttemptError::Fatal(AudioError::NoInputDevice))
    }

    fn negotiate_stream_config(
        device: &Device,
    ) -> Result<(StreamConfig, SampleFormat), OpenCaptureAttemptError> {
        if let Ok(def) = device.default_input_config() {
            return Ok((def.config(), def.sample_format()));
        }

        let mut ranges = device
            .supported_input_configs()
            .map_err(OpenCaptureAttemptError::from_cpal)?;
        let first = ranges
            .next()
            .ok_or(OpenCaptureAttemptError::Fatal(AudioError::NoInputDevice))?;
        let chosen = first.with_max_sample_rate();
        Ok((chosen.config(), chosen.sample_format()))
    }

    fn open_cpal_capture_once(
        config: &AudioConfig,
        recovery_attempts: u64,
    ) -> Result<ActiveAudioCapture, OpenCaptureAttemptError> {
        let host = cpal::default_host();
        let primary = Self::select_input_device(&host, config.preferred_device.as_deref())?;
        let mut candidates = vec![primary];
        if config.preferred_device.is_none()
            && recovery_attempts > 0
            && let Ok(all_devs) = host.input_devices()
        {
            let primary_name = candidates[0]
                .description()
                .ok()
                .map(|d| d.name().to_string());
            for dev in all_devs {
                let name = dev.description().ok().map(|d| d.name().to_string());
                if name != primary_name {
                    candidates.push(dev);
                }
            }
        }

        let mut last_err: Option<OpenCaptureAttemptError> = None;
        for device in candidates {
            match Self::open_cpal_capture_on_device(&device, config, recovery_attempts) {
                Ok(cap) => return Ok(cap),
                Err(OpenCaptureAttemptError::Fatal(err)) => {
                    return Err(OpenCaptureAttemptError::Fatal(err));
                }
                Err(err @ OpenCaptureAttemptError::Recoverable(_)) => {
                    last_err = Some(err);
                }
            }
        }
        Err(last_err.unwrap_or(OpenCaptureAttemptError::Fatal(AudioError::NoInputDevice)))
    }

    fn open_cpal_capture_on_device(
        device: &Device,
        config: &AudioConfig,
        recovery_attempts: u64,
    ) -> Result<ActiveAudioCapture, OpenCaptureAttemptError> {
        let (stream_cfg, sample_format) = Self::negotiate_stream_config(device)?;
        let format = AudioFormatSpec {
            sample_rate: stream_cfg.sample_rate,
            channels: stream_cfg.channels,
        };

        let ring_samples = ((u64::from(format.sample_rate)
            * u64::from(format.channels)
            * u64::from(config.ring_buffer_capacity_ms.max(500)))
            / 1000) as usize;
        let (prod, mut cons, metrics) = BoundedAudioRing::with_capacity(ring_samples);
        metrics
            .recovery_attempts
            .store(recovery_attempts, Ordering::Relaxed);

        let last_error = Arc::new(Mutex::new(None::<String>));
        let err_slot = Arc::clone(&last_error);
        let err_metrics = Arc::clone(&metrics);
        let err_cb = move |err: cpal::Error| {
            err_metrics
                .device_error_count
                .fetch_add(1, Ordering::Relaxed);
            if !matches!(
                err.kind(),
                cpal::ErrorKind::Xrun | cpal::ErrorKind::RealtimeDenied
            ) {
                err_metrics
                    .device_disconnected
                    .store(true, Ordering::Release);
            }
            if let Ok(mut guard) = err_slot.try_lock() {
                *guard = Some(err.to_string());
            }
        };

        let stream = build_typed_input_stream(device, stream_cfg, sample_format, prod, err_cb)?;
        stream.play().map_err(OpenCaptureAttemptError::from_cpal)?;

        let max_accum_samples = (u64::from(format.sample_rate)
            * u64::from(format.channels)
            * u64::from(config.max_recording_secs.max(1))) as usize;
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop_flag);
        let audio_level_bits = Arc::new(AtomicU32::new(0.0f32.to_bits()));
        let level_clone = Arc::clone(&audio_level_bits);

        let drain_join = std::thread::Builder::new()
            .name("vca-audio-drain".to_string())
            .spawn(move || {
                let mut accumulated = Vec::with_capacity(
                    (format.sample_rate as usize) * (format.channels as usize) * 2,
                );
                while !stop_clone.load(Ordering::Acquire) {
                    if accumulated.len() < max_accum_samples {
                        let start = accumulated.len();
                        let popped = cons.drain_all(&mut accumulated);
                        let batch = &accumulated[start..start + popped];
                        update_smoothed_rms(&level_clone, batch);
                        if accumulated.len() > max_accum_samples {
                            accumulated.truncate(max_accum_samples);
                        }
                    } else {
                        // Discard beyond max_recording_secs safely so memory stays bounded.
                        let mut scratch = [0.0f32; 1024];
                        let popped = cons.pop_into(&mut scratch);
                        update_smoothed_rms(&level_clone, &scratch[..popped]);
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                if accumulated.len() < max_accum_samples {
                    let _ = cons.drain_all(&mut accumulated);
                    if accumulated.len() > max_accum_samples {
                        accumulated.truncate(max_accum_samples);
                    }
                }
                level_clone.store(0.0f32.to_bits(), Ordering::Release);
                accumulated
            })
            .map_err(|e| {
                OpenCaptureAttemptError::Fatal(AudioError::Backend(format!(
                    "failed to spawn audio drain thread: {e}"
                )))
            })?;

        Ok(ActiveAudioCapture {
            _stream: Some(stream),
            format,
            metrics,
            last_error,
            audio_level_bits,
            stop_flag,
            drain_join: Some(drain_join),
        })
    }
}

impl AudioCaptureBackend for CpalAudioCapture {
    fn list_input_devices(&self) -> Result<Vec<AudioDeviceInfo>, AudioError> {
        let host = cpal::default_host();
        let default_name = host
            .default_input_device()
            .and_then(|d| d.description().ok().map(|desc| desc.name().to_string()));

        let devices = host.input_devices().map_err(map_cpal_error)?;
        let mut out = Vec::new();
        for dev in devices {
            let Ok(desc) = dev.description() else {
                continue;
            };
            let name = desc.name().to_string();
            let is_default = default_name.as_deref() == Some(name.as_str());
            let (rate, ch) = dev
                .default_input_config()
                .map(|c| (c.sample_rate(), c.channels()))
                .unwrap_or((0, 0));
            out.push(AudioDeviceInfo {
                name,
                is_default,
                default_sample_rate: rate,
                default_channels: ch,
            });
        }
        Ok(out)
    }

    fn start_capture(
        &self,
        config: &AudioConfig,
    ) -> Result<Box<dyn ActiveCaptureHandle>, AudioError> {
        // Bluetooth headset connects on Windows trigger brief WASAPI endpoint transitions
        // (~100-350 ms); retry smoothly before reporting failure.
        let capture = attempt_open_with_retries(
            0,
            &[Duration::from_millis(120), Duration::from_millis(280)],
            |attempts| Self::open_cpal_capture_once(config, attempts),
        )?;
        Ok(Box::new(capture))
    }

    fn recover_capture(
        &self,
        config: &AudioConfig,
    ) -> Result<Box<dyn ActiveCaptureHandle>, AudioError> {
        let capture = attempt_open_with_retries(
            1,
            &[Duration::from_millis(120), Duration::from_millis(280)],
            |attempts| Self::open_cpal_capture_once(config, attempts),
        )?;
        Ok(Box::new(capture))
    }
}

/// Active CPAL stream + bounded drain worker.
pub struct ActiveAudioCapture {
    _stream: Option<Stream>,
    format: AudioFormatSpec,
    metrics: Arc<cpal_metrics_alias::CaptureCallbackMetrics>,
    last_error: Arc<Mutex<Option<String>>>,
    audio_level_bits: Arc<AtomicU32>,
    stop_flag: Arc<AtomicBool>,
    drain_join: Option<JoinHandle<Vec<f32>>>,
}

use crate::audio::ring_buffer as cpal_metrics_alias;

impl ActiveCaptureHandle for ActiveAudioCapture {
    fn is_healthy(&self) -> bool {
        !self.metrics.device_disconnected.load(Ordering::Acquire)
    }

    fn last_error(&self) -> Option<String> {
        self.last_error.lock().ok().and_then(|g| g.clone())
    }

    fn metrics(&self) -> CaptureMetricsSnapshot {
        self.metrics.snapshot()
    }

    fn audio_level(&self) -> Option<f32> {
        let val = f32::from_bits(self.audio_level_bits.load(Ordering::Relaxed));
        Some(if val.is_finite() {
            val.clamp(0.0, 1.0)
        } else {
            0.0
        })
    }

    fn stop_and_drain(mut self: Box<Self>) -> Result<CapturedAudio, AudioError> {
        // Drop stream first so no further WASAPI callbacks fire.
        self._stream.take();
        self.stop_flag.store(true, Ordering::Release);
        self.audio_level_bits
            .store(0.0f32.to_bits(), Ordering::Release);
        let samples_interleaved = match self.drain_join.take() {
            Some(h) => h
                .join()
                .map_err(|_| AudioError::Backend("audio drain thread panicked".to_string()))?,
            None => Vec::new(),
        };
        self.audio_level_bits
            .store(0.0f32.to_bits(), Ordering::Release);
        let mut device_error = self.last_error();
        let metrics = self.metrics.snapshot();

        if metrics.device_disconnected {
            if samples_interleaved.is_empty() {
                return Err(AudioError::DeviceDisconnected(
                    device_error.unwrap_or_else(|| "microphone disconnected".to_string()),
                ));
            }
            if device_error.is_none() {
                device_error = Some("microphone disconnected".to_string());
            }
        }

        Ok(CapturedAudio {
            samples_interleaved,
            format: self.format,
            metrics,
            device_error,
        })
    }
}

impl Drop for ActiveAudioCapture {
    fn drop(&mut self) {
        self._stream.take();
        self.stop_flag.store(true, Ordering::Release);
        self.audio_level_bits
            .store(0.0f32.to_bits(), Ordering::Release);
        if let Some(handle) = self.drain_join.take() {
            let _ = handle.join();
        }
    }
}

fn compute_rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let mut sum_sq = 0.0f64;
    for &s in samples {
        let v = if s.is_finite() { f64::from(s) } else { 0.0 };
        sum_sq += v * v;
    }
    let rms = (sum_sq / samples.len() as f64).sqrt() as f32;
    if rms.is_finite() {
        rms.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

fn update_smoothed_rms(level_bits: &AtomicU32, batch: &[f32]) {
    let prev_raw = f32::from_bits(level_bits.load(Ordering::Relaxed));
    let prev = if prev_raw.is_finite() {
        prev_raw.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let next = if batch.is_empty() {
        let decayed = prev * 0.82;
        if decayed < 0.0005 { 0.0 } else { decayed }
    } else {
        let instant = compute_rms(batch);
        // Fast attack / smoother decay for responsive speech level metering off the RT thread.
        let alpha = if instant > prev { 0.6 } else { 0.28 };
        (prev * (1.0 - alpha) + instant * alpha).clamp(0.0, 1.0)
    };
    level_bits.store(next.to_bits(), Ordering::Relaxed);
}

fn build_typed_input_stream<E>(
    device: &Device,
    cfg: StreamConfig,
    format: SampleFormat,
    mut prod: RingProducer,
    err_cb: E,
) -> Result<Stream, OpenCaptureAttemptError>
where
    E: FnMut(cpal::Error) + Send + 'static,
{
    match format {
        SampleFormat::F32 => device
            .build_input_stream(
                cfg,
                move |data: &[f32], _| {
                    let t0 = Instant::now();
                    prod.push_nonblocking(data);
                    prod.metrics()
                        .record_callback_duration_us(t0.elapsed().as_micros() as u64);
                },
                err_cb,
                None,
            )
            .map_err(OpenCaptureAttemptError::from_cpal),

        SampleFormat::I16 => {
            let mut scratch = Vec::with_capacity(2048);
            device
                .build_input_stream(
                    cfg,
                    move |data: &[i16], _| {
                        let t0 = Instant::now();
                        i16_slice_to_f32(data, &mut scratch);
                        prod.push_nonblocking(&scratch);
                        prod.metrics()
                            .record_callback_duration_us(t0.elapsed().as_micros() as u64);
                    },
                    err_cb,
                    None,
                )
                .map_err(OpenCaptureAttemptError::from_cpal)
        }

        SampleFormat::I32 => {
            let mut scratch = Vec::with_capacity(2048);
            device
                .build_input_stream(
                    cfg,
                    move |data: &[i32], _| {
                        let t0 = Instant::now();
                        i32_slice_to_f32(data, &mut scratch);
                        prod.push_nonblocking(&scratch);
                        prod.metrics()
                            .record_callback_duration_us(t0.elapsed().as_micros() as u64);
                    },
                    err_cb,
                    None,
                )
                .map_err(OpenCaptureAttemptError::from_cpal)
        }

        SampleFormat::U16 => {
            let mut scratch = Vec::with_capacity(2048);
            device
                .build_input_stream(
                    cfg,
                    move |data: &[u16], _| {
                        let t0 = Instant::now();
                        u16_slice_to_f32(data, &mut scratch);
                        prod.push_nonblocking(&scratch);
                        prod.metrics()
                            .record_callback_duration_us(t0.elapsed().as_micros() as u64);
                    },
                    err_cb,
                    None,
                )
                .map_err(OpenCaptureAttemptError::from_cpal)
        }

        other => Err(OpenCaptureAttemptError::Fatal(
            AudioError::UnsupportedFormat(format!("unsupported CPAL sample format: {other:?}")),
        )),
    }
}

fn is_recoverable_cpal_error(err: &cpal::Error) -> bool {
    is_recoverable_cpal_error_parts(err.kind(), &err.to_string())
}

fn is_recoverable_cpal_error_parts(kind: cpal::ErrorKind, msg: &str) -> bool {
    if kind == cpal::ErrorKind::PermissionDenied
        || msg.contains("Access is denied")
        || msg.contains("-2147024891")
    {
        return false;
    }
    if matches!(
        kind,
        cpal::ErrorKind::DeviceNotAvailable
            | cpal::ErrorKind::DeviceChanged
            | cpal::ErrorKind::StreamInvalidated
            | cpal::ErrorKind::UnsupportedConfig
    ) {
        return true;
    }
    let lower = msg.to_ascii_lowercase();
    [
        "0x88890004", // AUDCLNT_E_DEVICE_INVALIDATED
        "0x88890008", // AUDCLNT_E_UNSUPPORTED_FORMAT (Bluetooth HFP switch)
        "0x8889000a", // AUDCLNT_E_DEVICE_IN_USE
        "0x8889000f", // AUDCLNT_E_ENDPOINT_CREATE_FAILED
        "0x80070490", // ERROR_NOT_FOUND
        "-2004287484",
        "-2004287480",
        "-2004287478",
        "-2004287473",
        "device invalidated",
        "device_invalidated",
        "endpoint",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn map_cpal_error(err: cpal::Error) -> AudioError {
    let kind = err.kind();
    let msg = err.to_string();
    if is_recoverable_cpal_error(&err) {
        return AudioError::DeviceDisconnected(msg);
    }
    if kind == cpal::ErrorKind::PermissionDenied
        || msg.contains("Access is denied")
        || msg.contains("-2147024891")
    {
        return AudioError::Backend(format!(
            "microphone access denied by Windows Privacy settings or restricted session ({msg})"
        ));
    }
    if kind == cpal::ErrorKind::UnsupportedConfig {
        return AudioError::UnsupportedFormat(msg);
    }
    AudioError::Backend(msg)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_active_capture(
        samples: Vec<f32>,
        disconnected: bool,
        err: Option<&str>,
    ) -> Box<ActiveAudioCapture> {
        let (_prod, _cons, metrics) = BoundedAudioRing::with_capacity(256);
        if disconnected {
            metrics.device_error_count.fetch_add(1, Ordering::Relaxed);
            metrics.device_disconnected.store(true, Ordering::Release);
        }
        let last_error = Arc::new(Mutex::new(err.map(str::to_string)));
        let audio_level_bits = Arc::new(AtomicU32::new(0.0f32.to_bits()));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let drain_join = std::thread::spawn(move || samples);
        Box::new(ActiveAudioCapture {
            _stream: None,
            format: AudioFormatSpec {
                sample_rate: 16_000,
                channels: 1,
            },
            metrics,
            last_error,
            audio_level_bits,
            stop_flag,
            drain_join: Some(drain_join),
        })
    }

    #[test]
    fn captured_audio_had_overflow_reflects_metrics() {
        let clean = CapturedAudio {
            samples_interleaved: vec![0.1, 0.2],
            format: AudioFormatSpec {
                sample_rate: 16_000,
                channels: 1,
            },
            metrics: CaptureMetricsSnapshot::default(),
            device_error: None,
        };
        assert!(!clean.had_overflow());

        let overflowed = CapturedAudio {
            metrics: CaptureMetricsSnapshot {
                overflow_events: 1,
                dropped_samples: 64,
                ..Default::default()
            },
            ..clean
        };
        assert!(overflowed.had_overflow());
    }

    #[test]
    fn active_capture_preserves_partial_audio_and_surfaces_error_on_disconnect() {
        let handle = dummy_active_capture(vec![0.1, -0.2, 0.3], true, Some("device unplugged"));
        let captured = handle
            .stop_and_drain()
            .expect("partial audio before disconnect should be returned");
        assert_eq!(captured.samples_interleaved, vec![0.1, -0.2, 0.3]);
        assert!(captured.metrics.device_disconnected);
        assert_eq!(captured.metrics.device_error_count, 1);
        assert_eq!(captured.device_error.as_deref(), Some("device unplugged"));

        let handle_fallback = dummy_active_capture(vec![0.4], true, None);
        let captured_fallback = handle_fallback
            .stop_and_drain()
            .expect("partial audio with missing error string should synthesize fallback error");
        assert_eq!(captured_fallback.samples_interleaved, vec![0.4]);
        assert_eq!(
            captured_fallback.device_error.as_deref(),
            Some("microphone disconnected")
        );
    }

    #[test]
    fn active_capture_errors_when_disconnected_without_samples() {
        let handle = dummy_active_capture(Vec::new(), true, Some("USB mic removed"));
        let err = handle.stop_and_drain().unwrap_err();
        assert!(matches!(err, AudioError::DeviceDisconnected(msg) if msg == "USB mic removed"));
    }

    #[test]
    fn recovery_retry_retries_once_on_recoverable_cpal_errors() {
        let mut calls = Vec::new();
        let result = attempt_open_with_single_retry(0, Duration::ZERO, |attempt| {
            calls.push(attempt);
            if attempt == 0 {
                Err(OpenCaptureAttemptError::from_cpal(cpal::Error::new(
                    cpal::ErrorKind::DeviceNotAvailable,
                )))
            } else {
                Ok(attempt)
            }
        });

        assert_eq!(result.unwrap(), 1);
        assert_eq!(calls, vec![0, 1]);

        let mut recover_calls = Vec::new();
        let recover_res = attempt_open_with_single_retry(1, Duration::ZERO, |attempt| {
            recover_calls.push(attempt);
            if attempt == 1 {
                Err(OpenCaptureAttemptError::from_cpal(cpal::Error::new(
                    cpal::ErrorKind::DeviceChanged,
                )))
            } else {
                Ok(attempt)
            }
        });
        assert_eq!(recover_res.unwrap(), 2);
        assert_eq!(recover_calls, vec![1, 2]);
    }

    #[test]
    fn recovery_retry_stops_after_single_retry_and_skips_fatal_errors() {
        let mut recoverable_calls = 0usize;
        let err = attempt_open_with_single_retry::<(), _>(1, Duration::ZERO, |_| {
            recoverable_calls += 1;
            Err(OpenCaptureAttemptError::from_cpal(cpal::Error::new(
                cpal::ErrorKind::DeviceNotAvailable,
            )))
        })
        .unwrap_err();
        assert_eq!(recoverable_calls, 2);
        assert!(matches!(err, AudioError::DeviceDisconnected(_)));

        let mut fatal_calls = 0usize;
        let fatal_err = attempt_open_with_single_retry::<(), _>(0, Duration::ZERO, |_| {
            fatal_calls += 1;
            Err(OpenCaptureAttemptError::Fatal(AudioError::DeviceNotFound(
                "missing".to_string(),
            )))
        })
        .unwrap_err();
        assert_eq!(fatal_calls, 1);
        assert!(matches!(fatal_err, AudioError::DeviceNotFound(name) if name == "missing"));
    }

    struct DelegatingBackend;

    impl AudioCaptureBackend for DelegatingBackend {
        fn list_input_devices(&self) -> Result<Vec<AudioDeviceInfo>, AudioError> {
            Ok(Vec::new())
        }

        fn start_capture(
            &self,
            _config: &AudioConfig,
        ) -> Result<Box<dyn ActiveCaptureHandle>, AudioError> {
            Ok(dummy_active_capture(vec![0.25], false, None))
        }
    }

    #[test]
    fn default_recover_capture_delegates_to_start_capture() {
        let backend = DelegatingBackend;
        let handle = backend.recover_capture(&AudioConfig::default()).unwrap();
        let captured = handle.stop_and_drain().unwrap();
        assert_eq!(captured.samples_interleaved, vec![0.25]);
        assert!(!captured.had_overflow());
    }

    #[test]
    fn generic_os_errors_are_not_treated_as_recoverable() {
        assert!(!is_recoverable_cpal_error_parts(
            cpal::ErrorKind::BackendError,
            "driver failure (os error 5)"
        ));
        assert!(!is_recoverable_cpal_error_parts(
            cpal::ErrorKind::Other,
            "unexpected os error during capture"
        ));
        assert!(is_recoverable_cpal_error_parts(
            cpal::ErrorKind::BackendError,
            "AUDCLNT_E_DEVICE_INVALIDATED (0x88890004)"
        ));
        assert!(is_recoverable_cpal_error_parts(
            cpal::ErrorKind::BackendError,
            "audio endpoint unavailable"
        ));
        assert!(is_recoverable_cpal_error_parts(
            cpal::ErrorKind::DeviceChanged,
            "rerouted"
        ));
        assert!(!is_recoverable_cpal_error_parts(
            cpal::ErrorKind::PermissionDenied,
            "endpoint access denied"
        ));
    }

    #[test]
    fn smoothed_rms_tracks_audio_level_and_decays_to_zero() {
        let level_bits = AtomicU32::new(0.0f32.to_bits());
        let loud = vec![0.5f32; 128];
        update_smoothed_rms(&level_bits, &loud);
        let after_loud = f32::from_bits(level_bits.load(Ordering::Relaxed));
        assert!(after_loud > 0.25 && after_loud <= 1.0);

        for _ in 0..40 {
            update_smoothed_rms(&level_bits, &[]);
        }
        let after_silence = f32::from_bits(level_bits.load(Ordering::Relaxed));
        assert_eq!(after_silence, 0.0);

        let handle = dummy_active_capture(vec![0.1, 0.2], false, None);
        handle
            .audio_level_bits
            .store(0.42f32.to_bits(), Ordering::Release);
        assert!((handle.audio_level().unwrap() - 0.42).abs() < 1e-4);
        let _ = handle.stop_and_drain().unwrap();
    }
}
