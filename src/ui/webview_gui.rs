use crate::config::VcaConfig;
use crate::runtime::{RuntimeCommand, RuntimePhase, RuntimeSnapshot, VcaRuntimeHandle};
use crate::speech::TtsPlaybackState;
use crate::ui::UiLaunchOptions;
use crate::ui::ipc::{
    self, IpcDispatchEffect, UiInboundMessage, UiToast, build_outbound_payload, build_push_script,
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
use std::sync::{Arc, Mutex};
use windows::Win32::Foundation::{
    COLORREF, ERROR_CLASS_ALREADY_EXISTS, GetLastError, HINSTANCE, HWND, LPARAM, LRESULT, POINT,
    RECT, WPARAM,
};
use windows::Win32::Graphics::Dwm::{
    DWMWA_BORDER_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE,
    DWMWCP_ROUND, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateBitmap,
    CreateCompatibleBitmap, CreateCompatibleDC, CreateFontW, CreateRoundRectRgn, CreateSolidBrush,
    DEFAULT_CHARSET, DEFAULT_PITCH, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_SINGLELINE,
    DT_VCENTER, DeleteDC, DeleteObject, DrawTextW, EndPaint, FW_SEMIBOLD, HFONT, HGDIOBJ,
    InvalidateRect, OUT_DEFAULT_PRECIS, PAINTSTRUCT, SRCCOPY, SelectObject, SetBkMode,
    SetTextColor, SetWindowRgn, TRANSPARENT,
};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIM_ADD, NIM_DELETE, NIM_MODIFY,
    NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CREATESTRUCTW, CS_HREDRAW, CS_VREDRAW, CW_USEDEFAULT, CreateIconIndirect,
    CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyMenu, DestroyWindow,
    DispatchMessageW, GWLP_USERDATA, GetClientRect, GetCursorPos, GetMessageW, GetWindowLongPtrW,
    GetWindowRect, HICON, ICONINFO, IDC_ARROW, IDI_APPLICATION, IsWindowVisible, KillTimer,
    LWA_ALPHA, LoadCursorW, LoadIconW, MF_SEPARATOR, MF_STRING, MINMAXINFO, MSG, PostMessageW,
    PostQuitMessage, RegisterClassExW, SPI_GETWORKAREA, SW_HIDE, SW_RESTORE, SW_SHOW,
    SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOZORDER, SetForegroundWindow,
    SetLayeredWindowAttributes, SetTimer, SetWindowLongPtrW, SetWindowPos, ShowWindow,
    SystemParametersInfoW, TPM_BOTTOMALIGN, TPM_LEFTALIGN, TrackPopupMenu, TranslateMessage,
    UnregisterClassW, WINDOW_EX_STYLE, WM_APP, WM_CLOSE, WM_COMMAND, WM_CREATE, WM_DESTROY,
    WM_ERASEBKGND, WM_GETMINMAXINFO, WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_NULL, WM_PAINT,
    WM_RBUTTONUP, WM_SIZE, WM_TIMER, WNDCLASSEXW, WS_CLIPCHILDREN, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_OVERLAPPEDWINDOW, WS_POPUP,
};
use windows::core::{PCWSTR, w};
use wry::dpi::{PhysicalPosition, PhysicalSize};
use wry::http::Request;
use wry::{NewWindowResponse, Rect, WebContext, WebView, WebViewBuilder};

const INDEX_HTML: &str = include_str!("../../assets/ui/index.html");
const STYLES_CSS: &str = include_str!("../../assets/ui/styles.css");
const APP_JS: &str = include_str!("../../assets/ui/app.js");

const WINDOW_CLASS_NAME: PCWSTR = w!("VCA_WebView_MainWindow");
const PILL_CLASS_NAME: PCWSTR = w!("VCA_WebView_VoiceOverlayPill");
const WINDOW_TITLE: PCWSTR = w!("VCA — Voice Controlled Actions");

