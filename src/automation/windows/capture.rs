use crate::automation::platform::WindowInfo;
use crate::execution::cancellation::TaskToken;
use crate::perception::types::{CapturedFrame, OcrError, OcrLimits, ScreenRect};
use std::time::{SystemTime, UNIX_EPOCH};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CreateCompatibleDC, CreateDIBSection,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, GetWindowDC, HDC, HGDIOBJ, ReleaseDC, SRCCOPY,
    SelectObject,
};
use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetWindowRect, IsIconic, IsWindow, IsWindowVisible,
};

const PW_RENDERFULLCONTENT: PRINT_WINDOW_FLAGS = PRINT_WINDOW_FLAGS(2);

struct DcReleaseGuard {
    hwnd: Option<HWND>,
    hdc: HDC,
}

impl Drop for DcReleaseGuard {
    fn drop(&mut self) {
        if !self.hdc.0.is_null() {
            unsafe {
                let _ = ReleaseDC(self.hwnd, self.hdc);
            }
        }
    }
}

struct CompatDcGuard(HDC);

impl Drop for CompatDcGuard {
    fn drop(&mut self) {
        if !self.0.0.is_null() {
            unsafe {
                let _ = DeleteDC(self.0);
            }
        }
    }
}

struct SelectedObjectGuard {
    hdc: HDC,
    old_obj: HGDIOBJ,
    owned_bmp: HGDIOBJ,
}

impl Drop for SelectedObjectGuard {
    fn drop(&mut self) {
        unsafe {
            if !self.hdc.0.is_null() && !self.old_obj.0.is_null() {
                let _ = SelectObject(self.hdc, self.old_obj);
            }
            if !self.owned_bmp.0.is_null() {
                let _ = DeleteObject(self.owned_bmp);
            }
        }
    }
}

fn current_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn check_token(token: Option<&TaskToken>, stage: &str) -> Result<(), OcrError> {
    if token.is_some_and(TaskToken::is_stale) {
        Err(OcrError::Cancelled(format!(
            "OCR capture cancelled at '{stage}'"
        )))
    } else {
        Ok(())
    }
}

