pub mod audio_output;
pub mod engine;
pub mod kokoro_tts;
pub mod model_manager;
pub mod onecore_tts;
pub mod tts;
pub mod vad;
pub mod worker;

pub use engine::{
    MoonshineOnnxEngine, ParakeetOnnxEngine, TinyAsrEngine, TranscriptionEngine,
    TranscriptionOutcome,
};
pub use model_manager::{
    ModelPaths, ModelStatus, download_default_models, inspect_models, resolve_ort_dll_path,
};
pub use tts::{LocalTtsController, TtsBackend, TtsPlaybackState, TtsStatusSnapshot, TtsVoiceInfo};
pub use vad::{
    EnergyVad, SileroVadBackend, SpeechVad, TinyAsrSileroVad, VadTrimConfig, VadTrimResult,
    trim_with_vad,
};
pub use worker::{SpeechJobOutcome, SpeechPipelineWorker};

use thiserror::Error;

/// Errors returned by the local VAD, model management, and Moonshine STT layer.
#[derive(Debug, Error)]
pub enum SpeechError {
    #[error("speech model files missing: {0}")]
    ModelsMissing(String),

    #[error("model initialization failed: {0}")]
    ModelInit(String),

    #[error("VAD processing failed: {0}")]
    VadFailure(String),

    #[error("speech inference failed: {0}")]
    InferenceFailure(String),

    #[error("speech job cancelled: {0}")]
    Cancelled(String),

    #[error("download failed: {0}")]
    Download(String),
}
