use crate::automation::application::ApplicationRegistry;
use crate::automation::controls::{
    EditableControlValidator, EditableResolution, EditableTargetSelector,
};
use crate::automation::ide::{IdeKind, IdePromptResolution, IdePromptRole, IdeTargetResolver};
use crate::automation::platform::{AutomationError, PlatformAutomation, WindowInfo, WindowQuery};
use crate::automation::readiness::WindowReadinessTracker;
use crate::config::{GeneralConfig, SafetyConfig};
use crate::conversation::AiDestination;
use crate::execution::action::{
    ActionId, ActionKind, ActionRecord, ExecutionLifecycle, KeyChord, KeyCode, TaskId,
    VerificationStatus,
};
use crate::execution::cancellation::{CancellationController, TaskToken};
use crate::execution::result::{ActionOutcome, ExecutionError, TaskReport};
use crate::safety::{SafetyPolicy, SafetyVerdict};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

/// Stable window identity captured during a workflow (`WaitForWindow` / `FocusApplication`)
/// and revalidated before any subsequent UIA or keyboard input action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinnedWindowTarget {
    pub app_id: Option<String>,
    pub window: WindowInfo,
}

impl PinnedWindowTarget {
    pub fn new(app_id: Option<String>, window: WindowInfo) -> Self {
        Self { app_id, window }
    }

    pub fn matches_expected_app(&self, expected_app_id: Option<&str>) -> bool {
        match (self.app_id.as_deref(), expected_app_id) {
            (Some(pinned_app), Some(expected)) => pinned_app.eq_ignore_ascii_case(expected),
            (_, None) => true,
            (None, Some(_)) => false,
        }
    }
}

/// Executes typed, validated actions through the native platform backend while
/// enforcing safety rules, readiness polling, and generation-stamped cancellation.
pub struct ExecutionEngine<P: PlatformAutomation> {
    platform: Arc<P>,
    general: GeneralConfig,
    safety: SafetyConfig,
    next_action_id: AtomicU64,
}

impl<P: PlatformAutomation> ExecutionEngine<P> {
    pub fn new(platform: Arc<P>, general: GeneralConfig, safety: SafetyConfig) -> Self {
        Self {
            platform,
            general,
            safety,
            next_action_id: AtomicU64::new(1),
        }
    }

    pub fn platform(&self) -> &P {
        &self.platform
    }

    /// Executes a planned sequence of actions for one task.
    /// Safe earlier steps execute; any destructive step stopped by `SafetyPolicy` halts cleanly.
    pub async fn execute_plan(
        &self,
        task_id: TaskId,
        actions: Vec<ActionKind>,
        registry: &ApplicationRegistry,
        cancellation: &CancellationController,
        token: &TaskToken,
    ) -> TaskReport {
        let mut outcomes = Vec::with_capacity(actions.len());
        let mut cancelled = false;
        let mut blocked_reason = None;
        let mut confirmation_prompt = None;
        let mut pinned_target: Option<PinnedWindowTarget> = None;

        for kind in actions {
            if token.is_stale() {
                cancelled = true;
                break;
            }

            let outcome = self
                .execute_single_with_pinned(
                    task_id,
                    kind,
                    registry,
                    cancellation,
                    token,
                    Some(&mut pinned_target),
                )
                .await;

            match &outcome.record.lifecycle {
                ExecutionLifecycle::Cancelled { .. } => {
                    cancelled = true;
                    outcomes.push(outcome);
                    break;
                }
                ExecutionLifecycle::Failed { .. } => {
                    if let VerificationStatus::Failed { ref reason } = outcome.record.verification {
                        if reason.starts_with("BLOCKED:") {
                            blocked_reason = Some(outcome.message.clone());
                        } else if reason.starts_with("CONFIRM:") {
                            confirmation_prompt = Some(outcome.message.clone());
                        }
                    }
                    outcomes.push(outcome);
                    break;
                }
                _ => {
                    outcomes.push(outcome);
                }
            }
        }

        TaskReport {
            task_id,
            generation: token.generation,
            outcomes,
            cancelled,
            blocked_reason,
            confirmation_prompt,
        }
    }

