use crate::config::HotkeyConfig;
use anyhow::{Context, Result};
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN,
    RegisterHotKey, UnregisterHotKey, VK_CAPITAL, VK_CONTROL, VK_ESCAPE, VK_F1, VK_LCONTROL,
    VK_LMENU, VK_LSHIFT, VK_LWIN, VK_MENU, VK_RCONTROL, VK_RETURN, VK_RMENU, VK_RSHIFT, VK_RWIN,
    VK_SHIFT, VK_SPACE, VK_TAB,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, HHOOK, KBDLLHOOKSTRUCT, LLKHF_INJECTED, MSG, PM_REMOVE,
    PeekMessageW, PostThreadMessageW, SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx,
    WH_KEYBOARD_LL, WM_HOTKEY, WM_KEYDOWN, WM_KEYUP, WM_QUIT, WM_SYSKEYDOWN, WM_SYSKEYUP,
};

const CANCEL_HOTKEY_ID: i32 = 1;
const WATCHDOG_INTERVAL: Duration = Duration::from_millis(35);
const MAX_PTT_HOLD: Duration = Duration::from_secs(60);

/// Semantic events emitted by the native Windows keyboard hook & hotkey listener.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeySignal {
    PushToTalkPressed,
    PushToTalkReleased,
    CancelPressed,
    FinishDictationPressed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HookBinding {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub win: bool,
    /// Primary virtual key (`VK_*`). May be a modifier itself (e.g. `VK_RCONTROL`) for standalone PTT.
    pub vk: u32,
    pub is_standalone_modifier: bool,
}

impl HookBinding {
    /// Parses shortcuts like `"Ctrl+Space"`, `"Ctrl+Shift+Escape"`, `"Escape"`, `"F13"`, or `"RightCtrl"`.
    pub fn parse(spec: &str) -> Result<Self> {
        let mut ctrl = false;
        let mut alt = false;
        let mut shift = false;
        let mut win = false;
        let mut primary: Option<(u32, bool)> = None;

        let tokens: Vec<String> = spec
            .split('+')
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        if tokens.is_empty() {
            anyhow::bail!("empty hotkey string");
        }

        if tokens.len() == 1
            && let Some(mod_vk) = parse_specific_modifier_vk(&tokens[0])
        {
            return Ok(Self {
                ctrl: false,
                alt: false,
                shift: false,
                win: false,
                vk: mod_vk,
                is_standalone_modifier: true,
            });
        }

        for tok in &tokens {
            match tok.as_str() {
                "ctrl" | "control" => ctrl = true,
                "alt" | "menu" => alt = true,
                "shift" => shift = true,
                "win" | "super" | "meta" => win = true,
                other => {
                    if primary.is_some() {
                        anyhow::bail!("multiple primary keys in hotkey '{spec}'");
                    }
                    let vk = parse_primary_vk(other).ok_or_else(|| {
                        anyhow::anyhow!("unsupported hotkey key '{other}' in '{spec}'")
                    })?;
                    primary = Some((vk, false));
                }
            }
        }

        let (vk, is_standalone_modifier) =
            primary.ok_or_else(|| anyhow::anyhow!("missing primary key in hotkey '{spec}'"))?;
        Ok(Self {
            ctrl,
            alt,
            shift,
            win,
            vk,
            is_standalone_modifier,
        })
    }

