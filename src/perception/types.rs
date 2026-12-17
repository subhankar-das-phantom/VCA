use crate::safety::QuarantinedText;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Default maximum width or height accepted for local OCR captures (4K bound).
pub const DEFAULT_MAX_OCR_DIMENSION_PX: u32 = 3840;

/// Default maximum uncompressed BGRA buffer size (~32 MiB) accepted for local OCR.
pub const DEFAULT_MAX_OCR_BUFFER_BYTES: usize = 32 * 1024 * 1024;

/// Default maximum character budget returned by OCR text normalization.
pub const DEFAULT_MAX_OCR_TEXT_CHARS: usize = 4096;

/// Default OCR timeout in milliseconds before returning `OcrError::Timeout`.
pub const DEFAULT_OCR_TIMEOUT_MS: u64 = 2500;

/// Axis-aligned screen or window-relative rectangle in pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct ScreenRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl ScreenRect {
    pub const fn new(x: i32, y: i32, width: u32, height: u32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub const fn from_ltrb(left: i32, top: i32, right: i32, bottom: i32) -> Self {
        let width = if right > left {
            (right as i64 - left as i64) as u32
        } else {
            0
        };
        let height = if bottom > top {
            (bottom as i64 - top as i64) as u32
        } else {
            0
        };
        Self {
            x: left,
            y: top,
            width,
            height,
        }
    }

    pub const fn is_empty(&self) -> bool {
        self.width == 0 || self.height == 0
    }

    pub const fn right(&self) -> i32 {
        self.x.saturating_add(self.width as i32)
    }

    pub const fn bottom(&self) -> i32 {
        self.y.saturating_add(self.height as i32)
    }

    pub const fn area(&self) -> u64 {
        (self.width as u64).saturating_mul(self.height as u64)
    }

    pub const fn center(&self) -> (i32, i32) {
        (
            self.x.saturating_add((self.width / 2) as i32),
            self.y.saturating_add((self.height / 2) as i32),
        )
    }

    pub const fn contains_point(&self, px: i32, py: i32) -> bool {
        !self.is_empty() && px >= self.x && px < self.right() && py >= self.y && py < self.bottom()
    }

    pub const fn contains_rect(&self, inner: &ScreenRect) -> bool {
        !self.is_empty()
            && !inner.is_empty()
            && inner.x >= self.x
            && inner.y >= self.y
            && inner.right() <= self.right()
            && inner.bottom() <= self.bottom()
    }

    pub fn offset_by(&self, dx: i32, dy: i32) -> Self {
        Self {
            x: self.x.saturating_add(dx),
            y: self.y.saturating_add(dy),
            width: self.width,
            height: self.height,
        }
    }

    pub fn clamp_to(&self, bounds: &ScreenRect) -> Option<Self> {
        let left = self.x.max(bounds.x);
        let top = self.y.max(bounds.y);
        let right = self.right().min(bounds.right());
        let bottom = self.bottom().min(bounds.bottom());
        if right <= left || bottom <= top {
            None
        } else {
            Some(Self::from_ltrb(left, top, right, bottom))
        }
    }

    pub fn intersection(&self, other: &ScreenRect) -> Option<Self> {
        self.clamp_to(other)
    }

    pub fn iou(&self, other: &ScreenRect) -> f32 {
        let Some(inter) = self.intersection(other) else {
            return 0.0;
        };
        let inter_area = inter.area() as f64;
        let union_area = (self.area() as f64) + (other.area() as f64) - inter_area;
        if union_area <= 0.0 {
            0.0
        } else {
            (inter_area / union_area) as f32
        }
    }
}

/// Bounded resource and timeout limits enforced on screen capture & local OCR.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct OcrLimits {
    pub max_dimension_px: u32,
    pub max_buffer_bytes: usize,
    pub max_chars: usize,
    pub timeout_ms: u64,
}

impl Default for OcrLimits {
    fn default() -> Self {
        Self {
            max_dimension_px: DEFAULT_MAX_OCR_DIMENSION_PX,
            max_buffer_bytes: DEFAULT_MAX_OCR_BUFFER_BYTES,
            max_chars: DEFAULT_MAX_OCR_TEXT_CHARS,
            timeout_ms: DEFAULT_OCR_TIMEOUT_MS,
        }
    }
}

