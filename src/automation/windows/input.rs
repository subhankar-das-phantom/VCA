use crate::automation::platform::{AutomationError, WindowInfo, WindowQuery};
use crate::automation::windows::window::{foreground_window, is_current_process_elevated};
use crate::automation::windows::{from_wide_slice, to_wide_null};
use crate::execution::action::{KeyChord, KeyCode, Modifier};
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND, RECT};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
    SetClipboardData,
};
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows::Win32::System::Ole::CF_UNICODETEXT;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE,
    MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MOVE,
    MOUSEEVENTF_VIRTUALDESK, MOUSEINPUT, SendInput, VIRTUAL_KEY, VK_BACK, VK_CONTROL, VK_DELETE,
    VK_DOWN, VK_END, VK_ESCAPE, VK_F1, VK_HOME, VK_LEFT, VK_LWIN, VK_MENU, VK_NEXT, VK_PRIOR,
    VK_RETURN, VK_RIGHT, VK_SHIFT, VK_SPACE, VK_TAB, VK_UP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, GetWindowRect, IsWindow, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
    SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};

fn window_display_label(win: &WindowInfo) -> String {
    if win.title.trim().is_empty() {
        win.process_name.clone()
    } else {
        win.title.clone()
    }
}

/// Validates a foreground window snapshot for elevation (UIPI), visibility, and process/PID identity.
pub(crate) fn validate_foreground_window(
    fg: Option<WindowInfo>,
    expected: Option<&WindowQuery>,
    self_elevated: bool,
) -> Result<WindowInfo, AutomationError> {
    let win = match fg {
        Some(win) => win,
        None => {
            return Err(match expected {
                Some(query) => AutomationError::WrongForegroundWindow {
                    expected: query.app_id.clone(),
                    actual: "<no foreground window>".to_string(),
                },
                None => AutomationError::WindowNotFound("no active foreground window".to_string()),
            });
        }
    };

    if win.is_elevated && !self_elevated {
        return Err(AutomationError::ElevatedTargetBlocked {
            title: window_display_label(&win),
        });
    }

    if !win.is_visible || win.is_minimized {
        return Err(match expected {
            Some(query) => AutomationError::WrongForegroundWindow {
                expected: query.app_id.clone(),
                actual: format!(
                    "{} ({}) [not visible/minimized]",
                    win.process_name, win.title
                ),
            },
            None => AutomationError::FocusVerificationFailed {
                title: window_display_label(&win),
            },
        });
    }

    if win.pid == 0 {
        return Err(AutomationError::FocusVerificationFailed {
            title: window_display_label(&win),
        });
    }

    if let Some(query) = expected {
        if let Some(expected_pid) = query.pid
            && win.pid != expected_pid
        {
            return Err(AutomationError::WrongForegroundWindow {
                expected: format!("{} (pid {expected_pid})", query.app_id),
                actual: format!("{} ({}, pid {})", win.process_name, win.title, win.pid),
            });
        }

        if !query.matches(&win) {
            return Err(AutomationError::WrongForegroundWindow {
                expected: query.app_id.clone(),
                actual: format!("{} ({})", win.process_name, win.title),
            });
        }
    }

    Ok(win)
}

/// Verifies foreground window target, elevation (UIPI), visibility, and process/PID identity,
/// returning the verified `WindowInfo`.
pub fn verify_foreground_and_pid(
    expected: Option<&WindowQuery>,
) -> Result<WindowInfo, AutomationError> {
    let fg = foreground_window()?;
    validate_foreground_window(fg, expected, is_current_process_elevated())
}

/// Verifies foreground window target & elevation (UIPI) before sending any Win32 input.
pub fn verify_foreground_target(expected: Option<&WindowQuery>) -> Result<(), AutomationError> {
    let fg = foreground_window()?;
    if expected.is_none() && fg.is_none() {
        return Ok(());
    }
    validate_foreground_window(fg, expected, is_current_process_elevated()).map(|_| ())
}

/// Sanitizes dictated text so newlines never trigger `Enter` submit and unsafe control
/// characters are stripped while preserving spaces and tabs.
pub fn sanitize_dictation_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push(' ');
            }
            '\n' | '\u{0085}' | '\u{2028}' | '\u{2029}' => out.push(' '),
            '\t' => out.push('\t'),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// Inserts literal text via Win32 Unicode `SendInput`.