    fn to_register_hotkey_mods(self) -> HOT_KEY_MODIFIERS {
        let mut mods = MOD_NOREPEAT;
        if self.ctrl {
            mods |= MOD_CONTROL;
        }
        if self.alt {
            mods |= MOD_ALT;
        }
        if self.shift {
            mods |= MOD_SHIFT;
        }
        if self.win {
            mods |= MOD_WIN;
        }
        mods
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct ModifierState {
    lctrl: bool,
    rctrl: bool,
    lalt: bool,
    ralt: bool,
    lshift: bool,
    rshift: bool,
    lwin: bool,
    rwin: bool,
}

impl ModifierState {
    fn ctrl(self) -> bool {
        self.lctrl || self.rctrl
    }
    fn alt(self) -> bool {
        self.lalt || self.ralt
    }
    fn shift(self) -> bool {
        self.lshift || self.rshift
    }
    fn win(self) -> bool {
        self.lwin || self.rwin
    }

    fn clear(&mut self) {
        *self = Self::default();
    }

    fn update_vk(&mut self, vk: u32, is_down: bool) {
        match vk {
            x if x == u32::from(VK_LCONTROL.0) => self.lctrl = is_down,
            x if x == u32::from(VK_RCONTROL.0) => self.rctrl = is_down,
            x if x == u32::from(VK_CONTROL.0) => {
                self.lctrl = is_down;
                self.rctrl = is_down;
            }
            x if x == u32::from(VK_LMENU.0) => self.lalt = is_down,
            x if x == u32::from(VK_RMENU.0) => self.ralt = is_down,
            x if x == u32::from(VK_MENU.0) => {
                self.lalt = is_down;
                self.ralt = is_down;
            }
            x if x == u32::from(VK_LSHIFT.0) => self.lshift = is_down,
            x if x == u32::from(VK_RSHIFT.0) => self.rshift = is_down,
            x if x == u32::from(VK_SHIFT.0) => {
                self.lshift = is_down;
                self.rshift = is_down;
            }
            x if x == u32::from(VK_LWIN.0) => self.lwin = is_down,
            x if x == u32::from(VK_RWIN.0) => self.rwin = is_down,
            _ => {}
        }
    }

    fn matches(self, b: HookBinding) -> bool {
        if b.is_standalone_modifier {
            return true;
        }
        (!b.ctrl || self.ctrl())
            && (!b.alt || self.alt())
            && (!b.shift || self.shift())
            && (!b.win || self.win())
    }
}

struct HookRuntimeState {
    ptt: HookBinding,
    cancel: HookBinding,
    finish_dictation: HookBinding,
    dictation_active: Arc<AtomicBool>,
    mods: ModifierState,
    ptt_down_since: Option<Instant>,
    cancel_latch: bool,
    tx: tokio::sync::mpsc::UnboundedSender<HotkeySignal>,
}

impl HookRuntimeState {
    /// Processes a physical keyboard hook event (`LLKHF_INJECTED` already filtered out).
    /// Returns `true` if the key event should be suppressed from the foreground application.
    fn handle_key(&mut self, vk: u32, is_down: bool) -> bool {
        self.mods.update_vk(vk, is_down);

        // 1. Dictation exit shortcut (Escape by default): ONLY active in DictationMode!
        if self.dictation_active.load(Ordering::Acquire)
            && vk_matches_binding(vk, self.finish_dictation)
            && is_down
            && self.mods.matches(self.finish_dictation)
        {
            let _ = self.tx.send(HotkeySignal::FinishDictationPressed);
            return true;
        }

        // 2. Cancel shortcut via hook (in addition to UIPI RegisterHotKey backup).
        if vk_matches_binding(vk, self.cancel) {
            if is_down && self.mods.matches(self.cancel) && !self.cancel_latch {
                self.cancel_latch = true;
                let _ = self.tx.send(HotkeySignal::CancelPressed);
                return true;
            } else if !is_down {
                self.cancel_latch = false;
            }
        }

        // 3. Push-to-talk hold press & release.
        if is_down {
            if vk_matches_binding(vk, self.ptt) && self.mods.matches(self.ptt) {
                if self.ptt_down_since.is_none() {
                    self.ptt_down_since = Some(Instant::now());
                    let _ = self.tx.send(HotkeySignal::PushToTalkPressed);
                }
                // Swallow primary non-modifier PTT key (initial press and key-repeats) so apps don't get stray spaces.
                return !self.ptt.is_standalone_modifier;
            }
        } else if self.ptt_down_since.is_some()
            && (vk_matches_binding(vk, self.ptt) || !self.mods.matches(self.ptt))
        {
            self.ptt_down_since = None;
            let _ = self.tx.send(HotkeySignal::PushToTalkReleased);
            return !self.ptt.is_standalone_modifier && vk_matches_binding(vk, self.ptt);
        }

        false
    }

    /// Reconciles active PTT hold against physical key state (`GetAsyncKeyState`) so missed
    /// `WM_KEYUP` events (UAC prompt, Admin window focus, screen lock) never leave PTT stuck.
    fn recover_if_released(&mut self) {
        let Some(since) = self.ptt_down_since else {
            return;
        };
        if since.elapsed() >= MAX_PTT_HOLD || !is_binding_physically_held(self.ptt) {
            self.ptt_down_since = None;
            self.mods.clear();
            let _ = self.tx.send(HotkeySignal::PushToTalkReleased);
        }
    }
}

thread_local! {
    static HOOK_STATE: RefCell<Option<HookRuntimeState>> = const { RefCell::new(None) };
}

struct OwnedHook(HHOOK);

impl Drop for OwnedHook {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            let _ = unsafe { UnhookWindowsHookEx(self.0) };
        }
    }
}

