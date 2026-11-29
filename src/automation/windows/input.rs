use crate::automation::platform::{AutomationError, WindowQuery};
use crate::automation::windows::window::{foreground_window, is_current_process_elevated};
use crate::execution::action::{KeyChord, KeyCode, Modifier};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, SendInput,
    VIRTUAL_KEY, VK_BACK, VK_CONTROL, VK_DELETE, VK_DOWN, VK_END, VK_ESCAPE, VK_F1, VK_HOME,
    VK_LEFT, VK_LWIN, VK_MENU, VK_NEXT, VK_PRIOR, VK_RETURN, VK_RIGHT, VK_SHIFT, VK_SPACE, VK_TAB,
    VK_UP,
};

/// Verifies foreground window target & elevation (UIPI) before sending any Win32 input.
pub fn verify_foreground_target(expected: Option<&WindowQuery>) -> Result<(), AutomationError> {
    let fg = foreground_window()?;
    let self_elevated = is_current_process_elevated();

    if let Some(ref win) = fg
        && win.is_elevated
        && !self_elevated
    {
        return Err(AutomationError::ElevatedTargetBlocked {
            title: if win.title.is_empty() {
                win.process_name.clone()
            } else {
                win.title.clone()
            },
        });
    }

    if let Some(query) = expected {
        match fg {
            Some(ref win) if query.matches(win) => Ok(()),
            Some(win) => Err(AutomationError::WrongForegroundWindow {
                expected: query.app_id.clone(),
                actual: format!("{} ({})", win.process_name, win.title),
            }),
            None => Err(AutomationError::WrongForegroundWindow {
                expected: query.app_id.clone(),
                actual: "<no foreground window>".to_string(),
            }),
        }
    } else {
        Ok(())
    }
}

/// Inserts literal text via Win32 Unicode `SendInput`.
/// Strips CR/LF newlines into spaces so dictation never accidentally triggers `Enter` submit.
pub fn type_text(text: &str, expected_target: Option<&WindowQuery>) -> Result<(), AutomationError> {
    verify_foreground_target(expected_target)?;

    let sanitized: String = text
        .chars()
        .map(|c| if c == '\r' || c == '\n' { ' ' } else { c })
        .collect();
    if sanitized.is_empty() {
        return Ok(());
    }

    let mut inputs = Vec::with_capacity(sanitized.len() * 2);
    for unit in sanitized.encode_utf16() {
        inputs.push(unicode_key_input(unit, false));
        inputs.push(unicode_key_input(unit, true));
    }

    dispatch_send_input(&inputs)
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