/// Validates and captures a single visible, non-elevated Win32 window (or explicit sub-region)
/// into a bounded in-memory BGRA8 frame.
pub fn capture_window_frame(
    win: &WindowInfo,
    region: Option<ScreenRect>,
    limits: &OcrLimits,
    token: Option<&TaskToken>,
) -> Result<CapturedFrame, OcrError> {
    check_token(token, "pre_capture")?;
    if win.is_elevated {
        return Err(OcrError::ElevatedTargetBlocked(win.title.clone()));
    }
    if !win.is_visible || win.is_minimized {
        return Err(OcrError::WindowUnavailable(format!(
            "window '{}' is hidden or minimized",
            win.title
        )));
    }

    let hwnd = HWND(win.hwnd as *mut core::ffi::c_void);
    if !unsafe { IsWindow(Some(hwnd)) }.as_bool()
        || !unsafe { IsWindowVisible(hwnd) }.as_bool()
        || unsafe { IsIconic(hwnd) }.as_bool()
    {
        return Err(OcrError::WindowUnavailable(format!(
            "HWND {} is closed, hidden, or minimized",
            win.hwnd
        )));
    }

    let mut rect = RECT::default();
    unsafe { GetWindowRect(hwnd, &mut rect) }.map_err(|err| {
        OcrError::WindowUnavailable(format!("GetWindowRect failed for HWND {}: {err}", win.hwnd))
    })?;
    let win_rect = ScreenRect::from_ltrb(rect.left, rect.top, rect.right, rect.bottom);
    if win_rect.is_empty() {
        return Err(OcrError::EmptyImage);
    }

    let target_rect = match region {
        Some(req) if req.is_empty() => return Err(OcrError::EmptyImage),
        Some(req) => req.clamp_to(&win_rect).ok_or_else(|| {
            OcrError::PermissionDenied(
                "requested capture region does not intersect target window bounds".to_string(),
            )
        })?,
        None => win_rect,
    };

    let max_dim = limits.max_dimension_px.max(1);
    if win_rect.width > max_dim || win_rect.height > max_dim {
        return Err(OcrError::DimensionLimitExceeded {
            width: win_rect.width,
            height: win_rect.height,
            max_dim,
        });
    }
    let full_bytes = (win_rect.width as usize)
        .checked_mul(4)
        .and_then(|row| row.checked_mul(win_rect.height as usize))
        .ok_or_else(|| OcrError::InvalidImageData("capture byte size overflow".to_string()))?;
    if full_bytes > limits.max_buffer_bytes.max(4) {
        return Err(OcrError::MemoryLimitExceeded {
            actual_bytes: full_bytes,
            max_bytes: limits.max_buffer_bytes.max(4),
        });
    }

    let dpi = unsafe { GetDpiForWindow(hwnd) };
    let dpi_scale_pct = if dpi > 0 { (dpi * 100) / 96 } else { 100 };

    check_token(token, "gdi_alloc")?;
    let raw_win_dc = unsafe { GetWindowDC(Some(hwnd)) };
    if raw_win_dc.0.is_null() {
        return Err(OcrError::RecognitionFailed(format!(
            "GetWindowDC returned null for HWND {}",
            win.hwnd
        )));
    }
    let win_dc = DcReleaseGuard {
        hwnd: Some(hwnd),
        hdc: raw_win_dc,
    };

    let full_pixels = capture_dc_or_print_window(hwnd, win_dc.hdc, &win_rect)?;

    check_token(token, "post_capture")?;
    let captured_at_epoch_ms = current_epoch_ms();

    let (crop_pixels, out_w, out_h, out_x, out_y) = if target_rect == win_rect {
        (
            full_pixels,
            win_rect.width,
            win_rect.height,
            win_rect.x,
            win_rect.y,
        )
    } else {
        let crop_x = (target_rect.x - win_rect.x).max(0) as usize;
        let crop_y = (target_rect.y - win_rect.y).max(0) as usize;
        let crop_w = target_rect.width as usize;
        let crop_h = target_rect.height as usize;
        let full_row = (win_rect.width as usize) * 4;
        let crop_row = crop_w * 4;
        let mut cropped = Vec::with_capacity(crop_row * crop_h);
        for row in 0..crop_h {
            let src_start = (crop_y + row) * full_row + crop_x * 4;
            let src_end = src_start + crop_row;
            cropped.extend_from_slice(&full_pixels[src_start..src_end]);
        }
        (
            cropped,
            target_rect.width,
            target_rect.height,
            target_rect.x,
            target_rect.y,
        )
    };

    let frame = CapturedFrame {
        width: out_w,
        height: out_h,
        stride_bytes: (out_w as usize) * 4,
        bgra_pixels: crop_pixels,
        origin_x: out_x,
        origin_y: out_y,
        dpi_scale_pct,
        captured_at_epoch_ms,
        window_hwnd: Some(win.hwnd),
        window_title: win.title.clone(),
        process_name: win.process_name.clone(),
    };
    frame.validate(limits)?;
    Ok(frame)
}

