use crate::execution::cancellation::TaskToken;
use crate::perception::ocr::{ScreenOcrBackend, normalize_ocr_text};
use crate::perception::types::{
    CapturedFrame, OcrError, OcrLimits, OcrLineResult, OcrResult, OcrWordSpan, ScreenRect,
};
use std::sync::Mutex;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::Graphics::Imaging::{BitmapAlphaMode, BitmapPixelFormat, SoftwareBitmap};
use windows::Media::Ocr::OcrEngine;
use windows::Security::Cryptography::CryptographicBuffer;
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize};

const ASYNC_STATUS_STARTED: i32 = 0;
const ASYNC_STATUS_COMPLETED: i32 = 1;
const ASYNC_STATUS_CANCELED: i32 = 2;

struct OcrWorkerRequest {
    frame: CapturedFrame,
    limits: OcrLimits,
    token: Option<TaskToken>,
    reply: mpsc::Sender<Result<OcrResult, OcrError>>,
}

/// Isolated WinRT Multi-Threaded Apartment worker owning `Windows.Media.Ocr::OcrEngine`.
#[derive(Debug)]
pub struct WindowsOcrWorker {
    tx: Mutex<Option<mpsc::SyncSender<OcrWorkerRequest>>>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl WindowsOcrWorker {
    pub fn new() -> Result<Self, OcrError> {
        let (tx, rx) = mpsc::sync_channel::<OcrWorkerRequest>(4);
        let (init_tx, init_rx) = mpsc::sync_channel::<Result<(), OcrError>>(1);

        let handle = std::thread::Builder::new()
            .name("vca-ocr-mta".to_string())
            .spawn(move || {
                // Initialize WinRT as MTA on this dedicated thread so IAsyncOperation completion
                // never depends on a single-threaded UI message pump.
                let ro_init = unsafe { RoInitialize(RO_INIT_MULTITHREADED) };
                if let Err(err) = ro_init {
                    let _ = init_tx.send(Err(OcrError::InitFailed(format!(
                        "RoInitialize(RO_INIT_MULTITHREADED) failed: {err}"
                    ))));
                    return;
                }
                let _ = init_tx.send(Ok(()));

                let mut cached_engine: Option<OcrEngine> = None;

                while let Ok(req) = rx.recv() {
                    let res = recognize_on_mta(
                        &mut cached_engine,
                        &req.frame,
                        &req.limits,
                        req.token.as_ref(),
                    );
                    let _ = req.reply.send(res);
                }

                drop(cached_engine);
                unsafe { RoUninitialize() };
            })
            .map_err(|err| OcrError::InitFailed(format!("failed to spawn vca-ocr-mta: {err}")))?;

        match init_rx.recv_timeout(Duration::from_secs(3)) {
            Ok(Ok(())) => Ok(Self {
                tx: Mutex::new(Some(tx)),
                thread: Mutex::new(Some(handle)),
            }),
            Ok(Err(err)) => {
                drop(tx);
                let _ = handle.join();
                Err(err)
            }
            Err(_) => Err(OcrError::InitFailed(
                "timed out waiting for vca-ocr-mta startup".to_string(),
            )),
        }
    }
}

impl Drop for WindowsOcrWorker {
    fn drop(&mut self) {
        if let Ok(mut slot) = self.tx.lock() {
            let _ = slot.take();
        }
        if let Ok(mut handle_slot) = self.thread.lock()
            && let Some(handle) = handle_slot.take()
        {
            let _ = handle.join();
        }
    }
}

impl ScreenOcrBackend for WindowsOcrWorker {
    fn engine_name(&self) -> &'static str {
        "windows-media-ocr"
    }

    fn recognize_frame(
        &self,
        frame: &CapturedFrame,
        limits: &OcrLimits,
        token: Option<&TaskToken>,
    ) -> Result<OcrResult, OcrError> {
        if token.is_some_and(TaskToken::is_stale) {
            return Err(OcrError::Cancelled(
                "local OCR cancelled before dispatch".to_string(),
            ));
        }
        frame.validate(limits)?;

        let (reply_tx, reply_rx) = mpsc::channel();
        let req = OcrWorkerRequest {
            frame: frame.clone(),
            limits: *limits,
            token: token.cloned(),
            reply: reply_tx,
        };

        let tx_clone = self
            .tx
            .lock()
            .map_err(|_| OcrError::InitFailed("OCR worker channel poisoned".to_string()))?
            .clone()
            .ok_or_else(|| OcrError::InitFailed("OCR worker is shut down".to_string()))?;

        tx_clone
            .try_send(req)
            .map_err(|_| OcrError::InitFailed("OCR worker queue full".to_string()))?;

        let timeout = Duration::from_millis(limits.timeout_ms.clamp(150, 15_000));
        let deadline = Instant::now() + timeout;
        loop {
            if token.is_some_and(TaskToken::is_stale) {
                return Err(OcrError::Cancelled(
                    "local OCR cancelled while awaiting result".to_string(),
                ));
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(OcrError::Timeout {
                    timeout_ms: limits.timeout_ms,
                });
            }
            let slice = deadline
                .saturating_duration_since(now)
                .min(Duration::from_millis(25));
            match reply_rx.recv_timeout(slice) {
                Ok(res) => return res,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(OcrError::RecognitionFailed(
                        "OCR worker disconnected before replying".to_string(),
                    ));
                }
            }
        }
    }
}