    /// Executes a single action through: Created -> Planned -> Validated -> Dispatched -> Executing -> Verifying -> Completed.
    pub async fn execute_single(
        &self,
        task_id: TaskId,
        kind: ActionKind,
        registry: &ApplicationRegistry,
        cancellation: &CancellationController,
        token: &TaskToken,
    ) -> ActionOutcome {
        self.execute_single_with_pinned(task_id, kind, registry, cancellation, token, None)
            .await
    }

    /// Executes a single action while enforcing and updating a plan-scoped `PinnedWindowTarget`.
    pub async fn execute_single_with_pinned(
        &self,
        task_id: TaskId,
        kind: ActionKind,
        registry: &ApplicationRegistry,
        cancellation: &CancellationController,
        token: &TaskToken,
        pinned_target: Option<&mut Option<PinnedWindowTarget>>,
    ) -> ActionOutcome {
        let action_id = ActionId(self.next_action_id.fetch_add(1, Ordering::Relaxed));
        let mut record = ActionRecord::new(action_id, task_id, token.generation, kind);
        record.transition(ExecutionLifecycle::Planned);

        if token.is_stale() {
            return cancel_record(record, "stale generation before validation");
        }

        // Stage 6: Validation & authoritative safety policy evaluation
        let verdict = SafetyPolicy::evaluate(&record.kind, &self.safety, registry);
        record.timestamps.validation_done_at = Some(Instant::now());

        match verdict {
            SafetyVerdict::Blocked { reason } => {
                record.verification = VerificationStatus::Failed {
                    reason: format!("BLOCKED: {reason}"),
                };
                record.transition(ExecutionLifecycle::Failed {
                    error: reason.clone(),
                });
                record.timestamps.completed_at = Some(Instant::now());
                let latencies = record.timestamps.breakdown();
                return ActionOutcome {
                    record,
                    message: reason,
                    latencies,
                };
            }
            SafetyVerdict::RequiresConfirmation { summary, reason } => {
                let msg = format!("{summary} ({reason})");
                record.verification = VerificationStatus::Failed {
                    reason: format!("CONFIRM: {msg}"),
                };
                record.transition(ExecutionLifecycle::Failed { error: msg.clone() });
                record.timestamps.completed_at = Some(Instant::now());
                let latencies = record.timestamps.breakdown();
                return ActionOutcome {
                    record,
                    message: msg,
                    latencies,
                };
            }
            SafetyVerdict::Allowed => {}
        }

        if let Err(err) = self.validate_action_inputs(&record.kind, registry) {
            let msg = err.to_string();
            record.verification = VerificationStatus::Failed {
                reason: msg.clone(),
            };
            record.transition(ExecutionLifecycle::Failed { error: msg.clone() });
            record.timestamps.completed_at = Some(Instant::now());
            let latencies = record.timestamps.breakdown();
            return ActionOutcome {
                record,
                message: msg,
                latencies,
            };
        }

        record.transition(ExecutionLifecycle::Validated);

        if token.is_stale() {
            return cancel_record(record, "cancelled before tool dispatch");
        }

        // Stage 7 -> 8: Tool dispatch + native API invocation
        record.transition(ExecutionLifecycle::Dispatched);
        record.timestamps.tool_dispatched_at = Some(Instant::now());
        record.transition(ExecutionLifecycle::Executing);

        let exec_res = self
            .dispatch_action(&mut record, registry, cancellation, token, pinned_target)
            .await;

        match exec_res {
            Ok((message, verification)) => {
                if token.is_stale() {
                    return cancel_record(record, "cancelled during verification");
                }
                record.transition(ExecutionLifecycle::Verifying);
                record.verification = verification;
                record.transition(ExecutionLifecycle::Completed);
                record.timestamps.completed_at = Some(Instant::now());
                let latencies = record.timestamps.breakdown();
                ActionOutcome {
                    record,
                    message,
                    latencies,
                }
            }
            Err(ExecutionError::Cancelled(reason)) => cancel_record(record, &reason),
            Err(err) => {
                let msg = err.to_string();
                record.verification = VerificationStatus::Failed {
                    reason: msg.clone(),
                };
                record.transition(ExecutionLifecycle::Failed { error: msg.clone() });
                record.timestamps.completed_at = Some(Instant::now());
                let latencies = record.timestamps.breakdown();
                ActionOutcome {
                    record,
                    message: msg,
                    latencies,
                }
            }
        }
    }

