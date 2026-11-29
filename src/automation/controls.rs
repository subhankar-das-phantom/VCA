use crate::automation::platform::{
    AutomationError, EditableControlInfo, PlatformAutomation, UiaSearchOptions, WindowInfo,
    WindowQuery,
};
use crate::execution::cancellation::TaskToken;

/// Criteria used to validate and select a safe, unambiguous editable target control.
#[derive(Debug, Clone, Default)]
pub struct EditableTargetSelector {
    pub app_id: String,
    pub label_hint: Option<String>,
    pub prefer_focused: bool,
    pub allow_password_fields: bool,
}

/// Resolution outcome for candidate editable controls discovered via UIA.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditableResolution {
    Selected(EditableControlInfo),
    Ambiguous {
        prompt: String,
        candidates: Vec<EditableControlInfo>,
    },
    NoneFound {
        reason: String,
    },
}

/// Verified foreground window and validated editable control ready for safe text entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedTextTarget {
    pub window: WindowInfo,
    pub control: EditableControlInfo,
    /// `true` when `UiAutomationBackend::focus_control` was invoked to move keyboard focus.
    pub focus_applied: bool,
}

/// Pure validation, disambiguation, and verification rules for editable desktop controls.
///
/// Browser-specific address-bar / DOM heuristics are intentionally excluded here
/// (handled separately by Phase 5 CDP automation).
pub struct EditableControlValidator;

impl EditableControlValidator {
    /// Returns a human-readable reason if `control` fails strict safety/editability rules.
    pub fn rejection_reason(control: &EditableControlInfo, allow_password: bool) -> Option<String> {
        if !control.is_enabled {
            return Some("control is disabled".to_string());
        }
        if control.is_offscreen {
            return Some("control is offscreen".to_string());
        }
        if control.is_read_only {
            return Some("control is read-only".to_string());
        }
        if control.is_password && !allow_password {
            return Some("password field is blocked by safety policy".to_string());
        }
        if !control.supports_text_or_value {
            return Some("control does not support text or value entry".to_string());
        }
        None
    }

    /// Strict safety predicate required before any text entry can target `control`.
    pub fn is_safe_editable(control: &EditableControlInfo, allow_password: bool) -> bool {
        Self::rejection_reason(control, allow_password).is_none()
    }

    /// Validates a single control and returns `ControlNotEditable` if any safety check fails.
    pub fn validate_control(
        control: &EditableControlInfo,
        allow_password: bool,
    ) -> Result<(), AutomationError> {
        if let Some(reason) = Self::rejection_reason(control, allow_password) {
            return Err(AutomationError::ControlNotEditable {
                control: Self::control_label(control),
                reason,
            });
        }
        Ok(())
    }

    /// Returns the best human-readable label for a control (`name`, `automation_id`, `class_name`, or type).
    pub fn control_label(control: &EditableControlInfo) -> String {
        if !control.name.trim().is_empty() {
            control.name.trim().to_string()
        } else if !control.automation_id.trim().is_empty() {
            control.automation_id.trim().to_string()
        } else if !control.class_name.trim().is_empty() {
            control.class_name.trim().to_string()
        } else {
            let kind = if control.control_type.trim().is_empty() {
                "control"
            } else {
                control.control_type.trim()
            };
            format!("<unnamed {kind}>")
        }
    }

    /// Formats a candidate control label + type for disambiguation prompts.
    pub fn describe_control(control: &EditableControlInfo) -> String {
        let label = Self::control_label(control);
        let kind = if control.control_type.trim().is_empty() {
            "Control"
        } else {
            control.control_type.trim()
        };
        format!("'{label}' ({kind})")
    }

