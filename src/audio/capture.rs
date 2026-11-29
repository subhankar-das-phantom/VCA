use crate::audio::AudioError;
use crate::audio::resampler::{
    AudioFormatSpec, i16_slice_to_f32, i32_slice_to_f32, u16_slice_to_f32,
};
use crate::audio::ring_buffer::{BoundedAudioRing, CaptureMetricsSnapshot, RingProducer};
use crate::config::AudioConfig;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Device, SampleFormat, Stream, StreamConfig};
use std::sync::atomic::{AtomicBool, Ordering};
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

/// Handle to a live recording session; dropping or calling `stop_and_drain` halts capture cleanly.
pub trait ActiveCaptureHandle: Send {
    fn is_healthy(&self) -> bool;
    fn last_error(&self) -> Option<String>;
    fn metrics(&self) -> CaptureMetricsSnapshot;
    fn stop_and_drain(self: Box<Self>) -> Result<CapturedAudio, AudioError>;
}

/// Abstract audio capture backend enabling deterministic testing alongside live CPAL WASAPI capture.
pub trait AudioCaptureBackend: Send + Sync {
    fn list_input_devices(&self) -> Result<Vec<AudioDeviceInfo>, AudioError>;
    fn start_capture(
        &self,
        config: &AudioConfig,
    ) -> Result<Box<dyn ActiveCaptureHandle>, AudioError>;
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
    ) -> Result<Device, AudioError> {
        let default_name = host
            .default_input_device()
            .and_then(|d| d.description().ok().map(|desc| desc.name().to_string()));

        if let Some(pref) = preferred {
            let pref_lower = pref.to_ascii_lowercase();
            let devices = host
                .input_devices()
                .map_err(|e| AudioError::Backend(e.to_string()))?;
            for dev in devices {
                if let Ok(desc) = dev.description()
                    && desc.name().to_ascii_lowercase().contains(&pref_lower)
                {
                    return Ok(dev);
                }
            }
            return Err(AudioError::DeviceNotFound(pref.to_string()));
        }

        if let Some(dev) = host.default_input_device() {
            return Ok(dev);
        }

        // Fallback: pick first enumerating input device if default query returned None.
        let mut devices = host
            .input_devices()
            .map_err(|e| AudioError::Backend(e.to_string()))?;
        if let Some(first) = devices.next() {
            return Ok(first);
        }

        let _ = default_name;
        Err(AudioError::NoInputDevice)
    }

    fn negotiate_stream_config(
        device: &Device,
    ) -> Result<(StreamConfig, SampleFormat), AudioError> {
        if let Ok(def) = device.default_input_config() {
            return Ok((def.config(), def.sample_format()));
        }

        let mut ranges = device
            .supported_input_configs()
            .map_err(|e| AudioError::UnsupportedFormat(e.to_string()))?;
        let first = ranges.next().ok_or(AudioError::NoInputDevice)?;
        let chosen = first.with_max_sample_rate();
        Ok((chosen.config(), chosen.sample_format()))
    }
}

impl AudioCaptureBackend for CpalAudioCapture {
    fn list_input_devices(&self) -> Result<Vec<AudioDeviceInfo>, AudioError> {
        let host = cpal::default_host();
        let default_name = host
            .default_input_device()
            .and_then(|d| d.description().ok().map(|desc| desc.name().to_string()));

        let devices = host
            .input_devices()
            .map_err(|e| AudioError::Backend(e.to_string()))?;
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
        let host = cpal::default_host();
        let device = Self::select_input_device(&host, config.preferred_device.as_deref())?;
        let (stream_cfg, sample_format) = Self::negotiate_stream_config(&device)?;
        let format = AudioFormatSpec {
            sample_rate: stream_cfg.sample_rate,
            channels: stream_cfg.channels,
        };

        let ring_samples = ((u64::from(format.sample_rate)
            * u64::from(format.channels)
            * u64::from(config.ring_buffer_capacity_ms.max(500)))
            / 1000) as usize;
        let (prod, mut cons, metrics) = BoundedAudioRing::with_capacity(ring_samples);

        let last_error = Arc::new(Mutex::new(None::<String>));
        let err_slot = Arc::clone(&last_error);
        let err_metrics = Arc::clone(&metrics);
        let err_cb = move |err: cpal::Error| {
            err_metrics
                .device_error_count
                .fetch_add(1, Ordering::Relaxed);
            err_metrics
                .device_disconnected
                .store(true, Ordering::Release);
            if let Ok(mut guard) = err_slot.try_lock() {
                *guard = Some(err.to_string());
            }
        };

        let stream = build_typed_input_stream(&device, stream_cfg, sample_format, prod, err_cb)?;
        stream.play().map_err(|e| {
            let msg = e.to_string();
            if msg.contains("Access is denied") || msg.contains("-2147024891") {
                AudioError::Backend(format!(
                    "microphone access denied by Windows Privacy settings or restricted session ({msg})"
                ))
            } else {
                AudioError::Backend(format!("failed to start audio stream: {msg}"))
            }
        })?;

        let max_accum_samples = (u64::from(format.sample_rate)
            * u64::from(format.channels)
            * u64::from(config.max_recording_secs.max(1))) as usize;
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop_flag);