    fn validate_action_inputs(
        &self,
        kind: &ActionKind,
        registry: &ApplicationRegistry,
    ) -> Result<(), ExecutionError> {
        match kind {
            ActionKind::OpenApplication { app_id, .. }
            | ActionKind::FocusApplication { app_id }
            | ActionKind::CloseApplication { app_id }
            | ActionKind::WaitForWindow { app_id, .. } => {
                let app = registry
                    .resolve_app(app_id)
                    .ok_or_else(|| AutomationError::ApplicationNotFound(app_id.clone()))?;
                if matches!(kind, ActionKind::OpenApplication { .. }) && app.executable.is_none() {
                    return Err(AutomationError::ApplicationNotFound(format!(
                        "{} (executable not found)",
                        app.display_name
                    ))
                    .into());
                }
                Ok(())
            }
            ActionKind::SearchWeb { browser_id, .. }
            | ActionKind::NavigateBrowser { browser_id, .. } => {
                let app = registry
                    .resolve_app(browser_id)
                    .ok_or_else(|| AutomationError::ApplicationNotFound(browser_id.clone()))?;
                if app.executable.is_none() {
                    return Err(AutomationError::ApplicationNotFound(format!(
                        "{} (browser executable not found)",
                        app.display_name
                    ))
                    .into());
                }
                Ok(())
            }
            ActionKind::OpenFolder { target } => {
                let path = resolve_folder_path(target, registry, &self.safety)?;
                if !path.is_dir() {
                    return Err(AutomationError::PathNotFound(path.display().to_string()).into());
                }
                Ok(())
            }
            ActionKind::OpenFile { path } => {
                if !path.exists() {
                    return Err(AutomationError::PathNotFound(path.display().to_string()).into());
                }
                Ok(())
            }
            ActionKind::FocusControl { label_hint, .. } if label_hint.trim().is_empty() => {
                Err(ExecutionError::Validation(
                    "cannot focus control with empty target hint".to_string(),
                ))
            }
            ActionKind::TypeText { text, .. } if text.is_empty() => Err(
                ExecutionError::Validation("cannot type empty text".to_string()),
            ),
            _ => Ok(()),
        }
    }

