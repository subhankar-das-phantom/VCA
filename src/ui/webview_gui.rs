use crate::config::VcaConfig;
use crate::runtime::{RuntimeCommand, RuntimePhase, RuntimeSnapshot, VcaRuntimeHandle};
use crate::speech::TtsPlaybackState;
use crate::ui::UiLaunchOptions;
use crate::ui::ipc::{
    self, BrowseResult, BrowseTarget, IpcDispatchEffect, OutboundCache, UiInboundMessage, UiToast,
    build_mic_level_script, build_outbound_payload_cached, build_push_script,
};
use crate::ui::win32_gui::{
    draw_rounded_card, draw_waveform_bars, is_overlay_active_phase, visual_state_badge,
};
use anyhow::{Result, anyhow};
use raw_window_handle::{
    HandleError, HasWindowHandle, RawWindowHandle, Win32WindowHandle, WindowHandle,
};
use std::collections::VecDeque;
use std::ffi::OsStr;
use std::num::NonZeroIsize;
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use windows::Win32::Foundation::{
    COLORREF, ERROR_CANCELLED, ERROR_CLASS_ALREADY_EXISTS, GetLastError, HINSTANCE, HWND, LPARAM,
    LRESULT, POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::Dwm::{
    DWMWA_BORDER_COLOR, DWMWA_CAPTION_COLOR, DWMWA_TEXT_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE,
    DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BeginPaint, BitBlt, CLEARTYPE_QUALITY,
    CLIP_DEFAULT_PRECIS, CreateBitmap, CreateCompatibleBitmap, CreateCompatibleDC,
    CreateDIBSection, CreateFontW, CreateRoundRectRgn, CreateSolidBrush, DEFAULT_CHARSET,
    DEFAULT_PITCH, DIB_RGB_COLORS, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_SINGLELINE,
    DT_VCENTER, DeleteDC, DeleteObject, DrawTextW, EndPaint, FW_SEMIBOLD, HBITMAP, HDC, HFONT,
    HGDIOBJ, InvalidateRect, OUT_DEFAULT_PRECIS, PAINTSTRUCT, SRCCOPY, SelectObject, SetBkMode,
    SetTextColor, SetWindowRgn, TRANSPARENT,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    CoTaskMemFree, CoUninitialize,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForSystem, GetDpiForWindow,
    SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::Shell::{
    FILEOPENDIALOGOPTIONS, FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM, FOS_PATHMUSTEXIST,
    FOS_PICKFOLDERS, FileOpenDialog, IFileOpenDialog, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP,
    NIIF_INFO, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW, SIGDN_FILESYSPATH,
    Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CREATESTRUCTW, CS_HREDRAW, CS_VREDRAW, CW_USEDEFAULT, CreateIconIndirect,
    CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyMenu, DestroyWindow,
    DispatchMessageW, GWLP_USERDATA, GetClientRect, GetCursorPos, GetMessageW, GetWindowLongPtrW,
    GetWindowRect, HICON, HWND_NOTOPMOST, HWND_TOPMOST, ICONINFO, IDC_ARROW, IDI_APPLICATION,
    IsWindowVisible, KillTimer, LWA_ALPHA, LoadCursorW, LoadIconW, MF_SEPARATOR, MF_STRING,
    MINMAXINFO, MSG, PostMessageW, PostQuitMessage, RegisterClassExW, SPI_GETWORKAREA, SW_HIDE,
    SW_RESTORE, SW_SHOW, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOZORDER,
    SetForegroundWindow, SetLayeredWindowAttributes, SetTimer, SetWindowLongPtrW, SetWindowPos,
    ShowWindow, SystemParametersInfoW, TPM_BOTTOMALIGN, TPM_LEFTALIGN, TrackPopupMenu,
    TranslateMessage, UnregisterClassW, WINDOW_EX_STYLE, WM_APP, WM_CLOSE, WM_COMMAND, WM_CREATE,
    WM_DESTROY, WM_DPICHANGED, WM_ERASEBKGND, WM_GETMINMAXINFO, WM_LBUTTONDBLCLK, WM_LBUTTONUP,
    WM_NULL, WM_PAINT, WM_RBUTTONUP, WM_SIZE, WM_TIMER, WNDCLASSEXW, WS_CLIPCHILDREN,
    WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_OVERLAPPEDWINDOW,
    WS_POPUP,
};
use windows::core::{HRESULT, PCWSTR, w};
use wry::dpi::{PhysicalPosition, PhysicalSize};
use wry::http::Request;
use wry::{NewWindowResponse, Rect, WebContext, WebView, WebViewBuilder};

const INDEX_HTML: &str = include_str!("../../assets/ui/index.html");
const STYLES_CSS: &str = include_str!("../../assets/ui/styles.css");
const APP_JS: &str = include_str!("../../assets/ui/app.js");
static ASSEMBLED_HTML: OnceLock<String> = OnceLock::new();

const WINDOW_CLASS_NAME: PCWSTR = w!("VCA_WebView_MainWindow");
const PILL_CLASS_NAME: PCWSTR = w!("VCA_WebView_VoiceOverlayPill");
const WINDOW_TITLE: PCWSTR = w!("VCA — Voice Controlled Actions");

const WM_VCA_RUNTIME_EVENT: u32 = WM_APP + 1;
const WM_VCA_TRAY: u32 = WM_APP + 2;
const WM_VCA_IPC_MSG: u32 = WM_APP + 3;
const WM_VCA_MIC_LEVEL: u32 = WM_APP + 4;

const TIMER_WAVE_ANIM: usize = 1001;
const TIMER_SMOKE_EXIT: usize = 1002;
const TRAY_ICON_ID: u32 = 1;
const MAX_IPC_QUEUE: usize = 64;

const PILL_FILL_BGR: COLORREF = COLORREF(0x0012_100F); // #0F1012
const PILL_TEXT_BGR: COLORREF = COLORREF(0x00E7_E4E4); // #E4E4E7
const PILL_CYAN_BGR: COLORREF = COLORREF(0x00D4_B606); // #06B6D4

const IDM_TRAY_TOGGLE_VIS: usize = 201;
const IDM_TRAY_TOGGLE_LISTEN: usize = 202;
const IDM_TRAY_CANCEL: usize = 203;
const IDM_TRAY_EXIT: usize = 204;

// #0F1012 in BGR (R=0x0F, G=0x10, B=0x12)
const BG_COLOR_BGR: COLORREF = COLORREF(0x0012_100F);
// #0F1012 in RGBA
const BG_COLOR_RGBA: (u8, u8, u8, u8) = (15, 16, 18, 255);
// Subtle matte border (#1D2024) in BGR
const BORDER_COLOR_BGR: COLORREF = COLORREF(0x0024_201D);
// Native Windows 11 titlebar colors matching app shell
const CAPTION_COLOR_BGR: COLORREF = COLORREF(0x0012_100F); // #0F1012
const CAPTION_TEXT_COLOR_BGR: COLORREF = COLORREF(0x00E7_E4E4); // #E4E4E7

const DEFAULT_FULL_WIDTH_DIP: i32 = 1080;
const DEFAULT_FULL_HEIGHT_DIP: i32 = 760;
const MIN_WINDOW_WIDTH_DIP: i32 = 680;
const MIN_WINDOW_HEIGHT_DIP: i32 = 220;
const COMPACT_WIDTH_DIP: i32 = 680;
const COMPACT_HEIGHT_DIP: i32 = 188;
const PILL_WIDTH_DIP: i32 = 320;
const PILL_HEIGHT_DIP: i32 = 52;

/// Scales a logical DIP value to physical pixels for `dpi` (clamped at >= 96 DPI and >= 1 px).
pub(crate) fn scale_dip(dip: i32, dpi: u32) -> i32 {
    let eff_dpi = dpi.max(96) as f64;
    ((dip as f64) * (eff_dpi / 96.0)).round().max(1.0) as i32
}

/// RAII guard for COM STA initialization on the UI thread.
struct ComGuard {
    initialized: bool,
}

impl ComGuard {
    fn init_sta() -> Self {
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        if hr.is_err() {
            tracing::warn!(hresult = ?hr, "CoInitializeEx(COINIT_APARTMENTTHREADED) returned error");
        }
        Self {
            initialized: hr.is_ok(),
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.initialized {
            unsafe {
                CoUninitialize();
            }
        }
    }
}

/// Wrapper implementing `HasWindowHandle` for a raw Win32 `HWND`.
struct HwndHandle(HWND);

impl HasWindowHandle for HwndHandle {
    fn window_handle(&self) -> std::result::Result<WindowHandle<'_>, HandleError> {
        let non_zero = NonZeroIsize::new(self.0.0 as isize).ok_or(HandleError::Unavailable)?;
        let handle = Win32WindowHandle::new(non_zero);
        // Safety: `HWND` remains valid for the duration of the child WebView construction call.
        Ok(unsafe { WindowHandle::borrow_raw(RawWindowHandle::Win32(handle)) })
    }
}

struct WebViewAppState {
    hwnd: HWND,
    pill_hwnd: Option<HWND>,
    pill_font: HFONT,
    pill_mem_dc: HDC,
    pill_mem_bmp: HBITMAP,
    pill_old_bmp: HGDIOBJ,
    pill_buf_size: (i32, i32),
    current_dpi: u32,
    anim_tick: u32,
    anim_timer_active: bool,
    runtime: VcaRuntimeHandle,
    current_config: VcaConfig,
    last_snapshot: RuntimeSnapshot,
    outbound_cache: OutboundCache,
    webview: Option<WebView>,
    ipc_queue: Arc<Mutex<VecDeque<String>>>,
    mic_level_bits: Arc<AtomicU32>,
    mic_level_posted: Arc<AtomicBool>,
    tray_icon: HICON,
    tray_added: bool,
    last_tray_tip: String,
    tray_hint_shown: bool,
    frontend_ready: bool,
    compact_mode: bool,
    full_window_size: (i32, i32),
    exiting: bool,
    shutdown_on_destroy: bool,
    shutdown_sent: bool,
}

impl WebViewAppState {
    fn push_state(
        &mut self,
        full_sync: bool,
        toast: Option<UiToast>,
        browse_result: Option<BrowseResult>,
    ) {
        let Some(webview) = self.webview.as_ref() else {
            return;
        };
        let payload = build_outbound_payload_cached(
            &self.last_snapshot,
            &self.current_config,
            &self.runtime,
            self.compact_mode,
            toast,
            browse_result,
            full_sync,
            &mut self.outbound_cache,
        );
        match build_push_script(&payload) {
            Ok(script) => {
                if let Err(err) = webview.evaluate_script(&script) {
                    tracing::warn!(%err, "failed to push state script to WebView2");
                }
            }
            Err(err) => {
                tracing::warn!(%err, "failed to serialize WebView2 state push script");
            }
        }
    }

    fn set_compact_mode(&mut self, compact: bool) {
        if self.compact_mode == compact {
            return;
        }
        let min_w = scale_dip(MIN_WINDOW_WIDTH_DIP, self.current_dpi);
        let min_h = scale_dip(MIN_WINDOW_HEIGHT_DIP, self.current_dpi);
        if compact {
            let mut rc = RECT::default();
            if unsafe { GetWindowRect(self.hwnd, &mut rc) }.is_ok() {
                let cur_w = (rc.right - rc.left).max(min_w);
                let cur_h = (rc.bottom - rc.top).max(min_h);
                self.full_window_size = (cur_w, cur_h);
            }
            self.compact_mode = true;
            let compact_w = scale_dip(COMPACT_WIDTH_DIP, self.current_dpi);
            let compact_h = scale_dip(COMPACT_HEIGHT_DIP, self.current_dpi);
            unsafe {
                let _ = SetWindowPos(
                    self.hwnd,
                    Some(HWND_TOPMOST),
                    0,
                    0,
                    compact_w,
                    compact_h,
                    SWP_NOMOVE | SWP_NOACTIVATE,
                );
            }
        } else {
            self.compact_mode = false;
            let (restore_w, restore_h) = self.full_window_size;
            unsafe {
                let _ = SetWindowPos(
                    self.hwnd,
                    Some(HWND_NOTOPMOST),
                    0,
                    0,
                    restore_w.max(min_w),
                    restore_h.max(min_h),
                    SWP_NOMOVE | SWP_NOACTIVATE,
                );
            }
        }
    }

    fn add_or_update_tray(&mut self, add: bool) {
        let tip_str = format_tray_tip(self.last_snapshot.phase.label());
        if !add && (!self.tray_added || !should_update_tray_tip(&self.last_tray_tip, &tip_str)) {
            return;
        }
        let mut nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: TRAY_ICON_ID,
            uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
            uCallbackMessage: WM_VCA_TRAY,
            hIcon: self.tray_icon,
            ..Default::default()
        };
        let tip_w = wide(&tip_str);
        let copy_len = tip_w.len().min(nid.szTip.len().saturating_sub(1));
        nid.szTip[..copy_len].copy_from_slice(&tip_w[..copy_len]);
        let ok = unsafe { Shell_NotifyIconW(if add { NIM_ADD } else { NIM_MODIFY }, &nid) };
        if ok.as_bool() {
            if add {
                self.tray_added = true;
            }
            self.last_tray_tip = tip_str;
        }
    }

    fn show_tray_minimized_hint_once(&mut self) {
        if !self.tray_added || self.tray_hint_shown {
            return;
        }
        self.tray_hint_shown = true;
        let mut nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: TRAY_ICON_ID,
            uFlags: NIF_INFO,
            dwInfoFlags: NIIF_INFO,
            ..Default::default()
        };
        let title_w = wide("VCA minimized to system tray");
        let t_len = title_w.len().min(nid.szInfoTitle.len().saturating_sub(1));
        nid.szInfoTitle[..t_len].copy_from_slice(&title_w[..t_len]);
        let body_w = wide(
            "Click the blue VCA mic icon in the taskbar ^ tray (or click the voice pill) to reopen.",
        );
        let b_len = body_w.len().min(nid.szInfo.len().saturating_sub(1));
        nid.szInfo[..b_len].copy_from_slice(&body_w[..b_len]);
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
        }
    }

    fn restore_main_window(&self) {
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_RESTORE);
            let _ = SetForegroundWindow(self.hwnd);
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
        self.last_tray_tip.clear();
    }

    fn ensure_pill_back_buffer(&mut self, screen_hdc: HDC, width: i32, height: i32) -> Option<HDC> {
        if !self.pill_mem_dc.is_invalid()
            && !self.pill_mem_bmp.is_invalid()
            && self.pill_buf_size == (width, height)
        {
            return Some(self.pill_mem_dc);
        }
        self.release_pill_back_buffer();
        unsafe {
            let mdc = CreateCompatibleDC(Some(screen_hdc));
            let mbmp = CreateCompatibleBitmap(screen_hdc, width, height);
            if !mdc.is_invalid() && !mbmp.is_invalid() {
                let ob = SelectObject(mdc, HGDIOBJ(mbmp.0));
                self.pill_mem_dc = mdc;
                self.pill_mem_bmp = mbmp;
                self.pill_old_bmp = ob;
                self.pill_buf_size = (width, height);
                Some(mdc)
            } else {
                if !mdc.is_invalid() {
                    let _ = DeleteDC(mdc);
                }
                if !mbmp.is_invalid() {
                    let _ = DeleteObject(HGDIOBJ(mbmp.0));
                }
                None
            }
        }
    }

    fn release_pill_back_buffer(&mut self) {
        unsafe {
            if !self.pill_mem_dc.is_invalid() {
                if !self.pill_old_bmp.is_invalid() {
                    SelectObject(self.pill_mem_dc, self.pill_old_bmp);
                    self.pill_old_bmp = HGDIOBJ::default();
                }
                if !self.pill_mem_bmp.is_invalid() {
                    let _ = DeleteObject(HGDIOBJ(self.pill_mem_bmp.0));
                    self.pill_mem_bmp = HBITMAP::default();
                }
                let _ = DeleteDC(self.pill_mem_dc);
                self.pill_mem_dc = HDC::default();
            } else if !self.pill_mem_bmp.is_invalid() {
                let _ = DeleteObject(HGDIOBJ(self.pill_mem_bmp.0));
                self.pill_mem_bmp = HBITMAP::default();
            }
        }
        self.pill_buf_size = (0, 0);
    }

    fn recreate_pill_font(&mut self) {
        let next = create_pill_font(self.current_dpi);
        if !self.pill_font.is_invalid() {
            unsafe {
                let _ = DeleteObject(HGDIOBJ(self.pill_font.0));
            }
        }
        self.pill_font = next;
    }

    fn reposition_overlay_pill(&mut self) {
        let Some(pill) = self.pill_hwnd else {
            return;
        };
        let (px, py, pill_w, pill_h) = pill_geometry(self.current_dpi);
        unsafe {
            let _ = SetWindowPos(
                pill,
                Some(HWND_TOPMOST),
                px,
                py,
                pill_w,
                pill_h,
                SWP_NOACTIVATE,
            );
            let rgn = CreateRoundRectRgn(0, 0, pill_w + 1, pill_h + 1, pill_h, pill_h);
            if !rgn.is_invalid() {
                let _ = SetWindowRgn(pill, Some(rgn), true);
            }
            let _ = InvalidateRect(Some(pill), None, false);
        }
        self.release_pill_back_buffer();
    }

    fn update_overlay_pill(&mut self) {
        let active = !self.exiting && is_overlay_active_phase(&self.last_snapshot);
        if active && !self.anim_timer_active {
            self.anim_timer_active = true;
            unsafe {
                SetTimer(Some(self.hwnd), TIMER_WAVE_ANIM, 45, None);
            }
        } else if !active && self.anim_timer_active {
            self.anim_timer_active = false;
            unsafe {
                let _ = KillTimer(Some(self.hwnd), TIMER_WAVE_ANIM);
            }
        }

        if let Some(pill) = self.pill_hwnd {
            unsafe {
                if active {
                    let _ = ShowWindow(pill, SW_SHOWNOACTIVATE);
                    let _ = InvalidateRect(Some(pill), None, false);
                } else {
                    let _ = ShowWindow(pill, SW_HIDE);
                }
            }
        }
    }

    fn destroy_overlay_pill(&mut self) {
        if self.anim_timer_active {
            self.anim_timer_active = false;
            unsafe {
                let _ = KillTimer(Some(self.hwnd), TIMER_WAVE_ANIM);
            }
        }
        self.release_pill_back_buffer();
        if let Some(pill) = self.pill_hwnd.take() {
            unsafe {
                let _ = DestroyWindow(pill);
            }
        }
        if !self.pill_font.is_invalid() {
            unsafe {
                let _ = DeleteObject(HGDIOBJ(self.pill_font.0));
            }
            self.pill_font = HFONT::default();
        }
    }
}

