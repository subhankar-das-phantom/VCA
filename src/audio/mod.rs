pub mod capture;
pub mod resampler;
pub mod ring_buffer;

pub use capture::{
    ActiveAudioCapture, AudioCaptureBackend, AudioDeviceInfo, CapturedAudio, CpalAudioCapture,
};
pub use resampler::{AudioFormatSpec, MonoResampler, downmix_to_mono_f32};
pub use ring_buffer::{BoundedAudioRing, CaptureCallbackMetrics, RingConsumer, RingProducer};

use thiserror::Error;

/// Errors returned by the audio capture, buffering, and resampling layer.
#[derive(Debug, Error)]
pub enum AudioError {
    #[error("no audio input device available on this system")]
    NoInputDevice,

    #[error("requested microphone '{0}' was not found")]
    DeviceNotFound(String),

    #[error("audio device disconnected or stream failed: {0}")]
    DeviceDisconnected(String),

    #[error("unsupported audio stream format: {0}")]
    UnsupportedFormat(String),

    #[error("resampling failed: {0}")]
    Resample(String),

    #[error("audio backend failure: {0}")]
    Backend(String),
}