/// Sanitizes CR/LF newlines into spaces so dictation never accidentally triggers `Enter` submit.
/// Dispatches one character at a time with a brief yield so modern XAML/WinUI 3 inputs
/// (such as Windows 11 Notepad) do not drop or repeat characters under burst load.
pub fn type_text(text: &str, expected_target: Option<&WindowQuery>) -> Result<(), AutomationError> {
    verify_foreground_target(expected_target)?;

    let sanitized = sanitize_dictation_text(text);
    if sanitized.is_empty() {
        return Ok(());
    }

    let mut chars = sanitized.chars().peekable();
    let mut utf16_buf = [0u16; 2];
    let mut char_inputs = Vec::with_capacity(4);
    while let Some(ch) = chars.next() {
        char_inputs.clear();
        for &mut unit in ch.encode_utf16(&mut utf16_buf) {
            char_inputs.push(unicode_key_input(unit, false));
            char_inputs.push(unicode_key_input(unit, true));
        }
        dispatch_send_input(&char_inputs)?;
        if chars.peek().is_some() {
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }
    Ok(())
}

/// Explicitly submits the focused prompt via `Enter`, guarded by `verify_foreground_target`.
pub fn submit_prompt(expected_target: Option<&WindowQuery>) -> Result<(), AutomationError> {
    let enter = KeyChord {
        modifiers: Vec::new(),
        key: KeyCode::Enter,
    };
    press_key(&enter, expected_target)
}

/// Dispatches an explicit keyboard chord (`Ctrl+L`, `Enter`, etc.) via Win32 `SendInput`.
pub fn press_key(
    chord: &KeyChord,
    expected_target: Option<&WindowQuery>,
) -> Result<(), AutomationError> {
    verify_foreground_target(expected_target)?;

    let primary_vk = map_key_code(chord.key)?;
    let mod_vks: Vec<VIRTUAL_KEY> = chord.modifiers.iter().copied().map(map_modifier).collect();

    let mut inputs = Vec::with_capacity(mod_vks.len() * 2 + 2);
    for &vk in &mod_vks {
        inputs.push(vk_key_input(vk, false));
    }
    inputs.push(vk_key_input(primary_vk, false));
    inputs.push(vk_key_input(primary_vk, true));
    for &vk in mod_vks.iter().rev() {
        inputs.push(vk_key_input(vk, true));
    }

    dispatch_send_input(&inputs)
}

/// Converts a physical virtual-screen coordinate `(x, y)` into `MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK`
/// normalized `[0..=65535]` units, rejecting coordinates outside `[vx..vx+vw, vy..vy+vh)`.
pub(crate) fn compute_virtual_desktop_mouse_coords(
    x: i32,
    y: i32,
    vx: i32,
    vy: i32,
    vw: i32,
    vh: i32,
) -> Result<(i32, i32), AutomationError> {
    if vw <= 1 || vh <= 1 {
        return Err(AutomationError::NativeFailure {
            op: "click_screen_point",
            detail: format!("invalid virtual desktop dimensions {vw}x{vh}"),
        });
    }
    let v_right = i64::from(vx) + i64::from(vw);
    let v_bottom = i64::from(vy) + i64::from(vh);
    if i64::from(x) < i64::from(vx)
        || i64::from(x) >= v_right
        || i64::from(y) < i64::from(vy)
        || i64::from(y) >= v_bottom
    {
        return Err(AutomationError::NativeFailure {
            op: "click_screen_point",
            detail: format!(
                "target coordinate ({x}, {y}) is outside virtual desktop bounds ({vx},{vy} {vw}x{vh})"
            ),
        });
    }
    let span_x = i64::from(vw - 1).max(1);
    let span_y = i64::from(vh - 1).max(1);
    let norm_x = ((i64::from(x) - i64::from(vx)) * 65_535 + span_x / 2) / span_x;
    let norm_y = ((i64::from(y) - i64::from(vy)) * 65_535 + span_y / 2) / span_y;
    Ok((
        norm_x.clamp(0, 65_535) as i32,
        norm_y.clamp(0, 65_535) as i32,
    ))
}

/// Verifies foreground window identity, elevation (UIPI), and live `GetWindowRect` containment,
/// then dispatches a left mouse click at physical screen coordinates `(x, y)` via virtual-desktop `SendInput`.
pub fn click_screen_point(
    x: i32,
    y: i32,
    expected_hwnd: Option<isize>,
) -> Result<(), AutomationError> {
    let fg = verify_foreground_and_pid(None)?;
    if let Some(hwnd) = expected_hwnd
        && fg.hwnd != hwnd
    {
        return Err(AutomationError::WrongForegroundWindow {
            expected: format!("hwnd {hwnd}"),
            actual: format!("hwnd {} ({})", fg.hwnd, fg.title),
        });
    }

    let raw_hwnd = HWND(fg.hwnd as *mut core::ffi::c_void);
    if !unsafe { IsWindow(Some(raw_hwnd)) }.as_bool() {
        return Err(AutomationError::WindowNotFound(format!(
            "target hwnd {} no longer valid before click",
            fg.hwnd
        )));
    }

    let mut rect = RECT::default();
    unsafe { GetWindowRect(raw_hwnd, &mut rect) }.map_err(|err| {
        AutomationError::NativeFailure {
            op: "GetWindowRect(click_screen_point)",
            detail: err.to_string(),
        }
    })?;
    if x < rect.left || x >= rect.right || y < rect.top || y >= rect.bottom {
        return Err(AutomationError::NativeFailure {
            op: "click_screen_point",
            detail: format!(
                "target coordinate ({x}, {y}) is outside live window bounds [{},{}..{},{}]",
                rect.left, rect.top, rect.right, rect.bottom
            ),
        });
    }

    let vx = unsafe { GetSystemMetrics(SM_XVIRTUALSCREEN) };
    let vy = unsafe { GetSystemMetrics(SM_YVIRTUALSCREEN) };
    let vw = unsafe { GetSystemMetrics(SM_CXVIRTUALSCREEN) };
    let vh = unsafe { GetSystemMetrics(SM_CYVIRTUALSCREEN) };
    let (nx, ny) = compute_virtual_desktop_mouse_coords(x, y, vx, vy, vw, vh)?;

    let abs_flags = MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK;
    let inputs = [
        mouse_input(nx, ny, MOUSEEVENTF_MOVE | abs_flags),
        mouse_input(nx, ny, MOUSEEVENTF_LEFTDOWN | abs_flags),
        mouse_input(nx, ny, MOUSEEVENTF_LEFTUP | abs_flags),
    ];
    dispatch_send_input(&inputs)
}

fn mouse_input(
    dx: i32,
    dy: i32,
    flags: windows::Win32::UI::Input::KeyboardAndMouse::MOUSE_EVENT_FLAGS,
) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: 0,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn dispatch_send_input(inputs: &[INPUT]) -> Result<(), AutomationError> {
    if inputs.is_empty() {
        return Ok(());
    }
    // Send in manageable chunks so long dictated text stays responsive and within Win32 limits.
    for chunk in inputs.chunks(256) {
        let sent = unsafe { SendInput(chunk, std::mem::size_of::<INPUT>() as i32) };
        if sent != chunk.len() as u32 {
            return Err(AutomationError::NativeFailure {
                op: "SendInput",
                detail: format!(
                    "expected to inject {} events, injected {}",
                    chunk.len(),
                    sent
                ),
            });
        }
    }
    Ok(())
}

fn unicode_key_input(scan: u16, key_up: bool) -> INPUT {
    let flags = if key_up {
        KEYEVENTF_UNICODE | KEYEVENTF_KEYUP
    } else {
        KEYEVENTF_UNICODE
    };
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(0),
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn vk_key_input(vk: VIRTUAL_KEY, key_up: bool) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: 0,
                dwFlags: if key_up {
                    KEYEVENTF_KEYUP
                } else {
                    Default::default()
                },
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn map_modifier(m: Modifier) -> VIRTUAL_KEY {
    match m {
        Modifier::Ctrl => VK_CONTROL,
        Modifier::Alt => VK_MENU,
        Modifier::Shift => VK_SHIFT,
        Modifier::Win => VK_LWIN,
    }
}

fn map_key_code(code: KeyCode) -> Result<VIRTUAL_KEY, AutomationError> {
    let vk = match code {
        KeyCode::Enter => VK_RETURN,
        KeyCode::Escape => VK_ESCAPE,
        KeyCode::Tab => VK_TAB,
        KeyCode::Space => VK_SPACE,
        KeyCode::Backspace => VK_BACK,
        KeyCode::Delete => VK_DELETE,
        KeyCode::Home => VK_HOME,
        KeyCode::End => VK_END,
        KeyCode::PageUp => VK_PRIOR,
        KeyCode::PageDown => VK_NEXT,
        KeyCode::Up => VK_UP,
        KeyCode::Down => VK_DOWN,
        KeyCode::Left => VK_LEFT,
        KeyCode::Right => VK_RIGHT,
        KeyCode::F(n) if (1..=24).contains(&n) => VIRTUAL_KEY(VK_F1.0 + u16::from(n - 1)),
        KeyCode::F(n) => return Err(AutomationError::InvalidChord(format!("F{n}"))),
        KeyCode::Char(c) => {
            let upper = c.to_ascii_uppercase();
            if upper.is_ascii_alphanumeric() {
                VIRTUAL_KEY(upper as u16)
            } else {
                return Err(AutomationError::InvalidChord(c.to_string()));
            }
        }
    };
    Ok(vk)
}

struct ClipboardGuard;

impl Drop for ClipboardGuard {
    fn drop(&mut self) {
        let _ = unsafe { CloseClipboard() };
    }
}

struct GlobalLockGuard(HGLOBAL);

impl Drop for GlobalLockGuard {
    fn drop(&mut self) {
        let _ = unsafe { GlobalUnlock(self.0) };
    }
}

/// Reads plain Unicode text (`CF_UNICODETEXT`) from the Windows clipboard without mutating it.
/// Returns `Ok(None)` when clipboard is empty or contains non-text data (images, files, etc.).
pub fn read_clipboard_text(max_chars: usize) -> Result<Option<String>, AutomationError> {
    if unsafe { IsClipboardFormatAvailable(u32::from(CF_UNICODETEXT.0)) }.is_err() {
        return Ok(None);
    }

    let mut opened = false;
    for attempt in 0..3 {
        if unsafe { OpenClipboard(None) }.is_ok() {
            opened = true;
            break;
        }
        if attempt < 2 {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
    if !opened {
        return Err(AutomationError::NativeFailure {
            op: "OpenClipboard",
            detail: "clipboard is currently locked by another application".to_string(),
        });
    }
    let _clip_guard = ClipboardGuard;

    if unsafe { IsClipboardFormatAvailable(u32::from(CF_UNICODETEXT.0)) }.is_err() {
        return Ok(None);
    }

    let handle = unsafe { GetClipboardData(u32::from(CF_UNICODETEXT.0)) }.map_err(|err| {
        AutomationError::NativeFailure {
            op: "GetClipboardData(CF_UNICODETEXT)",
            detail: err.to_string(),
        }
    })?;
    if handle.is_invalid() || handle.0.is_null() {
        return Ok(None);
    }

    let hmem = HGLOBAL(handle.0);
    let byte_len = unsafe { GlobalSize(hmem) };
    if byte_len < 2 {
        return Ok(None);
    }

    let ptr = unsafe { GlobalLock(hmem) };
    if ptr.is_null() {
        return Err(AutomationError::NativeFailure {
            op: "GlobalLock",
            detail: "failed to lock clipboard Unicode buffer".to_string(),
        });
    }
    let _lock_guard = GlobalLockGuard(hmem);

    let max_bytes = max_chars.clamp(64, 32_768).saturating_mul(2).min(byte_len);
    let raw_bytes = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), max_bytes) };
    let decoded = decode_clipboard_utf16_bytes(raw_bytes, max_chars);
    if decoded.is_empty() {
        Ok(None)
    } else {
        Ok(Some(decoded))
    }
}

pub(crate) fn decode_clipboard_utf16_bytes(raw_bytes: &[u8], max_chars: usize) -> String {
    let cap = max_chars.clamp(64, 32_768);
    let word_count = raw_bytes.len() / 2;
    let mut words = Vec::with_capacity(word_count);
    for &[lo, hi] in raw_bytes[..word_count * 2].as_chunks::<2>().0 {
        let code = u16::from_le_bytes([lo, hi]);
        if code == 0 {
            break;
        }
        words.push(code);
    }
    let text = from_wide_slice(&words);
    text.chars().take(cap).collect()
}

/// Writes plain UTF-16 text (`CF_UNICODETEXT`) to the Windows clipboard under RAII cleanup.
pub fn write_clipboard_text(text: &str) -> Result<(), AutomationError> {
    let sanitized = encode_clipboard_utf16_bytes(text);
    let mut opened = false;
    for attempt in 0..3 {
        if unsafe { OpenClipboard(None) }.is_ok() {
            opened = true;
            break;
        }
        if attempt < 2 {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
    if !opened {
        return Err(AutomationError::NativeFailure {
            op: "OpenClipboard(write)",
            detail: "clipboard is currently locked by another application".to_string(),
        });
    }
    let _clip_guard = ClipboardGuard;

    unsafe { EmptyClipboard() }.map_err(|err| AutomationError::NativeFailure {
        op: "EmptyClipboard",
        detail: err.to_string(),
    })?;

    let hmem = unsafe { GlobalAlloc(GMEM_MOVEABLE, sanitized.len()) }.map_err(|err| {
        AutomationError::NativeFailure {
            op: "GlobalAlloc",
            detail: err.to_string(),
        }
    })?;

    {
        let ptr = unsafe { GlobalLock(hmem) };
        if ptr.is_null() {
            let _ = unsafe { GlobalFree(Some(hmem)) };
            return Err(AutomationError::NativeFailure {
                op: "GlobalLock(write)",
                detail: "failed to lock allocated clipboard buffer".to_string(),
            });
        }
        let _lock_guard = GlobalLockGuard(hmem);
        unsafe {
            std::ptr::copy_nonoverlapping(sanitized.as_ptr(), ptr.cast::<u8>(), sanitized.len())
        };
    }

    if let Err(err) = unsafe { SetClipboardData(u32::from(CF_UNICODETEXT.0), Some(HANDLE(hmem.0))) }
    {
        let _ = unsafe { GlobalFree(Some(hmem)) };
        return Err(AutomationError::NativeFailure {
            op: "SetClipboardData(CF_UNICODETEXT)",
            detail: err.to_string(),
        });
    }
    Ok(())
}

pub(crate) fn encode_clipboard_utf16_bytes(text: &str) -> Vec<u8> {
    let clipped: String = text.chars().take(16_384).collect();
    let wide = to_wide_null(&clipped);
    let mut out = Vec::with_capacity(wide.len() * 2);
    for unit in wide {
        out.extend_from_slice(&unit.to_le_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{
        decode_clipboard_utf16_bytes, encode_clipboard_utf16_bytes, sanitize_dictation_text,
        validate_foreground_window,
    };
    use crate::automation::platform::{AutomationError, WindowInfo, WindowQuery};

    fn sample_window() -> WindowInfo {
        WindowInfo {
            hwnd: 101,
            pid: 4242,
            process_name: "notepad.exe".to_string(),
            exe_path: None,
            title: "Untitled - Notepad".to_string(),
            class_name: "Notepad".to_string(),
            is_visible: true,
            is_minimized: false,
            is_elevated: false,
        }
    }

    #[test]
    fn sanitize_dictation_text_converts_newlines_to_spaces_and_strips_unsafe_controls() {
        assert_eq!(sanitize_dictation_text("hello\nworld"), "hello world");
        assert_eq!(sanitize_dictation_text("hello\rworld"), "hello world");
        assert_eq!(sanitize_dictation_text("hello\r\nworld"), "hello world");
        assert_eq!(
            sanitize_dictation_text("line1\u{2028}line2\u{2029}line3\u{0085}end"),
            "line1 line2 line3 end"
        );
        // Preserves spaces, tabs, and non-ASCII text while stripping NUL/BEL/BS/ESC/DEL.
        assert_eq!(
            sanitize_dictation_text("keep\tspaces \x00\x07\x08\x1b[31mred\x7f — café"),
            "keep\tspaces [31mred — café"
        );
    }

    #[test]
    fn sanitize_dictation_text_never_retains_cr_or_lf() {
        let raw = "submit now\r\n\n\rplease";
        let sanitized = sanitize_dictation_text(raw);
        assert!(!sanitized.contains('\r'));
        assert!(!sanitized.contains('\n'));
        assert_eq!(sanitized, "submit now   please");
    }

    #[test]
    fn validate_foreground_window_blocks_elevated_and_non_visible_targets() {
        let mut win = sample_window();
        win.is_elevated = true;
        let err = validate_foreground_window(Some(win.clone()), None, false).unwrap_err();
        assert!(matches!(err, AutomationError::ElevatedTargetBlocked { .. }));

        // Allowed when current process is also elevated.
        assert!(validate_foreground_window(Some(win), None, true).is_ok());

        let mut hidden = sample_window();
        hidden.is_visible = false;
        assert!(matches!(
            validate_foreground_window(Some(hidden), None, false),
            Err(AutomationError::FocusVerificationFailed { .. })
        ));

        let mut minimized = sample_window();
        minimized.is_minimized = true;
        assert!(matches!(
            validate_foreground_window(Some(minimized), None, false),
            Err(AutomationError::FocusVerificationFailed { .. })
        ));

        let mut zero_pid = sample_window();
        zero_pid.pid = 0;
        assert!(matches!(
            validate_foreground_window(Some(zero_pid), None, false),
            Err(AutomationError::FocusVerificationFailed { .. })
        ));
    }

    #[test]
    fn validate_foreground_window_enforces_query_process_and_pid() {
        let win = sample_window();
        let matching_query = WindowQuery {
            app_id: "notepad".to_string(),
            process_names: vec!["notepad.exe".to_string()],
            title_contains: vec!["Notepad".to_string()],
            pid: Some(4242),
        };
        let verified = validate_foreground_window(Some(win.clone()), Some(&matching_query), false)
            .expect("matching window & PID should verify");
        assert_eq!(verified.pid, 4242);
        assert_eq!(verified.hwnd, 101);

        // Wrong PID must fail even if process_names matches.
        let wrong_pid_query = WindowQuery {
            pid: Some(9999),
            ..matching_query.clone()
        };
        assert!(matches!(
            validate_foreground_window(Some(win.clone()), Some(&wrong_pid_query), false),
            Err(AutomationError::WrongForegroundWindow { .. })
        ));

        // Wrong process must fail.
        let other_query = WindowQuery {
            app_id: "code".to_string(),
            process_names: vec!["Code.exe".to_string()],
            title_contains: vec![],
            pid: None,
        };
        assert!(matches!(
            validate_foreground_window(Some(win), Some(&other_query), false),
            Err(AutomationError::WrongForegroundWindow { .. })
        ));

        // Missing foreground window fails cleanly.
        assert!(matches!(
            validate_foreground_window(None, Some(&other_query), false),
            Err(AutomationError::WrongForegroundWindow { .. })
        ));
        assert!(matches!(
            validate_foreground_window(None, None, false),
            Err(AutomationError::WindowNotFound(_))
        ));
    }

    #[test]
    fn decode_clipboard_utf16_bytes_handles_null_terminator_and_limit() {
        let mut bytes = Vec::new();
        for unit in "hello café\0ignored".encode_utf16() {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        assert_eq!(decode_clipboard_utf16_bytes(&bytes, 200), "hello café");
        // Ignores trailing odd byte safely.
        assert_eq!(decode_clipboard_utf16_bytes(&[b'A', 0, 0x7f], 200), "A");
    }

    #[test]
    fn encode_and_decode_clipboard_utf16_roundtrips_cleanly() {
        let encoded = encode_clipboard_utf16_bytes("• Point 1\r\n• Point 2 — ok");
        assert_eq!(
            decode_clipboard_utf16_bytes(&encoded, 200),
            "• Point 1\r\n• Point 2 — ok"
        );
    }

    #[test]
    fn compute_virtual_desktop_mouse_coords_handles_primary_and_negative_secondary_monitor() {
        use crate::automation::windows::input::compute_virtual_desktop_mouse_coords;
        // Primary 1920x1080 top-left & center.
        let (x0, y0) = compute_virtual_desktop_mouse_coords(0, 0, 0, 0, 1920, 1080).unwrap();
        assert_eq!((x0, y0), (0, 0));
        let (xc, yc) = compute_virtual_desktop_mouse_coords(960, 540, 0, 0, 1920, 1080).unwrap();
        assert!((32750..=32820).contains(&xc));
        assert!((32750..=32820).contains(&yc));

        // Dual monitor: left secondary 1920x1080 at x=-1920, primary 2560x1440 at 150% DPI (vw=4480, vh=1440).
        let (sx, sy) =
            compute_virtual_desktop_mouse_coords(-960, 540, -1920, 0, 4480, 1440).unwrap();
        assert!((14000..=14100).contains(&sx));
        assert!((24500..=24650).contains(&sy));

        // Coordinates outside virtual screen bounds must be rejected cleanly.
        assert!(compute_virtual_desktop_mouse_coords(-2000, 100, -1920, 0, 4480, 1440).is_err());
        assert!(compute_virtual_desktop_mouse_coords(3000, 100, -1920, 0, 4480, 1440).is_err());
    }
}