pub fn run_webview_gui(
    runtime: VcaRuntimeHandle,
    initial_config: VcaConfig,
    options: UiLaunchOptions,
) -> Result<()> {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }

    // COM STA guard must outlive `web_context`, file dialogs, and the `WebView` child instance.
    let _com_guard = ComGuard::init_sta();

    let hmodule =
        unsafe { GetModuleHandleW(None) }.map_err(|e| anyhow!("GetModuleHandleW failed: {e}"))?;
    let hinstance = HINSTANCE::from(hmodule);

    let (app_icon, owns_icon) = create_app_icon();
    let registered_class = register_main_class(hinstance, app_icon).inspect_err(|_| {
        if owns_icon && !app_icon.is_invalid() {
            unsafe {
                let _ = DestroyIcon(app_icon);
            }
        }
    })?;
    let registered_pill_class = register_pill_class(hinstance);

    let initial_dpi = unsafe { GetDpiForSystem().max(96) };
    let (win_x, win_y, win_w, win_h) = clamped_centered_window(
        scale_dip(DEFAULT_FULL_WIDTH_DIP, initial_dpi),
        scale_dip(DEFAULT_FULL_HEIGHT_DIP, initial_dpi),
        scale_dip(MIN_WINDOW_WIDTH_DIP, initial_dpi),
        scale_dip(MIN_WINDOW_HEIGHT_DIP, initial_dpi),
    );

    let pill_font = create_pill_font(initial_dpi);
    let ipc_queue: Arc<Mutex<VecDeque<String>>> = Arc::new(Mutex::new(VecDeque::new()));
    let mic_level_bits = Arc::new(AtomicU32::new(0.0f32.to_bits()));
    let mic_level_posted = Arc::new(AtomicBool::new(false));
    let initial_snap = runtime.snapshot();
    let state = Box::new(WebViewAppState {
        hwnd: HWND::default(),
        pill_hwnd: None,
        pill_font,
        pill_mem_dc: HDC::default(),
        pill_mem_bmp: HBITMAP::default(),
        pill_old_bmp: HGDIOBJ::default(),
        pill_buf_size: (0, 0),
        current_dpi: initial_dpi,
        anim_tick: 0,
        anim_timer_active: false,
        runtime: runtime.clone(),
        current_config: initial_config,
        last_snapshot: initial_snap,
        outbound_cache: OutboundCache::new(),
        webview: None,
        ipc_queue: Arc::clone(&ipc_queue),
        mic_level_bits: Arc::clone(&mic_level_bits),
        mic_level_posted: Arc::clone(&mic_level_posted),
        tray_icon: app_icon,
        tray_added: false,
        last_tray_tip: String::new(),
        tray_hint_shown: false,
        frontend_ready: false,
        compact_mode: false,
        full_window_size: (win_w, win_h),
        exiting: false,
        shutdown_on_destroy: false,
        shutdown_sent: false,
    });
    let state_ptr = Box::into_raw(state);

    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            WINDOW_CLASS_NAME,
            WINDOW_TITLE,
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
    .map_err(|err| {
        unsafe {
            drop(Box::from_raw(state_ptr));
        }
        cleanup_class_and_icon(
            hinstance,
            registered_class,
            registered_pill_class,
            app_icon,
            owns_icon,
        );
        anyhow!("CreateWindowExW failed for WebView2 host: {err}")
    })?;

    let actual_dpi = window_dpi(hwnd, initial_dpi);
    if actual_dpi != initial_dpi {
        let (ax, ay, aw, ah) = clamped_centered_window(
            scale_dip(DEFAULT_FULL_WIDTH_DIP, actual_dpi),
            scale_dip(DEFAULT_FULL_HEIGHT_DIP, actual_dpi),
            scale_dip(MIN_WINDOW_WIDTH_DIP, actual_dpi),
            scale_dip(MIN_WINDOW_HEIGHT_DIP, actual_dpi),
        );
        unsafe {
            let st = &mut *state_ptr;
            st.current_dpi = actual_dpi;
            st.full_window_size = (aw, ah);
            st.recreate_pill_font();
            let _ = SetWindowPos(hwnd, None, ax, ay, aw, ah, SWP_NOZORDER | SWP_NOACTIVATE);
        }
    }

    apply_window_chrome(hwnd);

    let pill_hwnd = if registered_pill_class {
        spawn_voice_overlay_pill(hinstance, state_ptr, actual_dpi)
    } else {
        None
    };
    unsafe {
        (*state_ptr).pill_hwnd = pill_hwnd;
    }

    let data_dir = resolve_webview_data_dir();
    let mut web_context = WebContext::new(Some(data_dir));
    let html = assemble_html();
    let initial_bounds = rect_for_client(hwnd);

    let hwnd_raw = hwnd.0 as usize;
    let ipc_queue_for_handler = Arc::clone(&ipc_queue);

    let webview_res = WebViewBuilder::new_with_web_context(&mut web_context)
        .with_html(html)
        .with_background_color(BG_COLOR_RGBA)
        .with_bounds(initial_bounds)
        .with_navigation_handler(|uri| uri == "about:blank" || uri.starts_with("data:"))
        .with_new_window_req_handler(|_, _| NewWindowResponse::Deny)
        .with_devtools(cfg!(debug_assertions))
        .with_ipc_handler(move |req: Request<String>| {
            let body = req.body().to_string();
            let mut queue = ipc_queue_for_handler
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if queue.len() >= MAX_IPC_QUEUE {
                tracing::warn!(
                    limit = MAX_IPC_QUEUE,
                    "dropping WebView2 IPC message because queue is full"
                );
                return;
            }
            queue.push_back(body);
            drop(queue);
            unsafe {
                let target = HWND(hwnd_raw as *mut _);
                let _ = PostMessageW(Some(target), WM_VCA_IPC_MSG, WPARAM(0), LPARAM(0));
            }
        })
        .build_as_child(&HwndHandle(hwnd));

    let webview = match webview_res {
        Ok(wv) => wv,
        Err(err) => {
            // `shutdown_on_destroy` is still false, so WM_DESTROY will NOT send
            // RuntimeCommand::Shutdown or PostQuitMessage(0), allowing clean GDI fallback.
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            drop(web_context);
            cleanup_class_and_icon(
                hinstance,
                registered_class,
                registered_pill_class,
                app_icon,
                owns_icon,
            );
            return Err(anyhow!("WebView2 initialization failed: {err}"));
        }
    };

    unsafe {
        let st = &mut *state_ptr;
        st.webview = Some(webview);
        st.shutdown_on_destroy = true;
    }

    runtime.set_wake_callback(Some(Arc::new(move || unsafe {
        let target = HWND(hwnd_raw as *mut _);
        let _ = PostMessageW(Some(target), WM_VCA_RUNTIME_EVENT, WPARAM(0), LPARAM(0));
    })));
    runtime.set_mic_level_callback(Some(Arc::new(move |level: f32| {
        mic_level_bits.store(level.to_bits(), Ordering::Release);
        if !mic_level_posted.swap(true, Ordering::AcqRel) {
            unsafe {
                let target = HWND(hwnd_raw as *mut _);
                let _ = PostMessageW(Some(target), WM_VCA_MIC_LEVEL, WPARAM(0), LPARAM(0));
            }
        }
    })));

    if let Some(ms) = options.headless_smoke_ms {
        unsafe {
            SetTimer(Some(hwnd), TIMER_SMOKE_EXIT, ms.max(100) as u32, None);
        }
    }

    if options.start_minimized {
        unsafe {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
    } else {
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOW);
        }
    }

    unsafe {
        let _ = PostMessageW(Some(hwnd), WM_VCA_RUNTIME_EVENT, WPARAM(0), LPARAM(0));

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    runtime.set_mic_level_callback(None);
    runtime.set_wake_callback(None);
    // Explicitly drop `web_context` before unregistering the class / tearing down COM.
    drop(web_context);
    cleanup_class_and_icon(
        hinstance,
        registered_class,
        registered_pill_class,
        app_icon,
        owns_icon,
    );
    Ok(())
}