const WM_VCA_RUNTIME_EVENT: u32 = WM_APP + 1;
const WM_VCA_TRAY: u32 = WM_APP + 2;
const WM_VCA_IPC_MSG: u32 = WM_APP + 3;

const TIMER_WAVE_ANIM: usize = 1001;
const TRAY_ICON_ID: u32 = 1;
const MAX_IPC_QUEUE: usize = 64;

const PILL_FILL_BGR: COLORREF = COLORREF(0x0020_120C); // rgb(12, 18, 32)
const PILL_TEXT_BGR: COLORREF = COLORREF(0x00FC_FAF8); // #F8FAFC
const PILL_CYAN_BGR: COLORREF = COLORREF(0x00D4_B606); // #06B6D4

const IDM_TRAY_TOGGLE_VIS: usize = 201;
const IDM_TRAY_TOGGLE_LISTEN: usize = 202;
const IDM_TRAY_CANCEL: usize = 203;
const IDM_TRAY_EXIT: usize = 204;

// #0B0F17 in BGR
const BG_COLOR_BGR: COLORREF = COLORREF(0x0017_0F0B);
// #0B0F17 in RGBA
const BG_COLOR_RGBA: (u8, u8, u8, u8) = (11, 15, 23, 255);
// Subtle dark slate border in BGR (#161E2E)
const BORDER_COLOR_BGR: COLORREF = COLORREF(0x002E_1E16);

const DEFAULT_FULL_WIDTH: i32 = 1060;
const DEFAULT_FULL_HEIGHT: i32 = 760;
const MIN_WINDOW_WIDTH: i32 = 640;
const MIN_WINDOW_HEIGHT: i32 = 220;
const COMPACT_WIDTH: i32 = 680;
const COMPACT_HEIGHT: i32 = 235;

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
    anim_tick: u32,
    anim_timer_active: bool,
    runtime: VcaRuntimeHandle,
    current_config: VcaConfig,
    last_snapshot: RuntimeSnapshot,
    webview: Option<WebView>,
    ipc_queue: Arc<Mutex<VecDeque<String>>>,
    tray_icon: HICON,
    tray_added: bool,
    tray_hint_shown: bool,
    frontend_ready: bool,
    compact_mode: bool,
    full_window_size: (i32, i32),
    exiting: bool,
    shutdown_on_destroy: bool,
    shutdown_sent: bool,
}