    /// Resolves candidate controls strictly without ever guessing among ambiguous targets.
    pub fn resolve_candidates(
        controls: &[EditableControlInfo],
        selector: &EditableTargetSelector,
    ) -> Result<EditableResolution, AutomationError> {
        let valid: Vec<EditableControlInfo> = controls
            .iter()
            .filter(|c| Self::is_safe_editable(c, selector.allow_password_fields))
            .cloned()
            .collect();

        let hint = selector
            .label_hint
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        if let Some(hint) = hint {
            let exact: Vec<EditableControlInfo> = valid
                .iter()
                .filter(|c| matches_hint_exact(c, hint))
                .cloned()
                .collect();
            if exact.len() == 1 {
                return Ok(EditableResolution::Selected(exact[0].clone()));
            }
            if exact.len() > 1 {
                return Ok(EditableResolution::Ambiguous {
                    prompt: format_ambiguous_prompt(&selector.app_id, Some(hint), &exact),
                    candidates: exact,
                });
            }

            let partial: Vec<EditableControlInfo> = valid
                .iter()
                .filter(|c| matches_hint_partial(c, hint))
                .cloned()
                .collect();
            if partial.len() == 1 {
                return Ok(EditableResolution::Selected(partial[0].clone()));
            }
            if partial.len() > 1 {
                return Ok(EditableResolution::Ambiguous {
                    prompt: format_ambiguous_prompt(&selector.app_id, Some(hint), &partial),
                    candidates: partial,
                });
            }

            let token_matches: Vec<EditableControlInfo> = valid
                .iter()
                .filter(|c| matches_hint_tokens(c, hint))
                .cloned()
                .collect();
            if token_matches.len() == 1 {
                return Ok(EditableResolution::Selected(token_matches[0].clone()));
            }
            if token_matches.len() > 1 {
                return Ok(EditableResolution::Ambiguous {
                    prompt: format_ambiguous_prompt(&selector.app_id, Some(hint), &token_matches),
                    candidates: token_matches,
                });
            }

            let rejected_matching: Vec<String> = controls
                .iter()
                .filter(|c| {
                    matches_hint_exact(c, hint)
                        || matches_hint_partial(c, hint)
                        || matches_hint_tokens(c, hint)
                })
                .filter_map(|c| {
                    Self::rejection_reason(c, selector.allow_password_fields)
                        .map(|reason| format!("{}: {reason}", Self::describe_control(c)))
                })
                .collect();

            let reason = if rejected_matching.is_empty() {
                format!(
                    "no enabled editable control matching hint '{hint}' found in '{}'",
                    selector.app_id
                )
            } else {
                format!(
                    "control matching hint '{hint}' in '{}' is not editable ({})",
                    selector.app_id,
                    rejected_matching.join("; ")
                )
            };
            return Ok(EditableResolution::NoneFound { reason });
        }

        if valid.is_empty() {
            return Ok(EditableResolution::NoneFound {
                reason: format_none_found_reason(&selector.app_id, controls, selector),
            });
        }
        if valid.len() == 1 {
            return Ok(EditableResolution::Selected(valid[0].clone()));
        }

        if selector.prefer_focused {
            let focused: Vec<EditableControlInfo> = valid
                .iter()
                .filter(|c| c.has_keyboard_focus)
                .cloned()
                .collect();
            if focused.len() == 1 {
                return Ok(EditableResolution::Selected(focused[0].clone()));
            }
        }

        Ok(EditableResolution::Ambiguous {
            prompt: format_ambiguous_prompt(&selector.app_id, None, &valid),
            candidates: valid,
        })
    }

