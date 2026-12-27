//! Shared lock-free SPSC audio output playback, device hot-swap detection, and
//! cubic Hermite (Catmull-Rom) resampling for local TTS backends.

use crate::speech::tts::{TtsPlaybackState, TtsStatusSnapshot};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, Stream, StreamConfig};
use ringbuf::traits::{Consumer, Observer, Producer, Split};
use ringbuf::{HeapCons, HeapProd, HeapRb};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::Thread;
use std::time::Duration;

/// Default ring capacity for OneCore TTS (~10 s at 48 kHz mono `f32`).
pub const ONECORE_RING_CAPACITY_SAMPLES: usize = 480_000;
/// Default ring capacity for Kokoro TTS (~5 s at 48 kHz mono `f32`).
pub const KOKORO_RING_CAPACITY_SAMPLES: usize = 240_000;
const MIN_RING_CAPACITY_SAMPLES: usize = 256;
const PRODUCER_WAIT_TIMEOUT: Duration = Duration::from_millis(8);

/// Wait-free wakeup handle allowing the real-time audio callback to wake a parked
/// producer thread without touching any `Mutex`.
pub struct ProducerWake {
    waiting: AtomicBool,
    thread: Thread,
}

impl ProducerWake {
    pub fn new(thread: Thread) -> Self {
        Self {
            waiting: AtomicBool::new(false),
            thread,
        }
    }

    #[inline]
    pub fn set_waiting(&self, waiting: bool) {
        self.waiting.store(waiting, Ordering::Release);
    }

    /// Wakes the producer thread if it marked itself waiting. Safe to call from
    /// real-time audio callbacks (zero locks, zero allocations).
    #[inline]
    pub fn notify(&self) {
        if self.waiting.load(Ordering::Acquire) && self.waiting.swap(false, Ordering::AcqRel) {
            self.thread.unpark();
        }
    }
}

/// Shared lock-free playback control state accessed by the TTS controller, worker
/// thread, and real-time WASAPI audio callback.
pub struct AudioPlaybackState {
    pub generation: AtomicU64,
    pub clear_requested: AtomicBool,
    pub paused: AtomicBool,
    pub volume_pct: AtomicU32,
    pub playing: AtomicBool,
    pub synthesizing: AtomicBool,
    pub stream_errored: AtomicBool,
    pub active_chars: AtomicUsize,
    last_error: Mutex<Option<String>>,
    worker_thread: Mutex<Option<Thread>>,
}

impl Default for AudioPlaybackState {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioPlaybackState {
    pub fn new() -> Self {
        Self {
            generation: AtomicU64::new(0),
            clear_requested: AtomicBool::new(false),
            paused: AtomicBool::new(false),
            volume_pct: AtomicU32::new(100),
            playing: AtomicBool::new(false),
            synthesizing: AtomicBool::new(false),
            stream_errored: AtomicBool::new(false),
            active_chars: AtomicUsize::new(0),
            last_error: Mutex::new(None),
            worker_thread: Mutex::new(None),
        }
    }

    /// Registers the worker thread handle so `begin_speak`, `request_stop`, and
    /// shutdown can unpark it immediately without waiting for `park_timeout`.
    pub fn set_worker_thread(&self, thread: Thread) {
        *self.worker_thread.lock().unwrap_or_else(|e| e.into_inner()) = Some(thread);
    }

    pub fn clear_worker_thread(&self) {
        *self.worker_thread.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    pub fn wake_worker(&self) {
        if let Some(thread) = self
            .worker_thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            thread.unpark();
        }
    }

    /// Advances the playback generation for a new utterance and marks synthesis active.
    /// Any previously open stream has `stream_gen < new_gen` and immediately drains
    /// stale audio to silence in its real-time callback.
    pub fn begin_speak(&self, active_chars: usize) -> u64 {
        let next_gen = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
        self.clear_requested.store(false, Ordering::Release);
        self.paused.store(false, Ordering::Release);
        self.playing.store(false, Ordering::Release);
        self.synthesizing.store(true, Ordering::Release);
        self.active_chars.store(active_chars, Ordering::Release);
        self.clear_last_error();
        self.wake_worker();
        next_gen
    }

