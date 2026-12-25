use crate::config::VcaConfig;
use crate::runtime::{
    ConfirmationPromptInfo, DiscoveredModelInfo, FirstRunDiagnostics, ManagedModelKind,
    RuntimeCommand, RuntimePhase, RuntimeSnapshot, VcaRuntimeHandle,
};
use crate::ui::UiLaunchOptions;
use crate::ui::settings::{SettingsDraft, set_windows_startup_registration};
use anyhow::{Result, anyhow};
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::sync::Arc;
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DWMWA_BORDER_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE,
    DWMWCP_ROUND, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateBitmap,
    CreateCompatibleBitmap, CreateCompatibleDC, CreateFontW, CreatePen, CreateRoundRectRgn,
    CreateSolidBrush, DEFAULT_CHARSET, DEFAULT_PITCH, DT_CENTER, DT_END_ELLIPSIS, DT_LEFT,
    DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, DeleteDC, DeleteObject, DrawTextW, Ellipse, EndPaint,
    FW_BOLD, FW_NORMAL, FW_SEMIBOLD, FillRect, HBRUSH, HDC, HFONT, HGDIOBJ, InvalidateRect, LineTo,
    MoveToEx, OUT_DEFAULT_PRECIS, PAINTSTRUCT, PS_SOLID, RoundRect, SRCCOPY, SelectObject,
    SetBkColor, SetBkMode, SetTextColor, SetWindowRgn, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::{
    DRAWITEMSTRUCT, EM_SETCUEBANNER, EM_SETSEL, ICC_STANDARD_CLASSES, INITCOMMONCONTROLSEX,
    InitCommonControlsEx, ODS_DISABLED, ODS_FOCUS, ODS_SELECTED,
};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForWindow, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, GetFocus};
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
    Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, BS_OWNERDRAW, CREATESTRUCTW, CS_HREDRAW, CS_VREDRAW, CW_USEDEFAULT,
    CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyMenu,
    DestroyWindow, DispatchMessageW, ES_AUTOHSCROLL, ES_AUTOVSCROLL, ES_MULTILINE, ES_READONLY,
    GWLP_USERDATA, GetClientRect, GetCursorPos, GetDlgItem, GetMessageW, GetWindowLongPtrW,
    GetWindowTextLengthW, GetWindowTextW, HICON, HMENU, ICONINFO, IDC_ARROW, IDI_APPLICATION,
    LWA_ALPHA, LoadCursorW, LoadIconW, MB_ICONERROR, MB_OK, MF_DISABLED, MF_GRAYED, MF_SEPARATOR,
    MF_STRING, MINMAXINFO, MSG, MessageBoxW, PostMessageW, PostQuitMessage, RegisterClassExW,
    SPI_GETWORKAREA, SW_HIDE, SW_RESTORE, SW_SHOW, SW_SHOWNOACTIVATE, SendMessageW,
    SetForegroundWindow, SetLayeredWindowAttributes, SetTimer, SetWindowLongPtrW, SetWindowPos,
    SetWindowTextW, ShowWindow, SystemParametersInfoW, TPM_BOTTOMALIGN, TPM_LEFTALIGN,
    TrackPopupMenu, TranslateMessage, WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WM_CLOSE, WM_COMMAND,
    WM_CREATE, WM_CTLCOLORBTN, WM_CTLCOLOREDIT, WM_CTLCOLORSTATIC, WM_DESTROY, WM_DRAWITEM,
    WM_ERASEBKGND, WM_GETMINMAXINFO, WM_KEYDOWN, WM_LBUTTONDBLCLK, WM_NULL, WM_PAINT, WM_RBUTTONUP,
    WM_SETFONT, WM_SIZE, WM_TIMER, WNDCLASSEXW, WS_CAPTION, WS_CHILD, WS_CLIPCHILDREN,
    WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_OVERLAPPED,
    WS_OVERLAPPEDWINDOW, WS_POPUP, WS_SYSMENU, WS_TABSTOP, WS_VISIBLE, WS_VSCROLL,
};
use windows::core::{PCWSTR, w};

const WM_VCA_RUNTIME_EVENT: u32 = WM_APP + 1;
const WM_VCA_TRAY: u32 = WM_APP + 2;
const TRAY_ICON_ID: u32 = 1;
const TIMER_SMOKE_EXIT: usize = 9001;
const TIMER_SHUTDOWN_POLL: usize = 9002;
const TIMER_WAVE_ANIM: usize = 9003;
const MAX_VISIBLE_MODEL_ROWS: usize = 8;

const MAIN_CLASS_NAME: PCWSTR = w!("VcaMainDesktopWindow");
const PILL_CLASS_NAME: PCWSTR = w!("VcaVoiceOverlayPill");
const SETTINGS_CLASS_NAME: PCWSTR = w!("VcaSettingsDialogWindow");
const CONFIRM_CLASS_NAME: PCWSTR = w!("VcaConfirmDialogWindow");
const SETUP_CLASS_NAME: PCWSTR = w!("VcaSetupDiagnosticsWindow");

// Main Control IDs
const ID_BTN_LISTEN: isize = 101;
const ID_BTN_CANCEL: isize = 102;
const ID_BTN_SETTINGS: isize = 103;
const ID_BTN_SETUP: isize = 104;
const ID_BTN_HIDE: isize = 105;
const ID_EDIT_COMMAND: isize = 107;
const ID_BTN_RUN_CMD: isize = 108;
const ID_BTN_CONFIRM_BANNER_APPROVE: isize = 115;
const ID_BTN_CONFIRM_BANNER_CANCEL: isize = 116;
const ID_EDIT_ACTIVITY: isize = 117;
const ID_BTN_REFRESH_MODELS: isize = 118;
const ID_BTN_CLEAR_TASK: isize = 119;
const ID_BTN_CLEAR_CHAT: isize = 120;
const ID_MODEL_USE_BASE: isize = 600;
const ID_MODEL_OFFLOAD_BASE: isize = 620;

// Tray Menu IDs
const IDM_TRAY_OPEN: usize = 201;
const IDM_TRAY_START_LISTEN: usize = 202;
const IDM_TRAY_STOP_LISTEN: usize = 203;
const IDM_TRAY_CANCEL: usize = 204;
const IDM_TRAY_STATUS: usize = 205;
const IDM_TRAY_SETTINGS: usize = 206;
const IDM_TRAY_SETUP: usize = 207;
const IDM_TRAY_EXIT: usize = 208;

// Confirmation Dialog IDs
const ID_CONF_ACTION: isize = 401;
const ID_CONF_TARGET_APP: isize = 402;
const ID_CONF_TARGET_WIN: isize = 403;
const ID_CONF_REASON: isize = 404;
const ID_CONF_APPROVE: isize = 405;
const ID_CONF_CANCEL: isize = 406;

// Settings Dialog IDs
const ID_SET_PTT: isize = 301;
const ID_SET_CANCEL_HK: isize = 302;
const ID_SET_DICT_HK: isize = 303;
const ID_SET_AUDIO_DEV: isize = 304;
const ID_SET_SAMPLE_RATE: isize = 305;
const ID_SET_VAD: isize = 306;
const ID_SET_REASON_EN: isize = 307;
const ID_SET_BACKEND: isize = 308;
const ID_SET_OLLAMA_MODEL: isize = 309;
const ID_SET_GGUF_PATH: isize = 310;
const ID_SET_CTX: isize = 311;
const ID_SET_MAX_TOK: isize = 312;
const ID_SET_TIMEOUT: isize = 313;
const ID_SET_KEEPALIVE: isize = 314;
const ID_SET_AUTO_OLLAMA: isize = 315;
const ID_SET_BROWSER: isize = 316;
const ID_SET_LOG_LVL: isize = 317;
const ID_SET_START_MIN: isize = 318;
const ID_SET_WIN_STARTUP: isize = 319;
const ID_SET_FOLDER_NAME: isize = 320;
const ID_SET_FOLDER_PATH: isize = 321;
const ID_SET_SAVE: isize = 322;
const ID_SET_CLOSE: isize = 323;

// Setup / Diagnostics Dialog IDs
const ID_SETUP_BODY: isize = 501;
const ID_SETUP_REFRESH: isize = 502;
const ID_SETUP_CLOSE: isize = 503;

const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF((r as u32) | ((g as u32) << 8) | ((b as u32) << 16))
}

// Modern Obsidian & Cobalt Fluent Palette
const CLR_BG: COLORREF = rgb(9, 13, 22); // #090D16 deep obsidian
const CLR_SURFACE: COLORREF = rgb(17, 24, 39); // #111827 elevated slate card
const CLR_ROW_IDLE: COLORREF = rgb(13, 20, 34); // #0D1422 model row card
const CLR_ROW_ACTIVE: COLORREF = rgb(16, 33, 56); // #102138 active model tint
const CLR_ROW_LOADED: COLORREF = rgb(10, 36, 32); // #0A2420 VRAM/RAM resident tint
const CLR_INPUT: COLORREF = rgb(7, 10, 18); // #070A12 recessed input well
const CLR_BORDER: COLORREF = rgb(31, 41, 55); // #1F2937 crisp hairline
const CLR_BORDER_ACTIVE: COLORREF = rgb(59, 130, 246); // #3B82F6 focus / listening accent
const CLR_TEXT: COLORREF = rgb(248, 250, 252); // #F8FAFC bright primary text
const CLR_TEXT_BODY: COLORREF = rgb(203, 213, 225); // #CBD5E1 body text
const CLR_MUTED: COLORREF = rgb(148, 163, 184); // #94A3B8 subtle captions

const CLR_ACCENT: COLORREF = rgb(37, 99, 235);
const CLR_ACCENT_PRESSED: COLORREF = rgb(29, 78, 216);
const CLR_ACCENT_BORDER: COLORREF = rgb(96, 165, 250);
const CLR_CYAN: COLORREF = rgb(56, 189, 248);

const CLR_DANGER: COLORREF = rgb(220, 38, 38);
const CLR_DANGER_PRESSED: COLORREF = rgb(185, 28, 28);
const CLR_DANGER_BORDER: COLORREF = rgb(248, 113, 113);

const CLR_SUCCESS: COLORREF = rgb(5, 150, 105);
const CLR_SUCCESS_PRESSED: COLORREF = rgb(4, 120, 87);
const CLR_SUCCESS_BORDER: COLORREF = rgb(52, 211, 153);

const CLR_BTN_SEC: COLORREF = rgb(30, 41, 59);
const CLR_BTN_SEC_PRESSED: COLORREF = rgb(51, 65, 85);
const CLR_BTN_SEC_BORDER: COLORREF = rgb(71, 85, 105);

const CLR_ERR_BG: COLORREF = rgb(43, 18, 24);
const CLR_ERR_BORDER: COLORREF = rgb(239, 68, 68);
const CLR_ERR_TEXT: COLORREF = rgb(252, 165, 165);

const CLR_WARN_BG: COLORREF = rgb(42, 28, 10);
const CLR_WARN_BORDER: COLORREF = rgb(217, 119, 6);
const CLR_WARN_TEXT: COLORREF = rgb(253, 230, 138);

const CLR_DOT_OK: COLORREF = rgb(16, 185, 129);
const CLR_DOT_WARN: COLORREF = rgb(245, 158, 11);
const CLR_DOT_OFF: COLORREF = rgb(100, 116, 139);

fn wide(s: &str) -> Vec<u16> {
    OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

fn phase_colors(phase: RuntimePhase) -> (COLORREF, COLORREF, COLORREF) {
    match phase {
        RuntimePhase::Idle => (rgb(148, 163, 184), rgb(30, 41, 59), rgb(51, 65, 85)),
        RuntimePhase::Listening => (rgb(96, 165, 250), rgb(23, 37, 84), rgb(59, 130, 246)),
        RuntimePhase::Recognizing
        | RuntimePhase::Interpreting
        | RuntimePhase::WaitingForApplication
        | RuntimePhase::Executing => (rgb(56, 189, 248), rgb(12, 45, 72), rgb(14, 165, 233)),
        RuntimePhase::WaitingForClarification => {
            (rgb(253, 224, 71), rgb(59, 47, 11), rgb(234, 179, 8))
        }
        RuntimePhase::ConfirmationRequired => (rgb(251, 191, 36), rgb(69, 26, 3), rgb(217, 119, 6)),
        RuntimePhase::Blocked => (rgb(251, 146, 60), rgb(67, 20, 7), rgb(249, 115, 22)),
        RuntimePhase::Completed => (rgb(52, 211, 153), rgb(6, 78, 59), rgb(16, 185, 129)),
        RuntimePhase::Cancelled => (rgb(252, 211, 77), rgb(59, 47, 11), rgb(202, 138, 4)),
        RuntimePhase::Failed => (rgb(248, 113, 113), rgb(69, 10, 10), rgb(239, 68, 68)),
    }
}

fn is_overlay_active_phase(snap: &RuntimeSnapshot) -> bool {
    snap.listening
        || matches!(
            snap.phase,
            RuntimePhase::Listening
                | RuntimePhase::Recognizing
                | RuntimePhase::Interpreting
                | RuntimePhase::WaitingForApplication
                | RuntimePhase::Executing
        )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ButtonRole {
    Primary,
    Danger,
    Success,
    SubtleWarn,
    Secondary,
}

fn apply_window_chrome(hwnd: HWND) {
    unsafe {
        let dark: u32 = 1;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            (&raw const dark).cast(),
            std::mem::size_of_val(&dark) as u32,
        );
        let pref = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&raw const pref).cast(),
            std::mem::size_of_val(&pref) as u32,
        );
        let border = rgb(51, 65, 85);
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_BORDER_COLOR,
            (&raw const border).cast(),
            std::mem::size_of_val(&border) as u32,
        );
    }
}

struct GdiResources {
    font_brand: HFONT,
    font_section: HFONT,
    font_micro: HFONT,
    font_body: HFONT,
    font_mono: HFONT,
    brush_bg: HBRUSH,
    brush_surface: HBRUSH,
    brush_input: HBRUSH,
    tray_icon: HICON,
    owns_tray_icon: bool,
}

fn create_ui_font(name: PCWSTR, height: i32, weight: u32) -> HFONT {
    unsafe {
        CreateFontW(
            height,
            0,
            0,
            0,
            weight as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            DEFAULT_PITCH.0 as u32,
            name,
        )
    }
}

impl GdiResources {
    fn create(dpi: u32) -> Self {
        let scale = |pt: i32| -((pt * dpi as i32) / 72);
        let (tray_icon, owns_tray_icon) = create_clean_tray_icon();
        Self {
            font_brand: create_ui_font(w!("Segoe UI"), scale(14), FW_BOLD.0),
            font_section: create_ui_font(w!("Segoe UI"), scale(9), FW_SEMIBOLD.0),
            font_micro: create_ui_font(w!("Segoe UI"), scale(8), FW_BOLD.0),
            font_body: create_ui_font(w!("Segoe UI"), scale(10), FW_NORMAL.0),
            font_mono: create_ui_font(w!("Consolas"), scale(9), FW_NORMAL.0),
            brush_bg: unsafe { CreateSolidBrush(CLR_BG) },
            brush_surface: unsafe { CreateSolidBrush(CLR_SURFACE) },
            brush_input: unsafe { CreateSolidBrush(CLR_INPUT) },
            tray_icon,
            owns_tray_icon,
        }
    }