        let drain_join = std::thread::Builder::new()
            .name("vca-audio-drain".to_string())
            .spawn(move || {
                let mut accumulated = Vec::with_capacity(
                    (format.sample_rate as usize) * (format.channels as usize) * 2,
                );
                while !stop_clone.load(Ordering::Acquire) {
                    if accumulated.len() < max_accum_samples {
                        let before = accumulated.len();
                        let _ = cons.drain_all(&mut accumulated);
                        if accumulated.len() > max_accum_samples {
                            accumulated.truncate(max_accum_samples);
                        }
                        let _ = before;
                    } else {
                        // Discard beyond max_recording_secs safely so memory stays bounded.
                        let mut scratch = [0.0f32; 1024];
                        let _ = cons.pop_into(&mut scratch);
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                if accumulated.len() < max_accum_samples {
                    let _ = cons.drain_all(&mut accumulated);
                    if accumulated.len() > max_accum_samples {
                        accumulated.truncate(max_accum_samples);
                    }
                }
                accumulated
            })
            .map_err(|e| AudioError::Backend(format!("failed to spawn audio drain thread: {e}")))?;

        Ok(Box::new(ActiveAudioCapture {
            _stream: Some(stream),
            format,
            metrics,
            last_error,
            stop_flag,
            drain_join: Some(drain_join),
        }))
    }
}

/// Active CPAL stream + bounded drain worker.
pub struct ActiveAudioCapture {
    _stream: Option<Stream>,
    format: AudioFormatSpec,
    metrics: Arc<cpal_metrics_alias::CaptureCallbackMetrics>,
    last_error: Arc<Mutex<Option<String>>>,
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

    fn stop_and_drain(mut self: Box<Self>) -> Result<CapturedAudio, AudioError> {
        // Drop stream first so no further WASAPI callbacks fire.
        self._stream.take();
        self.stop_flag.store(true, Ordering::Release);
        let samples_interleaved = match self.drain_join.take() {
            Some(h) => h
                .join()
                .map_err(|_| AudioError::Backend("audio drain thread panicked".to_string()))?,
            None => Vec::new(),
        };
        let device_error = self.last_error();
        let metrics = self.metrics.snapshot();

        if metrics.device_disconnected && samples_interleaved.is_empty() {
            return Err(AudioError::DeviceDisconnected(
                device_error.unwrap_or_else(|| "microphone disconnected".to_string()),
            ));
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
        if let Some(handle) = self.drain_join.take() {
            let _ = handle.join();
        }
    }
}

fn build_typed_input_stream<E>(
    device: &Device,
    cfg: StreamConfig,
    format: SampleFormat,
    mut prod: RingProducer,
    err_cb: E,
) -> Result<Stream, AudioError>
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
            .map_err(map_cpal_stream_error),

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
                .map_err(map_cpal_stream_error)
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
                .map_err(map_cpal_stream_error)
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
                .map_err(map_cpal_stream_error)
        }

        other => Err(AudioError::UnsupportedFormat(format!(
            "unsupported CPAL sample format: {other:?}"
        ))),
    }
}

fn map_cpal_stream_error(err: cpal::Error) -> AudioError {
    let msg = err.to_string();
    if msg.contains("Access is denied") || msg.contains("-2147024891") {
        AudioError::Backend(format!(
            "microphone access denied by Windows Privacy settings or restricted session ({msg})"
        ))
    } else {
        AudioError::Backend(msg)
    }
}