    /// Aborts active synthesis/playback immediately and wakes the worker to close the stream.
    pub fn request_stop(&self) -> u64 {
        let next_gen = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
        self.paused.store(false, Ordering::Release);
        self.playing.store(false, Ordering::Release);
        self.synthesizing.store(false, Ordering::Release);
        self.active_chars.store(0, Ordering::Release);
        self.wake_worker();
        next_gen
    }

    /// Requests that the active audio callback discard any buffered samples and emit silence.
    pub fn request_clear(&self) {
        self.clear_requested.store(true, Ordering::Release);
        self.playing.store(false, Ordering::Release);
        self.wake_worker();
    }

    pub fn set_last_error(&self, message: impl Into<String>) {
        *self.last_error.lock().unwrap_or_else(|e| e.into_inner()) = Some(message.into());
    }

    /// Non-blocking error update safe to call from `cpal`'s stream error callback.
    pub fn set_last_error_nonblocking(&self, message: String) {
        if let Ok(mut guard) = self.last_error.try_lock() {
            *guard = Some(message);
        }
    }

    pub fn clear_last_error(&self) {
        *self.last_error.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    pub fn last_error(&self) -> Option<String> {
        self.last_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Builds a consistent `TtsStatusSnapshot` from the atomic playback flags.
    pub fn status_snapshot(
        &self,
        backend_label: String,
        rate: i32,
        muted: bool,
    ) -> TtsStatusSnapshot {
        let paused = self.paused.load(Ordering::Acquire);
        let playing = self.playing.load(Ordering::Acquire);
        let synthesizing = self.synthesizing.load(Ordering::Acquire);
        let last_error = self.last_error();
        let active_chars = if paused || playing || synthesizing {
            self.active_chars.load(Ordering::Relaxed)
        } else {
            0
        };
        let state = if last_error.is_some() && !playing && !synthesizing {
            TtsPlaybackState::Unavailable
        } else if paused {
            TtsPlaybackState::Paused
        } else if playing || synthesizing {
            TtsPlaybackState::Speaking
        } else {
            TtsPlaybackState::Idle
        };

        TtsStatusSnapshot {
            state,
            active_chars,
            last_error,
            backend_label,
            rate,
            volume: self.volume_pct.load(Ordering::Relaxed),
            muted,
            has_last_spoken: false,
        }
    }
}

/// Returns the current default OS output device display name, if any.
pub fn current_default_output_device_name() -> Option<String> {
    cpal::default_host()
        .default_output_device()
        .and_then(|d| d.description().ok().map(|desc| desc.name().to_string()))
}

struct ConsumerCallbackCtx {
    state: Arc<AudioPlaybackState>,
    wake: Arc<ProducerWake>,
    stream_generation: u64,
    channels: usize,
}

/// Lock-free, allocation-free, panic-free consumer callback filling `out` from `cons`.
fn fill_ring_output_buffer<T: Copy>(
    ctx: &ConsumerCallbackCtx,
    cons: &mut HeapCons<f32>,
    out: &mut [T],
    convert: impl Fn(f32) -> T,
) {
    let silence = convert(0.0);
    let cur_gen = ctx.state.generation.load(Ordering::Acquire);
    let stale_generation = ctx.stream_generation < cur_gen;
    let clear_now = ctx.state.clear_requested.load(Ordering::Acquire)
        && ctx.state.clear_requested.swap(false, Ordering::AcqRel);
    if stale_generation || clear_now {
        let occupied = cons.occupied_len();
        if occupied > 0 {
            let _ = cons.skip(occupied);
        }
        ctx.state.playing.store(false, Ordering::Release);
        out.fill(silence);
        ctx.wake.notify();
        return;
    }

    if ctx.state.paused.load(Ordering::Acquire) {
        out.fill(silence);
        return;
    }

    let gain = ctx.state.volume_pct.load(Ordering::Relaxed) as f32 / 100.0;
    let channels = ctx.channels.max(1);
    let mut wrote_audio = false;
    let mut sample_buf = [0.0f32; 1];

    for frame in out.chunks_mut(channels) {
        if cons.pop_slice(&mut sample_buf) == 1 {
            wrote_audio = true;
            let raw = sample_buf[0];
            let scaled = if raw.is_finite() {
                (raw * gain).clamp(-1.0, 1.0)
            } else {
                0.0
            };
            frame.fill(convert(scaled));
        } else {
            frame.fill(silence);
        }
    }

    let still_has_samples = !cons.is_empty();
    ctx.state
        .playing
        .store(wrote_audio || still_has_samples, Ordering::Release);
    if wrote_audio {
        ctx.wake.notify();
    }
}

/// Pushes mono `f32` samples into a lock-free SPSC producer ring buffer, parking
/// adaptively when full and aborting immediately on generation change or shutdown.
pub fn enqueue_samples(
    prod: &mut HeapProd<f32>,
    state: &AudioPlaybackState,
    wake: &ProducerWake,
    generation: u64,
    samples: &[f32],
    shutdown_flag: &AtomicBool,
) -> bool {
    let mut offset = 0usize;
    while offset < samples.len() {
        if shutdown_flag.load(Ordering::Acquire)
            || state.generation.load(Ordering::Acquire) != generation
        {
            return false;
        }
        let pushed = prod.push_slice(&samples[offset..]);
        if pushed > 0 {
            offset += pushed;
            state.playing.store(true, Ordering::Release);
            continue;
        }

        // Ring is temporarily full: mark waiting, re-check state to close the wakeup
        // race window, then park with a short bounded timeout as safety net.
        wake.set_waiting(true);
        let cancelled = shutdown_flag.load(Ordering::Acquire)
            || state.generation.load(Ordering::Acquire) != generation;
        if !cancelled && prod.vacant_len() == 0 {
            std::thread::park_timeout(PRODUCER_WAIT_TIMEOUT);
        }
        wake.set_waiting(false);
    }
    true
}

/// Transient `cpal` output stream paired with its dedicated lock-free SPSC ring producer.
/// Owned and dropped exclusively on the TTS worker thread.
pub struct ActiveOutputStream {
    stream: Stream,
    prod: HeapProd<f32>,
    wake: Arc<ProducerWake>,
    sample_rate: u32,
    device_name: String,
    generation: u64,
}

impl ActiveOutputStream {
    pub fn open(
        state: Arc<AudioPlaybackState>,
        generation: u64,
        capacity_samples: usize,
        log_label: &'static str,
    ) -> Result<Self, String> {
        let host = cpal::default_host();
        let device = host
            .default_output_device()
            .ok_or_else(|| "no default audio output device available".to_string())?;
        let device_name = device
            .description()
            .ok()
            .map(|d| d.name().to_string())
            .unwrap_or_else(|| "default".to_string());
        let supported = device
            .default_output_config()
            .map_err(|e| format!("failed to query default audio output config: {e}"))?;
        let sample_format = supported.sample_format();
        let config: StreamConfig = supported.config();
        let sample_rate = config.sample_rate;
        let channels = config.channels.max(1) as usize;

        let cap = capacity_samples.max(MIN_RING_CAPACITY_SAMPLES);
        let (prod, mut cons) = HeapRb::<f32>::new(cap).split();
        let wake = Arc::new(ProducerWake::new(std::thread::current()));

        let err_state = Arc::clone(&state);
        let err_wake = Arc::clone(&wake);
        let err_cb = move |err: cpal::Error| {
            tracing::warn!(
                backend = log_label,
                error = %err,
                "TTS CPAL output stream error (will reopen on next speak)"
            );
            err_state.stream_errored.store(true, Ordering::Release);
            err_state.set_last_error_nonblocking(format!("audio stream error: {err}"));
            err_wake.notify();
        };

        let ctx = ConsumerCallbackCtx {
            state,
            wake: Arc::clone(&wake),
            stream_generation: generation,
            channels,
        };

        let stream = match sample_format {
            SampleFormat::F32 => device.build_output_stream(
                config,
                move |out: &mut [f32], _| {
                    fill_ring_output_buffer(&ctx, &mut cons, out, |s| s);
                },
                err_cb,
                None,
            ),
            SampleFormat::I16 => device.build_output_stream(
                config,
                move |out: &mut [i16], _| {
                    fill_ring_output_buffer(&ctx, &mut cons, out, |s| {
                        (s.clamp(-1.0, 1.0) * i16::MAX as f32) as i16
                    });
                },
                err_cb,
                None,
            ),
            SampleFormat::U16 => device.build_output_stream(
                config,
                move |out: &mut [u16], _| {
                    fill_ring_output_buffer(&ctx, &mut cons, out, |s| {
                        ((s.clamp(-1.0, 1.0) * 0.5 + 0.5) * u16::MAX as f32) as u16
                    });
                },
                err_cb,
                None,
            ),
            other => {
                return Err(format!("unsupported audio output sample format: {other:?}"));
            }
        }
        .map_err(|e| format!("failed to build CPAL output stream: {e}"))?;

        stream
            .play()
            .map_err(|e| format!("failed to start CPAL output stream: {e}"))?;

        Ok(Self {
            stream,
            prod,
            wake,
            sample_rate,
            device_name,
            generation,
        })
    }

    #[inline]
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    #[inline]
    pub fn device_name(&self) -> &str {
        &self.device_name
    }

    #[inline]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    #[inline]
    pub fn is_queue_empty(&self) -> bool {
        self.prod.is_empty()
    }

    pub fn enqueue_samples(
        &mut self,
        state: &AudioPlaybackState,
        generation: u64,
        samples: &[f32],
        shutdown_flag: &AtomicBool,
    ) -> bool {
        enqueue_samples(
            &mut self.prod,
            state,
            &self.wake,
            generation,
            samples,
            shutdown_flag,
        )
    }

    /// Explicitly drops the underlying OS stream on the calling worker thread.
    pub fn close(self) {
        drop(self.stream);
    }
}

/// Computes the resampled output buffer length for `src_len` samples.
pub fn resampled_output_len(src_len: usize, src_rate: u32, dst_rate: u32) -> usize {
    if src_len == 0 {
        return 0;
    }
    if src_rate == dst_rate || src_rate == 0 || dst_rate == 0 {
        return src_len;
    }
    ((src_len as f64) * (dst_rate as f64) / (src_rate as f64))
        .round()
        .max(1.0) as usize
}

#[inline]
fn sanitize_sample(sample: f32) -> f32 {
    if sample.is_finite() { sample } else { 0.0 }
}

/// Resamples mono `f32` audio from `src_rate` to `dst_rate` using zero-latency
/// Catmull-Rom cubic Hermite interpolation with linear boundary extrapolation.
pub fn resample_cubic(samples: &[f32], src_rate: u32, dst_rate: u32) -> Vec<f32> {
    if samples.is_empty() {
        return Vec::new();
    }
    if src_rate == dst_rate || src_rate == 0 || dst_rate == 0 {
        return samples.iter().copied().map(sanitize_sample).collect();
    }

    let out_len = resampled_output_len(samples.len(), src_rate, dst_rate);
    if samples.len() == 1 {
        let val = sanitize_sample(samples[0]).clamp(-1.0, 1.0);
        return vec![val; out_len];
    }

    let ratio = src_rate as f64 / dst_rate as f64;
    let last_idx = samples.len() - 1;
    let mut out = Vec::with_capacity(out_len);

    for i in 0..out_len {
        let src_pos = i as f64 * ratio;
        let idx = src_pos.floor() as usize;
        if idx >= last_idx {
            out.push(sanitize_sample(samples[last_idx]).clamp(-1.0, 1.0));
            continue;
        }

        let t = (src_pos - idx as f64) as f32;
        let p1 = sanitize_sample(samples[idx]);
        let p2 = sanitize_sample(samples[idx + 1]);
        let p0 = if idx > 0 {
            sanitize_sample(samples[idx - 1])
        } else {
            2.0 * p1 - p2
        };
        let p3 = if idx + 2 < samples.len() {
            sanitize_sample(samples[idx + 2])
        } else {
            2.0 * p2 - p1
        };

        let a0 = -0.5 * p0 + 1.5 * p1 - 1.5 * p2 + 0.5 * p3;
        let a1 = p0 - 2.5 * p1 + 2.0 * p2 - 0.5 * p3;
        let a2 = -0.5 * p0 + 0.5 * p2;
        let a3 = p1;
        let v = ((a0 * t + a1) * t + a2) * t + a3;
        out.push(sanitize_sample(v).clamp(-1.0, 1.0));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f32::consts::PI;

    #[test]
    fn resampled_output_len_handles_edge_cases_and_ratios() {
        assert_eq!(resampled_output_len(0, 24_000, 48_000), 0);
        assert_eq!(resampled_output_len(123, 24_000, 24_000), 123);
        assert_eq!(resampled_output_len(123, 0, 48_000), 123);
        assert_eq!(resampled_output_len(123, 24_000, 0), 123);
        assert_eq!(resampled_output_len(240, 24_000, 48_000), 480);
        assert_eq!(resampled_output_len(480, 48_000, 24_000), 240);
        assert_eq!(resampled_output_len(1, 48_000, 16_000), 1);
    }

    #[test]
    fn resample_cubic_preserves_ramps_sines_and_sanitizes_edges() {
        assert!(resample_cubic(&[], 24_000, 48_000).is_empty());

        let ramp: Vec<f32> = (0..240).map(|i| i as f32 / 240.0).collect();
        let ramp_48k = resample_cubic(&ramp, 24_000, 48_000);
        assert_eq!(ramp_48k.len(), 480);
        assert!((ramp_48k[0] - ramp[0]).abs() < 1e-5);
        assert!((ramp_48k[1] - 0.5 * (ramp[0] + ramp[1])).abs() < 1e-5);
        assert!((ramp_48k[ramp_48k.len() - 1] - ramp[ramp.len() - 1]).abs() < 1e-3);
        assert_eq!(resample_cubic(&ramp, 24_000, 24_000), ramp);

        // Single-sample and non-finite input handling.
        assert_eq!(resample_cubic(&[0.5], 24_000, 48_000), vec![0.5, 0.5]);
        let dirty = [0.0, f32::NAN, f32::INFINITY, 0.25];
        let cleaned = resample_cubic(&dirty, 24_000, 48_000);
        assert!(
            cleaned
                .iter()
                .all(|s| s.is_finite() && (-1.0..=1.0).contains(s))
        );

        // Sine wave upsampling accuracy (440 Hz from 24 kHz to 48 kHz).
        let src_rate = 24_000u32;
        let dst_rate = 48_000u32;
        let freq = 440.0f32;
        let src_sine: Vec<f32> = (0..240)
            .map(|i| 0.5 * (2.0 * PI * freq * i as f32 / src_rate as f32).sin())
            .collect();
        let dst_sine = resample_cubic(&src_sine, src_rate, dst_rate);
        let max_err = dst_sine
            .iter()
            .enumerate()
            .skip(4)
            .take(dst_sine.len() - 8)
            .fold(0.0f32, |acc, (i, &actual)| {
                let expected = 0.5 * (2.0 * PI * freq * i as f32 / dst_rate as f32).sin();
                acc.max((actual - expected).abs())
            });
        assert!(
            max_err < 1e-3,
            "unexpected cubic resampling error: {max_err}"
        );
    }

    #[test]
    fn ring_callback_plays_scales_pauses_and_respects_clear_and_generation_abort() {
        let state = Arc::new(AudioPlaybackState::new());
        let generation = state.begin_speak(10);
        let wake = Arc::new(ProducerWake::new(std::thread::current()));
        let (mut prod, mut cons) = HeapRb::<f32>::new(256).split();
        let shutdown = AtomicBool::new(false);

        let samples = vec![0.5f32; 64];
        assert!(enqueue_samples(
            &mut prod, &state, &wake, generation, &samples, &shutdown
        ));
        assert_eq!(prod.occupied_len(), 64);

        let ctx = ConsumerCallbackCtx {
            state: Arc::clone(&state),
            wake: Arc::clone(&wake),
            stream_generation: generation,
            channels: 2,
        };

        // Paused callback outputs silence without draining samples.
        state.paused.store(true, Ordering::Release);
        let mut out = [1.0f32; 16];
        fill_ring_output_buffer(&ctx, &mut cons, &mut out, |s| s);
        assert!(out.iter().all(|&s| s == 0.0));
        assert_eq!(cons.occupied_len(), 64);

        // Resume at 50% volume -> stereo frames of 0.25.
        state.paused.store(false, Ordering::Release);
        state.volume_pct.store(50, Ordering::Relaxed);
        fill_ring_output_buffer(&ctx, &mut cons, &mut out, |s| s);
        assert!(out.iter().all(|&s| (s - 0.25).abs() < 1e-6));
        assert_eq!(cons.occupied_len(), 56);
        assert!(state.playing.load(Ordering::Acquire));

        // Explicit in-place clear drains remaining samples and resets flag.
        state.request_clear();
        fill_ring_output_buffer(&ctx, &mut cons, &mut out, |s| s);
        assert!(out.iter().all(|&s| s == 0.0));
        assert_eq!(cons.occupied_len(), 0);
        assert!(!state.clear_requested.load(Ordering::Acquire));
        assert!(!state.playing.load(Ordering::Acquire));

        // Generation abort discards stale audio immediately and cancels enqueue.
        assert!(enqueue_samples(
            &mut prod, &state, &wake, generation, &samples, &shutdown
        ));
        let next_gen = state.request_stop();
        assert!(next_gen > generation);
        fill_ring_output_buffer(&ctx, &mut cons, &mut out, |s| s);
        assert!(out.iter().all(|&s| s == 0.0));
        assert_eq!(cons.occupied_len(), 0);
        assert!(!enqueue_samples(
            &mut prod, &state, &wake, generation, &samples, &shutdown
        ));
    }

    #[test]
    fn enqueue_samples_aborts_cleanly_on_shutdown_and_wakes_when_consumer_drains() {
        let state = Arc::new(AudioPlaybackState::new());
        let generation = state.begin_speak(5);
        let shutdown = Arc::new(AtomicBool::new(false));
        let (mut prod, mut cons) = HeapRb::<f32>::new(256).split();
        let wake = Arc::new(ProducerWake::new(std::thread::current()));

        // Shutdown stops enqueue immediately without blocking.
        shutdown.store(true, Ordering::Release);
        assert!(!enqueue_samples(
            &mut prod,
            &state,
            &wake,
            generation,
            &[0.25; 512],
            &shutdown
        ));

        // Backpressure wait completes when a consumer drains from another thread.
        shutdown.store(false, Ordering::Release);
        let consumer_state = Arc::clone(&state);
        let consumer_wake = Arc::clone(&wake);
        let drain_handle = std::thread::spawn(move || {
            let ctx = ConsumerCallbackCtx {
                state: consumer_state,
                wake: consumer_wake,
                stream_generation: generation,
                channels: 1,
            };
            let mut total = 0usize;
            let mut buf = [0.0f32; 64];
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while total < 600 && std::time::Instant::now() < deadline {
                fill_ring_output_buffer(&ctx, &mut cons, &mut buf, |s| s);
                total += buf.iter().filter(|&&s| s > 0.0).count();
                if total < 600 {
                    std::thread::yield_now();
                }
            }
            total
        });

        let payload = vec![0.4f32; 600];
        let ok = enqueue_samples(&mut prod, &state, &wake, generation, &payload, &shutdown);
        assert!(ok);
        let drained = drain_handle.join().unwrap_or(0);
        assert_eq!(drained, 600);
    }

    #[test]
    fn playback_state_status_snapshot_tracks_lifecycle_and_errors() {
        let state = AudioPlaybackState::new();
        let idle = state.status_snapshot("test".to_string(), 0, false);
        assert_eq!(idle.state, TtsPlaybackState::Idle);
        assert_eq!(idle.active_chars, 0);

        let _gen = state.begin_speak(42);
        let speaking = state.status_snapshot("test".to_string(), 1, true);
        assert_eq!(speaking.state, TtsPlaybackState::Speaking);
        assert_eq!(speaking.active_chars, 42);
        assert_eq!(speaking.rate, 1);
        assert!(speaking.muted);

        state.paused.store(true, Ordering::Release);
        let paused = state.status_snapshot("test".to_string(), 1, false);
        assert_eq!(paused.state, TtsPlaybackState::Paused);
        assert_eq!(paused.active_chars, 42);

        state.request_stop();
        state.set_last_error("device missing");
        let unavailable = state.status_snapshot("test".to_string(), 0, false);
        assert_eq!(unavailable.state, TtsPlaybackState::Unavailable);
        assert_eq!(unavailable.last_error.as_deref(), Some("device missing"));
        assert_eq!(unavailable.active_chars, 0);
    }
}