    async fn dispatch_action(
        &self,
        record: &mut ActionRecord,
        registry: &ApplicationRegistry,
        cancellation: &CancellationController,
        token: &TaskToken,
        mut pinned_target: Option<&mut Option<PinnedWindowTarget>>,
    ) -> Result<(String, VerificationStatus), ExecutionError> {
        match &record.kind {
            ActionKind::OpenApplication { app_id, args } => {
                let app = registry
                    .resolve_app(app_id)
                    .ok_or_else(|| AutomationError::ApplicationNotFound(app_id.clone()))?;
                let exe = app.executable.as_ref().ok_or_else(|| {
                    AutomationError::ApplicationNotFound(app.display_name.clone())
                })?;

                let mut merged_args = app.default_args.clone();
                merged_args.extend(args.iter().cloned());

                let launch = self.platform.launch_application(exe, &merged_args)?;
                record.timestamps.native_api_returned_at = Some(Instant::now());
                if let Some(slot) = pinned_target.as_deref_mut() {
                    *slot = None;
                }

                let pid_note = launch
                    .pid
                    .map(|p| format!(" (pid {p})"))
                    .unwrap_or_default();
                Ok((
                    format!("Launched {}{pid_note}", app.display_name),
                    VerificationStatus::DispatchedOnly {
                        detail: format!("dispatched {}", launch.launched_target.display()),
                    },
                ))
            }

            ActionKind::FocusApplication { app_id } => {
                let app = registry
                    .resolve_app(app_id)
                    .ok_or_else(|| AutomationError::ApplicationNotFound(app_id.clone()))?;
                let query = app.to_window_query(None);
                let found = self
                    .platform
                    .find_window(&query)?
                    .ok_or_else(|| AutomationError::WindowNotFound(app.display_name.clone()))?;

                let focused = self.platform.focus_window(found.hwnd)?;
                let now = Instant::now();
                record.timestamps.native_api_returned_at = Some(now);
                record.timestamps.app_ready_at = Some(now);

                let verified = self
                    .platform
                    .foreground_window()?
                    .is_some_and(|fg| fg.hwnd == focused.hwnd || fg.pid == focused.pid);

                let status = if verified {
                    if let Some(slot) = pinned_target.as_deref_mut() {
                        *slot = Some(PinnedWindowTarget::new(
                            Some(app_id.clone()),
                            focused.clone(),
                        ));
                    }
                    VerificationStatus::Verified {
                        detail: format!("focused '{}' (hwnd {})", focused.title, focused.hwnd),
                    }
                } else {
                    VerificationStatus::DispatchedOnly {
                        detail: format!("requested focus for hwnd {}", focused.hwnd),
                    }
                };
                Ok((format!("Focused {}", app.display_name), status))
            }

            ActionKind::FocusControl {
                label_hint,
                expected_app_id,
            } => {
                let expected = self.resolve_expected_query_with_pinned(
                    expected_app_id.as_deref(),
                    pinned_target.as_deref().and_then(|s| s.as_ref()),
                    registry,
                )?;
                let control_label = self.focus_editable_control_with_uia(
                    expected.as_ref(),
                    expected_app_id.as_deref(),
                    label_hint,
                    token,
                )?;
                record.timestamps.native_api_returned_at = Some(Instant::now());
                Ok((
                    format!("Focused target field '{control_label}'"),
                    VerificationStatus::Verified {
                        detail: format!(
                            "foreground window, editability & focus verified for '{control_label}'"
                        ),
                    },
                ))
            }

            ActionKind::CloseApplication { app_id } => {
                let app = registry
                    .resolve_app(app_id)
                    .ok_or_else(|| AutomationError::ApplicationNotFound(app_id.clone()))?;
                let query = app.to_window_query(None);
                let found = self
                    .platform
                    .find_window(&query)?
                    .ok_or_else(|| AutomationError::WindowNotFound(app.display_name.clone()))?;
                self.platform.close_window(found.hwnd)?;
                record.timestamps.native_api_returned_at = Some(Instant::now());
                Ok((
                    format!("Sent close request to {}", app.display_name),
                    VerificationStatus::DispatchedOnly {
                        detail: format!("WM_CLOSE sent to hwnd {}", found.hwnd),
                    },
                ))
            }

            ActionKind::OpenFolder { target } => {
                let path = resolve_folder_path(target, registry, &self.safety)?;
                self.platform.open_folder(&path)?;
                record.timestamps.native_api_returned_at = Some(Instant::now());
                Ok((
                    format!("Opened folder {}", path.display()),
                    VerificationStatus::Verified {
                        detail: format!("verified directory {}", path.display()),
                    },
                ))
            }

            ActionKind::OpenFile { path } => {
                self.platform.open_file(path)?;
                record.timestamps.native_api_returned_at = Some(Instant::now());
                Ok((
                    format!("Opened file {}", path.display()),
                    VerificationStatus::DispatchedOnly {
                        detail: format!("opened {}", path.display()),
                    },
                ))
            }

            ActionKind::SearchWeb { query, browser_id } => {
                let url = AiDestination::SearchEngine.url_for_query(Some(query));
                let app_name = self.launch_browser_url(browser_id, &url, registry)?;
                record.timestamps.native_api_returned_at = Some(Instant::now());
                Ok((
                    format!("Opened search for '{query}' in {app_name}"),
                    VerificationStatus::DispatchedOnly {
                        detail: format!("navigated {app_name} to {url}"),
                    },
                ))
            }

            ActionKind::NavigateBrowser { url, browser_id } => {
                let app_name = self.launch_browser_url(browser_id, url, registry)?;
                record.timestamps.native_api_returned_at = Some(Instant::now());
                Ok((
                    format!("Opened {url} in {app_name}"),
                    VerificationStatus::DispatchedOnly {
                        detail: format!("navigated {app_name} to {url}"),
                    },
                ))
            }

            ActionKind::WaitForWindow { app_id, timeout_ms } => {
                let app = registry
                    .resolve_app(app_id)
                    .ok_or_else(|| AutomationError::ApplicationNotFound(app_id.clone()))?;
                let query = app.to_window_query(None);
                let effective_timeout = if *timeout_ms == 0 {
                    self.general.window_wait_timeout_ms
                } else {
                    *timeout_ms
                };
                let ready = WindowReadinessTracker::wait_for_ready(
                    self.platform.as_ref(),
                    &query,
                    effective_timeout,
                    self.general.poll_interval_ms,
                    token,
                )
                .await
                .map_err(|err| match err {
                    AutomationError::UiaCancelled(msg) => ExecutionError::Cancelled(msg),
                    other => ExecutionError::Automation(other),
                })?;
                let now = Instant::now();
                record.timestamps.native_api_returned_at = Some(now);
                record.timestamps.app_ready_at = Some(now);
                if let Some(slot) = pinned_target.as_deref_mut() {
                    *slot = Some(PinnedWindowTarget::new(
                        Some(app_id.clone()),
                        ready.window.clone(),
                    ));
                }
                Ok((
                    format!(
                        "Window ready: {} ('{}')",
                        app.display_name, ready.window.title
                    ),
                    VerificationStatus::Verified {
                        detail: format!(
                            "hwnd {} visible (pid {})",
                            ready.window.hwnd, ready.window.pid
                        ),
                    },
                ))
            }

            ActionKind::TypeText {
                text,
                expected_app_id,
            } => {
                let pinned_ref = pinned_target.as_deref().and_then(|s| s.as_ref());
                let expected = self.resolve_expected_query_with_pinned(
                    expected_app_id.as_deref(),
                    pinned_ref,
                    registry,
                )?;
                self.verify_editable_target_with_uia(
                    expected.as_ref(),
                    expected_app_id.as_deref(),
                    None,
                    None,
                    token,
                )?;
                self.reverify_pinned_foreground(pinned_ref, expected_app_id.as_deref())?;
                self.platform.type_text(text, expected.as_ref())?;
                record.timestamps.native_api_returned_at = Some(Instant::now());
                Ok((
                    format!("Typed {} characters (not submitted)", text.chars().count()),
                    VerificationStatus::Verified {
                        detail: "foreground window, identity & editable control verified; SendInput completed".to_string(),
                    },
                ))
            }

            ActionKind::PressKey {
                chord,
                expected_app_id,
            } => {
                let pinned_ref = pinned_target.as_deref().and_then(|s| s.as_ref());
                let expected = self.resolve_expected_query_with_pinned(
                    expected_app_id.as_deref(),
                    pinned_ref,
                    registry,
                )?;
                self.platform.press_key(chord, expected.as_ref())?;
                record.timestamps.native_api_returned_at = Some(Instant::now());
                Ok((
                    format!("Pressed shortcut {chord}"),
                    VerificationStatus::Verified {
                        detail: format!("dispatched {chord}"),
                    },
                ))
            }

            ActionKind::SubmitPrompt { expected_app_id } => {
                let pinned_ref = pinned_target.as_deref().and_then(|s| s.as_ref());
                let expected = self.resolve_expected_query_with_pinned(
                    expected_app_id.as_deref(),
                    pinned_ref,
                    registry,
                )?;
                self.verify_editable_target_with_uia(
                    expected.as_ref(),
                    expected_app_id.as_deref(),
                    Some(IdePromptRole::ChatPromptInput),
                    None,
                    token,
                )?;
                self.reverify_pinned_foreground(pinned_ref, expected_app_id.as_deref())?;
                let enter = KeyChord {
                    modifiers: Vec::new(),
                    key: KeyCode::Enter,
                };
                self.platform.press_key(&enter, expected.as_ref())?;
                record.timestamps.native_api_returned_at = Some(Instant::now());
                Ok((
                    "Submitted prompt via Enter".to_string(),
                    VerificationStatus::Verified {
                        detail: "explicit submit key dispatched on verified target".to_string(),
                    },
                ))
            }

            ActionKind::EnterDictation { target_app_id } => {
                let expected = self.resolve_expected_query(target_app_id.as_deref(), registry);
                if self.general.verify_foreground_before_typing && expected.is_some() {
                    let _ = EditableControlValidator::verify_foreground_window(
                        self.platform.as_ref(),
                        expected.as_ref(),
                    )?;
                }
                record.timestamps.native_api_returned_at = Some(Instant::now());
                Ok((
                    "Entered dictation mode".to_string(),
                    VerificationStatus::Verified {
                        detail: "conversation mode set to Dictation".to_string(),
                    },
                ))
            }

            ActionKind::ExitDictation => {
                record.timestamps.native_api_returned_at = Some(Instant::now());
                Ok((
                    "Finished dictation mode (text not submitted)".to_string(),
                    VerificationStatus::Verified {
                        detail: "exited DictationMode cleanly".to_string(),
                    },
                ))
            }

            ActionKind::CancelTask { reason } => {
                cancellation.cancel_active(reason.clone());
                record.timestamps.native_api_returned_at = Some(Instant::now());
                Ok((
                    format!("Cancelled active work: {reason}"),
                    VerificationStatus::Verified {
                        detail: "generation incremented & active token cancelled".to_string(),
                    },
                ))
            }

            ActionKind::ClickElement { .. }
            | ActionKind::Scroll { .. }
            | ActionKind::WaitForElement { .. }
            | ActionKind::ReadPage { .. } => Err(AutomationError::NativeFailure {
                op: "ActionDispatch",
                detail: "UIA/CDP element operations are scheduled for Phases 4–5".to_string(),
            }
            .into()),

            ActionKind::DeletePath { .. }
            | ActionKind::OverwriteFile { .. }
            | ActionKind::RunShellCommand { .. }
            | ActionKind::ModifySecuritySetting { .. }
            | ActionKind::ExternalPurchaseOrSend { .. } => {
                unreachable!("safety policy prevents unapproved execution")
            }
        }
    }