fn recognize_on_mta(
    cached_engine: &mut Option<OcrEngine>,
    frame: &CapturedFrame,
    limits: &OcrLimits,
    token: Option<&TaskToken>,
) -> Result<OcrResult, OcrError> {
    let start = Instant::now();
    if token.is_some_and(TaskToken::is_stale) {
        return Err(OcrError::Cancelled(
            "cancelled at OCR worker entry".to_string(),
        ));
    }

    let tight_pixels = frame.to_tight_bgra(limits)?;
    let win_max_dim = OcrEngine::MaxImageDimension().unwrap_or(limits.max_dimension_px);
    if frame.width > win_max_dim || frame.height > win_max_dim {
        return Err(OcrError::DimensionLimitExceeded {
            width: frame.width,
            height: frame.height,
            max_dim: win_max_dim,
        });
    }

    let engine = match cached_engine {
        Some(existing) => existing.clone(),
        None => {
            let created = OcrEngine::TryCreateFromUserProfileLanguages().map_err(|err| {
                OcrError::InitFailed(format!(
                    "Windows.Media.Ocr engine unavailable for user profile languages: {err}"
                ))
            })?;
            *cached_engine = Some(created.clone());
            created
        }
    };

    let language_tag = engine
        .RecognizerLanguage()
        .and_then(|lang| lang.LanguageTag())
        .map(|s| s.to_string_lossy())
        .unwrap_or_else(|_| "unknown".to_string());

    let ibuffer = CryptographicBuffer::CreateFromByteArray(&tight_pixels).map_err(|err| {
        OcrError::RecognitionFailed(format!("CryptographicBuffer allocation failed: {err}"))
    })?;
    let bitmap = SoftwareBitmap::CreateCopyWithAlphaFromBuffer(
        &ibuffer,
        BitmapPixelFormat::Bgra8,
        frame.width as i32,
        frame.height as i32,
        BitmapAlphaMode::Ignore,
    )
    .map_err(|err| OcrError::RecognitionFailed(format!("SoftwareBitmap creation failed: {err}")))?;

    let async_op = engine.RecognizeAsync(&bitmap).map_err(|err| {
        OcrError::RecognitionFailed(format!("OcrEngine::RecognizeAsync failed: {err}"))
    })?;

    let timeout_ms = limits.timeout_ms.clamp(150, 15_000);
    let deadline = start + Duration::from_millis(timeout_ms);

    loop {
        if token.is_some_and(TaskToken::is_stale) {
            let _ = async_op.Cancel();
            return Err(OcrError::Cancelled(
                "local OCR cancelled mid-recognition".to_string(),
            ));
        }
        let status = async_op.Status().map_err(|err| {
            OcrError::RecognitionFailed(format!("OcrEngine async status error: {err}"))
        })?;
        match status.0 {
            ASYNC_STATUS_STARTED => {
                if Instant::now() >= deadline {
                    let _ = async_op.Cancel();
                    return Err(OcrError::Timeout { timeout_ms });
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            ASYNC_STATUS_COMPLETED => break,
            ASYNC_STATUS_CANCELED => {
                return Err(OcrError::Cancelled("Windows OCR task canceled".to_string()));
            }
            _ => {
                return Err(OcrError::RecognitionFailed(
                    "Windows OCR async operation failed".to_string(),
                ));
            }
        }
    }

    let win_result = async_op
        .GetResults()
        .map_err(|err| OcrError::RecognitionFailed(format!("OCR GetResults failed: {err}")))?;

    let win_lines = win_result
        .Lines()
        .map_err(|err| OcrError::RecognitionFailed(format!("OCR Lines() failed: {err}")))?;
    let line_count = win_lines.Size().unwrap_or(0);

    let mut lines: Vec<OcrLineResult> = Vec::with_capacity(line_count as usize);
    let mut raw_text_lines: Vec<String> = Vec::with_capacity(line_count as usize);

    for idx in 0..line_count {
        if token.is_some_and(TaskToken::is_stale) {
            return Err(OcrError::Cancelled(
                "OCR cancelled while reading lines".to_string(),
            ));
        }
        let Ok(win_line) = win_lines.GetAt(idx) else {
            continue;
        };
        let line_text = win_line
            .Text()
            .map(|h| normalize_ocr_text(&h.to_string_lossy(), 1024))
            .unwrap_or_default();
        if line_text.is_empty() {
            continue;
        }

        let mut words_out: Vec<OcrWordSpan> = Vec::new();
        let mut union_left: Option<i32> = None;
        let mut union_top: Option<i32> = None;
        let mut union_right: Option<i32> = None;
        let mut union_bottom: Option<i32> = None;

        if let Ok(win_words) = win_line.Words() {
            let word_count = win_words.Size().unwrap_or(0);
            words_out.reserve(word_count as usize);
            for w_idx in 0..word_count {
                let Ok(win_word) = win_words.GetAt(w_idx) else {
                    continue;
                };
                let w_text = win_word
                    .Text()
                    .map(|h| normalize_ocr_text(&h.to_string_lossy(), 256))
                    .unwrap_or_default();
                if w_text.is_empty() {
                    continue;
                }
                if let Ok(r) = win_word.BoundingRect() {
                    let screen_rect = ScreenRect::new(
                        frame.origin_x.saturating_add(r.X.floor() as i32),
                        frame.origin_y.saturating_add(r.Y.floor() as i32),
                        r.Width.ceil().max(0.0) as u32,
                        r.Height.ceil().max(0.0) as u32,
                    );
                    union_left = Some(union_left.map_or(screen_rect.x, |l| l.min(screen_rect.x)));
                    union_top = Some(union_top.map_or(screen_rect.y, |t| t.min(screen_rect.y)));
                    union_right = Some(
                        union_right.map_or(screen_rect.right(), |rb| rb.max(screen_rect.right())),
                    );
                    union_bottom = Some(
                        union_bottom
                            .map_or(screen_rect.bottom(), |bb| bb.max(screen_rect.bottom())),
                    );
                    words_out.push(OcrWordSpan {
                        text: w_text,
                        rect: screen_rect,
                        line_index: lines.len(),
                    });
                }
            }
        }

        let line_rect = match (union_left, union_top, union_right, union_bottom) {
            (Some(l), Some(t), Some(r), Some(b)) => ScreenRect::from_ltrb(l, t, r, b),
            _ => frame.source_rect(),
        };
        raw_text_lines.push(line_text.clone());
        lines.push(OcrLineResult {
            text: line_text,
            rect: line_rect,
            words: words_out,
            // Windows.Media.Ocr does not expose numeric word confidence scores.
            confidence: None,
        });
    }

    let normalized_text = if raw_text_lines.is_empty() {
        win_result
            .Text()
            .map(|h| normalize_ocr_text(&h.to_string_lossy(), limits.max_chars))
            .unwrap_or_default()
    } else {
        normalize_ocr_text(&raw_text_lines.join("\n"), limits.max_chars)
    };

    Ok(OcrResult {
        text: normalized_text,
        lines,
        source_rect: frame.source_rect(),
        captured_at_epoch_ms: frame.captured_at_epoch_ms,
        window_hwnd: frame.window_hwnd,
        window_title: frame.window_title.clone(),
        process_name: frame.process_name.clone(),
        language_tag,
        elapsed_ms: start.elapsed().as_secs_f64() * 1000.0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::automation::windows::capture::render_synthetic_text_bitmap;

    #[test]
    fn windows_media_ocr_recognizes_synthetic_rendered_text_and_coordinates() {
        let frame =
            render_synthetic_text_bitmap(&["Save Changes", "Rust UI Automation Status"], 720, 220);
        let worker = WindowsOcrWorker::new().expect("WindowsOcrWorker initialized");
        let res = worker
            .recognize_frame(&frame, &OcrLimits::default(), None)
            .expect("Windows.Media.Ocr recognition succeeded");

        let lower = res.text.to_ascii_lowercase();
        assert!(
            lower.contains("save") && lower.contains("changes"),
            "expected OCR text to contain 'Save Changes', got: {:?}",
            res.text
        );
        assert!(
            lower.contains("rust"),
            "expected OCR text to contain 'Rust', got: {:?}",
            res.text
        );
        assert!(!res.lines.is_empty());
        assert!(
            res.lines
                .iter()
                .all(|l| frame.source_rect().contains_rect(&l.rect) || l.rect.x >= frame.origin_x),
            "OCR line rects must map relative to frame origin"
        );
    }
}