    fn destroy(&mut self) {
        unsafe {
            for f in [
                self.font_brand,
                self.font_section,
                self.font_micro,
                self.font_body,
                self.font_mono,
            ] {
                if !f.is_invalid() {
                    let _ = DeleteObject(HGDIOBJ(f.0));
                }
            }
            for b in [self.brush_bg, self.brush_surface, self.brush_input] {
                if !b.is_invalid() {
                    let _ = DeleteObject(HGDIOBJ(b.0));
                }
            }
            if self.owns_tray_icon && !self.tray_icon.is_invalid() {
                let _ = DestroyIcon(self.tray_icon);
            }
        }
    }
}

fn create_clean_tray_icon() -> (HICON, bool) {
    const SIZE: usize = 16;
    let mut color_pixels = vec![0u8; SIZE * SIZE * 4];
    let mut mask_pixels = [0u8; SIZE * SIZE / 8];

    for y in 0..SIZE {
        for x in 0..SIZE {
            let idx = (y * SIZE + x) * 4;
            let corner = ((x == 0 || x == 15) && (y <= 1 || y >= 14))
                || ((y == 0 || y == 15) && (x <= 1 || x >= 14));
            if corner {
                let m_idx = (y * SIZE + x) / 8;
                let bit = 7 - (x % 8);
                mask_pixels[m_idx] |= 1 << bit;
                continue;
            }
            let inner_v = (4..=11).contains(&y)
                && (((4..=5).contains(&x) && y <= 8)
                    || ((10..=11).contains(&x) && y <= 8)
                    || ((6..=9).contains(&x) && y >= 9));
            if inner_v {
                color_pixels[idx] = 255;
                color_pixels[idx + 1] = 255;
                color_pixels[idx + 2] = 255;
                color_pixels[idx + 3] = 255;
            } else {
                color_pixels[idx] = 235;
                color_pixels[idx + 1] = 99;
                color_pixels[idx + 2] = 37;
                color_pixels[idx + 3] = 255;
            }
        }
    }

    unsafe {
        let h_color = CreateBitmap(
            SIZE as i32,
            SIZE as i32,
            1,
            32,
            Some(color_pixels.as_ptr().cast()),
        );
        let h_mask = CreateBitmap(
            SIZE as i32,
            SIZE as i32,
            1,
            1,
            Some(mask_pixels.as_ptr().cast()),
        );
        if !h_color.is_invalid() && !h_mask.is_invalid() {
            let info = ICONINFO {
                fIcon: true.into(),
                xHotspot: 0,
                yHotspot: 0,
                hbmMask: h_mask,
                hbmColor: h_color,
            };
            let res = CreateIconIndirect(&info);
            let _ = DeleteObject(HGDIOBJ(h_color.0));
            let _ = DeleteObject(HGDIOBJ(h_mask.0));
            if let Ok(icon) = res {
                return (icon, true);
            }
        }
        let fallback = LoadIconW(None, IDI_APPLICATION).unwrap_or_default();
        (fallback, false)
    }
}

fn draw_rounded_card(hdc: HDC, rect: RECT, radius: i32, fill: COLORREF, border: COLORREF) {
    unsafe {
        let brush = CreateSolidBrush(fill);
        let pen = CreatePen(PS_SOLID, 1, border);
        let old_b = SelectObject(hdc, HGDIOBJ(brush.0));
        let old_p = SelectObject(hdc, HGDIOBJ(pen.0));
        let _ = RoundRect(
            hdc,
            rect.left,
            rect.top,
            rect.right,
            rect.bottom,
            radius,
            radius,
        );
        SelectObject(hdc, old_b);
        SelectObject(hdc, old_p);
        let _ = DeleteObject(HGDIOBJ(brush.0));
        let _ = DeleteObject(HGDIOBJ(pen.0));
    }
}

fn draw_dot(hdc: HDC, cx: i32, cy: i32, r: i32, color: COLORREF) {
    unsafe {
        let brush = CreateSolidBrush(color);
        let pen = CreatePen(PS_SOLID, 1, color);
        let old_b = SelectObject(hdc, HGDIOBJ(brush.0));
        let old_p = SelectObject(hdc, HGDIOBJ(pen.0));
        let _ = Ellipse(hdc, cx - r, cy - r, cx + r, cy + r);
        SelectObject(hdc, old_b);
        SelectObject(hdc, old_p);
        let _ = DeleteObject(HGDIOBJ(brush.0));
        let _ = DeleteObject(HGDIOBJ(pen.0));
    }
}

fn draw_mic_emblem(hdc: HDC, cx: i32, cy: i32, color: COLORREF) {
    unsafe {
        // Capsule body
        draw_rounded_card(
            hdc,
            RECT {
                left: cx - 3,
                top: cy - 8,
                right: cx + 4,
                bottom: cy + 2,
            },
            6,
            color,
            color,
        );
        // Mic arc/stand
        let pen = CreatePen(PS_SOLID, 2, color);
        let old_p = SelectObject(hdc, HGDIOBJ(pen.0));
        let _ = MoveToEx(hdc, cx - 6, cy - 1, None);
        let _ = LineTo(hdc, cx - 6, cy + 3);
        let _ = LineTo(hdc, cx + 6, cy + 3);
        let _ = LineTo(hdc, cx + 6, cy - 1);
        let _ = MoveToEx(hdc, cx, cy + 4, None);
        let _ = LineTo(hdc, cx, cy + 8);
        let _ = MoveToEx(hdc, cx - 4, cy + 8, None);
        let _ = LineTo(hdc, cx + 5, cy + 8);
        SelectObject(hdc, old_p);
        let _ = DeleteObject(HGDIOBJ(pen.0));
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_waveform_bars(
    hdc: HDC,
    left: i32,
    cy: i32,
    bar_count: usize,
    tick: u32,
    active: bool,
    primary_clr: COLORREF,
    secondary_clr: COLORREF,
) {
    let spacing = 6;
    let bar_w = 3;
    for i in 0..bar_count {
        let phase = (tick as f32) * 0.28 + (i as f32) * 0.65;
        let half_h = if active {
            let amp = (phase.sin() * 0.5 + 0.5) * 0.7 + ((phase * 1.7).cos() * 0.5 + 0.5) * 0.3;
            (3.0 + amp * 11.0).round() as i32
        } else {
            let rest = ((i as f32 * 0.7).sin().abs() * 3.0) as i32;
            2 + rest
        };
        let x = left + (i as i32) * spacing;
        let color = if i % 2 == 0 {
            primary_clr
        } else {
            secondary_clr
        };
        draw_rounded_card(
            hdc,
            RECT {
                left: x,
                top: cy - half_h,
                right: x + bar_w,
                bottom: cy + half_h,
            },
            3,
            color,
            color,
        );
    }
}

fn handle_draw_item(
    lparam: LPARAM,
    role: ButtonRole,
    font: HFONT,
    underlay_bg: COLORREF,
) -> LRESULT {
    let dis = unsafe { &*(lparam.0 as *const DRAWITEMSTRUCT) };
    let hdc = dis.hDC;
    let rc = dis.rcItem;
    let pressed = (dis.itemState.0 & ODS_SELECTED.0) != 0;
    let disabled = (dis.itemState.0 & ODS_DISABLED.0) != 0;
    let focused = (dis.itemState.0 & ODS_FOCUS.0) != 0;

    let (fill, border, text_clr) = match (role, pressed, disabled) {
        (ButtonRole::Primary, true, false) => (CLR_ACCENT_PRESSED, CLR_ACCENT_BORDER, CLR_TEXT),
        (ButtonRole::Primary, false, false) => (CLR_ACCENT, CLR_ACCENT_BORDER, CLR_TEXT),
        (ButtonRole::Danger, true, false) => (CLR_DANGER_PRESSED, CLR_DANGER_BORDER, CLR_TEXT),
        (ButtonRole::Danger, false, false) => (CLR_DANGER, CLR_DANGER_BORDER, CLR_TEXT),
        (ButtonRole::Success, true, false) => (CLR_SUCCESS_PRESSED, CLR_SUCCESS_BORDER, CLR_TEXT),
        (ButtonRole::Success, false, false) => (CLR_SUCCESS, CLR_SUCCESS_BORDER, CLR_TEXT),
        (ButtonRole::SubtleWarn, true, false) => (CLR_ERR_BG, CLR_ERR_BORDER, CLR_ERR_TEXT),
        (ButtonRole::SubtleWarn, false, false) => (rgb(38, 22, 28), rgb(185, 45, 58), CLR_ERR_TEXT),
        (ButtonRole::Secondary, true, false) => (CLR_BTN_SEC_PRESSED, CLR_BORDER_ACTIVE, CLR_TEXT),
        (ButtonRole::Secondary, false, false) => {
            let b = if focused {
                CLR_BORDER_ACTIVE
            } else {
                CLR_BTN_SEC_BORDER
            };
            (CLR_BTN_SEC, b, CLR_TEXT)
        }
        (_, _, true) => (rgb(18, 26, 40), rgb(35, 45, 62), CLR_MUTED),
    };

    unsafe {
        let bg_brush = CreateSolidBrush(underlay_bg);
        FillRect(hdc, &rc, bg_brush);
        let _ = DeleteObject(HGDIOBJ(bg_brush.0));

        let btn_rc = RECT {
            left: rc.left + 1,
            top: rc.top + 1,
            right: rc.right - 1,
            bottom: rc.bottom - 1,
        };
        draw_rounded_card(hdc, btn_rc, 10, fill, border);

        let text = get_ctrl_text(dis.hwndItem);
        let display_text = text.replace("&&", "&");
        let mut text_w = wide(&display_text);
        let old_font = SelectObject(hdc, HGDIOBJ(font.0));
        SetBkMode(hdc, TRANSPARENT);
        SetTextColor(hdc, text_clr);
        let mut text_rc = btn_rc;
        if pressed {
            text_rc.top += 1;
            text_rc.bottom += 1;
        }
        DrawTextW(
            hdc,
            &mut text_w,
            &mut text_rc,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
        );
        SelectObject(hdc, old_font);
    }
    LRESULT(1)
}

#[derive(Default)]
struct ModelRowControls {
    btn_use: HWND,
    btn_offload: HWND,
}

#[derive(Default)]
struct MainControls {
    btn_listen: HWND,
    btn_cancel: HWND,
    btn_settings: HWND,
    btn_setup: HWND,
    btn_hide: HWND,
    edit_command: HWND,
    btn_run_cmd: HWND,
    btn_refresh_models: HWND,
    model_rows: [ModelRowControls; MAX_VISIBLE_MODEL_ROWS],
    btn_confirm_approve: HWND,
    btn_confirm_cancel: HWND,
    btn_clear_task: HWND,
    btn_clear_chat: HWND,
    edit_activity: HWND,
}

struct MainAppState {
    hinstance: HINSTANCE,
    hwnd: HWND,
    pill_hwnd: Option<HWND>,
    runtime: VcaRuntimeHandle,
    current_config: VcaConfig,
    gdi: GdiResources,
    last_snapshot: RuntimeSnapshot,
    visible_models: Vec<DiscoveredModelInfo>,
    anim_tick: u32,
    anim_timer_active: bool,
    active_confirm_key: Option<(u64, u64)>,
    confirm_hwnd: Option<HWND>,
    settings_hwnd: Option<HWND>,
    setup_hwnd: Option<HWND>,
    tray_added: bool,
    exiting: bool,
    controls: MainControls,
}

fn select_display_models(all: &[DiscoveredModelInfo]) -> Vec<DiscoveredModelInfo> {
    let mut ordered = all.to_vec();
    ordered.sort_by_key(|m| {
        let is_embed = m.id.to_ascii_lowercase().contains("embed");
        let score = if is_embed {
            6
        } else {
            match (m.is_loaded, m.is_configured, m.kind) {
                (true, true, _) => 0,
                (true, false, _) => 1,
                (false, true, _) => 2,
                (false, false, ManagedModelKind::Speech) if m.id == "parakeet-v3" => 3,
                (false, false, ManagedModelKind::Ollama) => 3,
                (false, false, ManagedModelKind::Gguf) => 4,
                (false, false, ManagedModelKind::Speech) => 5,
            }
        };
        (score, m.display_name.clone())
    });
    ordered.truncate(MAX_VISIBLE_MODEL_ROWS);
    ordered
}

fn set_ctrl_font(ctrl: HWND, font: HFONT) {
    unsafe {
        let _ = SendMessageW(
            ctrl,
            WM_SETFONT,
            Some(WPARAM(font.0 as usize)),
            Some(LPARAM(1)),
        );
    }
}

fn set_ctrl_text(ctrl: HWND, text: &str) {
    let wtext = wide(text);
    unsafe {
        let _ = SetWindowTextW(ctrl, PCWSTR(wtext.as_ptr()));
    }
}

fn set_edit_cue_banner(ctrl: HWND, cue: &str) {
    let wcue = wide(cue);
    unsafe {
        let _ = SendMessageW(
            ctrl,
            EM_SETCUEBANNER,
            Some(WPARAM(1)),
            Some(LPARAM(wcue.as_ptr() as isize)),
        );
    }
}

fn get_ctrl_text(ctrl: HWND) -> String {
    unsafe {
        let len = GetWindowTextLengthW(ctrl);
        if len <= 0 {
            return String::new();
        }
        let mut buf = vec![0u16; (len as usize) + 2];
        let copied = GetWindowTextW(ctrl, &mut buf);
        String::from_utf16_lossy(&buf[..copied as usize])
    }
}

#[allow(clippy::too_many_arguments)]
fn create_child(
    hinst: HINSTANCE,
    parent: HWND,
    class: PCWSTR,
    text: &str,
    style: u32,
    ex_style: u32,
    id: isize,
    font: HFONT,
) -> HWND {
    let wtext = wide(text);
    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(ex_style),
            class,
            PCWSTR(wtext.as_ptr()),
            WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | style),
            0,
            0,
            100,
            24,
            Some(parent),
            Some(HMENU(id as *mut _)),
            Some(hinst),
            None,
        )
    }
    .unwrap_or_default();
    set_ctrl_font(hwnd, font);
    hwnd
}

fn main_button_role(id: isize, st: &MainAppState) -> ButtonRole {
    if id == ID_BTN_LISTEN {
        return if st.last_snapshot.listening {
            ButtonRole::Danger
        } else {
            ButtonRole::Primary
        };
    }
    if id == ID_BTN_RUN_CMD {
        return ButtonRole::Primary;
    }
    if id == ID_BTN_CONFIRM_BANNER_APPROVE {
        return ButtonRole::Success;
    }
    if (ID_MODEL_USE_BASE..ID_MODEL_USE_BASE + MAX_VISIBLE_MODEL_ROWS as isize).contains(&id) {
        let idx = (id - ID_MODEL_USE_BASE) as usize;
        if let Some(m) = st.visible_models.get(idx) {
            if m.is_loading {
                return ButtonRole::SubtleWarn;
            }
            if m.is_configured {
                return ButtonRole::Success;
            }
            return ButtonRole::Primary;
        }
    }
    if (ID_MODEL_OFFLOAD_BASE..ID_MODEL_OFFLOAD_BASE + MAX_VISIBLE_MODEL_ROWS as isize)
        .contains(&id)
    {
        return ButtonRole::SubtleWarn;
    }
    ButtonRole::Secondary
}