fn assemble_html() -> &'static str {
    ASSEMBLED_HTML
        .get_or_init(|| assemble_html_from(INDEX_HTML, STYLES_CSS, APP_JS))
        .as_str()
}

fn assemble_html_from(index_html: &str, styles_css: &str, app_js: &str) -> String {
    if let Some((before_css, after_css)) = index_html.split_once("/*__VCA_STYLES__*/") {
        let mut out = String::with_capacity(index_html.len() + styles_css.len() + app_js.len());
        out.push_str(before_css);
        out.push_str(styles_css);
        if let Some((before_js, after_js)) = after_css.split_once("/*__VCA_APP_JS__*/") {
            out.push_str(before_js);
            out.push_str(app_js);
            out.push_str(after_js);
        } else {
            out.push_str(after_css);
        }
        out
    } else {
        index_html.replace("/*__VCA_APP_JS__*/", app_js)
    }
}

fn format_tray_tip(phase_label: &str) -> String {
    format!("VCA — {phase_label}")
}

fn should_update_tray_tip(last_tip: &str, next_tip: &str) -> bool {
    last_tip != next_tip
}

fn resolve_webview_data_dir() -> PathBuf {
    let primary = std::env::var_os("LOCALAPPDATA")
        .filter(|v| !v.is_empty())
        .map(|v| PathBuf::from(v).join("VCA").join("webview2"));
    if let Some(dir) = primary {
        if std::fs::create_dir_all(&dir).is_ok() {
            return dir;
        }
        tracing::warn!(
            path = %dir.display(),
            "failed to create WebView2 data directory under LOCALAPPDATA; falling back to temp dir"
        );
    }
    let fallback = std::env::temp_dir().join("vca-webview2");
    let _ = std::fs::create_dir_all(&fallback);
    fallback
}