    fn launch_browser_url(
        &self,
        browser_id: &str,
        url: &str,
        registry: &ApplicationRegistry,
    ) -> Result<String, ExecutionError> {
        let app = registry
            .resolve_app(browser_id)
            .ok_or_else(|| AutomationError::ApplicationNotFound(browser_id.to_string()))?;
        let exe = app
            .executable
            .as_ref()
            .ok_or_else(|| AutomationError::ApplicationNotFound(app.display_name.clone()))?;
        self.platform
            .launch_application(exe, std::slice::from_ref(&url.to_string()))?;
        Ok(app.display_name.clone())
    }

    fn resolve_expected_query(
        &self,
        expected_app_id: Option<&str>,
        registry: &ApplicationRegistry,
    ) -> Option<WindowQuery> {
        if !self.general.verify_foreground_before_typing {
            return None;
        }
        expected_app_id
            .and_then(|id| registry.resolve_app(id))
            .map(|app| app.to_window_query(None))
    }

    fn resolve_expected_query_with_pinned(
        &self,
        expected_app_id: Option<&str>,
        pinned: Option<&PinnedWindowTarget>,
        registry: &ApplicationRegistry,
    ) -> Result<Option<WindowQuery>, ExecutionError> {
        self.reverify_pinned_foreground(pinned, expected_app_id)?;
        let mut expected = self.resolve_expected_query(expected_app_id, registry);
        if let (Some(query), Some(pin)) = (expected.as_mut(), pinned)
            && pin.matches_expected_app(expected_app_id)
        {
            query.pid = Some(pin.window.pid);
        }
        Ok(expected)
    }