impl MainAppState {
    fn create_controls(&mut self, hwnd: HWND) {
        let f_sec = self.gdi.font_section;
        let f_micro = self.gdi.font_micro;
        let f_body = self.gdi.font_body;
        let f_mono = self.gdi.font_mono;
        let owner_btn = BS_OWNERDRAW as u32 | WS_TABSTOP.0;

        let mk_model_row = |i: usize| ModelRowControls {
            btn_use: create_child(
                self.hinstance,
                hwnd,
                w!("BUTTON"),
                "Use",
                owner_btn,
                0,
                ID_MODEL_USE_BASE + i as isize,
                f_micro,
            ),
            btn_offload: create_child(
                self.hinstance,
                hwnd,
                w!("BUTTON"),
                "Offload",
                owner_btn,
                0,
                ID_MODEL_OFFLOAD_BASE + i as isize,
                f_micro,
            ),
        };

        self.controls = MainControls {
            btn_listen: create_child(
                self.hinstance,
                hwnd,
                w!("BUTTON"),
                "Start Listening",
                owner_btn,
                0,
                ID_BTN_LISTEN,
                f_sec,
            ),
            btn_cancel: create_child(
                self.hinstance,
                hwnd,
                w!("BUTTON"),
                "Cancel",
                owner_btn,
                0,
                ID_BTN_CANCEL,
                f_sec,
            ),
            btn_settings: create_child(
                self.hinstance,
                hwnd,
                w!("BUTTON"),
                "Settings",
                owner_btn,
                0,
                ID_BTN_SETTINGS,
                f_sec,
            ),
            btn_setup: create_child(
                self.hinstance,
                hwnd,
                w!("BUTTON"),
                "Diagnostics",
                owner_btn,
                0,
                ID_BTN_SETUP,
                f_sec,
            ),
            btn_hide: create_child(
                self.hinstance,
                hwnd,
                w!("BUTTON"),
                "Tray",
                owner_btn,
                0,
                ID_BTN_HIDE,
                f_sec,
            ),
            edit_command: create_child(
                self.hinstance,
                hwnd,
                w!("EDIT"),
                "",
                WS_TABSTOP.0 | ES_AUTOHSCROLL as u32,
                0,
                ID_EDIT_COMMAND,
                f_body,
            ),
            btn_run_cmd: create_child(
                self.hinstance,
                hwnd,
                w!("BUTTON"),
                "Run",
                owner_btn,
                0,
                ID_BTN_RUN_CMD,
                f_sec,
            ),
            btn_refresh_models: create_child(
                self.hinstance,
                hwnd,
                w!("BUTTON"),
                "Refresh",
                owner_btn,
                0,
                ID_BTN_REFRESH_MODELS,
                f_micro,
            ),
            model_rows: std::array::from_fn(mk_model_row),
            btn_confirm_approve: create_child(
                self.hinstance,
                hwnd,
                w!("BUTTON"),
                "Approve",
                owner_btn,
                0,
                ID_BTN_CONFIRM_BANNER_APPROVE,
                f_sec,
            ),
            btn_confirm_cancel: create_child(
                self.hinstance,
                hwnd,
                w!("BUTTON"),
                "Deny",
                owner_btn,
                0,
                ID_BTN_CONFIRM_BANNER_CANCEL,
                f_sec,
            ),
            btn_clear_task: create_child(
                self.hinstance,
                hwnd,
                w!("BUTTON"),
                "Clear Task",
                owner_btn,
                0,
                ID_BTN_CLEAR_TASK,
                f_micro,
            ),
            btn_clear_chat: create_child(
                self.hinstance,
                hwnd,
                w!("BUTTON"),
                "Clear Chat",
                owner_btn,
                0,
                ID_BTN_CLEAR_CHAT,
                f_micro,
            ),
            edit_activity: create_child(
                self.hinstance,
                hwnd,
                w!("EDIT"),
                "",
                ES_MULTILINE as u32 | ES_READONLY as u32 | ES_AUTOVSCROLL as u32 | WS_VSCROLL.0,
                0,
                ID_EDIT_ACTIVITY,
                f_mono,
            ),
        };
        set_edit_cue_banner(
            self.controls.edit_command,
            "Ask anything or command VCA (e.g. Open Chrome, Search gold price)...",
        );
        unsafe {
            let _ = ShowWindow(self.controls.btn_confirm_approve, SW_HIDE);
            let _ = ShowWindow(self.controls.btn_confirm_cancel, SW_HIDE);
            for row in &self.controls.model_rows {
                let _ = ShowWindow(row.btn_use, SW_HIDE);
                let _ = ShowWindow(row.btn_offload, SW_HIDE);
            }
        }
    }

    fn models_card_height(&self) -> i32 {
        let rows = self.visible_models.len().clamp(1, MAX_VISIBLE_MODEL_ROWS) as i32;
        40 + rows * 32 + 8
    }

    fn layout(&self, width: i32, height: i32) {
        let pad = 20;
        let inner_w = (width - pad * 2).max(460);
        let mv = |h: HWND, x: i32, y: i32, w: i32, hgt: i32| unsafe {
            let _ = SetWindowPos(h, None, x, y, w.max(20), hgt.max(18), Default::default());
        };

        // Top App Bar action buttons (y = 14, h = 34)
        let btn_y = 14;
        let btn_h = 34;
        let gap = 8;
        let mut rx = width - pad;
        let place_right = |h: HWND, bw: i32, cursor: &mut i32| {
            *cursor -= bw;
            mv(h, *cursor, btn_y, bw, btn_h);
            *cursor -= gap;
        };
        place_right(self.controls.btn_hide, 58, &mut rx);
        place_right(self.controls.btn_setup, 92, &mut rx);
        place_right(self.controls.btn_settings, 78, &mut rx);
        place_right(self.controls.btn_cancel, 68, &mut rx);
        place_right(self.controls.btn_listen, 128, &mut rx);

        // Hero Spotlight Card (y = 116..226)
        let cmd_y = 116;
        let run_w = 88;
        mv(
            self.controls.edit_command,
            pad + 28,
            cmd_y + 42,
            inner_w - 28 - 14 - run_w - 16,
            24,
        );
        mv(
            self.controls.btn_run_cmd,
            width - pad - 14 - run_w,
            cmd_y + 37,
            run_w,
            34,
        );

        // Models Card (y = 238, dynamic compact height)
        let models_top = 238;
        mv(
            self.controls.btn_refresh_models,
            width - pad - 14 - 72,
            models_top + 10,
            72,
            24,
        );
        for (idx, row) in self.controls.model_rows.iter().enumerate() {
            if let Some(m) = self.visible_models.get(idx) {
                let row_y = models_top + 40 + (idx as i32) * 32;
                let off_w = 66;
                let use_w = if m.is_loading { 72 } else { 64 };
                mv(
                    row.btn_use,
                    width - pad - 14 - off_w - 6 - use_w,
                    row_y + 2,
                    use_w,
                    24,
                );
                mv(
                    row.btn_offload,
                    width - pad - 14 - off_w,
                    row_y + 2,
                    off_w,
                    24,
                );
                set_ctrl_text(
                    row.btn_use,
                    if m.is_loading {
                        "Loading"
                    } else if m.is_configured {
                        "Active"
                    } else {
                        "Use"
                    },
                );
                unsafe {
                    let _ = ShowWindow(row.btn_use, SW_SHOW);
                    let _ = ShowWindow(row.btn_offload, SW_SHOW);
                    let _ = EnableWindow(row.btn_use, !m.is_configured && !m.is_loading);
                    let can_offload = m.is_loaded || m.is_configured || m.is_loading;
                    let _ = EnableWindow(row.btn_offload, can_offload);
                }
            } else {
                unsafe {
                    let _ = ShowWindow(row.btn_use, SW_HIDE);
                    let _ = ShowWindow(row.btn_offload, SW_HIDE);
                }
            }
        }

        let after_models_y = models_top + self.models_card_height() + 12;
        let activity_card_top = if self.last_snapshot.pending_confirmation.is_some() {
            let conf_y = after_models_y;
            mv(
                self.controls.btn_confirm_approve,
                width - pad - 14 - 84 - 8 - 76,
                conf_y + 9,
                84,
                32,
            );
            mv(
                self.controls.btn_confirm_cancel,
                width - pad - 14 - 76,
                conf_y + 9,
                76,
                32,
            );
            unsafe {
                let _ = ShowWindow(self.controls.btn_confirm_approve, SW_SHOW);
                let _ = ShowWindow(self.controls.btn_confirm_cancel, SW_SHOW);
            }
            conf_y + 60
        } else {
            unsafe {
                let _ = ShowWindow(self.controls.btn_confirm_approve, SW_HIDE);
                let _ = ShowWindow(self.controls.btn_confirm_cancel, SW_HIDE);
            }
            after_models_y
        };

        // Recent Activity card fills bottom space cleanly
        let act_h = (height - activity_card_top - pad).max(96);
        mv(
            self.controls.btn_clear_task,
            width - pad - 14 - 78 - 6 - 78,
            activity_card_top + 6,
            78,
            22,
        );
        mv(
            self.controls.btn_clear_chat,
            width - pad - 14 - 78,
            activity_card_top + 6,
            78,
            22,
        );
        mv(
            self.controls.edit_activity,
            pad + 16,
            activity_card_top + 34,
            inner_w - 32,
            act_h - 44,
        );
    }

    fn update_animation_and_overlay(&mut self, hide_for_smoke: bool) {
        let active = !self.exiting && is_overlay_active_phase(&self.last_snapshot);
        if active && !self.anim_timer_active {
            self.anim_timer_active = true;
            unsafe {
                SetTimer(Some(self.hwnd), TIMER_WAVE_ANIM, 45, None);
            }
        } else if !active && self.anim_timer_active {
            self.anim_timer_active = false;
            unsafe {
                let _ = windows::Win32::UI::WindowsAndMessaging::KillTimer(
                    Some(self.hwnd),
                    TIMER_WAVE_ANIM,
                );
            }
        }

        if let Some(pill) = self.pill_hwnd {
            unsafe {
                if active && !hide_for_smoke {
                    let _ = ShowWindow(pill, SW_SHOWNOACTIVATE);
                    let _ = InvalidateRect(Some(pill), None, false);
                } else {
                    let _ = ShowWindow(pill, SW_HIDE);
                }
            }
        }
    }

    fn add_or_update_tray(&mut self, add: bool) {
        let tip_str = format!("VCA — {}", self.last_snapshot.phase.label());
        let mut nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: TRAY_ICON_ID,
            uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
            uCallbackMessage: WM_VCA_TRAY,
            hIcon: self.gdi.tray_icon,
            ..Default::default()
        };
        let tip_w = wide(&tip_str);
        let copy_len = tip_w.len().min(nid.szTip.len() - 1);
        nid.szTip[..copy_len].copy_from_slice(&tip_w[..copy_len]);
        let ok = unsafe { Shell_NotifyIconW(if add { NIM_ADD } else { NIM_MODIFY }, &nid) };
        if add && ok.as_bool() {
            self.tray_added = true;
        }
    }

    fn remove_tray(&mut self) {
        if !self.tray_added {
            return;
        }
        let nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: TRAY_ICON_ID,
            ..Default::default()
        };
        unsafe {
            let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
        }
        self.tray_added = false;
    }

    fn sync_from_runtime(&mut self, hide_overlay_for_smoke: bool) {
        let snap = self.runtime.snapshot();
        self.last_snapshot = snap.clone();
        self.current_config = snap.active_config.clone();
        self.visible_models = select_display_models(&snap.diagnostics.models);

        if snap.shutdown_completed {
            self.finish_destroy_and_quit();
            return;
        }

        set_ctrl_text(
            self.controls.btn_listen,
            if snap.listening {
                "Stop Listening"
            } else {
                "Start Listening"
            },
        );

        let log_lines: Vec<String> = snap
            .recent_activity
            .iter()
            .rev()
            .take(50)
            .map(|e| format!("[{}] {}", e.phase.label(), e.text))
            .collect();
        let combined_log = if log_lines.is_empty() {
            "Ready — press your Push-to-Talk hotkey or type a command above.".to_string()
        } else {
            log_lines.join("\r\n")
        };
        set_ctrl_text(self.controls.edit_activity, &combined_log);
        unsafe {
            let _ = SendMessageW(
                self.controls.edit_activity,
                EM_SETSEL,
                Some(WPARAM(0)),
                Some(LPARAM(0)),
            );
        }

        if let Some(conf) = &snap.pending_confirmation {
            let key = (conf.workflow_id, conf.generation);
            if self.active_confirm_key != Some(key) {
                self.active_confirm_key = Some(key);
                if let Some(old_hwnd) = self.confirm_hwnd.take() {
                    unsafe {
                        let _ = DestroyWindow(old_hwnd);
                    }
                }
                self.confirm_hwnd = spawn_confirmation_window(self.hinstance, self.hwnd, conf);
            }
        } else {
            self.active_confirm_key = None;
            if let Some(old_hwnd) = self.confirm_hwnd.take() {
                unsafe {
                    let _ = DestroyWindow(old_hwnd);
                }
            }
        }

        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(self.hwnd, &mut rc);
        }
        self.layout(rc.right - rc.left, rc.bottom - rc.top);

        if let Some(setup_hwnd) = self.setup_hwnd {
            update_setup_window_text(setup_hwnd, &snap.diagnostics);
        }

        self.update_animation_and_overlay(hide_overlay_for_smoke);
        self.add_or_update_tray(false);
        unsafe {
            let _ = InvalidateRect(Some(self.hwnd), None, false);
            let _ = InvalidateRect(Some(self.controls.btn_listen), None, false);
        }
    }

    fn begin_clean_exit(&mut self) {
        if self.exiting {
            return;
        }
        self.exiting = true;
        if self.anim_timer_active {
            self.anim_timer_active = false;
            unsafe {
                let _ = windows::Win32::UI::WindowsAndMessaging::KillTimer(
                    Some(self.hwnd),
                    TIMER_WAVE_ANIM,
                );
            }
        }
        if let Some(p) = self.pill_hwnd.take() {
            unsafe {
                let _ = DestroyWindow(p);
            }
        }
        if let Some(h) = self.confirm_hwnd.take() {
            unsafe {
                let _ = DestroyWindow(h);
            }
        }
        if let Some(h) = self.settings_hwnd.take() {
            unsafe {
                let _ = DestroyWindow(h);
            }
        }
        if let Some(h) = self.setup_hwnd.take() {
            unsafe {
                let _ = DestroyWindow(h);
            }
        }
        let _ = self.runtime.try_send(RuntimeCommand::Shutdown);
        unsafe {
            SetTimer(Some(self.hwnd), TIMER_SHUTDOWN_POLL, 50, None);
        }
    }

    fn finish_destroy_and_quit(&mut self) {
        self.remove_tray();
        if let Some(p) = self.pill_hwnd.take() {
            unsafe {
                let _ = DestroyWindow(p);
            }
        }
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

pub fn run_desktop_gui(
    runtime: VcaRuntimeHandle,
    initial_config: VcaConfig,
    options: UiLaunchOptions,
) -> Result<()> {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let icc = INITCOMMONCONTROLSEX {
            dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_STANDARD_CLASSES,
        };
        let _ = InitCommonControlsEx(&icc);
    }

    let hmodule =
        unsafe { GetModuleHandleW(None) }.map_err(|e| anyhow!("GetModuleHandleW failed: {e}"))?;
    let hinstance = HINSTANCE::from(hmodule);

    register_window_classes(hinstance)?;

    let initial_snap = runtime.snapshot();
    let visible_models = select_display_models(&initial_snap.diagnostics.models);
    let dpi = 96u32;
    let state = Box::new(MainAppState {
        hinstance,
        hwnd: HWND::default(),
        pill_hwnd: None,
        runtime: runtime.clone(),
        current_config: initial_config,
        gdi: GdiResources::create(dpi),
        last_snapshot: initial_snap.clone(),
        visible_models,
        anim_tick: 0,
        anim_timer_active: false,
        active_confirm_key: None,
        confirm_hwnd: None,
        settings_hwnd: None,
        setup_hwnd: None,
        tray_added: false,
        exiting: false,
        controls: MainControls::default(),
    });
    let state_ptr = Box::into_raw(state);

    let (win_w, win_h) = (960, 740);
    let (win_x, win_y) = centered_position(win_w, win_h);
    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            MAIN_CLASS_NAME,
            w!("VCA — Voice Controlled Actions"),
            WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
            win_x,
            win_y,
            win_w,
            win_h,
            None,
            None,
            Some(hinstance),
            Some(state_ptr.cast()),
        )
    }
    .map_err(|e| {
        unsafe {
            drop(Box::from_raw(state_ptr));
        }
        anyhow!("CreateWindowExW failed: {e}")
    })?;

    apply_window_chrome(hwnd);

    // Spawn floating non-activating voice waveform overlay pill
    let pill_hwnd = spawn_voice_overlay_pill(hinstance, state_ptr);
    unsafe {
        (*state_ptr).pill_hwnd = pill_hwnd;
    }

    let hwnd_raw = hwnd.0 as usize;
    runtime.set_wake_callback(Some(Arc::new(move || unsafe {
        let target = HWND(hwnd_raw as *mut _);
        let _ = PostMessageW(Some(target), WM_VCA_RUNTIME_EVENT, WPARAM(0), LPARAM(0));
    })));

    let is_smoke = options.headless_smoke_ms.is_some();
    if is_smoke {
        unsafe {
            let _ = ShowWindow(hwnd, SW_HIDE);
            SetTimer(
                Some(hwnd),
                TIMER_SMOKE_EXIT,
                options.headless_smoke_ms.unwrap_or(150) as u32,
                None,
            );
        }
    } else if options.start_minimized {
        unsafe {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
    } else {
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOW);
        }
    }

    unsafe {
        let _ = PostMessageW(
            Some(hwnd),
            WM_VCA_RUNTIME_EVENT,
            WPARAM(if is_smoke { 1 } else { 0 }),
            LPARAM(0),
        );
        if options.show_first_run_if_incomplete
            && !is_smoke
            && !options.start_minimized
            && (!initial_snap.diagnostics.mic_ready || !initial_snap.diagnostics.stt_ready)
        {
            let _ = PostMessageW(
                Some(hwnd),
                WM_COMMAND,
                WPARAM(ID_BTN_SETUP as usize),
                LPARAM(0),
            );
        }

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            if msg.message == WM_KEYDOWN
                && msg.wParam.0 == 0x0D
                && let Ok(cmd_edit) = GetDlgItem(Some(hwnd), ID_EDIT_COMMAND as i32)
                && GetFocus() == cmd_edit
            {
                let _ = PostMessageW(
                    Some(hwnd),
                    WM_COMMAND,
                    WPARAM(ID_BTN_RUN_CMD as usize),
                    LPARAM(0),
                );
                continue;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    runtime.set_wake_callback(None);
    Ok(())
}

fn spawn_voice_overlay_pill(
    hinstance: HINSTANCE,
    main_state_ptr: *mut MainAppState,
) -> Option<HWND> {
    let pill_w = 320;
    let pill_h = 56;
    let mut work = RECT::default();
    let _ = unsafe {
        SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            Some((&raw mut work).cast()),
            Default::default(),
        )
    };
    let px = work.left + ((work.right - work.left - pill_w) / 2).max(0);
    let py = (work.bottom - pill_h - 24).max(work.top);

    let Ok(pill) = (unsafe {
        CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED,
            PILL_CLASS_NAME,
            w!("VCA Listening"),
            WS_POPUP,
            px,
            py,
            pill_w,
            pill_h,
            None,
            None,
            Some(hinstance),
            Some(main_state_ptr.cast()),
        )
    }) else {
        return None;
    };

    unsafe {
        let rgn = CreateRoundRectRgn(0, 0, pill_w + 1, pill_h + 1, pill_h, pill_h);
        if !rgn.is_invalid() {
            let _ = SetWindowRgn(pill, Some(rgn), true);
        }
        let _ = SetLayeredWindowAttributes(pill, COLORREF(0), 238, LWA_ALPHA);
        let _ = ShowWindow(pill, SW_HIDE);
    }
    Some(pill)
}