fn register_main_class(hinstance: HINSTANCE, icon: HICON) -> Result<bool> {
    let bg_brush = unsafe { CreateSolidBrush(BG_COLOR_BGR) };
    let cursor = unsafe { LoadCursorW(None, IDC_ARROW) }.unwrap_or_default();
    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(main_wnd_proc),
        hInstance: hinstance,
        hIcon: icon,
        hIconSm: icon,
        hCursor: cursor,
        hbrBackground: bg_brush,
        lpszClassName: WINDOW_CLASS_NAME,
        ..Default::default()
    };

    let atom = unsafe { RegisterClassExW(&wc) };
    if atom != 0 {
        return Ok(true);
    }
    let err = unsafe { GetLastError() };
    if !bg_brush.is_invalid() {
        unsafe {
            let _ = DeleteObject(HGDIOBJ(bg_brush.0));
        }
    }
    if err == ERROR_CLASS_ALREADY_EXISTS {
        Ok(false)
    } else {
        Err(anyhow!(
            "RegisterClassExW failed for WebView2 host: {err:?}"
        ))
    }
}

fn cleanup_class_and_icon(
    hinstance: HINSTANCE,
    registered_class: bool,
    registered_pill_class: bool,
    icon: HICON,
    owns_icon: bool,
) {
    if registered_class {
        unsafe {
            let _ = UnregisterClassW(WINDOW_CLASS_NAME, Some(hinstance));
        }
    }
    if registered_pill_class {
        unsafe {
            let _ = UnregisterClassW(PILL_CLASS_NAME, Some(hinstance));
        }
    }
    if owns_icon && !icon.is_invalid() {
        unsafe {
            let _ = DestroyIcon(icon);
        }
    }
}