/// Captures an explicitly authorized bounded desktop region when user permission is provided.
/// Never captures an unbounded desktop continuously and rejects elevated active windows.
pub fn capture_authorized_region(
    region: ScreenRect,
    foreground_window: Option<&WindowInfo>,
    limits: &OcrLimits,
    token: Option<&TaskToken>,
) -> Result<CapturedFrame, OcrError> {
    check_token(token, "pre_region_capture")?;
    if region.is_empty() {
        return Err(OcrError::EmptyImage);
    }
    if let Some(fg) = foreground_window
        && fg.is_elevated
    {
        return Err(OcrError::ElevatedTargetBlocked(fg.title.clone()));
    }

    let max_dim = limits.max_dimension_px.max(1);
    if region.width > max_dim || region.height > max_dim {
        return Err(OcrError::DimensionLimitExceeded {
            width: region.width,
            height: region.height,
            max_dim,
        });
    }
    let bytes = (region.width as usize)
        .checked_mul(4)
        .and_then(|r| r.checked_mul(region.height as usize))
        .ok_or_else(|| OcrError::InvalidImageData("region byte size overflow".to_string()))?;
    if bytes > limits.max_buffer_bytes.max(4) {
        return Err(OcrError::MemoryLimitExceeded {
            actual_bytes: bytes,
            max_bytes: limits.max_buffer_bytes.max(4),
        });
    }

    let screen_dc_raw = unsafe { GetDC(None) };
    if screen_dc_raw.0.is_null() {
        return Err(OcrError::RecognitionFailed(
            "GetDC(None) returned null".to_string(),
        ));
    }
    let screen_dc = DcReleaseGuard {
        hwnd: None,
        hdc: screen_dc_raw,
    };

    let mem_dc_raw = unsafe { CreateCompatibleDC(Some(screen_dc.hdc)) };
    if mem_dc_raw.0.is_null() {
        return Err(OcrError::RecognitionFailed(
            "CreateCompatibleDC failed".to_string(),
        ));
    }
    let mem_dc = CompatDcGuard(mem_dc_raw);

    let (hbmp, bits_ptr) = create_top_down_dib(screen_dc.hdc, region.width, region.height)?;
    let old_obj = unsafe { SelectObject(mem_dc.0, hbmp) };
    let _sel = SelectedObjectGuard {
        hdc: mem_dc.0,
        old_obj,
        owned_bmp: hbmp,
    };

    unsafe {
        BitBlt(
            mem_dc.0,
            0,
            0,
            region.width as i32,
            region.height as i32,
            Some(screen_dc.hdc),
            region.x,
            region.y,
            SRCCOPY,
        )
    }
    .map_err(|err| OcrError::RecognitionFailed(format!("BitBlt region capture failed: {err}")))?;

    check_token(token, "post_region_capture")?;
    let pixels = unsafe { std::slice::from_raw_parts(bits_ptr, bytes) }.to_vec();

    let (hwnd_opt, title, proc_name) = match foreground_window {
        Some(w) => (Some(w.hwnd), w.title.clone(), w.process_name.clone()),
        None => (None, "Authorized Region".to_string(), "desktop".to_string()),
    };

    let frame = CapturedFrame {
        width: region.width,
        height: region.height,
        stride_bytes: (region.width as usize) * 4,
        bgra_pixels: pixels,
        origin_x: region.x,
        origin_y: region.y,
        dpi_scale_pct: 100,
        captured_at_epoch_ms: current_epoch_ms(),
        window_hwnd: hwnd_opt,
        window_title: title,
        process_name: proc_name,
    };
    frame.validate(limits)?;
    Ok(frame)
}