    /// Verifies foreground window presence, UIPI elevation compatibility, visibility, and process/PID.
    pub fn verify_foreground_window<P: PlatformAutomation + ?Sized>(
        platform: &P,
        expected_window: Option<&WindowQuery>,
    ) -> Result<WindowInfo, AutomationError> {
        let fg = platform.foreground_window()?;
        let win = match fg {
            Some(win) => win,
            None => {
                return Err(match expected_window {
                    Some(query) => AutomationError::WrongForegroundWindow {
                        expected: query.app_id.clone(),
                        actual: "<no foreground window>".to_string(),
                    },
                    None => AutomationError::WindowNotFound(
                        "no active foreground window available".to_string(),
                    ),
                });
            }
        };

        if win.is_elevated && !current_process_elevated() {
            return Err(AutomationError::ElevatedTargetBlocked {
                title: window_display_label(&win),
            });
        }

        if !win.is_visible || win.is_minimized {
            return Err(match expected_window {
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

        if let Some(query) = expected_window {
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

    /// Discovers controls on the verified foreground window via `UiAutomationBackend`
    /// and returns the raw `EditableResolution` without collapsing ambiguity into an error.
    pub fn discover_and_resolve<P: PlatformAutomation + ?Sized>(
        platform: &P,
        expected_window: Option<&WindowQuery>,
        selector: &EditableTargetSelector,
        options: &UiaSearchOptions,
        token: Option<&TaskToken>,
    ) -> Result<(WindowInfo, EditableResolution, Vec<EditableControlInfo>), AutomationError> {
        check_token(token, "before foreground window check")?;

        let win = Self::verify_foreground_window(platform, expected_window)?;

        check_token(token, "before UIA discovery")?;

        let uia = platform
            .uia_backend()
            .ok_or_else(|| AutomationError::NativeFailure {
                op: "uia_backend",
                detail: "UI Automation backend is unavailable on this platform".to_string(),
            })?;

        let controls = uia.discover_editable_controls(win.hwnd, options, token)?;

        check_token(token, "after UIA discovery")?;

        let resolution = Self::resolve_candidates(&controls, selector)?;
        Ok((win, resolution, controls))
    }

    /// Combines foreground/PID/elevation verification with bounded UIA discovery & strict validation.
    pub fn verify_control_for_text_entry<P: PlatformAutomation + ?Sized>(
        platform: &P,
        expected_window: Option<&WindowQuery>,
        selector: &EditableTargetSelector,
        options: &UiaSearchOptions,
        token: Option<&TaskToken>,
    ) -> Result<VerifiedTextTarget, AutomationError> {
        let (win, resolution, raw_controls) =
            Self::discover_and_resolve(platform, expected_window, selector, options, token)?;

        let app_label = target_app_label(expected_window, selector, &win);

        match resolution {
            EditableResolution::Selected(control) => {
                Self::validate_control(&control, selector.allow_password_fields)?;
                Ok(VerifiedTextTarget {
                    window: win,
                    control,
                    focus_applied: false,
                })
            }
            EditableResolution::Ambiguous { prompt, .. } => Err(AutomationError::AmbiguousTarget {
                app: app_label,
                detail: prompt,
            }),
            EditableResolution::NoneFound { reason } => {
                if let Some(rejected) = find_single_rejected_candidate(&raw_controls, selector) {
                    Self::validate_control(rejected, selector.allow_password_fields)?;
                }
                Err(AutomationError::NoEditableControl {
                    app: format!("{app_label} ({reason})"),
                })
            }
        }
    }

    /// Verifies the target window and editable control, focuses the control if not already focused,
    /// and re-verifies cancellation and foreground window identity before text entry.
    pub fn prepare_verified_text_target<P: PlatformAutomation + ?Sized>(
        platform: &P,
        expected_window: Option<&WindowQuery>,
        selector: &EditableTargetSelector,
        options: &UiaSearchOptions,
        token: Option<&TaskToken>,
    ) -> Result<VerifiedTextTarget, AutomationError> {
        let mut verified = Self::verify_control_for_text_entry(
            platform,
            expected_window,
            selector,
            options,
            token,
        )?;

        check_token(token, "before focusing editable control")?;

        if verified.control.has_keyboard_focus {
            return Ok(verified);
        }

        let uia = platform
            .uia_backend()
            .ok_or_else(|| AutomationError::NativeFailure {
                op: "uia_backend",
                detail: "UI Automation backend is unavailable on this platform".to_string(),
            })?;

        let focused = uia.focus_control(&verified.control, options, token)?;

        check_token(token, "after focusing editable control")?;

        Self::validate_control(&focused, selector.allow_password_fields)?;
        let fresh_window = Self::verify_foreground_window(platform, expected_window)?;

        verified.window = fresh_window;
        verified.control = focused;
        verified.focus_applied = true;
        Ok(verified)
    }
}

/// Convenience wrapper for `EditableControlValidator::verify_control_for_text_entry`.
pub fn verify_control_for_text_entry<P: PlatformAutomation + ?Sized>(
    platform: &P,
    expected_window: Option<&WindowQuery>,
    selector: &EditableTargetSelector,
    options: &UiaSearchOptions,
    token: Option<&TaskToken>,
) -> Result<VerifiedTextTarget, AutomationError> {
    EditableControlValidator::verify_control_for_text_entry(
        platform,
        expected_window,
        selector,
        options,
        token,
    )
}

/// Convenience wrapper for `EditableControlValidator::prepare_verified_text_target`.
pub fn prepare_verified_text_target<P: PlatformAutomation + ?Sized>(
    platform: &P,
    expected_window: Option<&WindowQuery>,
    selector: &EditableTargetSelector,
    options: &UiaSearchOptions,
    token: Option<&TaskToken>,
) -> Result<VerifiedTextTarget, AutomationError> {
    EditableControlValidator::prepare_verified_text_target(
        platform,
        expected_window,
        selector,
        options,
        token,
    )
}

fn check_token(token: Option<&TaskToken>, stage: &str) -> Result<(), AutomationError> {
    if token.is_some_and(TaskToken::is_stale) {
        return Err(AutomationError::UiaCancelled(format!(
            "control verification cancelled {stage}"
        )));
    }
    Ok(())
}

fn current_process_elevated() -> bool {
    #[cfg(target_os = "windows")]
    {
        crate::automation::windows::window::is_current_process_elevated()
    }
    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

fn window_display_label(win: &WindowInfo) -> String {
    if win.title.trim().is_empty() {
        win.process_name.clone()
    } else {
        win.title.clone()
    }
}

fn target_app_label(
    expected_window: Option<&WindowQuery>,
    selector: &EditableTargetSelector,
    win: &WindowInfo,
) -> String {
    if !selector.app_id.trim().is_empty() {
        selector.app_id.clone()
    } else if let Some(query) = expected_window
        && !query.app_id.trim().is_empty()
    {
        query.app_id.clone()
    } else if !win.process_name.trim().is_empty() {
        win.process_name.clone()
    } else {
        win.title.clone()
    }
}

fn matches_hint_exact(control: &EditableControlInfo, hint: &str) -> bool {
    (!control.name.trim().is_empty() && control.name.trim().eq_ignore_ascii_case(hint))
        || (!control.automation_id.trim().is_empty()
            && control.automation_id.trim().eq_ignore_ascii_case(hint))
}

fn matches_hint_partial(control: &EditableControlInfo, hint: &str) -> bool {
    let hint_lower = hint.to_ascii_lowercase();
    control.name.to_ascii_lowercase().contains(&hint_lower)
        || control
            .automation_id
            .to_ascii_lowercase()
            .contains(&hint_lower)
}

fn normalized_words(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_ascii_lowercase)
        .collect()
}

pub(crate) fn matches_hint_tokens(control: &EditableControlInfo, hint: &str) -> bool {
    let hint_tokens = normalized_words(hint);
    if hint_tokens.is_empty() {
        return false;
    }
    let name_tokens = normalized_words(&control.name);
    let aid_tokens = normalized_words(&control.automation_id);
    hint_tokens.iter().all(|ht| name_tokens.contains(ht))
        || hint_tokens.iter().all(|ht| aid_tokens.contains(ht))
}

fn find_single_rejected_candidate<'a>(
    raw_controls: &'a [EditableControlInfo],
    selector: &EditableTargetSelector,
) -> Option<&'a EditableControlInfo> {
    let hint = selector
        .label_hint
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if let Some(hint) = hint {
        let matched: Vec<&EditableControlInfo> = raw_controls
            .iter()
            .filter(|c| matches_hint_exact(c, hint) || matches_hint_partial(c, hint))
            .collect();
        if matched.len() == 1
            && !EditableControlValidator::is_safe_editable(
                matched[0],
                selector.allow_password_fields,
            )
        {
            return Some(matched[0]);
        }
        return None;
    }

    if raw_controls.len() == 1
        && !EditableControlValidator::is_safe_editable(
            &raw_controls[0],
            selector.allow_password_fields,
        )
    {
        Some(&raw_controls[0])
    } else {
        None
    }
}

fn format_ambiguous_prompt(
    app_id: &str,
    hint: Option<&str>,
    candidates: &[EditableControlInfo],
) -> String {
    let names: Vec<String> = candidates
        .iter()
        .map(EditableControlValidator::describe_control)
        .collect();
    let app_label = if app_id.trim().is_empty() {
        "the active window"
    } else {
        app_id
    };
    match hint {
        Some(h) => format!(
            "Multiple editable controls matched '{h}' in '{app_label}' [{}]; please focus or name the exact target field.",
            names.join(", ")
        ),
        None => format!(
            "Multiple editable controls found in '{app_label}' [{}]; please focus or name the target field.",
            names.join(", ")
        ),
    }
}

fn format_none_found_reason(
    app_id: &str,
    controls: &[EditableControlInfo],
    selector: &EditableTargetSelector,
) -> String {
    if controls.is_empty() {
        return format!("no enabled editable control found in '{app_id}'");
    }
    let details: Vec<String> = controls
        .iter()
        .take(4)
        .filter_map(|c| {
            EditableControlValidator::rejection_reason(c, selector.allow_password_fields).map(
                |reason| {
                    format!(
                        "{}: {reason}",
                        EditableControlValidator::describe_control(c)
                    )
                },
            )
        })
        .collect();
    if details.is_empty() {
        format!("no enabled editable control found in '{app_id}'")
    } else {
        format!(
            "no enabled editable control found in '{app_id}'; rejected [{}]",
            details.join("; ")
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::automation::platform::{LaunchResult, PlatformCapabilities, UiAutomationBackend};
    use crate::execution::action::KeyChord;
    use crate::execution::cancellation::CancellationController;
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    fn base_control(name: &str) -> EditableControlInfo {
        EditableControlInfo {
            name: name.to_string(),
            automation_id: String::new(),
            control_type: "Edit".to_string(),
            class_name: "RichEditD2DPT".to_string(),
            is_enabled: true,
            is_offscreen: false,
            is_keyboard_focusable: true,
            has_keyboard_focus: false,
            is_read_only: false,
            is_password: false,
            supports_text_or_value: true,
            hwnd: 500,
            pid: 1234,
            runtime_id: vec![42, 1],
        }
    }

    fn base_window() -> WindowInfo {
        WindowInfo {
            hwnd: 500,
            pid: 1234,
            process_name: "Antigravity.exe".to_string(),
            exe_path: Some(PathBuf::from("C:\\Apps\\Antigravity.exe")),
            title: "Antigravity".to_string(),
            class_name: "Chrome_WidgetWin_1".to_string(),
            is_visible: true,
            is_minimized: false,
            is_elevated: false,
        }
    }

    #[derive(Default)]
    struct MockUiaBackend {
        controls: Mutex<Vec<EditableControlInfo>>,
        focus_calls: AtomicUsize,
        cancel_on_discover: Option<CancellationController>,
        cancel_on_focus: Option<CancellationController>,
        make_focused_read_only: AtomicBool,
    }

    impl UiAutomationBackend for MockUiaBackend {
        fn discover_editable_controls(
            &self,
            _hwnd: isize,
            _options: &UiaSearchOptions,
            token: Option<&TaskToken>,
        ) -> Result<Vec<EditableControlInfo>, AutomationError> {
            if token.is_some_and(TaskToken::is_stale) {
                return Err(AutomationError::UiaCancelled(
                    "mock UIA discover cancelled".to_string(),
                ));
            }
            if let Some(ctrl) = &self.cancel_on_discover {
                ctrl.cancel_active("cancelled during discovery");
            }
            Ok(self.controls.lock().unwrap().clone())
        }

        fn focused_control(
            &self,
            _hwnd: isize,
            _options: &UiaSearchOptions,
            token: Option<&TaskToken>,
        ) -> Result<Option<EditableControlInfo>, AutomationError> {
            if token.is_some_and(TaskToken::is_stale) {
                return Err(AutomationError::UiaCancelled(
                    "mock UIA focused_control cancelled".to_string(),
                ));
            }
            Ok(self
                .controls
                .lock()
                .unwrap()
                .iter()
                .find(|c| c.has_keyboard_focus)
                .cloned())
        }

        fn focus_control(
            &self,
            control: &EditableControlInfo,
            _options: &UiaSearchOptions,
            token: Option<&TaskToken>,
        ) -> Result<EditableControlInfo, AutomationError> {
            if token.is_some_and(TaskToken::is_stale) {
                return Err(AutomationError::UiaCancelled(
                    "mock UIA focus_control cancelled".to_string(),
                ));
            }
            self.focus_calls.fetch_add(1, Ordering::SeqCst);
            if let Some(ctrl) = &self.cancel_on_focus {
                ctrl.cancel_active("cancelled during focus");
            }
            let mut updated = control.clone();
            updated.has_keyboard_focus = true;
            if self.make_focused_read_only.load(Ordering::SeqCst) {
                updated.is_read_only = true;
            }
            Ok(updated)
        }
    }

    struct MockControlPlatform {
        foreground: Mutex<Option<WindowInfo>>,
        uia: Option<MockUiaBackend>,
    }

    impl MockControlPlatform {
        fn new(win: Option<WindowInfo>, uia: Option<MockUiaBackend>) -> Self {
            Self {
                foreground: Mutex::new(win),
                uia,
            }
        }
    }

    impl PlatformAutomation for MockControlPlatform {
        fn capabilities(&self) -> PlatformCapabilities {
            PlatformCapabilities {
                platform_name: "mock-controls",
                can_launch_apps: false,
                can_enumerate_windows: true,
                can_focus_windows: true,
                can_inject_input: true,
                can_read_accessibility_tree: self.uia.is_some(),
                can_capture_global_ptt: false,
                notes: "unit test mock",
            }
        }

        fn uia_backend(&self) -> Option<&dyn UiAutomationBackend> {
            self.uia.as_ref().map(|u| u as &dyn UiAutomationBackend)
        }

        fn launch_application(
            &self,
            _executable: &Path,
            _args: &[String],
        ) -> Result<LaunchResult, AutomationError> {
            unreachable!("not used in control tests")
        }

        fn open_folder(&self, _path: &Path) -> Result<(), AutomationError> {
            unreachable!("not used in control tests")
        }

        fn open_file(&self, _path: &Path) -> Result<(), AutomationError> {
            unreachable!("not used in control tests")
        }

        fn enumerate_windows(&self) -> Result<Vec<WindowInfo>, AutomationError> {
            Ok(self.foreground.lock().unwrap().iter().cloned().collect())
        }

        fn foreground_window(&self) -> Result<Option<WindowInfo>, AutomationError> {
            Ok(self.foreground.lock().unwrap().clone())
        }

        fn focus_window(&self, _hwnd: isize) -> Result<WindowInfo, AutomationError> {
            self.foreground
                .lock()
                .unwrap()
                .clone()
                .ok_or_else(|| AutomationError::WindowNotFound("none".to_string()))
        }

        fn close_window(&self, _hwnd: isize) -> Result<(), AutomationError> {
            Ok(())
        }

        fn type_text(
            &self,
            _text: &str,
            _expected_target: Option<&WindowQuery>,
        ) -> Result<(), AutomationError> {
            Ok(())
        }

        fn press_key(
            &self,
            _chord: &KeyChord,
            _expected_target: Option<&WindowQuery>,
        ) -> Result<(), AutomationError> {
            Ok(())
        }
    }

    #[test]
    fn never_guesses_first_control_when_two_or_more_valid_controls_exist() {
        let c1 = base_control("Chat Prompt");
        let c2 = base_control("Search Files");
        let selector = EditableTargetSelector {
            app_id: "antigravity".to_string(),
            label_hint: None,
            prefer_focused: false,
            allow_password_fields: false,
        };

        let res = EditableControlValidator::resolve_candidates(&[c1, c2], &selector).unwrap();
        match res {
            EditableResolution::Ambiguous { prompt, candidates } => {
                assert_eq!(candidates.len(), 2);
                assert!(prompt.contains("Chat Prompt"));
                assert!(prompt.contains("Search Files"));
                assert!(prompt.contains("Edit"));
            }
            other => panic!("expected Ambiguous, got {other:?}"),
        }
    }

    #[test]
    fn rejects_disabled_offscreen_readonly_password_and_non_text_controls() {
        let mut disabled = base_control("Disabled");
        disabled.is_enabled = false;

        let mut offscreen = base_control("Offscreen");
        offscreen.is_offscreen = true;

        let mut read_only = base_control("ReadOnly");
        read_only.is_read_only = true;

        let mut password = base_control("Password");
        password.is_password = true;

        let mut non_text = base_control("Button");
        non_text.supports_text_or_value = false;

        let selector = EditableTargetSelector {
            app_id: "app".to_string(),
            label_hint: None,
            prefer_focused: true,
            allow_password_fields: false,
        };

        for bad in [&disabled, &offscreen, &read_only, &password, &non_text] {
            assert!(!EditableControlValidator::is_safe_editable(bad, false));
            let res =
                EditableControlValidator::resolve_candidates(std::slice::from_ref(bad), &selector)
                    .unwrap();
            assert!(
                matches!(res, EditableResolution::NoneFound { .. }),
                "expected NoneFound for {bad:?}, got {res:?}"
            );

            let platform = MockControlPlatform::new(
                Some(base_window()),
                Some(MockUiaBackend {
                    controls: Mutex::new(vec![bad.clone()]),
                    ..Default::default()
                }),
            );
            let err = verify_control_for_text_entry(
                &platform,
                None,
                &selector,
                &UiaSearchOptions::default(),
                None,
            )
            .unwrap_err();
            assert!(
                matches!(err, AutomationError::ControlNotEditable { .. }),
                "expected ControlNotEditable for {bad:?}, got {err:?}"
            );
        }

        // Password control becomes allowed only when allow_password_fields = true.
        assert!(EditableControlValidator::is_safe_editable(&password, true));
        let allow_pw_selector = EditableTargetSelector {
            allow_password_fields: true,
            ..selector
        };
        assert_eq!(
            EditableControlValidator::resolve_candidates(&[password], &allow_pw_selector).unwrap(),
            EditableResolution::Selected(EditableControlInfo {
                is_password: true,
                ..base_control("Password")
            })
        );
    }

    #[test]
    fn focused_control_disambiguation_requires_exactly_one_focused_when_prefer_focused() {
        let mut c1 = base_control("Chat Prompt");
        c1.has_keyboard_focus = true;
        let c2 = base_control("Terminal Filter");

        let selector = EditableTargetSelector {
            app_id: "antigravity".to_string(),
            label_hint: None,
            prefer_focused: true,
            allow_password_fields: false,
        };

        let res =
            EditableControlValidator::resolve_candidates(&[c1.clone(), c2.clone()], &selector)
                .unwrap();
        assert_eq!(res, EditableResolution::Selected(c1.clone()));

        // If two controls both report keyboard focus, never pick the first blindly.
        let mut c2_focused = c2;
        c2_focused.has_keyboard_focus = true;
        let res_double_focused =
            EditableControlValidator::resolve_candidates(&[c1, c2_focused], &selector).unwrap();
        assert!(matches!(
            res_double_focused,
            EditableResolution::Ambiguous { .. }
        ));
    }

    #[test]
    fn token_hint_matches_natural_field_phrases_without_guessing() {
        let doc = EditableControlInfo {
            control_type: "Document".to_string(),
            ..base_control("Search icon")
        };
        let omnibox = base_control("Address and search bar");
        let mut combo = EditableControlInfo {
            control_type: "ComboBox".to_string(),
            ..base_control("Ask Google")
        };
        combo.is_keyboard_focusable = true;
        let controls = vec![doc, omnibox.clone(), combo];

        // Spoken phrase "address bar" matches "Address and search bar" by tokens cleanly.
        let address_hint = EditableTargetSelector {
            app_id: "chrome".to_string(),
            label_hint: Some("address bar".to_string()),
            prefer_focused: false,
            allow_password_fields: false,
        };
        assert_eq!(
            EditableControlValidator::resolve_candidates(&controls, &address_hint).unwrap(),
            EditableResolution::Selected(omnibox)
        );

        // Broad hint "search" matches two candidates and stays Ambiguous.
        let broad_hint = EditableTargetSelector {
            app_id: "chrome".to_string(),
            label_hint: Some("search".to_string()),
            prefer_focused: false,
            allow_password_fields: false,
        };
        assert!(matches!(
            EditableControlValidator::resolve_candidates(&controls, &broad_hint).unwrap(),
            EditableResolution::Ambiguous { .. }
        ));
    }

    #[test]
    fn label_hint_disambiguates_and_never_falls_back_on_mismatch() {
        let mut c1 = base_control("Ask anything");
        c1.automation_id = "chatPromptInput".to_string();
        let mut c2 = base_control("Search workspace");
        c2.automation_id = "workbenchSearch".to_string();

        // Exact match by automation_id (case-insensitive) -> Selected.
        let by_id = EditableTargetSelector {
            app_id: "antigravity".to_string(),
            label_hint: Some("CHATPROMPTINPUT".to_string()),
            prefer_focused: false,
            allow_password_fields: false,
        };
        assert_eq!(
            EditableControlValidator::resolve_candidates(&[c1.clone(), c2.clone()], &by_id)
                .unwrap(),
            EditableResolution::Selected(c1.clone())
        );

        // Multiple partial matches -> Ambiguous with candidates.
        let mut c3 = base_control("Search files");
        c3.automation_id = "fileSearch".to_string();
        let multi_hint = EditableTargetSelector {
            app_id: "antigravity".to_string(),
            label_hint: Some("search".to_string()),
            prefer_focused: true,
            allow_password_fields: false,
        };
        match EditableControlValidator::resolve_candidates(
            &[c1.clone(), c2.clone(), c3],
            &multi_hint,
        )
        .unwrap()
        {
            EditableResolution::Ambiguous { prompt, candidates } => {
                assert_eq!(candidates.len(), 2);
                assert!(prompt.contains("Search workspace"));
                assert!(prompt.contains("Search files"));
            }
            other => panic!("expected Ambiguous for multi hint match, got {other:?}"),
        }

        // Zero matches -> NoneFound, even when 1 unrelated valid control exists!
        let miss_hint = EditableTargetSelector {
            app_id: "antigravity".to_string(),
            label_hint: Some("Commit message".to_string()),
            prefer_focused: true,
            allow_password_fields: false,
        };
        let miss_res = EditableControlValidator::resolve_candidates(&[c1, c2], &miss_hint).unwrap();
        assert!(matches!(miss_res, EditableResolution::NoneFound { .. }));
    }

    #[test]
    fn task_token_cancellation_aborts_verification_and_focus_before_typing() {
        let controller = CancellationController::new();
        let token = controller.begin_task(None);
        controller.cancel_active("user said stop");

        let platform = MockControlPlatform::new(
            Some(base_window()),
            Some(MockUiaBackend {
                controls: Mutex::new(vec![base_control("Chat Prompt")]),
                ..Default::default()
            }),
        );
        let selector = EditableTargetSelector {
            app_id: "antigravity".to_string(),
            ..Default::default()
        };

        let err = prepare_verified_text_target(
            &platform,
            None,
            &selector,
            &UiaSearchOptions::default(),
            Some(&token),
        )
        .unwrap_err();
        assert!(matches!(err, AutomationError::UiaCancelled(_)));
        assert_eq!(
            platform
                .uia
                .as_ref()
                .unwrap()
                .focus_calls
                .load(Ordering::SeqCst),
            0
        );

        // Cancellation occurring mid-discovery also aborts cleanly before focus_control.
        let controller2 = CancellationController::new();
        let token2 = controller2.begin_task(None);
        let platform2 = MockControlPlatform::new(
            Some(base_window()),
            Some(MockUiaBackend {
                controls: Mutex::new(vec![base_control("Chat Prompt")]),
                cancel_on_discover: Some(controller2.clone()),
                ..Default::default()
            }),
        );
        let err2 = prepare_verified_text_target(
            &platform2,
            None,
            &selector,
            &UiaSearchOptions::default(),
            Some(&token2),
        )
        .unwrap_err();
        assert!(matches!(err2, AutomationError::UiaCancelled(_)));
        assert_eq!(
            platform2
                .uia
                .as_ref()
                .unwrap()
                .focus_calls
                .load(Ordering::SeqCst),
            0
        );

        // Cancellation occurring during focus_control aborts before returning a prepared target.
        let controller3 = CancellationController::new();
        let token3 = controller3.begin_task(None);
        let platform3 = MockControlPlatform::new(
            Some(base_window()),
            Some(MockUiaBackend {
                controls: Mutex::new(vec![base_control("Chat Prompt")]),
                cancel_on_focus: Some(controller3.clone()),
                ..Default::default()
            }),
        );
        let err3 = prepare_verified_text_target(
            &platform3,
            None,
            &selector,
            &UiaSearchOptions::default(),
            Some(&token3),
        )
        .unwrap_err();
        assert!(matches!(err3, AutomationError::UiaCancelled(_)));
    }

    #[test]
    fn prepare_verified_text_target_checks_window_and_focuses_unfocused_control() {
        let win = base_window();
        let query = WindowQuery {
            app_id: "antigravity".to_string(),
            process_names: vec!["Antigravity.exe".to_string()],
            title_contains: vec![],
            pid: Some(1234),
        };
        let selector = EditableTargetSelector {
            app_id: "antigravity".to_string(),
            label_hint: Some("Chat Prompt".to_string()),
            prefer_focused: true,
            allow_password_fields: false,
        };

        let platform = MockControlPlatform::new(
            Some(win.clone()),
            Some(MockUiaBackend {
                controls: Mutex::new(vec![base_control("Chat Prompt")]),
                ..Default::default()
            }),
        );

        let prepared = prepare_verified_text_target(
            &platform,
            Some(&query),
            &selector,
            &UiaSearchOptions::default(),
            None,
        )
        .expect("should verify and focus target");

        assert!(prepared.focus_applied);
        assert!(prepared.control.has_keyboard_focus);
        assert_eq!(prepared.window.pid, 1234);
        assert_eq!(
            platform
                .uia
                .as_ref()
                .unwrap()
                .focus_calls
                .load(Ordering::SeqCst),
            1
        );

        // Wrong foreground PID must fail before UIA discovery.
        let wrong_pid_query = WindowQuery {
            pid: Some(9999),
            ..query.clone()
        };
        let err = prepare_verified_text_target(
            &platform,
            Some(&wrong_pid_query),
            &selector,
            &UiaSearchOptions::default(),
            None,
        )
        .unwrap_err();
        assert!(matches!(err, AutomationError::WrongForegroundWindow { .. }));

        // Elevated foreground target must be blocked.
        let mut elevated_win = win;
        elevated_win.is_elevated = true;
        let elevated_platform = MockControlPlatform::new(
            Some(elevated_win),
            Some(MockUiaBackend {
                controls: Mutex::new(vec![base_control("Chat Prompt")]),
                ..Default::default()
            }),
        );
        let elev_err = prepare_verified_text_target(
            &elevated_platform,
            Some(&query),
            &selector,
            &UiaSearchOptions::default(),
            None,
        )
        .unwrap_err();
        assert!(matches!(
            elev_err,
            AutomationError::ElevatedTargetBlocked { .. }
        ));
    }

    #[test]
    fn prepare_verified_text_target_revalidates_after_focus() {
        let win = base_window();
        let selector = EditableTargetSelector {
            app_id: "antigravity".to_string(),
            ..Default::default()
        };
        let platform = MockControlPlatform::new(
            Some(win),
            Some(MockUiaBackend {
                controls: Mutex::new(vec![base_control("Chat Prompt")]),
                make_focused_read_only: AtomicBool::new(true),
                ..Default::default()
            }),
        );

        let err = prepare_verified_text_target(
            &platform,
            None,
            &selector,
            &UiaSearchOptions::default(),
            None,
        )
        .unwrap_err();
        assert!(matches!(err, AutomationError::ControlNotEditable { .. }));
    }
}