    fn reverify_pinned_foreground(
        &self,
        pinned: Option<&PinnedWindowTarget>,
        expected_app_id: Option<&str>,
    ) -> Result<(), ExecutionError> {
        let Some(pin) = pinned else {
            return Ok(());
        };
        if !pin.matches_expected_app(expected_app_id)
            || !self.general.verify_foreground_before_typing
        {
            return Ok(());
        }

        let windows = self.platform.enumerate_windows()?;
        let still_open = windows.iter().any(|w| {
            w.is_visible
                && !w.is_minimized
                && w.hwnd == pin.window.hwnd
                && w.pid == pin.window.pid
                && w.process_name
                    .eq_ignore_ascii_case(&pin.window.process_name)
        });
        if !still_open {
            return Err(AutomationError::WindowNotFound(format!(
                "pinned target '{}' (hwnd {}, pid {}) is no longer open",
                pin.window.title, pin.window.hwnd, pin.window.pid
            ))
            .into());
        }

        let fg = self.platform.foreground_window()?.ok_or_else(|| {
            AutomationError::WrongForegroundWindow {
                expected: format!(
                    "{} (hwnd {}, pid {})",
                    pin.window.title, pin.window.hwnd, pin.window.pid
                ),
                actual: "<no foreground window>".to_string(),
            }
        })?;
        if fg.hwnd != pin.window.hwnd
            || fg.pid != pin.window.pid
            || !fg
                .process_name
                .eq_ignore_ascii_case(&pin.window.process_name)
        {
            return Err(AutomationError::WrongForegroundWindow {
                expected: format!(
                    "{} (hwnd {}, pid {})",
                    pin.window.title, pin.window.hwnd, pin.window.pid
                ),
                actual: format!(
                    "{} ({}, hwnd {}, pid {})",
                    fg.process_name, fg.title, fg.hwnd, fg.pid
                ),
            }
            .into());
        }
        Ok(())
    }