fn window_dpi(hwnd: HWND, fallback: u32) -> u32 {
    let dpi = unsafe { GetDpiForWindow(hwnd) };
    if dpi >= 96 { dpi } else { fallback.max(96) }
}

fn create_pill_font(dpi: u32) -> HFONT {
    let face = wide("Segoe UI Variable Text");
    unsafe {
        CreateFontW(
            -scale_dip(14, dpi),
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
            CLEARTYPE_QUALITY,
            DEFAULT_PITCH.0 as u32,
            PCWSTR(face.as_ptr()),
        )
    }
}

fn register_pill_class(hinstance: HINSTANCE) -> bool {
    let cursor = unsafe { LoadCursorW(None, IDC_ARROW) }.unwrap_or_default();
    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(pill_wnd_proc),
        hInstance: hinstance,
        hCursor: cursor,
        lpszClassName: PILL_CLASS_NAME,
        ..Default::default()
    };
    let atom = unsafe { RegisterClassExW(&wc) };
    if atom != 0 {
        return true;
    }
    unsafe { GetLastError() == ERROR_CLASS_ALREADY_EXISTS }
}

fn pill_geometry(dpi: u32) -> (i32, i32, i32, i32) {
    let pill_w = scale_dip(PILL_WIDTH_DIP, dpi);
    let pill_h = scale_dip(PILL_HEIGHT_DIP, dpi);
    let bottom_margin = scale_dip(24, dpi);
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
    let py = (work.bottom - pill_h - bottom_margin).max(work.top);
    (px, py, pill_w, pill_h)
}

fn spawn_voice_overlay_pill(
    hinstance: HINSTANCE,
    main_state_ptr: *mut WebViewAppState,
    dpi: u32,
) -> Option<HWND> {
    let (px, py, pill_w, pill_h) = pill_geometry(dpi);
    let pill = unsafe {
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
    }
    .ok()?;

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
    let state_ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut WebViewAppState;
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
        WM_LBUTTONUP => {
            st.restore_main_window();
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn paint_voice_overlay_pill(hwnd: HWND, st: &mut WebViewAppState) {
    let mut ps = PAINTSTRUCT::default();
    let screen_hdc = unsafe { BeginPaint(hwnd, &mut ps) };
    let mut rc = RECT::default();
    unsafe {
        let _ = GetClientRect(hwnd, &mut rc);
    }
    let width = (rc.right - rc.left).max(1);
    let height = (rc.bottom - rc.top).max(1);

    let cached_hdc = st.ensure_pill_back_buffer(screen_hdc, width, height);
    let hdc = cached_hdc.unwrap_or(screen_hdc);

    let (_badge_label, p_fg, _, p_border) = visual_state_badge(&st.last_snapshot);
    draw_rounded_card(
        hdc,
        RECT {
            left: 0,
            top: 0,
            right: width,
            bottom: height,
        },
        height,
        PILL_FILL_BGR,
        p_border,
    );
    draw_waveform_bars(
        hdc,
        scale_dip(22, st.current_dpi),
        height / 2,
        12,
        st.anim_tick,
        true,
        p_fg,
        PILL_CYAN_BGR,
    );

    unsafe {
        SetBkMode(hdc, TRANSPARENT);
        let old_f = SelectObject(hdc, HGDIOBJ(st.pill_font.0));
        SetTextColor(hdc, PILL_TEXT_BGR);
        let status_label = if st.last_snapshot.dictating {
            "Dictating... speak now"
        } else {
            match st.last_snapshot.phase {
                RuntimePhase::Listening => "Listening... speak now",
                RuntimePhase::Recognizing => "Processing speech...",
                RuntimePhase::WaitingForClarification => "Awaiting selection...",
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
                _ => match st.last_snapshot.tts_status.state {
                    TtsPlaybackState::Speaking => "Speaking...",
                    TtsPlaybackState::Paused => "Paused",
                    _ => st.last_snapshot.phase.label(),
                },
            }
        };
        let mut trc = RECT {
            left: scale_dip(102, st.current_dpi),
            top: scale_dip(6, st.current_dpi),
            right: width - scale_dip(20, st.current_dpi),
            bottom: height - scale_dip(6, st.current_dpi),
        };
        let mut tw = wide(status_label);
        DrawTextW(
            hdc,
            &mut tw,
            &mut trc,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
        );
        SelectObject(hdc, old_f);

        if let Some(mdc) = cached_hdc {
            let _ = BitBlt(screen_hdc, 0, 0, width, height, Some(mdc), 0, 0, SRCCOPY);
        }
        let _ = EndPaint(hwnd, &ps);
    }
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
        let border = BORDER_COLOR_BGR;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_BORDER_COLOR,
            (&raw const border).cast(),
            std::mem::size_of_val(&border) as u32,
        );
        let caption = CAPTION_COLOR_BGR;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_CAPTION_COLOR,
            (&raw const caption).cast(),
            std::mem::size_of_val(&caption) as u32,
        );
        let text = CAPTION_TEXT_COLOR_BGR;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_TEXT_COLOR,
            (&raw const text).cast(),
            std::mem::size_of_val(&text) as u32,
        );
    }
}

fn clamped_centered_window_in_work_area(
    work: (i32, i32, i32, i32),
    desired: (i32, i32),
    min_size: (i32, i32),
) -> (i32, i32, i32, i32) {
    let (work_left, work_top, work_right, work_bottom) = work;
    let (desired_w, desired_h) = desired;
    let (min_w, min_h) = min_size;
    let work_w = (work_right - work_left).max(min_w);
    let work_h = (work_bottom - work_top).max(min_h);
    let w = desired_w.min(work_w).max(min_w);
    let h = desired_h.min(work_h).max(min_h);
    let x = work_left + ((work_w - w) / 2).max(0);
    let y = work_top + ((work_h - h) / 2).max(0);
    (x, y, w, h)
}