fn capture_dc_or_print_window(
    hwnd: HWND,
    win_dc: HDC,
    win_rect: &ScreenRect,
) -> Result<Vec<u8>, OcrError> {
    let width = win_rect.width;
    let height = win_rect.height;
    let mem_dc_raw = unsafe { CreateCompatibleDC(Some(win_dc)) };
    if mem_dc_raw.0.is_null() {
        return Err(OcrError::RecognitionFailed(
            "CreateCompatibleDC failed".to_string(),
        ));
    }
    let mem_dc = CompatDcGuard(mem_dc_raw);

    let (hbmp, bits_ptr) = create_top_down_dib(win_dc, width, height)?;
    let old_obj = unsafe { SelectObject(mem_dc.0, hbmp) };
    let _sel = SelectedObjectGuard {
        hdc: mem_dc.0,
        old_obj,
        owned_bmp: hbmp,
    };

    let bytes = (width as usize) * (height as usize) * 4;
    let printed = unsafe { PrintWindow(hwnd, mem_dc.0, PW_RENDERFULLCONTENT) }.as_bool();
    let mut pixels = unsafe { std::slice::from_raw_parts(bits_ptr, bytes) }.to_vec();

    if !printed || is_uniform_bgra(&pixels) {
        if unsafe {
            BitBlt(
                mem_dc.0,
                0,
                0,
                width as i32,
                height as i32,
                Some(win_dc),
                0,
                0,
                SRCCOPY,
            )
        }
        .is_ok()
        {
            pixels = unsafe { std::slice::from_raw_parts(bits_ptr, bytes) }.to_vec();
        } else if !printed {
            return Err(OcrError::RecognitionFailed(
                "PrintWindow and BitBlt both failed".to_string(),
            ));
        }

        // Modern XAML / DirectComposition surfaces may only composite onto the DWM screen DC.
        // Fall back to desktop BitBlt STRICTLY within `win_rect` and ONLY when `hwnd` is foreground.
        if is_uniform_bgra(&pixels) && unsafe { GetForegroundWindow() } == hwnd {
            let screen_raw = unsafe { GetDC(None) };
            if !screen_raw.0.is_null() {
                let screen_dc = DcReleaseGuard {
                    hwnd: None,
                    hdc: screen_raw,
                };
                if unsafe {
                    BitBlt(
                        mem_dc.0,
                        0,
                        0,
                        width as i32,
                        height as i32,
                        Some(screen_dc.hdc),
                        win_rect.x,
                        win_rect.y,
                        SRCCOPY,
                    )
                }
                .is_ok()
                {
                    pixels = unsafe { std::slice::from_raw_parts(bits_ptr, bytes) }.to_vec();
                }
            }
        }
    }

    Ok(pixels)
}

/// Samples up to 512 pixels to detect blank/uniform frames produced by unrendered DComp surfaces.
pub(crate) fn is_uniform_bgra(pixels: &[u8]) -> bool {
    if pixels.len() < 4 {
        return true;
    }
    let pixel_count = pixels.len() / 4;
    let step = (pixel_count / 512).max(1);
    let first = [pixels[0], pixels[1], pixels[2]];
    for idx in (0..pixel_count).step_by(step) {
        let off = idx * 4;
        if [pixels[off], pixels[off + 1], pixels[off + 2]] != first {
            return false;
        }
    }
    true
}