/// Explicit, permission-scoped target for single-shot screen capture.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum OcrCaptureTarget {
    /// Capture an explicit non-elevated visible window (or a sub-region clamped to its bounds).
    Window {
        hwnd: isize,
        region: Option<ScreenRect>,
    },
    /// Capture an explicitly authorized region on the active monitor/display.
    AuthorizedDisplayRegion {
        region: ScreenRect,
        expected_hwnd: Option<isize>,
    },
}

/// Bounded in-memory BGRA8 frame passed to the local OCR engine (never persisted or uploaded).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedFrame {
    pub width: u32,
    pub height: u32,
    pub stride_bytes: usize,
    pub bgra_pixels: Vec<u8>,
    pub origin_x: i32,
    pub origin_y: i32,
    pub dpi_scale_pct: u32,
    pub captured_at_epoch_ms: u64,
    pub window_hwnd: Option<isize>,
    pub window_title: String,
    pub process_name: String,
}

impl CapturedFrame {
    /// Bounding rectangle of the captured area in screen coordinates.
    pub fn source_rect(&self) -> ScreenRect {
        ScreenRect::new(self.origin_x, self.origin_y, self.width, self.height)
    }

    /// Validates image dimensions, stride integrity, and memory ceilings before OCR runs.
    pub fn validate(&self, limits: &OcrLimits) -> Result<(), OcrError> {
        if self.width == 0 || self.height == 0 || self.bgra_pixels.is_empty() {
            return Err(OcrError::EmptyImage);
        }
        let max_dim = limits.max_dimension_px.max(1);
        if self.width > max_dim || self.height > max_dim {
            return Err(OcrError::DimensionLimitExceeded {
                width: self.width,
                height: self.height,
                max_dim,
            });
        }
        let min_row_bytes = (self.width as usize)
            .checked_mul(4)
            .ok_or_else(|| OcrError::InvalidImageData("width*4 byte overflow".to_string()))?;
        if self.stride_bytes < min_row_bytes {
            return Err(OcrError::InvalidImageData(format!(
                "row stride {} is smaller than minimum BGRA row bytes {}",
                self.stride_bytes, min_row_bytes
            )));
        }
        let expected_bytes = self
            .stride_bytes
            .checked_mul(self.height as usize)
            .ok_or_else(|| OcrError::InvalidImageData("stride*height byte overflow".to_string()))?;
        if self.bgra_pixels.len() < expected_bytes {
            return Err(OcrError::InvalidImageData(format!(
                "pixel buffer truncated: got {} bytes, need at least {} bytes ({}x{}, stride {})",
                self.bgra_pixels.len(),
                expected_bytes,
                self.width,
                self.height,
                self.stride_bytes
            )));
        }
        let tight_bytes = min_row_bytes
            .checked_mul(self.height as usize)
            .ok_or_else(|| OcrError::InvalidImageData("tight buffer size overflow".to_string()))?;
        let max_bytes = limits.max_buffer_bytes.max(4);
        if tight_bytes > max_bytes || self.bgra_pixels.len() > max_bytes {
            return Err(OcrError::MemoryLimitExceeded {
                actual_bytes: tight_bytes.max(self.bgra_pixels.len()),
                max_bytes,
            });
        }
        Ok(())
    }

    /// Returns a tightly packed top-down BGRA pixel vector (`width * height * 4`).
    pub fn to_tight_bgra(&self, limits: &OcrLimits) -> Result<Vec<u8>, OcrError> {
        self.validate(limits)?;
        let row_bytes = (self.width as usize) * 4;
        if self.stride_bytes == row_bytes
            && self.bgra_pixels.len() == row_bytes * (self.height as usize)
        {
            return Ok(self.bgra_pixels.clone());
        }
        let mut out = Vec::with_capacity(row_bytes * (self.height as usize));
        for row in 0..(self.height as usize) {
            let start = row * self.stride_bytes;
            let end = start + row_bytes;
            out.extend_from_slice(&self.bgra_pixels[start..end]);
        }
        Ok(out)
    }
}