fn clamped_centered_window(
    desired_w: i32,
    desired_h: i32,
    min_w: i32,
    min_h: i32,
) -> (i32, i32, i32, i32) {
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
        clamped_centered_window_in_work_area(
            (work.left, work.top, work.right, work.bottom),
            (desired_w, desired_h),
            (min_w, min_h),
        )
    } else {
        (CW_USEDEFAULT, CW_USEDEFAULT, desired_w, desired_h)
    }
}

fn rect_for_client(hwnd: HWND) -> Rect {
    let mut rc = RECT::default();
    unsafe {
        let _ = GetClientRect(hwnd, &mut rc);
    }
    rect_for_size(rc.right - rc.left, rc.bottom - rc.top)
}

fn rect_for_size(width: i32, height: i32) -> Rect {
    Rect {
        position: PhysicalPosition::new(0i32, 0i32).into(),
        size: PhysicalSize::new(width.max(1) as u32, height.max(1) as u32).into(),
    }
}

fn wide(s: &str) -> Vec<u16> {
    OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// Opens a native Windows file/folder picker using `IFileOpenDialog` (`Win32_UI_Shell` only).
/// Returns `None` cleanly when cancelled by the user.
fn show_browse_dialog(owner: HWND, target: BrowseTarget, is_folder: bool) -> Option<String> {
    let dialog: IFileOpenDialog =
        match unsafe { CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER) } {
            Ok(d) => d,
            Err(err) => {
                tracing::warn!(%err, "failed to create IFileOpenDialog");
                return None;
            }
        };

    if let Ok(opts) = unsafe { dialog.GetOptions() } {
        let extra = if is_folder {
            FOS_PICKFOLDERS.0 | FOS_FORCEFILESYSTEM.0 | FOS_PATHMUSTEXIST.0
        } else {
            FOS_FORCEFILESYSTEM.0 | FOS_FILEMUSTEXIST.0 | FOS_PATHMUSTEXIST.0
        };
        let _ = unsafe { dialog.SetOptions(FILEOPENDIALOGOPTIONS(opts.0 | extra)) };
    }

    let title = match target {
        BrowseTarget::GgufModelPath if !is_folder => w!("Select GGUF Model File"),
        BrowseTarget::NewFolderPath => w!("Select Project Folder"),
        BrowseTarget::GgufModelPath => w!("Select Folder"),
    };
    let _ = unsafe { dialog.SetTitle(title) };

    if let Err(err) = unsafe { dialog.Show(Some(owner)) } {
        if err.code() != HRESULT::from_win32(ERROR_CANCELLED.0) {
            tracing::warn!(%err, "IFileOpenDialog::Show failed");
        }
        return None;
    }

    let item = unsafe { dialog.GetResult() }.ok()?;
    let pwstr = unsafe { item.GetDisplayName(SIGDN_FILESYSPATH) }.ok()?;
    let path = unsafe { pwstr.to_string() }.ok();
    unsafe {
        CoTaskMemFree(Some(pwstr.0.cast()));
    }
    path.filter(|s| !s.is_empty())
}

/// Rasterizes a 4x4 supersampled premultiplied 32-bit BGRA rounded cobalt microphone badge.
fn rasterize_app_icon_bgra(size: usize) -> Vec<u8> {
    const SUB: usize = 4;
    const SUB_SQ: f32 = (SUB * SUB) as f32;
    let mut pixels = vec![0u8; size * size * 4];
    let scale = 32.0 / size as f32;

    for y in 0..size {
        for x in 0..size {
            let mut sum_b = 0.0f32;
            let mut sum_g = 0.0f32;
            let mut sum_r = 0.0f32;
            let mut sum_a = 0.0f32;

            for sy in 0..SUB {
                for sx in 0..SUB {
                    let xf = (x as f32 + (sx as f32 + 0.5) / SUB as f32) * scale;
                    let yf = (y as f32 + (sy as f32 + 0.5) / SUB as f32) * scale;

                    // Rounded square badge bounds (radius 7.5 in 32x32 design space)
                    let pad = 0.5;
                    let r_corner = 7.5;
                    let min_c = pad + r_corner;
                    let max_c = 32.0 - pad - r_corner;
                    let dx = if xf < min_c {
                        min_c - xf
                    } else if xf > max_c {
                        xf - max_c
                    } else {
                        0.0
                    };
                    let dy = if yf < min_c {
                        min_c - yf
                    } else if yf > max_c {
                        yf - max_c
                    } else {
                        0.0
                    };
                    let dist_sq = dx * dx + dy * dy;
                    if dist_sq > r_corner * r_corner {
                        continue;
                    }

                    // Microphone capsule
                    let in_capsule = (12.2..=19.8).contains(&xf) && (8.4..=16.0).contains(&yf)
                        || (xf - 16.0).powi(2) + (yf - 8.4).powi(2) <= 3.8_f32.powi(2)
                        || (xf - 16.0).powi(2) + (yf - 16.0).powi(2) <= 3.8_f32.powi(2);

                    // U-shaped cradle arc
                    let dist_cradle = ((xf - 16.0).powi(2) + (yf - 15.6).powi(2)).sqrt();
                    let in_cradle = yf >= 14.8 && (5.5..=7.5).contains(&dist_cradle);

                    // Stand stem and base
                    let in_stem = (14.9..=17.1).contains(&xf) && (22.2..=25.4).contains(&yf);
                    let in_base = (11.6..=20.4).contains(&xf) && (24.5..=26.4).contains(&yf);

                    let (b, g, r) = if in_capsule || in_cradle || in_stem || in_base {
                        // Crisp off-white (#F4F4F5)
                        (245.0, 244.0, 244.0)
                    } else if dist_sq > (r_corner - 1.1).powi(2)
                        || xf < 1.5
                        || xf > 30.5
                        || yf < 1.5
                        || yf > 30.5
                    {
                        // Subtle deep cobalt rim (#1D4ED8)
                        (216.0, 78.0, 29.0)
                    } else {
                        // Smooth cobalt gradient (#3B82F6 -> #2563EB)
                        let t = (yf / 31.0).clamp(0.0, 1.0);
                        let r = 59.0 * (1.0 - t) + 37.0 * t;
                        let g = 130.0 * (1.0 - t) + 99.0 * t;
                        let b = 246.0 * (1.0 - t) + 235.0 * t;
                        (b, g, r)
                    };

                    sum_b += b;
                    sum_g += g;
                    sum_r += r;
                    sum_a += 1.0;
                }
            }

            if sum_a > 0.0 {
                // Premultiplied BGRA output for smooth taskbar/tray alpha blending.
                let alpha = (sum_a / SUB_SQ * 255.0).round().clamp(0.0, 255.0) as u8;
                let b = (sum_b / SUB_SQ).round().clamp(0.0, alpha as f32) as u8;
                let g = (sum_g / SUB_SQ).round().clamp(0.0, alpha as f32) as u8;
                let r = (sum_r / SUB_SQ).round().clamp(0.0, alpha as f32) as u8;
                let idx = (y * size + x) * 4;
                pixels[idx] = b;
                pixels[idx + 1] = g;
                pixels[idx + 2] = r;
                pixels[idx + 3] = alpha;
            }
        }
    }
    pixels
}