    fn focus_editable_control_with_uia(
        &self,
        expected: Option<&WindowQuery>,
        expected_app_id: Option<&str>,
        label_hint: &str,
        token: &TaskToken,
    ) -> Result<String, ExecutionError> {
        if self.platform.uia_backend().is_none() {
            return Err(AutomationError::NativeFailure {
                op: "FocusControl",
                detail: "UI Automation backend is unavailable on this platform".to_string(),
            }
            .into());
        }
        self.verify_editable_target_with_uia(
            expected,
            expected_app_id,
            None,
            Some(label_hint),
            token,
        )?
        .ok_or_else(|| {
            AutomationError::NativeFailure {
                op: "FocusControl",
                detail: "target field focus requires foreground verification".to_string(),
            }
            .into()
        })
    }

    fn verify_editable_target_with_uia(
        &self,
        expected: Option<&WindowQuery>,
        expected_app_id: Option<&str>,
        requested_ide_role: Option<IdePromptRole>,
        label_hint: Option<&str>,
        token: &TaskToken,
    ) -> Result<Option<String>, ExecutionError> {
        if !self.general.verify_foreground_before_typing && label_hint.is_none() {
            return Ok(None);
        }
        let Some(uia) = self.platform.uia_backend() else {
            return Ok(None);
        };

        let win =
            EditableControlValidator::verify_foreground_window(self.platform.as_ref(), expected)?;
        let app_label = expected_app_id
            .map(str::to_string)
            .unwrap_or_else(|| win.process_name.clone());

        if let Some(ide_kind) = IdeTargetResolver::classify_window(&win) {
            let options = match ide_kind {
                IdeKind::Antigravity | IdeKind::VsCode => {
                    crate::automation::platform::UiaSearchOptions::for_ide()
                }
                _ => crate::automation::platform::UiaSearchOptions::default(),
            };
            let controls = uia.discover_editable_controls(win.hwnd, &options, Some(token))?;
            return match IdeTargetResolver::resolve_prompt_control_with_intent(
                ide_kind,
                &controls,
                requested_ide_role,
                label_hint,
            ) {
                IdePromptResolution::Selected(ctrl) => {
                    EditableControlValidator::validate_control(&ctrl, false)?;
                    if !ctrl.has_keyboard_focus {
                        uia.focus_control(&ctrl, &options, Some(token))?;
                    }
                    Ok(Some(EditableControlValidator::control_label(&ctrl)))
                }
                IdePromptResolution::Ambiguous { prompt, .. } => {
                    Err(AutomationError::AmbiguousTarget {
                        app: app_label,
                        detail: prompt,
                    }
                    .into())
                }
                IdePromptResolution::NotFound(reason) => Err(AutomationError::NoEditableControl {
                    app: format!("{app_label}: {reason}"),
                }
                .into()),
            };
        }

        let options = crate::automation::platform::UiaSearchOptions::default();
        let clean_hint = label_hint
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let selector = EditableTargetSelector {
            app_id: app_label.clone(),
            prefer_focused: clean_hint.is_none(),
            label_hint: clean_hint,
            allow_password_fields: false,
        };
        let (_win, resolution, _all) = EditableControlValidator::discover_and_resolve(
            self.platform.as_ref(),
            expected,
            &selector,
            &options,
            Some(token),
        )?;
        match resolution {
            EditableResolution::Selected(ctrl) => {
                EditableControlValidator::validate_control(&ctrl, false)?;
                if !ctrl.has_keyboard_focus {
                    uia.focus_control(&ctrl, &options, Some(token))?;
                }
                Ok(Some(EditableControlValidator::control_label(&ctrl)))
            }
            EditableResolution::Ambiguous { prompt, .. } => Err(AutomationError::AmbiguousTarget {
                app: app_label,
                detail: prompt,
            }
            .into()),
            EditableResolution::NoneFound { reason } => Err(AutomationError::NoEditableControl {
                app: format!("{app_label}: {reason}"),
            }
            .into()),
        }
    }
}

fn resolve_folder_path(
    target: &str,
    registry: &ApplicationRegistry,
    safety: &SafetyConfig,
) -> Result<PathBuf, ExecutionError> {
    if let Some(folder) = registry.resolve_folder(target) {
        return Ok(folder.path.clone());
    }
    if safety.allow_unregistered_folder_paths {
        let candidate = PathBuf::from(target.trim_matches('"'));
        if candidate.is_dir() {
            return Ok(candidate);
        }
    }
    Err(AutomationError::PathNotFound(target.to_string()).into())
}

fn cancel_record(mut record: ActionRecord, reason: &str) -> ActionOutcome {
    record.verification = VerificationStatus::Skipped {
        reason: reason.to_string(),
    };
    record.transition(ExecutionLifecycle::Cancelled {
        reason: reason.to_string(),
    });
    record.timestamps.completed_at = Some(Instant::now());
    let latencies = record.timestamps.breakdown();
    ActionOutcome {
        record,
        message: format!("Cancelled: {reason}"),
        latencies,
    }
}
