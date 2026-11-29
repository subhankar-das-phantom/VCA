use ringbuf::HeapRb;
use ringbuf::traits::{Consumer, Observer, Producer, Split};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Lock-free telemetry counters updated safely from the real-time audio callback.
#[derive(Debug, Default)]
pub struct CaptureCallbackMetrics {
    pub pushed_samples: AtomicU64,
    pub dropped_samples: AtomicU64,
    pub overflow_events: AtomicU64,
    pub callback_count: AtomicU64,
    pub max_callback_us: AtomicU64,
    pub device_error_count: AtomicU64,
    pub device_disconnected: AtomicBool,
    pub recovery_attempts: AtomicU64,
}

impl CaptureCallbackMetrics {
    pub fn snapshot(&self) -> CaptureMetricsSnapshot {
        CaptureMetricsSnapshot {
            pushed_samples: self.pushed_samples.load(Ordering::Relaxed),
            dropped_samples: self.dropped_samples.load(Ordering::Relaxed),
            overflow_events: self.overflow_events.load(Ordering::Relaxed),
            callback_count: self.callback_count.load(Ordering::Relaxed),
            max_callback_us: self.max_callback_us.load(Ordering::Relaxed),
            device_error_count: self.device_error_count.load(Ordering::Relaxed),
            device_disconnected: self.device_disconnected.load(Ordering::Acquire),
            recovery_attempts: self.recovery_attempts.load(Ordering::Relaxed),
        }
    }

    pub fn record_recovery_attempt(&self) {
        self.recovery_attempts.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_callback_duration_us(&self, us: u64) {
        self.callback_count.fetch_add(1, Ordering::Relaxed);
        let mut prev = self.max_callback_us.load(Ordering::Relaxed);
        while us > prev {
            match self.max_callback_us.compare_exchange_weak(
                prev,
                us,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(actual) => prev = actual,
            }
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CaptureMetricsSnapshot {
    pub pushed_samples: u64,
    pub dropped_samples: u64,
    pub overflow_events: u64,
    pub callback_count: u64,
    pub max_callback_us: u64,
    pub device_error_count: u64,
    pub device_disconnected: bool,
    pub recovery_attempts: u64,
}

impl CaptureMetricsSnapshot {
    /// Returns `true` if any samples were dropped or overflow events were recorded.
    pub fn had_overflow(&self) -> bool {
        self.overflow_events > 0 || self.dropped_samples > 0
    }
}

/// Bounded lock-free SPSC ring buffer separating real-time WASAPI audio capture
/// from background resampling, VAD, and transcription.
pub struct BoundedAudioRing;

pub struct RingProducer {
    prod: ringbuf::HeapProd<f32>,
    metrics: Arc<CaptureCallbackMetrics>,
}

pub struct RingConsumer {
    cons: ringbuf::HeapCons<f32>,
    metrics: Arc<CaptureCallbackMetrics>,
}

impl BoundedAudioRing {
    /// Creates a lock-free SPSC ring buffer with fixed capacity in `f32` samples.
    pub fn with_capacity(
        capacity_samples: usize,
    ) -> (RingProducer, RingConsumer, Arc<CaptureCallbackMetrics>) {
        let cap = capacity_samples.max(256);
        let rb = HeapRb::<f32>::new(cap);
        let (prod, cons) = rb.split();
        let metrics = Arc::new(CaptureCallbackMetrics::default());
        (
            RingProducer {
                prod,
                metrics: Arc::clone(&metrics),
            },
            RingConsumer {
                cons,
                metrics: Arc::clone(&metrics),
            },
            metrics,
        )
    }
}

impl RingProducer {
    /// Pushes interleaved samples from the real-time audio callback with zero allocations
    /// and zero blocking. Excess samples during overflow are counted and dropped cleanly.
    pub fn push_nonblocking(&mut self, samples: &[f32]) -> usize {
        if samples.is_empty() {
            return 0;
        }
        let pushed = self.prod.push_slice(samples);
        self.metrics
            .pushed_samples
            .fetch_add(pushed as u64, Ordering::Relaxed);
        if pushed < samples.len() {
            let dropped = (samples.len() - pushed) as u64;
            self.metrics
                .dropped_samples
                .fetch_add(dropped, Ordering::Relaxed);
            self.metrics.overflow_events.fetch_add(1, Ordering::Relaxed);
        }
        pushed
    }

    pub fn metrics(&self) -> &Arc<CaptureCallbackMetrics> {
        &self.metrics
    }
}

impl RingConsumer {
    pub fn available_samples(&self) -> usize {
        self.cons.occupied_len()
    }

    /// Drains up to `out.len()` samples into `out`, returning count read.
    pub fn pop_into(&mut self, out: &mut [f32]) -> usize {
        self.cons.pop_slice(out)
    }

    /// Drains all currently queued samples into `dest`.
    pub fn drain_all(&mut self, dest: &mut Vec<f32>) -> usize {
        let avail = self.cons.occupied_len();
        if avail == 0 {
            return 0;
        }
        let start = dest.len();
        dest.resize(start + avail, 0.0);
        let popped = self.cons.pop_slice(&mut dest[start..]);
        dest.truncate(start + popped);
        popped
    }

    pub fn metrics(&self) -> &Arc<CaptureCallbackMetrics> {
        &self.metrics
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overflow_counters_and_snapshot_flag_track_dropped_samples() {
        let (mut prod, mut cons, metrics) = BoundedAudioRing::with_capacity(256);

        let within_cap = vec![0.25f32; 128];
        assert_eq!(prod.push_nonblocking(&within_cap), 128);
        let snap_ok = metrics.snapshot();
        assert_eq!(snap_ok.pushed_samples, 128);
        assert_eq!(snap_ok.dropped_samples, 0);
        assert_eq!(snap_ok.overflow_events, 0);
        assert!(!snap_ok.had_overflow());

        let excess = vec![0.5f32; 200];
        let pushed = prod.push_nonblocking(&excess);
        assert_eq!(pushed, 128);
        let snap_overflow = metrics.snapshot();
        assert_eq!(snap_overflow.pushed_samples, 256);
        assert_eq!(snap_overflow.dropped_samples, 72);
        assert_eq!(snap_overflow.overflow_events, 1);
        assert!(snap_overflow.had_overflow());

        let mut drained = Vec::new();
        assert_eq!(cons.drain_all(&mut drained), 256);
        assert_eq!(&drained[..128], &within_cap[..]);
        assert_eq!(&drained[128..], &excess[..128]);
    }

    #[test]
    fn recovery_attempts_and_disconnect_flags_are_captured_in_snapshot() {
        let (_prod, _cons, metrics) = BoundedAudioRing::with_capacity(256);
        assert_eq!(metrics.snapshot().recovery_attempts, 0);

        metrics.record_recovery_attempt();
        metrics.record_recovery_attempt();
        metrics.device_error_count.fetch_add(1, Ordering::Relaxed);
        metrics.device_disconnected.store(true, Ordering::Release);

        let snap = metrics.snapshot();
        assert_eq!(snap.recovery_attempts, 2);
        assert_eq!(snap.device_error_count, 1);
        assert!(snap.device_disconnected);
        assert!(!snap.had_overflow());
    }
}