/// Native Win32 `WH_KEYBOARD_LL` push-to-talk + `RegisterHotKey` cancel listener.
/// Hook lifetime and Win32 message pump are strictly bound to one dedicated OS thread.
pub struct WindowsHotkeyListener {
    thread_id: Arc<AtomicU32>,
    dictation_active: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl WindowsHotkeyListener {
    pub fn start(
        config: &HotkeyConfig,
        tx: tokio::sync::mpsc::UnboundedSender<HotkeySignal>,
    ) -> Result<Self> {
        let ptt = HookBinding::parse(&config.push_to_talk)
            .with_context(|| format!("invalid push_to_talk '{}'", config.push_to_talk))?;
        let cancel = HookBinding::parse(&config.cancel)
            .with_context(|| format!("invalid cancel '{}'", config.cancel))?;
        let finish_dictation = HookBinding::parse(&config.finish_dictation)
            .with_context(|| format!("invalid finish_dictation '{}'", config.finish_dictation))?;

        let (init_tx, init_rx) = mpsc::channel::<Result<u32>>();
        let thread_id_store = Arc::new(AtomicU32::new(0));
        let tid_clone = Arc::clone(&thread_id_store);
        let dictation_active = Arc::new(AtomicBool::new(false));
        let dict_clone = Arc::clone(&dictation_active);

        let join = std::thread::Builder::new()
            .name("vca-hotkey-pump".to_string())
            .spawn(move || {
                let tid = unsafe { GetCurrentThreadId() };
                tid_clone.store(tid, Ordering::Release);

                HOOK_STATE.with(|slot| {
                    *slot.borrow_mut() = Some(HookRuntimeState {
                        ptt,
                        cancel,
                        finish_dictation,
                        dictation_active: dict_clone,
                        mods: ModifierState::default(),
                        ptt_down_since: None,
                        cancel_latch: false,
                        tx: tx.clone(),
                    });
                });

                let hook = match unsafe {
                    SetWindowsHookExW(WH_KEYBOARD_LL, Some(ll_keyboard_proc), None, 0)
                } {
                    Ok(h) => OwnedHook(h),
                    Err(e) => {
                        HOOK_STATE.with(|slot| *slot.borrow_mut() = None);
                        let _ = init_tx.send(Err(anyhow::anyhow!(
                            "SetWindowsHookExW(WH_KEYBOARD_LL) failed: {e}"
                        )));
                        return;
                    }
                };

                // Secondary UIPI-crossing Cancel registration (best-effort).
                let cancel_reg_ok = if !cancel.is_standalone_modifier {
                    unsafe {
                        RegisterHotKey(
                            None,
                            CANCEL_HOTKEY_ID,
                            cancel.to_register_hotkey_mods(),
                            cancel.vk,
                        )
                    }
                    .is_ok()
                } else {
                    false
                };

                let _ = init_tx.send(Ok(tid));

                let mut msg = MSG::default();
                let mut last_check = Instant::now();
                loop {
                    while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
                        if msg.message == WM_QUIT {
                            if cancel_reg_ok {
                                let _ = unsafe { UnregisterHotKey(None, CANCEL_HOTKEY_ID) };
                            }
                            drop(hook);
                            HOOK_STATE.with(|slot| *slot.borrow_mut() = None);
                            return;
                        }
                        if msg.message == WM_HOTKEY && msg.wParam.0 as i32 == CANCEL_HOTKEY_ID {
                            let _ = tx.send(HotkeySignal::CancelPressed);
                        }
                        let _ = unsafe { TranslateMessage(&msg) };
                        unsafe { DispatchMessageW(&msg) };
                    }

                    // Active-only reconciliation: checks GetAsyncKeyState only while PTT is held.
                    if last_check.elapsed() >= WATCHDOG_INTERVAL {
                        last_check = Instant::now();
                        HOOK_STATE.with(|slot| {
                            if let Some(state) = slot.borrow_mut().as_mut() {
                                state.recover_if_released();
                            }
                        });
                    }

                    std::thread::sleep(Duration::from_millis(8));
                }
            })
            .context("failed to spawn vca-hotkey-pump thread")?;

        let tid = init_rx
            .recv()
            .context("hotkey thread failed during initialization")??;
        thread_id_store.store(tid, Ordering::Release);

        Ok(Self {
            thread_id: thread_id_store,
            dictation_active,
            join: Some(join),
        })
    }