/// Creates a smooth antialiased 32x32 32-bit BGRA icon via `CreateDIBSection` + `CreateIconIndirect`.
fn create_app_icon() -> (HICON, bool) {
    const SIZE: usize = 32;
    let color_pixels = rasterize_app_icon_bgra(SIZE);
    let mask_pixels = [0u8; SIZE * SIZE / 8];

    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: SIZE as i32,
            biHeight: -(SIZE as i32), // top-down DIB matching rasterizer row order
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            biSizeImage: color_pixels.len() as u32,
            ..Default::default()
        },
        ..Default::default()
    };

    unsafe {
        let mut bits_ptr: *mut core::ffi::c_void = core::ptr::null_mut();
        let h_color = CreateDIBSection(None, &bmi, DIB_RGB_COLORS, &mut bits_ptr, None, 0)
            .ok()
            .filter(|_| !bits_ptr.is_null())
            .inspect(|_| {
                std::ptr::copy_nonoverlapping(
                    color_pixels.as_ptr(),
                    bits_ptr.cast::<u8>(),
                    color_pixels.len(),
                );
            })
            .unwrap_or_else(|| {
                CreateBitmap(
                    SIZE as i32,
                    SIZE as i32,
                    1,
                    32,
                    Some(color_pixels.as_ptr().cast()),
                )
            });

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
        } else {
            if !h_color.is_invalid() {
                let _ = DeleteObject(HGDIOBJ(h_color.0));
            }
            if !h_mask.is_invalid() {
                let _ = DeleteObject(HGDIOBJ(h_mask.0));
            }
        }
        let fallback = LoadIconW(None, IDI_APPLICATION).unwrap_or_default();
        (fallback, false)
    }
}