impl WebViewAppState {
    fn push_state(&self, toast: Option<UiToast>) {
        let Some(webview) = self.webview.as_ref() else {
            return;
        };
        let payload = build_outbound_payload(
            &self.runtime,
            &self.current_config,
            self.compact_mode,
            toast,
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
        if compact {
            let mut rc = RECT::default();
            if unsafe { GetWindowRect(self.hwnd, &mut rc) }.is_ok() {
                let cur_w = (rc.right - rc.left).max(MIN_WINDOW_WIDTH);
                let cur_h = (rc.bottom - rc.top).max(MIN_WINDOW_HEIGHT);
                self.full_window_size = (cur_w, cur_h);
            }
            self.compact_mode = true;
            unsafe {
                let _ = SetWindowPos(
                    self.hwnd,
                    None,
                    0,
                    0,
                    COMPACT_WIDTH,
                    COMPACT_HEIGHT,
                    SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
        } else {
            self.compact_mode = false;
            let (restore_w, restore_h) = self.full_window_size;
            unsafe {
                let _ = SetWindowPos(
                    self.hwnd,
                    None,
                    0,
                    0,
                    restore_w.max(MIN_WINDOW_WIDTH),
                    restore_h.max(MIN_WINDOW_HEIGHT),
                    SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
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
            hIcon: self.tray_icon,
            ..Default::default()
        };
        let tip_w = wide(&tip_str);
        let copy_len = tip_w.len().min(nid.szTip.len().saturating_sub(1));
        nid.szTip[..copy_len].copy_from_slice(&tip_w[..copy_len]);
        let ok = unsafe { Shell_NotifyIconW(if add { NIM_ADD } else { NIM_MODIFY }, &nid) };
        if add && ok.as_bool() {
            self.tray_added = true;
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

    // COM STA guard must outlive `web_context` and the `WebView` child instance.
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

    let (win_x, win_y, win_w, win_h) = clamped_centered_window(
        DEFAULT_FULL_WIDTH,
        DEFAULT_FULL_HEIGHT,
        MIN_WINDOW_WIDTH,
        MIN_WINDOW_HEIGHT,
    );

    let pill_font = create_pill_font();
    let ipc_queue: Arc<Mutex<VecDeque<String>>> = Arc::new(Mutex::new(VecDeque::new()));
    let initial_snap = runtime.snapshot();
    let state = Box::new(WebViewAppState {
        hwnd: HWND::default(),
        pill_hwnd: None,
        pill_font,
        anim_tick: 0,
        anim_timer_active: false,
        runtime: runtime.clone(),
        current_config: initial_config,
        last_snapshot: initial_snap,
        webview: None,
        ipc_queue: Arc::clone(&ipc_queue),
        tray_icon: app_icon,
        tray_added: false,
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

    apply_window_chrome(hwnd);

    let pill_hwnd = if registered_pill_class {
        spawn_voice_overlay_pill(hinstance, state_ptr)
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

fn assemble_html() -> String {
    if let Some((before_css, after_css)) = INDEX_HTML.split_once("/*__VCA_STYLES__*/") {
        let mut out = String::with_capacity(INDEX_HTML.len() + STYLES_CSS.len() + APP_JS.len());
        out.push_str(before_css);
        out.push_str(STYLES_CSS);
        if let Some((before_js, after_js)) = after_css.split_once("/*__VCA_APP_JS__*/") {
            out.push_str(before_js);
            out.push_str(APP_JS);
            out.push_str(after_js);
        } else {
            out.push_str(after_css);
        }
        out
    } else {
        INDEX_HTML.replace("/*__VCA_APP_JS__*/", APP_JS)
    }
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

fn create_pill_font() -> HFONT {
    let face = wide("Segoe UI Variable Text");
    unsafe {
        CreateFontW(
            -14,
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

fn spawn_voice_overlay_pill(
    hinstance: HINSTANCE,
    main_state_ptr: *mut WebViewAppState,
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
    let st = unsafe { &*state_ptr };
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

fn paint_voice_overlay_pill(hwnd: HWND, st: &WebViewAppState) {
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

    let (_badge_label, p_fg, _, p_border) = visual_state_badge(&st.last_snapshot);
    draw_rounded_card(
        hdc,
        RECT {
            left: 1,
            top: 1,
            right: width - 1,
            bottom: height - 1,
        },
        height - 2,
        PILL_FILL_BGR,
        p_border,
    );
    draw_waveform_bars(
        hdc,
        22,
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
    }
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
        let work_w = (work.right - work.left).max(min_w);
        let work_h = (work.bottom - work.top).max(min_h);
        let w = desired_w.min(work_w).max(min_w);
        let h = desired_h.min(work_h).max(min_h);
        let x = work.left + ((work_w - w) / 2).max(0);
        let y = work.top + ((work_h - h) / 2).max(0);
        (x, y, w, h)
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

/// Creates a 32x32 rounded cobalt microphone icon via `CreateIconIndirect`.
fn create_app_icon() -> (HICON, bool) {
    const SIZE: usize = 32;
    let mut color_pixels = vec![0u8; SIZE * SIZE * 4];
    let mut mask_pixels = [0u8; SIZE * SIZE / 8];

    let set_mask_transparent = |mask: &mut [u8], x: usize, y: usize| {
        let idx = (y * SIZE + x) / 8;
        let bit = 7 - (x % 8);
        mask[idx] |= 1 << bit;
    };

    for y in 0..SIZE {
        for x in 0..SIZE {
            let idx = (y * SIZE + x) * 4;
            let xf = x as f32 + 0.5;
            let yf = y as f32 + 0.5;

            // Rounded square badge bounds (radius 7)
            let dx = if xf < 7.0 {
                7.0 - xf
            } else if xf > 25.0 {
                xf - 25.0
            } else {
                0.0
            };
            let dy = if yf < 7.0 {
                7.0 - yf
            } else if yf > 25.0 {
                yf - 25.0
            } else {
                0.0
            };
            if dx * dx + dy * dy > 49.0 {
                set_mask_transparent(&mut mask_pixels, x, y);
                continue;
            }

            // White microphone capsule
            let in_capsule = (12.0..=20.0).contains(&xf) && (8.0..=16.5).contains(&yf)
                || (xf - 16.0).powi(2) + (yf - 8.5).powi(2) <= 16.0
                || (xf - 16.0).powi(2) + (yf - 16.0).powi(2) <= 16.0;

            // White U-shaped cradle arc
            let dist_cradle = ((xf - 16.0).powi(2) + (yf - 15.5).powi(2)).sqrt();
            let in_cradle = yf >= 15.0 && (5.6..=7.8).contains(&dist_cradle);

            // White stand stem and base
            let in_stem = (14.8..=17.2).contains(&xf) && (22.0..=25.5).contains(&yf);
            let in_base = (11.5..=20.5).contains(&xf) && (24.5..=26.6).contains(&yf);

            if in_capsule || in_cradle || in_stem || in_base {
                // Crisp off-white (#F8FAFC in BGRA)
                color_pixels[idx] = 0xFC;
                color_pixels[idx + 1] = 0xFA;
                color_pixels[idx + 2] = 0xF8;
                color_pixels[idx + 3] = 0xFF;
            } else if dx * dx + dy * dy > 36.0 || x == 0 || x == 31 || y == 0 || y == 31 {
                // Deeper cobalt border (#1D4ED8 in BGRA)
                color_pixels[idx] = 0xD8;
                color_pixels[idx + 1] = 0x4E;
                color_pixels[idx + 2] = 0x1D;
                color_pixels[idx + 3] = 0xFF;
            } else {
                // Cobalt gradient (#2563EB -> #3B82F6 in BGRA)
                let t = y as f32 / (SIZE - 1) as f32;
                let r = (59.0 * (1.0 - t) + 37.0 * t) as u8;
                let g = (130.0 * (1.0 - t) + 99.0 * t) as u8;
                let b = (246.0 * (1.0 - t) + 235.0 * t) as u8;
                color_pixels[idx] = b;
                color_pixels[idx + 1] = g;
                color_pixels[idx + 2] = r;
                color_pixels[idx + 3] = 0xFF;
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

    let state_ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut WebViewAppState };
    if state_ptr.is_null() {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }
    let st = unsafe { &mut *state_ptr };

    match msg {
        WM_GETMINMAXINFO => {
            let mmi = unsafe { &mut *(lparam.0 as *mut MINMAXINFO) };
            mmi.ptMinTrackSize.x = MIN_WINDOW_WIDTH;
            mmi.ptMinTrackSize.y = MIN_WINDOW_HEIGHT;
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
        WM_VCA_IPC_MSG => {
            let pending: Vec<String> = {
                let mut queue = st.ipc_queue.lock().unwrap_or_else(|p| p.into_inner());
                queue.drain(..).collect()
            };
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
                                    st.push_state(None);
                                }
                            }
                            IpcDispatchEffect::PushState { toast } => {
                                if st.frontend_ready {
                                    st.push_state(toast);
                                }
                            }
                            IpcDispatchEffect::SetCompactMode(compact) => {
                                st.set_compact_mode(compact);
                                if st.frontend_ready {
                                    st.push_state(None);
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
            LRESULT(0)
        }
        WM_TIMER => {
            if wparam.0 == TIMER_WAVE_ANIM {
                st.anim_tick = st.anim_tick.wrapping_add(1);
                if let Some(pill) = st.pill_hwnd {
                    unsafe {
                        let _ = InvalidateRect(Some(pill), None, false);
                    }
                }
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
                st.push_state(None);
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
