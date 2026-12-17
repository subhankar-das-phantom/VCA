pub mod fusion;
pub mod ocr;
pub mod types;

pub use fusion::{PerceptionTargetMeta, fuse_uia_and_ocr, should_invoke_ocr};
pub use ocr::{
    ScreenOcrBackend, find_ocr_target_candidates, normalize_ocr_text, quarantine_ocr_result,
};
pub use types::{
    CapturedFrame, DEFAULT_MAX_OCR_BUFFER_BYTES, DEFAULT_MAX_OCR_DIMENSION_PX,
    DEFAULT_MAX_OCR_TEXT_CHARS, DEFAULT_OCR_TIMEOUT_MS, OcrCaptureTarget, OcrError,
    OcrFallbackPolicy, OcrLimits, OcrLineResult, OcrResult, OcrWordSpan, PerceivedItem,
    PerceptionSource, ScreenRect, UnifiedPerceptionSnapshot,
};