    /// Toggles dictation-mode `Escape` capture dynamically without touching global shortcuts when idle.
    pub fn set_dictation_active(&self, active: bool) {
        self.dictation_active.store(active, Ordering::Release);
    }
}

impl Drop for WindowsHotkeyListener {
    fn drop(&mut self) {
        let tid = self.thread_id.load(Ordering::Acquire);
        if tid != 0 {
            let _ = unsafe { PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0)) };
        }
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
    }
}

unsafe extern "system" fn ll_keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 && lparam.0 != 0 {
        let kb = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        let is_injected = (kb.flags.0 & LLKHF_INJECTED.0) != 0;
        if !is_injected {
            let msg = wparam.0 as u32;
            let is_down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
            let is_up = msg == WM_KEYUP || msg == WM_SYSKEYUP;
            if is_down || is_up {
                let suppress = HOOK_STATE.with(|slot| {
                    slot.borrow_mut()
                        .as_mut()
                        .is_some_and(|st| st.handle_key(kb.vkCode, is_down))
                });
                if suppress {
                    return LRESULT(1);
                }
            }
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

fn vk_matches_binding(vk: u32, binding: HookBinding) -> bool {
    if vk == binding.vk {
        return true;
    }
    match binding.vk {
        x if x == u32::from(VK_CONTROL.0) => {
            vk == u32::from(VK_LCONTROL.0) || vk == u32::from(VK_RCONTROL.0)
        }
        x if x == u32::from(VK_MENU.0) => {
            vk == u32::from(VK_LMENU.0) || vk == u32::from(VK_RMENU.0)
        }
        x if x == u32::from(VK_SHIFT.0) => {
            vk == u32::from(VK_LSHIFT.0) || vk == u32::from(VK_RSHIFT.0)
        }
        _ => false,
    }
}

fn is_vk_physically_down(vk: i32) -> bool {
    (unsafe { GetAsyncKeyState(vk) } as u16 & 0x8000) != 0
}

fn is_binding_physically_held(b: HookBinding) -> bool {
    if b.is_standalone_modifier {
        return is_vk_physically_down(b.vk as i32);
    }

    // Primary key events for non-modifier PTT combos (e.g., Space in Ctrl+Space) are swallowed
    // by `ll_keyboard_proc`, so Windows does not set `GetAsyncKeyState(b.vk)`. Track hold state
    // via un-swallowed required modifiers (plus WM_KEYUP / MAX_PTT_HOLD).
    let has_modifiers = b.ctrl || b.alt || b.shift || b.win;
    if !has_modifiers {
        return true;
    }

    (!b.ctrl || is_vk_physically_down(i32::from(VK_CONTROL.0)))
        && (!b.alt || is_vk_physically_down(i32::from(VK_MENU.0)))
        && (!b.shift || is_vk_physically_down(i32::from(VK_SHIFT.0)))
        && (!b.win
            || is_vk_physically_down(i32::from(VK_LWIN.0))
            || is_vk_physically_down(i32::from(VK_RWIN.0)))
}

fn parse_specific_modifier_vk(lower: &str) -> Option<u32> {
    let vk = match lower {
        "rctrl" | "rightctrl" | "rightcontrol" => VK_RCONTROL.0,
        "lctrl" | "leftctrl" | "leftcontrol" => VK_LCONTROL.0,
        "ralt" | "rightalt" => VK_RMENU.0,
        "lalt" | "leftalt" => VK_LMENU.0,
        "rshift" | "rightshift" => VK_RSHIFT.0,
        "lshift" | "leftshift" => VK_LSHIFT.0,
        "capslock" | "caps" => VK_CAPITAL.0,
        _ => return None,
    };
    Some(u32::from(vk))
}

fn parse_primary_vk(lower: &str) -> Option<u32> {
    let vk = match lower {
        "space" | "spacebar" => u32::from(VK_SPACE.0),
        "esc" | "escape" => u32::from(VK_ESCAPE.0),
        "enter" | "return" => u32::from(VK_RETURN.0),
        "tab" => u32::from(VK_TAB.0),
        s if s.starts_with('f') && s.len() <= 3 => {
            let n: u16 = s[1..].parse().ok()?;
            if (1..=24).contains(&n) {
                u32::from(VK_F1.0 + (n - 1))
            } else {
                return None;
            }
        }
        s if s.chars().count() == 1 => {
            let ch = s.chars().next()?.to_ascii_uppercase();
            if ch.is_ascii_alphanumeric() {
                ch as u32
            } else {
                return None;
            }
        }
        _ => return None,
    };
    Some(vk)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_combo_and_standalone_ptt_bindings() {
        let ctrl_space = HookBinding::parse("Ctrl+Space").unwrap();
        assert!(ctrl_space.ctrl);
        assert!(!ctrl_space.is_standalone_modifier);
        assert_eq!(ctrl_space.vk, u32::from(VK_SPACE.0));

        let rctrl = HookBinding::parse("RightCtrl").unwrap();
        assert!(rctrl.is_standalone_modifier);
        assert_eq!(rctrl.vk, u32::from(VK_RCONTROL.0));
    }

    #[test]
    fn hook_state_handles_press_release_and_dictation_escape() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let dict_flag = Arc::new(AtomicBool::new(false));
        let mut st = HookRuntimeState {
            ptt: HookBinding::parse("Ctrl+Space").unwrap(),
            cancel: HookBinding::parse("Ctrl+Shift+Escape").unwrap(),
            finish_dictation: HookBinding::parse("Escape").unwrap(),
            dictation_active: Arc::clone(&dict_flag),
            mods: ModifierState::default(),
            ptt_down_since: None,
            cancel_latch: false,
            tx,
        };

        // Escape when NOT dictating must pass through untouched.
        assert!(!st.handle_key(u32::from(VK_ESCAPE.0), true));
        assert!(rx.try_recv().is_err());

        // Press Ctrl then Space -> triggers PTT Pressed and suppresses Space.
        assert!(!st.handle_key(u32::from(VK_LCONTROL.0), true));
        assert!(st.handle_key(u32::from(VK_SPACE.0), true));
        assert_eq!(rx.try_recv().unwrap(), HotkeySignal::PushToTalkPressed);

        // Repeat Space down while held stays suppressed and does NOT duplicate PTT Pressed.
        assert!(st.handle_key(u32::from(VK_SPACE.0), true));
        assert!(rx.try_recv().is_err());

        // Release Ctrl (even before Space) -> triggers PTT Released cleanly!
        assert!(!st.handle_key(u32::from(VK_LCONTROL.0), false));
        assert_eq!(rx.try_recv().unwrap(), HotkeySignal::PushToTalkReleased);

        // Escape while DictationMode active -> emits FinishDictationPressed and suppresses Escape.
        dict_flag.store(true, Ordering::Release);
        assert!(st.handle_key(u32::from(VK_ESCAPE.0), true));
        assert_eq!(rx.try_recv().unwrap(), HotkeySignal::FinishDictationPressed);

        // Simulated missed key-up watchdog recovery clears stuck PTT & modifiers.
        st.ptt_down_since = Some(Instant::now() - MAX_PTT_HOLD - Duration::from_secs(1));
        st.mods.lctrl = true;
        st.recover_if_released();
        assert!(st.ptt_down_since.is_none());
        assert!(!st.mods.ctrl());
        assert_eq!(rx.try_recv().unwrap(), HotkeySignal::PushToTalkReleased);
    }
}