unsafe extern "system" fn pill_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_CREATE {
        let cs = unsafe { &*(lparam.0 as *const CREATESTRUCTW) };
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);
        }
        return LRESULT(0);
    }
    let state_ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut MainAppState;
    if state_ptr.is_null() {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }
    let st = unsafe { &mut *state_ptr };

    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            paint_voice_overlay_pill(hwnd, st);
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn paint_voice_overlay_pill(hwnd: HWND, st: &MainAppState) {
    let mut ps = PAINTSTRUCT::default();
    let screen_hdc = unsafe { BeginPaint(hwnd, &mut ps) };
    let mut rc = RECT::default();
    unsafe {
        let _ = GetClientRect(hwnd, &mut rc);
    }
    let width = (rc.right - rc.left).max(1);
    let height = (rc.bottom - rc.top).max(1);

    let (hdc, mem_dc, mem_bmp, old_bmp) = unsafe {
        let mdc = CreateCompatibleDC(Some(screen_hdc));
        let mbmp = CreateCompatibleBitmap(screen_hdc, width, height);
        if !mdc.is_invalid() && !mbmp.is_invalid() {
            let ob = SelectObject(mdc, HGDIOBJ(mbmp.0));
            (mdc, Some(mdc), Some(mbmp), Some(ob))
        } else {
            if !mdc.is_invalid() {
                let _ = DeleteDC(mdc);
            }
            if !mbmp.is_invalid() {
                let _ = DeleteObject(HGDIOBJ(mbmp.0));
            }
            (screen_hdc, None, None, None)
        }
    };

    let (p_fg, _, p_border) = phase_colors(st.last_snapshot.phase);
    draw_rounded_card(
        hdc,
        RECT {
            left: 1,
            top: 1,
            right: width - 1,
            bottom: height - 1,
        },
        height - 2,
        rgb(12, 18, 32),
        p_border,
    );

    // Animated waveform equalizer bars inside floating pill
    draw_waveform_bars(hdc, 22, height / 2, 12, st.anim_tick, true, p_fg, CLR_CYAN);

    unsafe {
        SetBkMode(hdc, TRANSPARENT);
        let old_f = SelectObject(hdc, HGDIOBJ(st.gdi.font_section.0));
        SetTextColor(hdc, CLR_TEXT);
        let status_label = match st.last_snapshot.phase {
            RuntimePhase::Listening => "Listening... speak now",
            RuntimePhase::Recognizing => "Recognizing speech...",
            RuntimePhase::WaitingForClarification => "Waiting for clarification...",
            RuntimePhase::Interpreting
            | RuntimePhase::WaitingForApplication
            | RuntimePhase::Executing => {
                if !st.last_snapshot.live_transcript.trim().is_empty() {
                    st.last_snapshot.live_transcript.as_str()
                } else {
                    st.last_snapshot.current_step.as_str()
                }
            }
            _ if st.last_snapshot.listening => "Listening... speak now",
            _ => st.last_snapshot.phase.label(),
        };
        let mut trc = RECT {
            left: 102,
            top: 6,
            right: width - 20,
            bottom: height - 6,
        };
        let mut tw = wide(status_label);
        DrawTextW(
            hdc,
            &mut tw,
            &mut trc,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
        );
        SelectObject(hdc, old_f);

        if let (Some(mdc), Some(mbmp), Some(ob)) = (mem_dc, mem_bmp, old_bmp) {
            let _ = BitBlt(screen_hdc, 0, 0, width, height, Some(mdc), 0, 0, SRCCOPY);
            SelectObject(mdc, ob);
            let _ = DeleteObject(HGDIOBJ(mbmp.0));
            let _ = DeleteDC(mdc);
        }
        let _ = EndPaint(hwnd, &ps);
    }
}

fn centered_position(width: i32, height: i32) -> (i32, i32) {
    let mut work = RECT::default();
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            Some((&raw mut work).cast()),
            Default::default(),
        )
    };
    if ok.is_ok() {
        let x = work.left + ((work.right - work.left - width) / 2).max(0);
        let y = work.top + ((work.bottom - work.top - height) / 2).max(0);
        (x, y)
    } else {
        (CW_USEDEFAULT, CW_USEDEFAULT)
    }
}

type WndProcEntry = (
    PCWSTR,
    Option<unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT>,
);

fn register_window_classes(hinstance: HINSTANCE) -> Result<()> {
    let cursor = unsafe { LoadCursorW(None, IDC_ARROW) }.unwrap_or_default();
    let classes: &[WndProcEntry] = &[
        (MAIN_CLASS_NAME, Some(main_wnd_proc)),
        (PILL_CLASS_NAME, Some(pill_wnd_proc)),
        (SETTINGS_CLASS_NAME, Some(settings_wnd_proc)),
        (CONFIRM_CLASS_NAME, Some(confirm_wnd_proc)),
        (SETUP_CLASS_NAME, Some(setup_wnd_proc)),
    ];

    for (name, proc_fn) in classes {
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: *proc_fn,
            hInstance: hinstance,
            hCursor: cursor,
            hbrBackground: HBRUSH(std::ptr::null_mut()),
            lpszClassName: *name,
            ..Default::default()
        };
        let atom = unsafe { RegisterClassExW(&wc) };
        if atom == 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() != Some(1410) {
                return Err(anyhow!("RegisterClassExW failed: {err}"));
            }
        }
    }
    Ok(())
}