fn create_top_down_dib(
    hdc: HDC,
    width: u32,
    height: u32,
) -> Result<(HGDIOBJ, *const u8), OcrError> {
    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width as i32,
            // Negative height allocates a top-down DIB matching WinRT SoftwareBitmap row order.
            biHeight: -(height as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits_ptr: *mut core::ffi::c_void = std::ptr::null_mut();
    let hbmp = unsafe { CreateDIBSection(Some(hdc), &bmi, DIB_RGB_COLORS, &mut bits_ptr, None, 0) }
        .map_err(|err| OcrError::RecognitionFailed(format!("CreateDIBSection failed: {err}")))?;
    if bits_ptr.is_null() {
        unsafe {
            let _ = DeleteObject(HGDIOBJ(hbmp.0));
        }
        return Err(OcrError::RecognitionFailed(
            "CreateDIBSection returned null pixel pointer".to_string(),
        ));
    }
    Ok((HGDIOBJ(hbmp.0), bits_ptr as *const u8))
}

/// Renders synthetic black text lines onto a crisp white BGRA8 buffer strictly in RAM via Win32 GDI.
/// Used for offline & live `Windows.Media.Ocr` verification without manipulating user windows.
pub fn render_synthetic_text_bitmap(lines: &[&str], width: u32, height: u32) -> CapturedFrame {
    use crate::automation::windows::to_wide_null;
    use windows::Win32::Foundation::COLORREF;
    use windows::Win32::Graphics::Gdi::{
        CLIP_DEFAULT_PRECIS, CreateFontW, CreateSolidBrush, DEFAULT_CHARSET, DEFAULT_PITCH,
        DEFAULT_QUALITY, DT_LEFT, DT_WORDBREAK, DrawTextW, FF_SWISS, FW_SEMIBOLD, FillRect,
        OUT_DEFAULT_PRECIS, SetBkColor, SetBkMode, SetTextColor, TRANSPARENT,
    };

    let w = width.max(120);
    let h = height.max(80);
    let screen_dc_raw = unsafe { GetDC(None) };
    let screen_dc = DcReleaseGuard {
        hwnd: None,
        hdc: screen_dc_raw,
    };
    let mem_dc = CompatDcGuard(unsafe { CreateCompatibleDC(Some(screen_dc.hdc)) });
    let (hbmp, bits_ptr) = create_top_down_dib(screen_dc.hdc, w, h).expect("synthetic DIB");
    let old_obj = unsafe { SelectObject(mem_dc.0, hbmp) };
    let _sel = SelectedObjectGuard {
        hdc: mem_dc.0,
        old_obj,
        owned_bmp: hbmp,
    };

    let bg_brush = unsafe { CreateSolidBrush(COLORREF(0x00FF_FFFF)) };
    let full_rect = RECT {
        left: 0,
        top: 0,
        right: w as i32,
        bottom: h as i32,
    };
    unsafe {
        let _ = FillRect(mem_dc.0, &full_rect, bg_brush);
        let _ = DeleteObject(HGDIOBJ(bg_brush.0));
    }

    let font_face = to_wide_null("Segoe UI");
    let hfont = unsafe {
        CreateFontW(
            -32,
            0,
            0,
            0,
            FW_SEMIBOLD.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            DEFAULT_QUALITY,
            (DEFAULT_PITCH.0 | FF_SWISS.0) as u32,
            windows::core::PCWSTR(font_face.as_ptr()),
        )
    };
    let old_font = if !hfont.0.is_null() {
        Some(unsafe { SelectObject(mem_dc.0, HGDIOBJ(hfont.0)) })
    } else {
        None
    };

    unsafe {
        let _ = SetBkMode(mem_dc.0, TRANSPARENT);
        let _ = SetBkColor(mem_dc.0, COLORREF(0x00FF_FFFF));
        let _ = SetTextColor(mem_dc.0, COLORREF(0x0010_1010));
    }

    let mut y = 20i32;
    for line in lines {
        let mut wide: Vec<u16> = line.encode_utf16().collect();
        let mut draw_rect = RECT {
            left: 24,
            top: y,
            right: (w as i32).saturating_sub(24),
            bottom: (h as i32).saturating_sub(16),
        };
        unsafe {
            let _ = DrawTextW(mem_dc.0, &mut wide, &mut draw_rect, DT_LEFT | DT_WORDBREAK);
        }
        y = y.saturating_add(44);
    }

    if let Some(prev) = old_font {
        unsafe {
            let _ = SelectObject(mem_dc.0, prev);
            let _ = DeleteObject(HGDIOBJ(hfont.0));
        }
    }

    let bytes = (w as usize) * (h as usize) * 4;
    let pixels = unsafe { std::slice::from_raw_parts(bits_ptr, bytes) }.to_vec();
    CapturedFrame {
        width: w,
        height: h,
        stride_bytes: (w as usize) * 4,
        bgra_pixels: pixels,
        origin_x: 100,
        origin_y: 200,
        dpi_scale_pct: 100,
        captured_at_epoch_ms: current_epoch_ms(),
        window_hwnd: Some(9001),
        window_title: "Synthetic OCR Bitmap".to_string(),
        process_name: "synthetic.exe".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_uniform_bgra_distinguishes_blank_vs_rendered_pixels() {
        let blank = vec![0u8; 400];
        assert!(is_uniform_bgra(&blank));
        let solid_white = [255u8, 255, 255, 255].repeat(100);
        assert!(is_uniform_bgra(&solid_white));

        let mut rendered = solid_white;
        rendered[200] = 10;
        rendered[201] = 10;
        rendered[202] = 10;
        assert!(!is_uniform_bgra(&rendered));
    }
}