/// Word-level OCR detection with screen bounding box.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OcrWordSpan {
    pub text: String,
    pub rect: ScreenRect,
    pub line_index: usize,
}

/// Line-level OCR result with normalized text, bounding box, words, and optional confidence.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OcrLineResult {
    pub text: String,
    pub rect: ScreenRect,
    pub words: Vec<OcrWordSpan>,
    /// Confidence in `[0.0, 1.0]` when supplied by the backend (`Windows.Media.Ocr` leaves `None`).
    pub confidence: Option<f32>,
}

/// Structured output returned by a local OCR recognizer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OcrResult {
    pub text: String,
    pub lines: Vec<OcrLineResult>,
    pub source_rect: ScreenRect,
    pub captured_at_epoch_ms: u64,
    pub window_hwnd: Option<isize>,
    pub window_title: String,
    pub process_name: String,
    pub language_tag: String,
    pub elapsed_ms: f64,
}

/// Provenance tag distinguishing UIA vs local OCR perception items.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PerceptionSource {
    UiAutomation,
    LocalOcr,
}

impl PerceptionSource {
    pub fn label(self) -> &'static str {
        match self {
            Self::UiAutomation => "uia",
            Self::LocalOcr => "ocr",
        }
    }
}

/// One unified screen perception element merged from UIA or local OCR.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PerceivedItem {
    pub source: PerceptionSource,
    pub text: String,
    pub rect: Option<ScreenRect>,
    pub kind_label: String,
    pub is_interactive: bool,
    pub confidence: Option<f32>,
    pub window_hwnd: Option<isize>,
}

/// Strategy controlling when OCR supplements or falls back behind UI Automation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OcrFallbackPolicy {
    /// Run UIA first and invoke local OCR only when UIA yields insufficient readable text/controls.
    #[default]
    FallbackWhenInsufficient,
    /// Query both UIA and OCR and deduplicate merged items carefully (for visual/canvas windows).
    HybridSupplement,
    /// UIA only (skip screen capture and OCR).
    UiaOnly,
}

/// Unified, strictly quarantined perception snapshot across UIA and local OCR.
#[derive(Debug, Clone, PartialEq)]
pub struct UnifiedPerceptionSnapshot {
    pub window_hwnd: Option<isize>,
    pub window_title: String,
    pub process_name: String,
    pub uia_item_count: usize,
    pub ocr_item_count: usize,
    pub used_ocr_fallback: bool,
    pub items: Vec<PerceivedItem>,
    pub merged_text: String,
    pub quarantined: QuarantinedText,
    pub elapsed_ms: f64,
}

/// Structured errors for explicit local screen capture & OCR.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum OcrError {
    #[error("captured image for OCR is empty")]
    EmptyImage,

    #[error("invalid image data for OCR: {0}")]
    InvalidImageData(String),

    #[error("image dimensions {width}x{height} exceed local OCR maximum {max_dim}px per side")]
    DimensionLimitExceeded {
        width: u32,
        height: u32,
        max_dim: u32,
    },

    #[error("image buffer size {actual_bytes} bytes exceeds local OCR budget {max_bytes} bytes")]
    MemoryLimitExceeded {
        actual_bytes: usize,
        max_bytes: usize,
    },

    #[error("screen capture for OCR denied: {0}")]
    PermissionDenied(String),

    #[error(
        "target window '{0}' is elevated (Administrator); Win32 UIPI blocks non-elevated capture/OCR"
    )]
    ElevatedTargetBlocked(String),

    #[error("target window unavailable for OCR: {0}")]
    WindowUnavailable(String),

    #[error("local OCR engine initialization failed: {0}")]
    InitFailed(String),

    #[error("local OCR text recognition failed: {0}")]
    RecognitionFailed(String),

    #[error("local OCR timed out after {timeout_ms} ms")]
    Timeout { timeout_ms: u64 },

    #[error("local OCR cancelled: {0}")]
    Cancelled(String),
}