unsafe extern "system" fn main_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_CREATE {
        let cs = unsafe { &*(lparam.0 as *const CREATESTRUCTW) };
        let state_ptr = cs.lpCreateParams as *mut MainAppState;
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize);
            let st = &mut *state_ptr;
            st.hwnd = hwnd;
            let dpi = GetDpiForWindow(hwnd).max(96);
            st.gdi.destroy();
            st.gdi = GdiResources::create(dpi);
            st.create_controls(hwnd);
            st.add_or_update_tray(true);
        }
        return LRESULT(0);
    }

    let state_ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut MainAppState;
    if state_ptr.is_null() {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }
    let st = unsafe { &mut *state_ptr };

    match msg {
        WM_GETMINMAXINFO => {
            let mmi = unsafe { &mut *(lparam.0 as *mut MINMAXINFO) };
            mmi.ptMinTrackSize.x = 800;
            mmi.ptMinTrackSize.y = 580;
            LRESULT(0)
        }
        WM_SIZE => {
            let w = (lparam.0 & 0xFFFF) as i32;
            let h = ((lparam.0 >> 16) & 0xFFFF) as i32;
            st.layout(w, h);
            LRESULT(0)
        }
        WM_VCA_RUNTIME_EVENT => {
            st.sync_from_runtime(wparam.0 == 1);
            LRESULT(0)
        }
        WM_TIMER => {
            if wparam.0 == TIMER_SMOKE_EXIT {
                st.begin_clean_exit();
            } else if wparam.0 == TIMER_SHUTDOWN_POLL {
                let snap = st.runtime.snapshot();
                if snap.shutdown_completed {
                    st.finish_destroy_and_quit();
                }
            } else if wparam.0 == TIMER_WAVE_ANIM {
                st.anim_tick = st.anim_tick.wrapping_add(1);
                unsafe {
                    let _ = InvalidateRect(
                        Some(hwnd),
                        Some(&RECT {
                            left: 20,
                            top: 116,
                            right: 900,
                            bottom: 226,
                        }),
                        false,
                    );
                    if let Some(pill) = st.pill_hwnd {
                        let _ = InvalidateRect(Some(pill), None, false);
                    }
                }
            }
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            paint_main_window(hwnd, st);
            LRESULT(0)
        }
        WM_DRAWITEM => {
            let id = wparam.0 as isize;
            let underlay = if id == ID_BTN_LISTEN
                || id == ID_BTN_CANCEL
                || id == ID_BTN_SETTINGS
                || id == ID_BTN_SETUP
                || id == ID_BTN_HIDE
                || id == ID_BTN_RUN_CMD
                || id == ID_BTN_REFRESH_MODELS
                || id == ID_BTN_CLEAR_TASK
                || id == ID_BTN_CLEAR_CHAT
            {
                CLR_SURFACE
            } else if id == ID_BTN_CONFIRM_BANNER_APPROVE || id == ID_BTN_CONFIRM_BANNER_CANCEL {
                CLR_WARN_BG
            } else if (ID_MODEL_USE_BASE..ID_MODEL_USE_BASE + MAX_VISIBLE_MODEL_ROWS as isize)
                .contains(&id)
                || (ID_MODEL_OFFLOAD_BASE..ID_MODEL_OFFLOAD_BASE + MAX_VISIBLE_MODEL_ROWS as isize)
                    .contains(&id)
            {
                let idx = if id >= ID_MODEL_OFFLOAD_BASE {
                    (id - ID_MODEL_OFFLOAD_BASE) as usize
                } else {
                    (id - ID_MODEL_USE_BASE) as usize
                };
                st.visible_models
                    .get(idx)
                    .map(|m| {
                        if m.is_loading {
                            CLR_WARN_BG
                        } else if m.is_loaded {
                            CLR_ROW_LOADED
                        } else if m.is_configured {
                            CLR_ROW_ACTIVE
                        } else {
                            CLR_ROW_IDLE
                        }
                    })
                    .unwrap_or(CLR_SURFACE)
            } else {
                CLR_BG
            };
            handle_draw_item(
                lparam,
                main_button_role(id, st),
                st.gdi.font_section,
                underlay,
            )
        }
        WM_CTLCOLORSTATIC | WM_CTLCOLOREDIT | WM_CTLCOLORBTN => {
            let hdc = HDC(wparam.0 as *mut _);
            let ctrl = HWND(lparam.0 as *mut _);
            unsafe {
                SetBkMode(hdc, TRANSPARENT);
                if ctrl == st.controls.edit_command {
                    SetBkColor(hdc, CLR_INPUT);
                    SetTextColor(hdc, CLR_TEXT);
                    LRESULT(st.gdi.brush_input.0 as isize)
                } else if ctrl == st.controls.edit_activity {
                    SetBkColor(hdc, CLR_SURFACE);
                    SetTextColor(hdc, CLR_TEXT_BODY);
                    LRESULT(st.gdi.brush_surface.0 as isize)
                } else {
                    SetBkColor(hdc, CLR_BG);
                    SetTextColor(hdc, CLR_TEXT);
                    LRESULT(st.gdi.brush_bg.0 as isize)
                }
            }
        }
        WM_VCA_TRAY => {
            let event = (lparam.0 & 0xFFFF) as u32;
            if event == WM_RBUTTONUP {
                show_tray_context_menu(hwnd, st);
            } else if event == WM_LBUTTONDBLCLK {
                unsafe {
                    let _ = ShowWindow(hwnd, SW_RESTORE);
                    let _ = SetForegroundWindow(hwnd);
                }
            }
            LRESULT(0)
        }
        WM_COMMAND => {
            let cmd_id = (wparam.0 & 0xFFFF) as isize;
            let cmd_usize = cmd_id as usize;
            if (ID_MODEL_USE_BASE..ID_MODEL_USE_BASE + MAX_VISIBLE_MODEL_ROWS as isize)
                .contains(&cmd_id)
            {
                let idx = (cmd_id - ID_MODEL_USE_BASE) as usize;
                if let Some(m) = st.visible_models.get(idx).cloned() {
                    let _ = st.runtime.try_send(RuntimeCommand::ActivateModel {
                        kind: m.kind,
                        id: m.id,
                        persist: true,
                    });
                }
                return LRESULT(0);
            }
            if (ID_MODEL_OFFLOAD_BASE..ID_MODEL_OFFLOAD_BASE + MAX_VISIBLE_MODEL_ROWS as isize)
                .contains(&cmd_id)
            {
                let idx = (cmd_id - ID_MODEL_OFFLOAD_BASE) as usize;
                if let Some(m) = st.visible_models.get(idx).cloned() {
                    let _ = st.runtime.try_send(RuntimeCommand::OffloadModel {
                        kind: m.kind,
                        id: m.id,
                        persist: true,
                    });
                }
                return LRESULT(0);
            }
            match cmd_id {
                ID_BTN_LISTEN => {
                    if st.last_snapshot.listening {
                        let _ = st.runtime.try_send(RuntimeCommand::StopListening);
                    } else {
                        let _ = st.runtime.try_send(RuntimeCommand::StartListening);
                    }
                }
                ID_BTN_CANCEL => {
                    let _ = st
                        .runtime
                        .try_send(RuntimeCommand::CancelActive("user clicked Cancel".into()));
                }
                ID_BTN_RUN_CMD => {
                    let text = get_ctrl_text(st.controls.edit_command);
                    if !text.trim().is_empty() {
                        set_ctrl_text(st.controls.edit_command, "");
                        let _ = st.runtime.try_send(RuntimeCommand::SubmitUtterance(text));
                    }
                }
                ID_EDIT_COMMAND => {
                    let notif = ((wparam.0 >> 16) & 0xFFFF) as u16;
                    if notif == 0x0100 || notif == 0x0200 {
                        unsafe {
                            let _ = InvalidateRect(Some(hwnd), None, false);
                        }
                    }
                }
                ID_BTN_REFRESH_MODELS => {
                    let _ = st.runtime.try_send(RuntimeCommand::RefreshDiagnostics);
                }
                ID_BTN_CLEAR_TASK => {
                    let _ = st.runtime.try_send(RuntimeCommand::ClearTaskContext);
                }
                ID_BTN_CLEAR_CHAT => {
                    let _ = st.runtime.try_send(RuntimeCommand::ClearConversation);
                }
                ID_BTN_CONFIRM_BANNER_APPROVE => {
                    if let Some(conf) = &st.last_snapshot.pending_confirmation {
                        let _ = st.runtime.try_send(RuntimeCommand::RespondConfirmation {
                            workflow_id: conf.workflow_id,
                            generation: conf.generation,
                            approved: true,
                        });
                    }
                }
                ID_BTN_CONFIRM_BANNER_CANCEL => {
                    if let Some(conf) = &st.last_snapshot.pending_confirmation {
                        let _ = st.runtime.try_send(RuntimeCommand::RespondConfirmation {
                            workflow_id: conf.workflow_id,
                            generation: conf.generation,
                            approved: false,
                        });
                    }
                }
                ID_BTN_HIDE => unsafe {
                    let _ = ShowWindow(hwnd, SW_HIDE);
                },
                ID_BTN_SETTINGS => open_settings_window(st),
                ID_BTN_SETUP => open_setup_window(st),
                _ => match cmd_usize {
                    IDM_TRAY_OPEN => unsafe {
                        let _ = ShowWindow(hwnd, SW_RESTORE);
                        let _ = SetForegroundWindow(hwnd);
                    },
                    IDM_TRAY_START_LISTEN => {
                        let _ = st.runtime.try_send(RuntimeCommand::StartListening);
                    }
                    IDM_TRAY_STOP_LISTEN => {
                        let _ = st.runtime.try_send(RuntimeCommand::StopListening);
                    }
                    IDM_TRAY_CANCEL => {
                        let _ = st
                            .runtime
                            .try_send(RuntimeCommand::CancelActive("tray Cancel".into()));
                    }
                    IDM_TRAY_SETTINGS | IDM_TRAY_STATUS => {
                        if cmd_usize == IDM_TRAY_SETTINGS {
                            open_settings_window(st);
                        } else {
                            open_setup_window(st);
                        }
                    }
                    IDM_TRAY_SETUP => open_setup_window(st),
                    IDM_TRAY_EXIT => st.begin_clean_exit(),
                    _ => {}
                },
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            if st.exiting {
                st.finish_destroy_and_quit();
            } else {
                unsafe {
                    let _ = ShowWindow(hwnd, SW_HIDE);
                }
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            st.remove_tray();
            st.gdi.destroy();
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                drop(Box::from_raw(state_ptr));
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn paint_main_window(hwnd: HWND, st: &MainAppState) {
    let mut ps = PAINTSTRUCT::default();
    let screen_hdc = unsafe { BeginPaint(hwnd, &mut ps) };
    let mut rc = RECT::default();
    unsafe {
        let _ = GetClientRect(hwnd, &mut rc);
    }
    let width = (rc.right - rc.left).max(1);
    let height = (rc.bottom - rc.top).max(1);

    let (hdc, mem_dc, mem_bmp, old_bmp) = unsafe {
        let mdc = CreateCompatibleDC(Some(screen_hdc));
        let mbmp = CreateCompatibleBitmap(screen_hdc, width, height);
        if !mdc.is_invalid() && !mbmp.is_invalid() {
            let ob = SelectObject(mdc, HGDIOBJ(mbmp.0));
            (mdc, Some(mdc), Some(mbmp), Some(ob))
        } else {
            if !mdc.is_invalid() {
                let _ = DeleteDC(mdc);
            }
            if !mbmp.is_invalid() {
                let _ = DeleteObject(HGDIOBJ(mbmp.0));
            }
            (screen_hdc, None, None, None)
        }
    };

    unsafe {
        FillRect(hdc, &rc, st.gdi.brush_bg);
        SetBkMode(hdc, TRANSPARENT);

        // 1. Top Header Bar (0..62px)
        FillRect(
            hdc,
            &RECT {
                left: 0,
                top: 0,
                right: width,
                bottom: 62,
            },
            st.gdi.brush_surface,
        );
        let pen = CreatePen(PS_SOLID, 1, CLR_BORDER);
        let old_pen = SelectObject(hdc, HGDIOBJ(pen.0));
        let _ = MoveToEx(hdc, 0, 62, None);
        let _ = LineTo(hdc, width, 62);
        SelectObject(hdc, old_pen);
        let _ = DeleteObject(HGDIOBJ(pen.0));

        // Glowing vector mic badge + brand
        draw_rounded_card(
            hdc,
            RECT {
                left: 20,
                top: 13,
                right: 56,
                bottom: 49,
            },
            12,
            CLR_ACCENT,
            CLR_ACCENT_BORDER,
        );
        draw_mic_emblem(hdc, 38, 31, CLR_TEXT);

        let old_font = SelectObject(hdc, HGDIOBJ(st.gdi.font_brand.0));
        SetTextColor(hdc, CLR_TEXT);
        let mut title_w = wide("VCA");
        DrawTextW(
            hdc,
            &mut title_w,
            &mut RECT {
                left: 66,
                top: 14,
                right: 118,
                bottom: 46,
            },
            DT_LEFT | DT_VCENTER | DT_SINGLELINE,
        );

        // Semantic status pill
        let (p_fg, p_bg, p_border) = phase_colors(st.last_snapshot.phase);
        draw_rounded_card(
            hdc,
            RECT {
                left: 120,
                top: 17,
                right: 300,
                bottom: 45,
            },
            14,
            p_bg,
            p_border,
        );
        draw_dot(hdc, 136, 31, 4, p_fg);
        SelectObject(hdc, HGDIOBJ(st.gdi.font_section.0));
        SetTextColor(hdc, p_fg);
        let mut label_w = wide(st.last_snapshot.phase.label());
        DrawTextW(
            hdc,
            &mut label_w,
            &mut RECT {
                left: 146,
                top: 17,
                right: 292,
                bottom: 45,
            },
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
        );

        // 2. Compact Readiness Chips Strip (y = 74..104)
        let pad = 20;
        let d = &st.last_snapshot.diagnostics;
        let chips: [(&str, COLORREF); 4] = [
            (
                if st.last_snapshot.listening {
                    "Mic Listening"
                } else if d.mic_ready {
                    "Mic Ready"
                } else {
                    "Mic Unavail"
                },
                if st.last_snapshot.listening {
                    CLR_DOT_WARN
                } else if d.mic_ready {
                    CLR_DOT_OK
                } else {
                    CLR_ERR_BORDER
                },
            ),
            (
                if st.last_snapshot.phase == RuntimePhase::Recognizing {
                    "STT Busy"
                } else if d
                    .models
                    .iter()
                    .any(|m| m.kind == crate::runtime::ManagedModelKind::Speech && m.is_loading)
                {
                    "Speech Loading"
                } else if d.stt_ready {
                    "Voice ONNX Ready"
                } else {
                    "Speech Unavail"
                },
                if st.last_snapshot.phase == RuntimePhase::Recognizing
                    || d.models
                        .iter()
                        .any(|m| m.kind == crate::runtime::ManagedModelKind::Speech && m.is_loading)
                {
                    CLR_DOT_WARN
                } else if d.stt_ready {
                    CLR_DOT_OK
                } else {
                    CLR_ERR_BORDER
                },
            ),
            (
                if st.last_snapshot.loading_model_label.is_some()
                    || d.models
                        .iter()
                        .any(|m| m.kind != crate::runtime::ManagedModelKind::Speech && m.is_loading)
                {
                    "Ollama Loading"
                } else if !d.reasoning_enabled {
                    "Reasoning Off"
                } else if d.reasoning_ready {
                    if d.reasoning_backend == "ollama" {
                        "Ollama Ready"
                    } else {
                        "GGUF Ready"
                    }
                } else if d.ollama_daemon_running {
                    "Ollama Busy"
                } else {
                    "Ollama Offline"
                },
                if st.last_snapshot.loading_model_label.is_some()
                    || d.models
                        .iter()
                        .any(|m| m.kind != crate::runtime::ManagedModelKind::Speech && m.is_loading)
                    || (!d.reasoning_ready && d.ollama_daemon_running)
                {
                    CLR_DOT_WARN
                } else if d.reasoning_ready {
                    CLR_DOT_OK
                } else {
                    CLR_DOT_OFF
                },
            ),
            (
                if d.chrome_bridge_connected {
                    "Chrome Connected"
                } else {
                    "Chrome Disconn."
                },
                if d.chrome_bridge_connected {
                    CLR_DOT_OK
                } else {
                    CLR_DOT_WARN
                },
            ),
        ];

        let mut cx = pad;
        let chip_y = 74;
        let chip_h = 28;
        SelectObject(hdc, HGDIOBJ(st.gdi.font_micro.0));
        for (text, dot_c) in chips {
            let w_est = ((text.len() as i32) * 7 + 30).clamp(96, 170);
            if cx + w_est > width - pad - 88 {
                break;
            }
            draw_rounded_card(
                hdc,
                RECT {
                    left: cx,
                    top: chip_y,
                    right: cx + w_est,
                    bottom: chip_y + chip_h,
                },
                10,
                CLR_SURFACE,
                CLR_BORDER,
            );
            draw_dot(hdc, cx + 13, chip_y + chip_h / 2, 3, dot_c);
            SetTextColor(hdc, CLR_TEXT_BODY);
            let mut tw = wide(text);
            DrawTextW(
                hdc,
                &mut tw,
                &mut RECT {
                    left: cx + 22,
                    top: chip_y,
                    right: cx + w_est - 8,
                    bottom: chip_y + chip_h,
                },
                DT_LEFT | DT_VCENTER | DT_SINGLELINE,
            );
            cx += w_est + 8;
        }
        let apps_rc = RECT {
            left: (width - pad - 84).max(cx),
            top: chip_y,
            right: width - pad,
            bottom: chip_y + chip_h,
        };
        draw_rounded_card(hdc, apps_rc, 10, CLR_SURFACE, CLR_BORDER);
        draw_dot(
            hdc,
            apps_rc.left + 13,
            chip_y + chip_h / 2,
            3,
            CLR_ACCENT_BORDER,
        );
        SetTextColor(hdc, CLR_TEXT_BODY);
        let mut apps_w = wide(&format!("{} Apps", d.registered_apps_count));
        DrawTextW(
            hdc,
            &mut apps_w,
            &mut RECT {
                left: apps_rc.left + 22,
                top: chip_y,
                right: apps_rc.right - 8,
                bottom: chip_y + chip_h,
            },
            DT_LEFT | DT_VCENTER | DT_SINGLELINE,
        );

        // 3. Hero Voice Waveform & Command Spotlight Card (y = 116..226)
        let hero_active = is_overlay_active_phase(&st.last_snapshot);
        draw_rounded_card(
            hdc,
            RECT {
                left: pad,
                top: 116,
                right: width - pad,
                bottom: 226,
            },
            14,
            CLR_SURFACE,
            if hero_active { p_border } else { CLR_BORDER },
        );
        draw_waveform_bars(
            hdc,
            pad + 16,
            133,
            12,
            st.anim_tick,
            hero_active,
            if hero_active { p_fg } else { CLR_DOT_OFF },
            CLR_CYAN,
        );
        SelectObject(hdc, HGDIOBJ(st.gdi.font_section.0));
        SetTextColor(hdc, if hero_active { p_fg } else { CLR_MUTED });
        let hero_status = format_hero_status_line(&st.last_snapshot);
        let mut hstat_w = wide(&hero_status);
        DrawTextW(
            hdc,
            &mut hstat_w,
            &mut RECT {
                left: pad + 96,
                top: 122,
                right: width - pad - 16,
                bottom: 146,
            },
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
        );

        let well_border = if GetFocus() == st.controls.edit_command {
            CLR_BORDER_ACTIVE
        } else {
            CLR_BORDER
        };
        draw_rounded_card(
            hdc,
            RECT {
                left: pad + 14,
                top: 152,
                right: width - pad - 14 - 88 - 10,
                bottom: 188,
            },
            10,
            CLR_INPUT,
            well_border,
        );
        SetTextColor(hdc, CLR_ACCENT_BORDER);
        let mut prompt_w = wide(">");
        DrawTextW(
            hdc,
            &mut prompt_w,
            &mut RECT {
                left: pad + 18,
                top: 152,
                right: pad + 32,
                bottom: 188,
            },
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
        );

        // Compact single-line workflow/execution/error readout beneath input well
        SelectObject(hdc, HGDIOBJ(st.gdi.font_micro.0));
        let (summary_clr, summary_line) = format_pipeline_summary_line(&st.last_snapshot);
        SetTextColor(hdc, summary_clr);
        let mut sum_w = wide(&summary_line);
        DrawTextW(
            hdc,
            &mut sum_w,
            &mut RECT {
                left: pad + 16,
                top: 196,
                right: width - pad - 16,
                bottom: 218,
            },
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
        );

        // 4. Local Models & Memory Manager Card (y = 238)
        let models_top = 238;
        let models_h = st.models_card_height();
        draw_rounded_card(
            hdc,
            RECT {
                left: pad,
                top: models_top,
                right: width - pad,
                bottom: models_top + models_h,
            },
            14,
            CLR_SURFACE,
            CLR_BORDER,
        );
        draw_dot(hdc, pad + 18, models_top + 22, 4, CLR_ACCENT_BORDER);
        SelectObject(hdc, HGDIOBJ(st.gdi.font_micro.0));
        SetTextColor(hdc, CLR_TEXT);
        let mut mhdr_w = wide(&format!(
            "ACTIVE & AVAILABLE LOCAL MODELS ({})",
            d.models.len()
        ));
        DrawTextW(
            hdc,
            &mut mhdr_w,
            &mut RECT {
                left: pad + 28,
                top: models_top + 11,
                right: width - pad - 100,
                bottom: models_top + 33,
            },
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
        );

        if st.visible_models.is_empty() {
            SelectObject(hdc, HGDIOBJ(st.gdi.font_section.0));
            SetTextColor(hdc, CLR_MUTED);
            let mut empty_w = wide("No local Speech ONNX, Ollama, or GGUF models detected yet.");
            DrawTextW(
                hdc,
                &mut empty_w,
                &mut RECT {
                    left: pad + 18,
                    top: models_top + 44,
                    right: width - pad - 18,
                    bottom: models_top + 74,
                },
                DT_LEFT | DT_VCENTER | DT_SINGLELINE,
            );
        } else {
            for (idx, m) in st.visible_models.iter().enumerate() {
                let row_y = models_top + 40 + (idx as i32) * 32;
                let (row_fill, row_border, dot_clr) = if m.is_loading {
                    (CLR_WARN_BG, CLR_WARN_BORDER, CLR_DOT_WARN)
                } else if m.is_loaded {
                    (CLR_ROW_LOADED, CLR_SUCCESS_BORDER, CLR_DOT_OK)
                } else if m.is_configured {
                    (CLR_ROW_ACTIVE, CLR_BORDER_ACTIVE, CLR_ACCENT_BORDER)
                } else {
                    (CLR_ROW_IDLE, CLR_BORDER, CLR_DOT_OFF)
                };
                draw_rounded_card(
                    hdc,
                    RECT {
                        left: pad + 14,
                        top: row_y,
                        right: width - pad - 14,
                        bottom: row_y + 28,
                    },
                    8,
                    row_fill,
                    row_border,
                );
                draw_dot(hdc, pad + 26, row_y + 14, 3, dot_clr);

                let kind_tag = match m.kind {
                    ManagedModelKind::Speech => "SPEECH ONNX",
                    ManagedModelKind::Ollama => "OLLAMA",
                    ManagedModelKind::Gguf => "GGUF LOCAL",
                };
                SelectObject(hdc, HGDIOBJ(st.gdi.font_section.0));
                SetTextColor(hdc, CLR_TEXT);
                let mut name_w = wide(&m.display_name);
                DrawTextW(
                    hdc,
                    &mut name_w,
                    &mut RECT {
                        left: pad + 38,
                        top: row_y,
                        right: pad + 300,
                        bottom: row_y + 28,
                    },
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
                );

                SelectObject(hdc, HGDIOBJ(st.gdi.font_micro.0));
                SetTextColor(hdc, CLR_MUTED);
                let meta = format!("{kind_tag}  •  {}  •  {}", m.size_label, m.detail);
                let mut meta_w = wide(&meta);
                DrawTextW(
                    hdc,
                    &mut meta_w,
                    &mut RECT {
                        left: pad + 306,
                        top: row_y,
                        right: width - pad - 160,
                        bottom: row_y + 28,
                    },
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
                );
            }
        }

        // 5. Optional Confirmation Banner
        let after_models_y = models_top + models_h + 12;
        let activity_card_top = if let Some(conf) = &st.last_snapshot.pending_confirmation {
            draw_rounded_card(
                hdc,
                RECT {
                    left: pad,
                    top: after_models_y,
                    right: width - pad,
                    bottom: after_models_y + 50,
                },
                12,
                CLR_WARN_BG,
                CLR_WARN_BORDER,
            );
            draw_dot(hdc, pad + 18, after_models_y + 25, 5, CLR_DOT_WARN);
            SelectObject(hdc, HGDIOBJ(st.gdi.font_section.0));
            SetTextColor(hdc, CLR_WARN_TEXT);
            let mut banner_w = wide(&format!(
                "Confirmation Required: {} ({})",
                conf.proposed_action, conf.target_app
            ));
            DrawTextW(
                hdc,
                &mut banner_w,
                &mut RECT {
                    left: pad + 32,
                    top: after_models_y + 6,
                    right: width - pad - 186,
                    bottom: after_models_y + 44,
                },
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
            );
            after_models_y + 60
        } else {
            after_models_y
        };

        // 6. Recent Activity Timeline Card
        let act_rc = RECT {
            left: pad,
            top: activity_card_top,
            right: width - pad,
            bottom: (height - pad).max(activity_card_top + 96),
        };
        draw_rounded_card(hdc, act_rc, 14, CLR_SURFACE, CLR_BORDER);
        draw_dot(hdc, act_rc.left + 18, act_rc.top + 18, 4, CLR_ACCENT_BORDER);
        SelectObject(hdc, HGDIOBJ(st.gdi.font_micro.0));
        SetTextColor(hdc, CLR_MUTED);
        let mut albl_w = wide(&format!(
            "RECENT ACTIVITY   •   Workflow: {}",
            st.last_snapshot.current_workflow
        ));
        DrawTextW(
            hdc,
            &mut albl_w,
            &mut RECT {
                left: act_rc.left + 28,
                top: act_rc.top + 9,
                right: act_rc.right - 182,
                bottom: act_rc.top + 27,
            },
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
        );

        SelectObject(hdc, old_font);

        if let (Some(mdc), Some(mbmp), Some(ob)) = (mem_dc, mem_bmp, old_bmp) {
            let _ = BitBlt(screen_hdc, 0, 0, width, height, Some(mdc), 0, 0, SRCCOPY);
            SelectObject(mdc, ob);
            let _ = DeleteObject(HGDIOBJ(mbmp.0));
            let _ = DeleteDC(mdc);
        }
        let _ = EndPaint(hwnd, &ps);
    }
}

fn show_tray_context_menu(hwnd: HWND, st: &MainAppState) {
    let Ok(menu) = (unsafe { CreatePopupMenu() }) else {
        return;
    };
    let snap = &st.last_snapshot;
    let status_text = wide(&format!("Status: {}", snap.phase.label()));

    unsafe {
        let _ = AppendMenuW(menu, MF_STRING, IDM_TRAY_OPEN, w!("Open VCA"));
        let _ = AppendMenuW(
            menu,
            MF_STRING
                | if snap.listening {
                    MF_GRAYED
                } else {
                    Default::default()
                },
            IDM_TRAY_START_LISTEN,
            w!("Start Listening"),
        );
        let _ = AppendMenuW(
            menu,
            MF_STRING
                | if !snap.listening {
                    MF_GRAYED
                } else {
                    Default::default()
                },
            IDM_TRAY_STOP_LISTEN,
            w!("Stop Listening"),
        );
        let _ = AppendMenuW(menu, MF_STRING, IDM_TRAY_CANCEL, w!("Cancel Active"));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(
            menu,
            MF_STRING | MF_DISABLED,
            IDM_TRAY_STATUS,
            PCWSTR(status_text.as_ptr()),
        );
        let _ = AppendMenuW(menu, MF_STRING, IDM_TRAY_SETTINGS, w!("Settings..."));
        let _ = AppendMenuW(
            menu,
            MF_STRING,
            IDM_TRAY_SETUP,
            w!("Setup && Diagnostics..."),
        );
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, IDM_TRAY_EXIT, w!("Exit VCA"));

        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(hwnd);
        let _ = TrackPopupMenu(
            menu,
            TPM_LEFTALIGN | TPM_BOTTOMALIGN,
            pt.x,
            pt.y,
            None,
            hwnd,
            None,
        );
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
    }
}

// ---------------------------------------------------------------------------
// Native Confirmation Dialog
// ---------------------------------------------------------------------------

struct ConfirmDialogState {
    runtime: VcaRuntimeHandle,
    workflow_id: u64,
    generation: u64,
    responded: bool,
    font_title: HFONT,
    font_body: HFONT,
    font_btn: HFONT,
    brush_bg: HBRUSH,
    brush_surface: HBRUSH,
}

fn spawn_confirmation_window(
    hinstance: HINSTANCE,
    parent: HWND,
    info: &ConfirmationPromptInfo,
) -> Option<HWND> {
    let f_title = create_ui_font(w!("Segoe UI"), -15, FW_SEMIBOLD.0);
    let f_body = create_ui_font(w!("Segoe UI"), -13, FW_NORMAL.0);
    let f_btn = create_ui_font(w!("Segoe UI"), -13, FW_SEMIBOLD.0);
    let state = Box::new(ConfirmDialogState {
        runtime: unsafe { &*(GetWindowLongPtrW(parent, GWLP_USERDATA) as *const MainAppState) }
            .runtime
            .clone(),
        workflow_id: info.workflow_id,
        generation: info.generation,
        responded: false,
        font_title: f_title,
        font_body: f_body,
        font_btn: f_btn,
        brush_bg: unsafe { CreateSolidBrush(CLR_BG) },
        brush_surface: unsafe { CreateSolidBrush(CLR_SURFACE) },
    });
    let ptr = Box::into_raw(state);
    let (cx, cy) = centered_position(540, 340);
    let Ok(dlg) = (unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW,
            CONFIRM_CLASS_NAME,
            w!("VCA — Action Confirmation Required"),
            WS_POPUP | WS_CAPTION | WS_SYSMENU | WS_CLIPCHILDREN | WS_VISIBLE,
            cx,
            cy,
            540,
            340,
            Some(parent),
            None,
            Some(hinstance),
            Some(ptr.cast()),
        )
    }) else {
        unsafe {
            drop(Box::from_raw(ptr));
        }
        return None;
    };

    apply_window_chrome(dlg);

    let ro = ES_READONLY as u32 | ES_AUTOHSCROLL as u32;
    let mk_lbl = |t: &str, y: i32| {
        let h = create_child(hinstance, dlg, w!("STATIC"), t, 0, 0, 0, f_body);
        unsafe {
            let _ = SetWindowPos(h, None, 24, y, 128, 22, Default::default());
        }
    };
    let mk_val = |t: &str, y: i32, id: isize| {
        let h = create_child(hinstance, dlg, w!("EDIT"), t, ro, 0, id, f_body);
        unsafe {
            let _ = SetWindowPos(h, None, 160, y, 344, 22, Default::default());
        }
    };

    mk_lbl("Proposed Action", 66);
    mk_val(&info.proposed_action, 66, ID_CONF_ACTION);
    mk_lbl("Target App", 102);
    mk_val(&info.target_app, 102, ID_CONF_TARGET_APP);
    mk_lbl("Target Window", 138);
    mk_val(&info.target_window, 138, ID_CONF_TARGET_WIN);
    mk_lbl("Safety Reason", 174);
    let reason_edit = create_child(
        hinstance,
        dlg,
        w!("EDIT"),
        &info.reason,
        ES_MULTILINE as u32 | ES_READONLY as u32,
        0,
        ID_CONF_REASON,
        f_body,
    );
    unsafe {
        let _ = SetWindowPos(reason_edit, None, 160, 174, 344, 62, Default::default());
    }

    let btn_ok = create_child(
        hinstance,
        dlg,
        w!("BUTTON"),
        "Approve && Execute",
        BS_OWNERDRAW as u32 | WS_TABSTOP.0,
        0,
        ID_CONF_APPROVE,
        f_btn,
    );
    let btn_no = create_child(
        hinstance,
        dlg,
        w!("BUTTON"),
        "Cancel Action",
        BS_OWNERDRAW as u32 | WS_TABSTOP.0,
        0,
        ID_CONF_CANCEL,
        f_btn,
    );
    unsafe {
        let _ = SetWindowPos(btn_ok, None, 224, 254, 152, 34, Default::default());
        let _ = SetWindowPos(btn_no, None, 386, 254, 126, 34, Default::default());
        let _ = SetForegroundWindow(dlg);
    }
    Some(dlg)
}

unsafe extern "system" fn confirm_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_CREATE {
        let cs = unsafe { &*(lparam.0 as *const CREATESTRUCTW) };
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);
        }
        return LRESULT(0);
    }
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut ConfirmDialogState;
    if ptr.is_null() {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }
    let st = unsafe { &mut *ptr };

    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = unsafe { BeginPaint(hwnd, &mut ps) };
            let mut rc = RECT::default();
            unsafe {
                let _ = GetClientRect(hwnd, &mut rc);
                FillRect(hdc, &rc, st.brush_bg);
            }
            draw_rounded_card(
                hdc,
                RECT {
                    left: 16,
                    top: 14,
                    right: rc.right - 16,
                    bottom: 50,
                },
                10,
                CLR_WARN_BG,
                CLR_WARN_BORDER,
            );
            draw_dot(hdc, 34, 32, 5, CLR_DOT_WARN);
            unsafe {
                SetBkMode(hdc, TRANSPARENT);
                let old_f = SelectObject(hdc, HGDIOBJ(st.font_title.0));
                SetTextColor(hdc, CLR_WARN_TEXT);
                let mut tw = wide("Security Confirmation Required");
                DrawTextW(
                    hdc,
                    &mut tw,
                    &mut RECT {
                        left: 48,
                        top: 14,
                        right: rc.right - 24,
                        bottom: 50,
                    },
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE,
                );
                SelectObject(hdc, old_f);
            }
            for (y, h) in [(61, 30), (97, 30), (133, 30), (169, 72)] {
                draw_rounded_card(
                    hdc,
                    RECT {
                        left: 154,
                        top: y,
                        right: 512,
                        bottom: y + h,
                    },
                    8,
                    CLR_SURFACE,
                    CLR_BORDER,
                );
            }
            unsafe {
                let _ = EndPaint(hwnd, &ps);
            }
            LRESULT(0)
        }
        WM_DRAWITEM => {
            let id = wparam.0 as isize;
            let role = if id == ID_CONF_APPROVE {
                ButtonRole::Success
            } else {
                ButtonRole::Secondary
            };
            handle_draw_item(lparam, role, st.font_btn, CLR_BG)
        }
        WM_CTLCOLORSTATIC | WM_CTLCOLOREDIT => {
            let hdc = HDC(wparam.0 as *mut _);
            unsafe {
                SetBkMode(hdc, TRANSPARENT);
                if msg == WM_CTLCOLOREDIT {
                    SetBkColor(hdc, CLR_SURFACE);
                    SetTextColor(hdc, CLR_TEXT);
                    LRESULT(st.brush_surface.0 as isize)
                } else {
                    SetBkColor(hdc, CLR_BG);
                    SetTextColor(hdc, CLR_MUTED);
                    LRESULT(st.brush_bg.0 as isize)
                }
            }
        }
        WM_COMMAND => {
            let id = (wparam.0 & 0xFFFF) as isize;
            if id == ID_CONF_APPROVE || id == ID_CONF_CANCEL {
                st.responded = true;
                let _ = st.runtime.try_send(RuntimeCommand::RespondConfirmation {
                    workflow_id: st.workflow_id,
                    generation: st.generation,
                    approved: id == ID_CONF_APPROVE,
                });
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            if !st.responded {
                st.responded = true;
                let _ = st.runtime.try_send(RuntimeCommand::RespondConfirmation {
                    workflow_id: st.workflow_id,
                    generation: st.generation,
                    approved: false,
                });
            }
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            unsafe {
                let _ = DeleteObject(HGDIOBJ(st.font_title.0));
                let _ = DeleteObject(HGDIOBJ(st.font_body.0));
                let _ = DeleteObject(HGDIOBJ(st.font_btn.0));
                let _ = DeleteObject(HGDIOBJ(st.brush_bg.0));
                let _ = DeleteObject(HGDIOBJ(st.brush_surface.0));
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                drop(Box::from_raw(ptr));
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

// ---------------------------------------------------------------------------
// Native Settings Dialog
// ---------------------------------------------------------------------------

struct SettingsDialogState {
    main_hwnd: HWND,
    runtime: VcaRuntimeHandle,
    base_config: VcaConfig,
    font_sec: HFONT,
    font_body: HFONT,
    font_btn: HFONT,
    brush_bg: HBRUSH,
    brush_surface: HBRUSH,
    brush_input: HBRUSH,
    input_frames: Vec<RECT>,
    reasoning_enabled: bool,
    auto_start_ollama: bool,
    start_minimized: bool,
    launch_on_windows_startup: bool,
}

fn draw_toggle_switch(lparam: LPARAM, checked: bool, font: HFONT) -> LRESULT {
    let dis = unsafe { &*(lparam.0 as *const DRAWITEMSTRUCT) };
    let hdc = dis.hDC;
    let rc = dis.rcItem;
    let focused = (dis.itemState.0 & ODS_FOCUS.0) != 0;

    unsafe {
        let surf_brush = CreateSolidBrush(CLR_SURFACE);
        FillRect(hdc, &rc, surf_brush);
        let _ = DeleteObject(HGDIOBJ(surf_brush.0));

        let text = get_ctrl_text(dis.hwndItem);
        let mut text_w = wide(&text);
        let old_font = SelectObject(hdc, HGDIOBJ(font.0));
        SetBkMode(hdc, TRANSPARENT);
        SetTextColor(hdc, CLR_TEXT_BODY);
        DrawTextW(
            hdc,
            &mut text_w,
            &mut RECT {
                left: rc.left,
                top: rc.top,
                right: (rc.right - 48).max(rc.left + 20),
                bottom: rc.bottom,
            },
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
        );
        SelectObject(hdc, old_font);

        let cy = (rc.top + rc.bottom) / 2;
        let track_rc = RECT {
            left: rc.right - 40,
            top: cy - 10,
            right: rc.right - 2,
            bottom: cy + 10,
        };
        let (track_fill, track_border) = if checked {
            (CLR_ACCENT, CLR_ACCENT_BORDER)
        } else if focused {
            (CLR_BTN_SEC, CLR_BORDER_ACTIVE)
        } else {
            (CLR_INPUT, CLR_BTN_SEC_BORDER)
        };
        draw_rounded_card(hdc, track_rc, 20, track_fill, track_border);

        let thumb_cx = if checked {
            track_rc.right - 10
        } else {
            track_rc.left + 10
        };
        draw_dot(
            hdc,
            thumb_cx,
            cy,
            6,
            if checked { CLR_TEXT } else { CLR_MUTED },
        );
    }
    LRESULT(1)
}

fn open_settings_window(st: &mut MainAppState) {
    if let Some(existing) = st.settings_hwnd {
        unsafe {
            let _ = ShowWindow(existing, SW_RESTORE);
            let _ = SetForegroundWindow(existing);
        }
        return;
    }

    let draft = SettingsDraft::from_config(&st.current_config);
    let f_sec = create_ui_font(w!("Segoe UI"), -12, FW_BOLD.0);
    let f_body = create_ui_font(w!("Segoe UI"), -13, FW_NORMAL.0);
    let f_btn = create_ui_font(w!("Segoe UI"), -13, FW_SEMIBOLD.0);
    let dlg_state = Box::new(SettingsDialogState {
        main_hwnd: st.hwnd,
        runtime: st.runtime.clone(),
        base_config: st.current_config.clone(),
        font_sec: f_sec,
        font_body: f_body,
        font_btn: f_btn,
        brush_bg: unsafe { CreateSolidBrush(CLR_BG) },
        brush_surface: unsafe { CreateSolidBrush(CLR_SURFACE) },
        brush_input: unsafe { CreateSolidBrush(CLR_INPUT) },
        input_frames: Vec::new(),
        reasoning_enabled: draft.reasoning_enabled,
        auto_start_ollama: draft.auto_start_ollama,
        start_minimized: draft.start_minimized,
        launch_on_windows_startup: draft.launch_on_windows_startup,
    });
    let ptr = Box::into_raw(dlg_state);
    let (sx, sy) = centered_position(820, 560);
    let Ok(dlg) = (unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            SETTINGS_CLASS_NAME,
            w!("VCA Settings (SafetyPolicy remains enforced)"),
            WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_CLIPCHILDREN | WS_VISIBLE,
            sx,
            sy,
            820,
            560,
            Some(st.hwnd),
            None,
            Some(st.hinstance),
            Some(ptr.cast()),
        )
    }) else {
        unsafe {
            drop(Box::from_raw(ptr));
        }
        return;
    };
    apply_window_chrome(dlg);

    let st_ref = unsafe { &mut *ptr };

    let mut add_field = |x: i32, y_pos: &mut i32, label: &str, val: &str, id: isize| {
        let lbl = create_child(st.hinstance, dlg, w!("STATIC"), label, 0, 0, 0, f_body);
        let edit = create_child(
            st.hinstance,
            dlg,
            w!("EDIT"),
            val,
            WS_TABSTOP.0 | ES_AUTOHSCROLL as u32,
            0,
            id,
            f_body,
        );
        unsafe {
            let _ = SetWindowPos(lbl, None, x, *y_pos + 4, 168, 20, Default::default());
            let _ = SetWindowPos(edit, None, x + 178, *y_pos + 4, 178, 20, Default::default());
        }
        st_ref.input_frames.push(RECT {
            left: x + 172,
            top: *y_pos,
            right: x + 362,
            bottom: *y_pos + 28,
        });
        *y_pos += 34;
    };
    let add_check = |x: i32, y_pos: &mut i32, label: &str, id: isize| {
        let chk = create_child(
            st.hinstance,
            dlg,
            w!("BUTTON"),
            label,
            BS_OWNERDRAW as u32 | WS_TABSTOP.0,
            0,
            id,
            f_body,
        );
        unsafe {
            let _ = SetWindowPos(chk, None, x, *y_pos, 360, 26, Default::default());
        }
        *y_pos += 30;
    };

    let mut ly = 54;
    add_field(
        30,
        &mut ly,
        "Push-to-Talk Hotkey",
        &draft.push_to_talk,
        ID_SET_PTT,
    );
    add_field(
        30,
        &mut ly,
        "Cancel Hotkey",
        &draft.cancel_hotkey,
        ID_SET_CANCEL_HK,
    );
    add_field(
        30,
        &mut ly,
        "Finish Dictation",
        &draft.finish_dictation,
        ID_SET_DICT_HK,
    );
    add_field(
        30,
        &mut ly,
        "Audio Input Device",
        &draft.preferred_audio_device,
        ID_SET_AUDIO_DEV,
    );
    add_field(
        30,
        &mut ly,
        "Sample Rate (Hz)",
        &draft.audio_sample_rate,
        ID_SET_SAMPLE_RATE,
    );
    add_field(
        30,
        &mut ly,
        "VAD Threshold",
        &draft.vad_threshold,
        ID_SET_VAD,
    );
    add_field(
        30,
        &mut ly,
        "Default Browser",
        &draft.default_browser,
        ID_SET_BROWSER,
    );
    add_field(30, &mut ly, "Log Level", &draft.log_level, ID_SET_LOG_LVL);
    add_check(
        30,
        &mut ly,
        "Start Minimized to System Tray",
        ID_SET_START_MIN,
    );
    add_check(
        30,
        &mut ly,
        "Launch VCA on Windows Startup",
        ID_SET_WIN_STARTUP,
    );
    add_field(30, &mut ly, "Add Folder Name", "", ID_SET_FOLDER_NAME);
    add_field(30, &mut ly, "Add Folder Path", "", ID_SET_FOLDER_PATH);

    let mut ry = 54;
    add_check(
        424,
        &mut ry,
        "Enable Optional Local Reasoning (LLM)",
        ID_SET_REASON_EN,
    );
    add_field(
        424,
        &mut ry,
        "Backend (ollama/llama)",
        &draft.reasoning_backend,
        ID_SET_BACKEND,
    );
    add_field(
        424,
        &mut ry,
        "Ollama Model Tag",
        &draft.ollama_model,
        ID_SET_OLLAMA_MODEL,
    );
    add_field(
        424,
        &mut ry,
        "GGUF Model Path",
        &draft.gguf_model_path,
        ID_SET_GGUF_PATH,
    );
    add_field(424, &mut ry, "Context Size", &draft.ctx_size, ID_SET_CTX);
    add_field(
        424,
        &mut ry,
        "Max Output Tokens",
        &draft.max_tokens,
        ID_SET_MAX_TOK,
    );
    add_field(
        424,
        &mut ry,
        "Timeout (ms)",
        &draft.request_timeout_ms,
        ID_SET_TIMEOUT,
    );
    add_field(
        424,
        &mut ry,
        "Ollama Keep-Alive",
        &draft.ollama_keep_alive,
        ID_SET_KEEPALIVE,
    );
    add_check(
        424,
        &mut ry,
        "Auto-Start Ollama When Needed",
        ID_SET_AUTO_OLLAMA,
    );

    let btn_save = create_child(
        st.hinstance,
        dlg,
        w!("BUTTON"),
        "Save Settings",
        BS_OWNERDRAW as u32 | WS_TABSTOP.0,
        0,
        ID_SET_SAVE,
        f_btn,
    );
    let btn_close = create_child(
        st.hinstance,
        dlg,
        w!("BUTTON"),
        "Cancel",
        BS_OWNERDRAW as u32 | WS_TABSTOP.0,
        0,
        ID_SET_CLOSE,
        f_btn,
    );
    unsafe {
        let _ = SetWindowPos(btn_save, None, 540, 470, 134, 34, Default::default());
        let _ = SetWindowPos(btn_close, None, 684, 470, 102, 34, Default::default());
        let _ = InvalidateRect(Some(dlg), None, false);
    }
    st.settings_hwnd = Some(dlg);
}

unsafe extern "system" fn settings_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_CREATE {
        let cs = unsafe { &*(lparam.0 as *const CREATESTRUCTW) };
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);
        }
        return LRESULT(0);
    }
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut SettingsDialogState;
    if ptr.is_null() {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }
    let st = unsafe { &mut *ptr };

    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = unsafe { BeginPaint(hwnd, &mut ps) };
            let mut rc = RECT::default();
            unsafe {
                let _ = GetClientRect(hwnd, &mut rc);
                FillRect(hdc, &rc, st.brush_bg);
            }
            draw_rounded_card(
                hdc,
                RECT {
                    left: 16,
                    top: 14,
                    right: 400,
                    bottom: 454,
                },
                12,
                CLR_SURFACE,
                CLR_BORDER,
            );
            draw_rounded_card(
                hdc,
                RECT {
                    left: 410,
                    top: 14,
                    right: 792,
                    bottom: 454,
                },
                12,
                CLR_SURFACE,
                CLR_BORDER,
            );

            unsafe {
                SetBkMode(hdc, TRANSPARENT);
                let old_f = SelectObject(hdc, HGDIOBJ(st.font_sec.0));
                SetTextColor(hdc, CLR_ACCENT_BORDER);
                let mut l_hdr = wide("HOTKEYS, AUDIO & GENERAL");
                DrawTextW(
                    hdc,
                    &mut l_hdr,
                    &mut RECT {
                        left: 30,
                        top: 22,
                        right: 386,
                        bottom: 44,
                    },
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
                );
                let mut r_hdr = wide("LOCAL REASONING (OPTIONAL)");
                DrawTextW(
                    hdc,
                    &mut r_hdr,
                    &mut RECT {
                        left: 424,
                        top: 22,
                        right: 778,
                        bottom: 44,
                    },
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE,
                );
                SelectObject(hdc, old_f);
            }

            for frame in &st.input_frames {
                draw_rounded_card(hdc, *frame, 7, CLR_INPUT, CLR_BORDER);
            }
            unsafe {
                let _ = EndPaint(hwnd, &ps);
            }
            LRESULT(0)
        }
        WM_DRAWITEM => {
            let id = wparam.0 as isize;
            match id {
                ID_SET_REASON_EN => draw_toggle_switch(lparam, st.reasoning_enabled, st.font_body),
                ID_SET_AUTO_OLLAMA => {
                    draw_toggle_switch(lparam, st.auto_start_ollama, st.font_body)
                }
                ID_SET_START_MIN => draw_toggle_switch(lparam, st.start_minimized, st.font_body),
                ID_SET_WIN_STARTUP => {
                    draw_toggle_switch(lparam, st.launch_on_windows_startup, st.font_body)
                }
                ID_SET_SAVE => handle_draw_item(lparam, ButtonRole::Primary, st.font_btn, CLR_BG),
                _ => handle_draw_item(lparam, ButtonRole::Secondary, st.font_btn, CLR_BG),
            }
        }
        WM_CTLCOLORSTATIC | WM_CTLCOLORBTN | WM_CTLCOLOREDIT => {
            let hdc = HDC(wparam.0 as *mut _);
            unsafe {
                SetBkMode(hdc, TRANSPARENT);
                if msg == WM_CTLCOLOREDIT {
                    SetBkColor(hdc, CLR_INPUT);
                    SetTextColor(hdc, CLR_TEXT);
                    LRESULT(st.brush_input.0 as isize)
                } else {
                    SetBkColor(hdc, CLR_SURFACE);
                    SetTextColor(hdc, CLR_TEXT_BODY);
                    LRESULT(st.brush_surface.0 as isize)
                }
            }
        }
        WM_COMMAND => {
            let id = (wparam.0 & 0xFFFF) as isize;
            let toggle_invalidate = |cid: isize| unsafe {
                if let Ok(h) = GetDlgItem(Some(hwnd), cid as i32) {
                    let _ = InvalidateRect(Some(h), None, false);
                }
            };
            if id == ID_SET_REASON_EN {
                st.reasoning_enabled = !st.reasoning_enabled;
                toggle_invalidate(id);
            } else if id == ID_SET_AUTO_OLLAMA {
                st.auto_start_ollama = !st.auto_start_ollama;
                toggle_invalidate(id);
            } else if id == ID_SET_START_MIN {
                st.start_minimized = !st.start_minimized;
                toggle_invalidate(id);
            } else if id == ID_SET_WIN_STARTUP {
                st.launch_on_windows_startup = !st.launch_on_windows_startup;
                toggle_invalidate(id);
            } else if id == ID_SET_CLOSE {
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
            } else if id == ID_SET_SAVE {
                let get_i = |cid: isize| unsafe {
                    let h = GetDlgItem(Some(hwnd), cid as i32).unwrap_or_default();
                    get_ctrl_text(h)
                };

                let draft = SettingsDraft {
                    push_to_talk: get_i(ID_SET_PTT),
                    cancel_hotkey: get_i(ID_SET_CANCEL_HK),
                    finish_dictation: get_i(ID_SET_DICT_HK),
                    preferred_audio_device: get_i(ID_SET_AUDIO_DEV),
                    audio_sample_rate: get_i(ID_SET_SAMPLE_RATE),
                    vad_threshold: get_i(ID_SET_VAD),
                    reasoning_enabled: st.reasoning_enabled,
                    reasoning_backend: get_i(ID_SET_BACKEND),
                    ollama_model: get_i(ID_SET_OLLAMA_MODEL),
                    gguf_model_path: get_i(ID_SET_GGUF_PATH),
                    ctx_size: get_i(ID_SET_CTX),
                    max_tokens: get_i(ID_SET_MAX_TOK),
                    request_timeout_ms: get_i(ID_SET_TIMEOUT),
                    ollama_keep_alive: get_i(ID_SET_KEEPALIVE),
                    auto_start_ollama: st.auto_start_ollama,
                    default_browser: get_i(ID_SET_BROWSER),
                    log_level: get_i(ID_SET_LOG_LVL),
                    start_minimized: st.start_minimized,
                    launch_on_windows_startup: st.launch_on_windows_startup,
                    new_folder_name: get_i(ID_SET_FOLDER_NAME),
                    new_folder_path: get_i(ID_SET_FOLDER_PATH),
                };

                match draft.validate_and_save(&st.base_config, None, None) {
                    Ok((updated, _saved_path)) => {
                        let _ = set_windows_startup_registration(
                            updated.general.launch_on_windows_startup,
                            None,
                        );
                        let main_ptr = unsafe { GetWindowLongPtrW(st.main_hwnd, GWLP_USERDATA) }
                            as *mut MainAppState;
                        if !main_ptr.is_null() {
                            unsafe {
                                (*main_ptr).current_config = updated.clone();
                            }
                        }
                        let _ = st
                            .runtime
                            .try_send(RuntimeCommand::ReloadConfig(Box::new(updated)));
                        unsafe {
                            let _ = DestroyWindow(hwnd);
                        }
                    }
                    Err(err) => {
                        let msg_w = wide(&err.to_string());
                        unsafe {
                            MessageBoxW(
                                Some(hwnd),
                                PCWSTR(msg_w.as_ptr()),
                                w!("Invalid Setting"),
                                MB_OK | MB_ICONERROR,
                            );
                        }
                    }
                }
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            let main_ptr =
                unsafe { GetWindowLongPtrW(st.main_hwnd, GWLP_USERDATA) } as *mut MainAppState;
            if !main_ptr.is_null() {
                unsafe {
                    (*main_ptr).settings_hwnd = None;
                }
            }
            unsafe {
                let _ = DeleteObject(HGDIOBJ(st.font_sec.0));
                let _ = DeleteObject(HGDIOBJ(st.font_body.0));
                let _ = DeleteObject(HGDIOBJ(st.font_btn.0));
                let _ = DeleteObject(HGDIOBJ(st.brush_bg.0));
                let _ = DeleteObject(HGDIOBJ(st.brush_surface.0));
                let _ = DeleteObject(HGDIOBJ(st.brush_input.0));
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                drop(Box::from_raw(ptr));
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

// ---------------------------------------------------------------------------
// First-Run Setup & Diagnostics Dialog
// ---------------------------------------------------------------------------

struct SetupDialogState {
    main_hwnd: HWND,
    runtime: VcaRuntimeHandle,
    font_mono: HFONT,
    font_btn: HFONT,
    brush_bg: HBRUSH,
    brush_surface: HBRUSH,
}

fn format_setup_guide(d: &FirstRunDiagnostics) -> String {
    let devs = if d.audio_devices.is_empty() {
        "None detected".to_string()
    } else {
        d.audio_devices.join(", ")
    };
    let models_block = if d.models.is_empty() {
        "  (none detected on disk or Ollama)".to_string()
    } else {
        d.models
            .iter()
            .map(|m| format!("  - {} [{}] {}", m.display_name, m.size_label, m.detail))
            .collect::<Vec<_>>()
            .join("\r\n")
    };
    format!(
        "VCA Version: {}\r\n\
        ------------------------------------------------------------\r\n\
        1. Audio Devices : {}\r\n   Status: {}\r\n\r\n\
        2. Local Speech (VAD + Moonshine ONNX): {}\r\n   (Optional setup command: vca models download)\r\n\r\n\
        3. Optional Local Reasoning: {}\r\n   Note: Deterministic app & browser commands work offline without an LLM.\r\n\r\n\
        4. Discovered Local Models:\r\n{}\r\n\r\n\
        5. Chrome Extension Bridge: {}\r\n   To enable normal-profile Chrome automation:\r\n   a) Open chrome://extensions and enable Developer mode\r\n   b) Click 'Load unpacked' and select the extension\\ folder\r\n   c) Confirm extension ID matches appenmknalkpliajihhbmolknikffipc\r\n   (Silent extension installation is never performed.)\r\n\r\n\
        6. Registered Applications ({}) & Project Folders ({}):\r\n   {}\r\n",
        d.version,
        devs,
        d.mic_status,
        d.stt_status,
        d.reasoning_status,
        models_block,
        d.chrome_bridge_status,
        d.registered_apps_count,
        d.registered_folders_count,
        d.app_names_sample.join(", ")
    )
}

fn update_setup_window_text(hwnd: HWND, d: &FirstRunDiagnostics) {
    let body = unsafe { GetDlgItem(Some(hwnd), ID_SETUP_BODY as i32).unwrap_or_default() };
    if !body.is_invalid() {
        set_ctrl_text(body, &format_setup_guide(d));
    }
}

fn open_setup_window(st: &mut MainAppState) {
    if let Some(existing) = st.setup_hwnd {
        unsafe {
            let _ = ShowWindow(existing, SW_RESTORE);
            let _ = SetForegroundWindow(existing);
        }
        let _ = st.runtime.try_send(RuntimeCommand::RefreshDiagnostics);
        return;
    }

    let f_mono = create_ui_font(w!("Consolas"), -12, FW_NORMAL.0);
    let f_btn = create_ui_font(w!("Segoe UI"), -13, FW_SEMIBOLD.0);
    let dlg_state = Box::new(SetupDialogState {
        main_hwnd: st.hwnd,
        runtime: st.runtime.clone(),
        font_mono: f_mono,
        font_btn: f_btn,
        brush_bg: unsafe { CreateSolidBrush(CLR_BG) },
        brush_surface: unsafe { CreateSolidBrush(CLR_SURFACE) },
    });
    let ptr = Box::into_raw(dlg_state);
    let (dx, dy) = centered_position(660, 460);
    let Ok(dlg) = (unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            SETUP_CLASS_NAME,
            w!("VCA — System Diagnostics & Setup"),
            WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_CLIPCHILDREN | WS_VISIBLE,
            dx,
            dy,
            660,
            460,
            Some(st.hwnd),
            None,
            Some(st.hinstance),
            Some(ptr.cast()),
        )
    }) else {
        unsafe {
            drop(Box::from_raw(ptr));
        }
        return;
    };

    apply_window_chrome(dlg);

    let body = create_child(
        st.hinstance,
        dlg,
        w!("EDIT"),
        &format_setup_guide(&st.last_snapshot.diagnostics),
        ES_MULTILINE as u32 | ES_READONLY as u32 | WS_VSCROLL.0,
        0,
        ID_SETUP_BODY,
        f_mono,
    );
    let btn_ref = create_child(
        st.hinstance,
        dlg,
        w!("BUTTON"),
        "Refresh Checks",
        BS_OWNERDRAW as u32 | WS_TABSTOP.0,
        0,
        ID_SETUP_REFRESH,
        f_btn,
    );
    let btn_close = create_child(
        st.hinstance,
        dlg,
        w!("BUTTON"),
        "Close",
        BS_OWNERDRAW as u32 | WS_TABSTOP.0,
        0,
        ID_SETUP_CLOSE,
        f_btn,
    );
    unsafe {
        let _ = SetWindowPos(body, None, 28, 28, 590, 324, Default::default());
        let _ = SetWindowPos(btn_ref, None, 390, 376, 134, 34, Default::default());
        let _ = SetWindowPos(btn_close, None, 534, 376, 98, 34, Default::default());
    }
    st.setup_hwnd = Some(dlg);
    let _ = st.runtime.try_send(RuntimeCommand::RefreshDiagnostics);
}

unsafe extern "system" fn setup_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_CREATE {
        let cs = unsafe { &*(lparam.0 as *const CREATESTRUCTW) };
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);
        }
        return LRESULT(0);
    }
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut SetupDialogState;
    if ptr.is_null() {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }
    let st = unsafe { &mut *ptr };

    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = unsafe { BeginPaint(hwnd, &mut ps) };
            let mut rc = RECT::default();
            unsafe {
                let _ = GetClientRect(hwnd, &mut rc);
                FillRect(hdc, &rc, st.brush_bg);
            }
            draw_rounded_card(
                hdc,
                RECT {
                    left: 16,
                    top: 16,
                    right: rc.right - 16,
                    bottom: 364,
                },
                12,
                CLR_SURFACE,
                CLR_BORDER,
            );
            unsafe {
                let _ = EndPaint(hwnd, &ps);
            }
            LRESULT(0)
        }
        WM_DRAWITEM => {
            let id = wparam.0 as isize;
            let role = if id == ID_SETUP_REFRESH {
                ButtonRole::Primary
            } else {
                ButtonRole::Secondary
            };
            handle_draw_item(lparam, role, st.font_btn, CLR_BG)
        }
        WM_CTLCOLORSTATIC | WM_CTLCOLOREDIT => {
            let hdc = HDC(wparam.0 as *mut _);
            unsafe {
                SetBkMode(hdc, TRANSPARENT);
                SetBkColor(hdc, CLR_SURFACE);
                SetTextColor(hdc, CLR_TEXT_BODY);
            }
            LRESULT(st.brush_surface.0 as isize)
        }
        WM_COMMAND => {
            let id = (wparam.0 & 0xFFFF) as isize;
            if id == ID_SETUP_REFRESH {
                let _ = st.runtime.try_send(RuntimeCommand::RefreshDiagnostics);
            } else if id == ID_SETUP_CLOSE {
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            let main_ptr =
                unsafe { GetWindowLongPtrW(st.main_hwnd, GWLP_USERDATA) } as *mut MainAppState;
            if !main_ptr.is_null() {
                unsafe {
                    (*main_ptr).setup_hwnd = None;
                }
            }
            unsafe {
                let _ = DeleteObject(HGDIOBJ(st.font_mono.0));
                let _ = DeleteObject(HGDIOBJ(st.font_btn.0));
                let _ = DeleteObject(HGDIOBJ(st.brush_bg.0));
                let _ = DeleteObject(HGDIOBJ(st.brush_surface.0));
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                drop(Box::from_raw(ptr));
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn format_hero_status_line(snap: &RuntimeSnapshot) -> String {
    let tts_note = match snap.tts_status.state {
        crate::speech::TtsPlaybackState::Speaking => "   |   Read-Aloud: Speaking",
        crate::speech::TtsPlaybackState::Paused => "   |   Read-Aloud: Paused",
        _ => "",
    };
    if snap.listening {
        return format!("Listening via microphone... release hotkey when finished{tts_note}");
    }
    if is_overlay_active_phase(snap) {
        return format!(
            "{}   |   Target: {}{tts_note}",
            snap.current_step, snap.selected_target
        );
    }
    if !snap.pipeline_stage.is_empty() && snap.pipeline_stage != "Idle" {
        return format!(
            "{}   |   Target: {}{tts_note}",
            snap.pipeline_stage, snap.selected_target
        );
    }
    format!("{}{tts_note}", snap.hotkeys_summary)
}

fn format_pipeline_summary_line(snap: &RuntimeSnapshot) -> (COLORREF, String) {
    let wf_hint = (!snap.current_workflow.is_empty() && snap.current_workflow != "None")
        .then_some(snap.current_workflow.as_str());
    let target_tag = (!snap.selected_target.is_empty() && snap.selected_target != "None")
        .then_some(snap.selected_target.as_str());

    if snap.phase == RuntimePhase::ConfirmationRequired
        && let Some(conf) = &snap.pending_confirmation
    {
        return (
            CLR_WARN_TEXT,
            format!(
                "Awaiting approval: {} — {}",
                conf.proposed_action, conf.reason
            ),
        );
    }
    if snap.phase == RuntimePhase::WaitingForClarification {
        return (
            CLR_WARN_TEXT,
            format!("Needs clarification: {}", snap.current_step),
        );
    }
    if snap.phase == RuntimePhase::Blocked {
        let reason = snap.last_error.as_deref().unwrap_or(&snap.current_step);
        return (
            rgb(251, 146, 60),
            if snap.live_transcript.is_empty() {
                format!("Blocked: {reason}")
            } else {
                format!(
                    "Heard: \"{}\"   |   Blocked: {reason}",
                    snap.live_transcript
                )
            },
        );
    }
    if let Some(err) = &snap.last_error {
        let mut parts = Vec::new();
        if !snap.live_transcript.is_empty() {
            parts.push(format!("Heard: \"{}\"", snap.live_transcript));
        }
        if !snap.interpreted_command.is_empty() {
            parts.push(format!("Intent: {}", snap.interpreted_command));
        }
        if let Some(t) = target_tag {
            parts.push(format!("Target: {t}"));
        }
        parts.push(format!("Result: Error — {err}"));
        return (CLR_ERR_TEXT, parts.join("   |   "));
    }
    if let Some(loading_lbl) = &snap.loading_model_label
        && snap.live_transcript.is_empty()
    {
        return (CLR_DOT_WARN, loading_lbl.clone());
    }
    if is_overlay_active_phase(snap) {
        let wf_txt = wf_hint.unwrap_or(snap.interpreted_command.as_str());
        return (
            CLR_CYAN,
            format!(
                "Active [{}]: {}   |   {}",
                snap.phase.label(),
                snap.current_step,
                wf_txt
            ),
        );
    }
    if !snap.live_transcript.is_empty() || !snap.interpreted_command.is_empty() || wf_hint.is_some()
    {
        let body_clr = match snap.phase {
            RuntimePhase::Cancelled => CLR_WARN_TEXT,
            RuntimePhase::Completed => rgb(52, 211, 153),
            _ => CLR_TEXT_BODY,
        };
        let right_part = wf_hint.unwrap_or(snap.interpreted_command.as_str());
        return (
            body_clr,
            format!(
                "Heard: \"{}\"   ->   {}   [{}]",
                snap.live_transcript, right_part, snap.current_step
            ),
        );
    }

    let p = &snap.privacy;
    let incog = if p.browser_incognito {
        "Incognito(non-retained)"
    } else {
        "Standard Tab"
    };
    let ext = if p.has_extracted_content {
        format!("Extracted: {} chars", p.extracted_chars)
    } else {
        "Extracted: 0 chars".to_string()
    };
    (
        CLR_MUTED,
        format!(
            "Local-only AI & Policies Active   |   {incog}   |   {ext}   |   On-demand Capture & Clipboard"
        ),
    )
}

#[cfg(test)]
mod stage_e_gui_tests {
    use super::*;
    use crate::config::VcaConfig;
    use crate::runtime::FirstRunDiagnostics;

    #[test]
    fn pipeline_summary_keeps_heard_intent_and_target_when_action_fails() {
        let mut snap = RuntimeSnapshot::new(&VcaConfig::default(), FirstRunDiagnostics::default());
        snap.phase = RuntimePhase::Failed;
        snap.live_transcript = "Open Calculator".to_string();
        snap.interpreted_command = "OpenApplication(calculator)".to_string();
        snap.selected_target = "Calculator".to_string();
        snap.pipeline_stage = "STT OK -> Intent OK -> Action Execution Failed".to_string();
        snap.last_error = Some("executable spawn failed".to_string());

        let hero = format_hero_status_line(&snap);
        assert!(hero.contains("STT OK -> Intent OK -> Action Execution Failed"));
        assert!(hero.contains("Target: Calculator"));

        let (_clr, summary) = format_pipeline_summary_line(&snap);
        assert!(summary.contains("Heard: \"Open Calculator\""));
        assert!(summary.contains("Intent: OpenApplication(calculator)"));
        assert!(summary.contains("Target: Calculator"));
        assert!(summary.contains("Result: Error — executable spawn failed"));
    }
}