fn show_tray_context_menu(hwnd: HWND, st: &WebViewAppState) {
    let Ok(menu) = (unsafe { CreatePopupMenu() }) else {
        return;
    };
    let toggle_listen_label = if st.last_snapshot.listening {
        w!("Stop Listening")
    } else {
        w!("Start Listening")
    };

    unsafe {
        let _ = AppendMenuW(menu, MF_STRING, IDM_TRAY_TOGGLE_VIS, w!("Show / Hide VCA"));
        let _ = AppendMenuW(menu, MF_STRING, IDM_TRAY_TOGGLE_LISTEN, toggle_listen_label);
        let _ = AppendMenuW(menu, MF_STRING, IDM_TRAY_CANCEL, w!("Cancel Active Task"));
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

extern "system" fn main_wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if msg == WM_CREATE {
        let cs = unsafe { &*(lparam.0 as *const CREATESTRUCTW) };
        let state_ptr = cs.lpCreateParams as *mut WebViewAppState;
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize);
            let st = &mut *state_ptr;
            st.hwnd = hwnd;
            st.add_or_update_tray(true);
        }
        return LRESULT(0);
    }

    let state_ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut WebViewAppState;
    if state_ptr.is_null() {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }
    let st = unsafe { &mut *state_ptr };

    match msg {
        WM_GETMINMAXINFO => {
            let mmi = unsafe { &mut *(lparam.0 as *mut MINMAXINFO) };
            mmi.ptMinTrackSize.x = scale_dip(MIN_WINDOW_WIDTH_DIP, st.current_dpi);
            mmi.ptMinTrackSize.y = scale_dip(MIN_WINDOW_HEIGHT_DIP, st.current_dpi);
            LRESULT(0)
        }
        WM_DPICHANGED => {
            let old_dpi = st.current_dpi.max(96);
            let new_dpi = {
                let raw = (wparam.0 & 0xFFFF) as u32;
                if raw >= 96 {
                    raw
                } else {
                    window_dpi(hwnd, old_dpi)
                }
            };
            st.current_dpi = new_dpi;
            let suggested = unsafe { &*(lparam.0 as *const RECT) };
            let min_w = scale_dip(MIN_WINDOW_WIDTH_DIP, new_dpi);
            let min_h = scale_dip(MIN_WINDOW_HEIGHT_DIP, new_dpi);
            let w = (suggested.right - suggested.left).max(min_w);
            let h = (suggested.bottom - suggested.top).max(min_h);
            if st.compact_mode {
                let ratio = new_dpi as f64 / old_dpi as f64;
                st.full_window_size = (
                    ((st.full_window_size.0 as f64) * ratio)
                        .round()
                        .max(min_w as f64) as i32,
                    ((st.full_window_size.1 as f64) * ratio)
                        .round()
                        .max(min_h as f64) as i32,
                );
            } else {
                st.full_window_size = (w, h);
            }
            unsafe {
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    suggested.left,
                    suggested.top,
                    w,
                    h,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            st.recreate_pill_font();
            st.reposition_overlay_pill();
            LRESULT(0)
        }
        WM_SIZE => {
            let w = (lparam.0 & 0xFFFF) as i32;
            let h = ((lparam.0 >> 16) & 0xFFFF) as i32;
            if w > 0
                && h > 0
                && let Some(webview) = st.webview.as_ref()
                && let Err(err) = webview.set_bounds(rect_for_size(w, h))
            {
                tracing::debug!(%err, width = w, height = h, "WebView2 set_bounds failed");
            }
            LRESULT(0)
        }
        WM_VCA_MIC_LEVEL => {
            st.mic_level_posted.store(false, Ordering::Release);
            let level = f32::from_bits(st.mic_level_bits.load(Ordering::Acquire));
            if st.frontend_ready
                && let Some(webview) = st.webview.as_ref()
            {
                let script = build_mic_level_script(level);
                if let Err(err) = webview.evaluate_script(&script) {
                    tracing::trace!(%err, "failed to push mic level to WebView2");
                }
            }
            LRESULT(0)
        }
        WM_VCA_IPC_MSG => {
            let pending: Vec<String> = {
                let mut queue = st.ipc_queue.lock().unwrap_or_else(|p| p.into_inner());
                queue.drain(..).collect()
            };
            let mut deferred_browse: Option<(BrowseTarget, bool)> = None;
            for raw in pending {
                match ipc::parse_inbound_message(&raw) {
                    Ok(inbound) => {
                        let is_ready = matches!(inbound, UiInboundMessage::Ready);
                        if is_ready {
                            st.frontend_ready = true;
                        }
                        let effect = ipc::dispatch_inbound_message(
                            inbound,
                            &st.runtime,
                            &mut st.current_config,
                        );
                        match effect {
                            IpcDispatchEffect::None => {
                                if is_ready {
                                    st.last_snapshot = st.runtime.snapshot();
                                    st.push_state(true, None, None);
                                }
                            }
                            IpcDispatchEffect::PushState { toast } => {
                                if st.frontend_ready {
                                    st.push_state(false, toast, None);
                                }
                            }
                            IpcDispatchEffect::PushFullState { toast } => {
                                if st.frontend_ready {
                                    st.last_snapshot = st.runtime.snapshot();
                                    st.push_state(true, toast, None);
                                }
                            }
                            IpcDispatchEffect::BrowsePath { target, is_folder } => {
                                // Defer modal dialog until after `&mut WebViewAppState` is dropped
                                // so re-entrant messages pumped by the dialog loop cannot alias `st`.
                                deferred_browse = Some((target, is_folder));
                            }
                            IpcDispatchEffect::SetCompactMode(compact) => {
                                st.set_compact_mode(compact);
                                if st.frontend_ready {
                                    st.push_state(false, None, None);
                                }
                            }
                            IpcDispatchEffect::MinimizeToTray => {
                                unsafe {
                                    let _ = ShowWindow(hwnd, SW_HIDE);
                                }
                                st.show_tray_minimized_hint_once();
                            }
                            IpcDispatchEffect::ExitApp => {
                                st.exiting = true;
                                unsafe {
                                    let _ = DestroyWindow(hwnd);
                                }
                                return LRESULT(0);
                            }
                        }
                    }
                    Err(err) => {
                        tracing::warn!(%err, "rejected invalid WebView IPC message");
                    }
                }
            }
            if let Some((target, is_folder)) = deferred_browse {
                let _ = st;
                if let Some(path) = show_browse_dialog(hwnd, target, is_folder) {
                    let after_ptr =
                        unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut WebViewAppState;
                    if !after_ptr.is_null() {
                        let st_after = unsafe { &mut *after_ptr };
                        if st_after.frontend_ready {
                            st_after.push_state(
                                false,
                                None,
                                Some(BrowseResult {
                                    target: target.as_str().to_string(),
                                    path,
                                }),
                            );
                        }
                    }
                }
            }
            LRESULT(0)
        }
        WM_TIMER => {
            match wparam.0 {
                TIMER_WAVE_ANIM => {
                    st.anim_tick = st.anim_tick.wrapping_add(1);
                    if let Some(pill) = st.pill_hwnd {
                        unsafe {
                            let _ = InvalidateRect(Some(pill), None, false);
                        }
                    }
                }
                TIMER_SMOKE_EXIT => {
                    unsafe {
                        let _ = KillTimer(Some(hwnd), TIMER_SMOKE_EXIT);
                    }
                    st.exiting = true;
                    unsafe {
                        let _ = DestroyWindow(hwnd);
                    }
                    return LRESULT(0);
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_VCA_RUNTIME_EVENT => {
            let snap = st.runtime.snapshot();
            st.current_config = snap.active_config.clone();
            st.last_snapshot = snap;
            st.update_overlay_pill();
            st.add_or_update_tray(false);
            if st.frontend_ready {
                st.push_state(false, None, None);
            }
            LRESULT(0)
        }
        WM_VCA_TRAY => {
            let event = (lparam.0 & 0xFFFF) as u32;
            match event {
                WM_LBUTTONUP | WM_LBUTTONDBLCLK => {
                    st.restore_main_window();
                }
                WM_RBUTTONUP => {
                    show_tray_context_menu(hwnd, st);
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_COMMAND => {
            let cmd = wparam.0 & 0xFFFF;
            match cmd {
                IDM_TRAY_TOGGLE_VIS => unsafe {
                    if IsWindowVisible(hwnd).as_bool() {
                        let _ = ShowWindow(hwnd, SW_HIDE);
                    } else {
                        let _ = ShowWindow(hwnd, SW_RESTORE);
                        let _ = SetForegroundWindow(hwnd);
                    }
                },
                IDM_TRAY_TOGGLE_LISTEN => {
                    if st.last_snapshot.listening {
                        let _ = st.runtime.try_send(RuntimeCommand::StopListening);
                    } else {
                        let _ = st.runtime.try_send(RuntimeCommand::StartListening);
                    }
                }
                IDM_TRAY_CANCEL => {
                    let _ = st
                        .runtime
                        .try_send(RuntimeCommand::CancelActive("tray Cancel".into()));
                }
                IDM_TRAY_EXIT => {
                    st.exiting = true;
                    unsafe {
                        let _ = DestroyWindow(hwnd);
                    }
                    return LRESULT(0);
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            if st.exiting {
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
            } else {
                unsafe {
                    let _ = ShowWindow(hwnd, SW_HIDE);
                }
                st.show_tray_minimized_hint_once();
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            st.runtime.set_mic_level_callback(None);
            st.runtime.set_wake_callback(None);
            st.destroy_overlay_pill();
            // Drop WebView before COM teardown / PostQuitMessage.
            let _ = st.webview.take();
            let post_quit = st.shutdown_on_destroy;
            if st.shutdown_on_destroy && !st.shutdown_sent {
                st.shutdown_sent = true;
                let _ = st.runtime.try_send(RuntimeCommand::Shutdown);
            }
            st.remove_tray();
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                drop(Box::from_raw(state_ptr));
                if post_quit {
                    PostQuitMessage(0);
                }
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scale_dip_handles_standard_and_high_dpi_with_floor() {
        assert_eq!(scale_dip(100, 96), 100);
        assert_eq!(scale_dip(100, 0), 100);
        assert_eq!(scale_dip(100, 72), 100);
        assert_eq!(scale_dip(100, 120), 125);
        assert_eq!(scale_dip(680, 144), 1020);
        assert_eq!(scale_dip(188, 192), 376);
        assert_eq!(scale_dip(0, 96), 1);
    }

    #[test]
    fn assemble_html_inlines_css_and_js_without_placeholders() {
        let html = assemble_html();
        assert!(!html.contains("/*__VCA_STYLES__*/"));
        assert!(!html.contains("/*__VCA_APP_JS__*/"));
        assert!(html.contains(STYLES_CSS));
        assert!(html.contains(APP_JS));

        let fallback = assemble_html_from(
            "<script>/*__VCA_APP_JS__*/</script>",
            "body{}",
            "window.__test = 1;",
        );
        assert_eq!(fallback, "<script>window.__test = 1;</script>");
    }

    #[test]
    fn rasterize_app_icon_bgra_is_supersampled_and_premultiplied() {
        let pixels = rasterize_app_icon_bgra(32);
        assert_eq!(pixels.len(), 32 * 32 * 4);

        // Extreme corner is outside the rounded square.
        assert_eq!(pixels[3], 0);
        // Center pixel is fully opaque.
        let center_idx = (16 * 32 + 16) * 4;
        assert_eq!(pixels[center_idx + 3], 255);

        // Rounded edge produces smooth intermediate alpha values.
        let has_antialiased = pixels
            .as_chunks::<4>()
            .0
            .iter()
            .any(|p| p[3] > 0 && p[3] < 255);
        assert!(has_antialiased, "expected anti-aliased edge pixels");

        // Premultiplied BGRA invariant holds for every pixel.
        for px in pixels.as_chunks::<4>().0 {
            let a = px[3];
            assert!(px[0] <= a && px[1] <= a && px[2] <= a);
        }
    }

    #[test]
    fn tray_tip_formatting_and_dedup() {
        let tip = format_tray_tip("Listening");
        assert_eq!(tip, "VCA — Listening");
        assert!(!should_update_tray_tip(&tip, "VCA — Listening"));
        assert!(should_update_tray_tip(&tip, "VCA — Idle"));
    }

    #[test]
    fn clamped_centered_window_in_work_area_centers_and_clamps() {
        assert_eq!(
            clamped_centered_window_in_work_area((0, 0, 1920, 1040), (1080, 760), (680, 220)),
            (420, 140, 1080, 760)
        );
        // Non-zero work area origin (e.g. left/top taskbar or secondary monitor).
        assert_eq!(
            clamped_centered_window_in_work_area((1920, 40, 3840, 1080), (1080, 760), (680, 220)),
            (2340, 180, 1080, 760)
        );
        // Smaller than desired clamps down to work area while respecting min size.
        assert_eq!(
            clamped_centered_window_in_work_area((0, 0, 800, 600), (1080, 760), (680, 220)),
            (0, 0, 800, 600)
        );
    }
}
