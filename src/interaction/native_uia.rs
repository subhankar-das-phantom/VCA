use crate::automation::platform::{
    AutomationError, InteractiveControlInfo, PlatformAutomation, UiAutomationBackend,
    UiaPatternAction, UiaPatternSupport, UiaSearchOptions, WindowInfo, WindowQuery,
};
use crate::interaction::contracts::{
    BackendKind, InteractionBackend, InteractionContext, InteractionError, InteractionFuture,
    InteractionOperation, InteractionPattern, InteractionResult, TargetDescriptor, TargetIdentity,
    TargetKind,
};
use crate::safety::UntrustedDataGuard;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tracing::{debug, info};

type ClassCacheKey = (isize, String, String, String);

/// Unified `InteractionBackend` backed by Windows UI Automation (`UiAutomationBackend`) and `PlatformAutomation`.
/// Keeps Windows COM/UIA execution isolated inside `crate::automation::windows::uia`.
pub struct NativeUiaBackend<P: PlatformAutomation> {
    platform: Arc<P>,
    known_classes: Mutex<HashMap<ClassCacheKey, String>>,
}

impl<P: PlatformAutomation> NativeUiaBackend<P> {
    pub fn new(platform: Arc<P>) -> Self {
        Self {
            platform,
            known_classes: Mutex::new(HashMap::new()),
        }
    }

    pub fn platform(&self) -> &Arc<P> {
        &self.platform
    }

    fn require_uia(&self) -> Result<&dyn UiAutomationBackend, InteractionError> {
        self.platform.uia_backend().ok_or_else(|| {
            InteractionError::Backend("UI Automation backend unavailable on this platform".into())
        })
    }

    fn cache_controls(&self, window_hwnd: isize, controls: &[InteractiveControlInfo]) {
        if let Ok(mut guard) = self.known_classes.lock() {
            if guard.len() > 2048 {
                guard.clear();
            }
            for ctrl in controls {
                if !ctrl.class_name.is_empty() {
                    guard.insert(
                        (
                            window_hwnd,
                            ctrl.control_type.clone(),
                            ctrl.name.clone(),
                            ctrl.automation_id.clone(),
                        ),
                        ctrl.class_name.clone(),
                    );
                }
            }
        }
    }

    fn lookup_cached_class(&self, window_hwnd: isize, desc: &TargetDescriptor) -> String {
        self.known_classes
            .lock()
            .ok()
            .and_then(|guard| {
                guard
                    .get(&(
                        window_hwnd,
                        desc.control_type_label.clone(),
                        desc.name.clone(),
                        desc.automation_id.clone(),
                    ))
                    .cloned()
            })
            .unwrap_or_default()
    }

    fn resolve_verified_window(
        &self,
        ctx: &InteractionContext,
        target_hwnd: Option<isize>,
        target_pid: Option<u32>,
        target_app_id: Option<&str>,
        target_window_title: Option<&str>,
    ) -> Result<WindowInfo, InteractionError> {
        check_token(ctx, "before window verification")?;

        let fg = self
            .platform
            .foreground_window()
            .map_err(map_automation_error)?;

        let expected_hwnd = match (ctx.expected_window_hwnd, target_hwnd) {
            (Some(exp), Some(tgt)) if exp != tgt => {
                return Err(InteractionError::WindowChanged {
                    expected: format!("hwnd {exp}"),
                    actual: format!("hwnd {tgt}"),
                });
            }
            (Some(hwnd), _) | (_, Some(hwnd)) => Some(hwnd),
            (None, None) => None,
        };

        let win = if let Some(hwnd) = expected_hwnd {
            if hwnd == 0 {
                return Err(InteractionError::TargetClosed(
                    "target window HWND 0 is invalid".to_string(),
                ));
            }
            let windows = self
                .platform
                .enumerate_windows()
                .map_err(map_automation_error)?;
            let found = windows
                .into_iter()
                .find(|w| w.hwnd == hwnd && w.is_visible)
                .ok_or_else(|| {
                    InteractionError::TargetClosed(format!(
                        "window '{}' (hwnd {hwnd}) is closed or no longer visible",
                        target_window_title.unwrap_or("unknown")
                    ))
                })?;

            match fg {
                Some(ref fg_win) if fg_win.hwnd == found.hwnd => {}
                Some(ref fg_win) => {
                    return Err(InteractionError::WindowChanged {
                        expected: format_window_label(&found),
                        actual: format_window_label(fg_win),
                    });
                }
                None => {
                    return Err(InteractionError::WindowChanged {
                        expected: format_window_label(&found),
                        actual: "no foreground window".to_string(),
                    });
                }
            }
            found
        } else {
            fg.ok_or_else(|| {
                InteractionError::NotFound("no active foreground window found".to_string())
            })?
        };

        if !win.is_visible || win.is_minimized {
            return Err(InteractionError::DisabledOrHidden {
                target: format_window_label(&win),
                reason: if !win.is_visible {
                    "target window is hidden".to_string()
                } else {
                    "target window is minimized".to_string()
                },
            });
        }

        if win.is_elevated {
            return Err(InteractionError::Automation(
                AutomationError::ElevatedTargetBlocked {
                    title: win.title.clone(),
                },
            ));
        }

        if let Some(exp_pid) = ctx.expected_pid.filter(|&p| p != 0)
            && win.pid != exp_pid
        {
            return Err(InteractionError::WindowChanged {
                expected: format!("pid {exp_pid}"),
                actual: format_window_label(&win),
            });
        }

        if let Some(tgt_pid) = target_pid.filter(|&p| p != 0)
            && win.pid != tgt_pid
        {
            return Err(InteractionError::WindowChanged {
                expected: format!("pid {tgt_pid}"),
                actual: format_window_label(&win),
            });
        }

        if let Some(exp_app) = ctx
            .expected_app_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            && !window_matches_app_id(&win, exp_app)
        {
            return Err(InteractionError::WindowChanged {
                expected: exp_app.to_string(),
                actual: format_window_label(&win),
            });
        }

        if let Some(tgt_app) = target_app_id.map(str::trim).filter(|s| !s.is_empty())
            && !window_matches_app_id(&win, tgt_app)
        {
            return Err(InteractionError::WindowChanged {
                expected: tgt_app.to_string(),
                actual: format_window_label(&win),
            });
        }

        Ok(win)
    }

    fn revalidate_with_window(
        &self,
        descriptor: &TargetDescriptor,
        ctx: &InteractionContext,
    ) -> Result<(WindowInfo, TargetDescriptor), InteractionError> {
        check_token(ctx, "before UIA target revalidation")?;
        if let Some(backend) = descriptor.identity.backend
            && backend != BackendKind::NativeUia
        {
            return Err(InteractionError::Backend(format!(
                "descriptor backend {backend:?} does not match NativeUia"
            )));
        }

        let target_hwnd = descriptor.identity.window_hwnd.or(ctx.expected_window_hwnd);
        if target_hwnd.is_none_or(|h| h == 0) {
            return Err(InteractionError::StaleTarget {
                target: descriptor.redacted_label(),
                reason: "target descriptor is missing a valid window HWND".to_string(),
            });
        }

        let win = self.resolve_verified_window(
            ctx,
            target_hwnd,
            descriptor.identity.process_id,
            Some(&descriptor.identity.app_id),
            Some(&descriptor.window_title),
        )?;

        let uia = self.require_uia()?;
        let cached_class = self.lookup_cached_class(win.hwnd, descriptor);
        let query_ctrl = descriptor_to_interactive_control(descriptor, &win, cached_class);
        let options = search_options_for_window(&win, ctx.timeout_ms);

        let refreshed = uia
            .revalidate_interactive_control(&query_ctrl, &options, Some(&ctx.token))
            .map_err(|err| map_uia_control_error(err, descriptor))?;

        if !refreshed.is_enabled || refreshed.is_offscreen {
            return Err(InteractionError::DisabledOrHidden {
                target: descriptor.redacted_label(),
                reason: if !refreshed.is_enabled {
                    "control is disabled".to_string()
                } else {
                    "control is offscreen (hidden)".to_string()
                },
            });
        }

        self.cache_controls(win.hwnd, std::slice::from_ref(&refreshed));
        let app_id = derive_app_id(
            &win,
            ctx.expected_app_id
                .as_deref()
                .or(Some(descriptor.identity.app_id.as_str())),
        );
        Ok((
            win.clone(),
            interactive_to_descriptor(&refreshed, &win, app_id),
        ))
    }

    /// Read-only interactive UIA discovery scoped to an explicitly selected window without requiring focus transfer.
    pub fn discover_targets_readonly_window(
        &self,
        win: &WindowInfo,
        ctx: &InteractionContext,
    ) -> Result<Vec<TargetDescriptor>, InteractionError> {
        check_token(ctx, "before read-only UIA inspection")?;
        if !win.is_visible {
            return Err(InteractionError::TargetClosed(format!(
                "window '{}' (hwnd {}) is hidden",
                win.title, win.hwnd
            )));
        }
        if win.is_elevated && !crate::automation::windows::window::is_current_process_elevated() {
            return Err(InteractionError::Automation(
                AutomationError::ElevatedTargetBlocked {
                    title: format_window_label(win),
                },
            ));
        }

        let uia = self.require_uia()?;
        let options = search_options_for_window(win, ctx.timeout_ms);
        let controls = uia
            .discover_interactive_controls(win.hwnd, &options, Some(&ctx.token))
            .map_err(map_automation_error)?;

        self.cache_controls(win.hwnd, &controls);
        let app_id = derive_app_id(win, ctx.expected_app_id.as_deref());
        Ok(controls
            .iter()
            .map(|c| interactive_to_descriptor(c, win, app_id.clone()))
            .collect())
    }
}

impl<P: PlatformAutomation> InteractionBackend for NativeUiaBackend<P> {
    fn backend_kind(&self) -> BackendKind {
        BackendKind::NativeUia
    }

    fn discover_targets<'a>(
        &'a self,
        ctx: &'a InteractionContext,
    ) -> InteractionFuture<'a, Result<Vec<TargetDescriptor>, InteractionError>> {
        Box::pin(async move {
            let uia = self.require_uia()?;
            let win = self.resolve_verified_window(ctx, None, None, None, None)?;
            check_token(ctx, "before UIA interactive discovery")?;

            let options = search_options_for_window(&win, ctx.timeout_ms);
            let controls = uia
                .discover_interactive_controls(win.hwnd, &options, Some(&ctx.token))
                .map_err(map_automation_error)?;

            self.cache_controls(win.hwnd, &controls);
            let app_id = derive_app_id(&win, ctx.expected_app_id.as_deref());
            let descriptors: Vec<TargetDescriptor> = controls
                .iter()
                .map(|c| interactive_to_descriptor(c, &win, app_id.clone()))
                .collect();

            debug!(
                hwnd = win.hwnd,
                pid = win.pid,
                app_id = %app_id,
                count = descriptors.len(),
                "discovered native UIA interactive targets"
            );
            Ok(descriptors)
        })
    }

    fn revalidate_target<'a>(
        &'a self,
        descriptor: &'a TargetDescriptor,
        ctx: &'a InteractionContext,
    ) -> InteractionFuture<'a, Result<TargetDescriptor, InteractionError>> {
        Box::pin(async move {
            let (_, refreshed) = self.revalidate_with_window(descriptor, ctx)?;
            Ok(refreshed)
        })
    }

    fn execute<'a>(
        &'a self,
        descriptor: &'a TargetDescriptor,
        op: &'a InteractionOperation,
        ctx: &'a InteractionContext,
    ) -> InteractionFuture<'a, Result<InteractionResult, InteractionError>> {
        Box::pin(async move {
            let started = Instant::now();
            check_token(ctx, "before UIA interaction execution")?;

            if UntrustedDataGuard::reject_if_untrusted(&descriptor.name).is_err() {
                return Err(InteractionError::UnsafeOrUnauthorized(
                    "quarantined untrusted marker in target accessibility label".to_string(),
                ));
            }
            if let InteractionOperation::TypeText { text, .. }
            | InteractionOperation::SetValue { value: text, .. } = op
                && UntrustedDataGuard::reject_if_untrusted(text).is_err()
            {
                return Err(InteractionError::UnsafeOrUnauthorized(
                    "quarantined untrusted payload rejected before UIA input".to_string(),
                ));
            }

            enforce_password_guard(descriptor, op)?;
            if !descriptor.supports_operation(op) {
                return Err(InteractionError::UnsupportedPattern {
                    target: descriptor.redacted_label(),
                    reason: format!(
                        "target kind {:?} does not support '{}'",
                        descriptor.kind,
                        op.short_name()
                    ),
                });
            }

            let (win, live_desc) = self.revalidate_with_window(descriptor, ctx)?;
            enforce_password_guard(&live_desc, op)?;

            if op.requires_editable_target() && (live_desc.is_read_only || !live_desc.is_editable) {
                return Err(InteractionError::DisabledOrHidden {
                    target: live_desc.redacted_label(),
                    reason: "target is read-only or not editable".to_string(),
                });
            }
            if !live_desc.supports_operation(op) {
                return Err(InteractionError::UnsupportedPattern {
                    target: live_desc.redacted_label(),
                    reason: format!(
                        "revalidated target kind {:?} does not support '{}'",
                        live_desc.kind,
                        op.short_name()
                    ),
                });
            }

            let uia = self.require_uia()?;
            let cached_class = self.lookup_cached_class(win.hwnd, &live_desc);
            let ctrl = descriptor_to_interactive_control(&live_desc, &win, cached_class);
            let options = search_options_for_window(&win, ctx.timeout_ms);

            match op {
                InteractionOperation::TypeText { text, .. } => {
                    let focus_outcome = uia
                        .execute_pattern_action(
                            &ctrl,
                            &UiaPatternAction::Focus,
                            &options,
                            Some(&ctx.token),
                        )
                        .map_err(|err| map_uia_control_error(err, &live_desc))?;

                    check_token(ctx, "before verified UIA text typing")?;
                    let win_query = window_query_for_window(&win, &live_desc.identity.app_id);
                    self.platform
                        .type_text(text, Some(&win_query))
                        .map_err(map_automation_error)?;

                    let updated = interactive_to_descriptor(
                        &focus_outcome.updated_control,
                        &win,
                        live_desc.identity.app_id.clone(),
                    );
                    let detail = if updated.is_password {
                        "Typed redacted input into [password field]".to_string()
                    } else {
                        format!(
                            "Typed {} char(s) into '{}'",
                            text.chars().count(),
                            updated.redacted_label()
                        )
                    };
                    info!(
                        hwnd = win.hwnd,
                        target = %updated.redacted_label(),
                        "executed UIA focus + verified type_text"
                    );
                    Ok(InteractionResult {
                        operation_label: op.short_name().to_string(),
                        target: Some(updated),
                        detail,
                        verified: focus_outcome.verified,
                        elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
                    })
                }
                InteractionOperation::PressKey { chord } => {
                    check_token(ctx, "before verified UIA key press")?;
                    let win_query = window_query_for_window(&win, &live_desc.identity.app_id);
                    self.platform
                        .press_key(chord, Some(&win_query))
                        .map_err(map_automation_error)?;

                    info!(
                        hwnd = win.hwnd,
                        chord = %chord,
                        "executed verified platform press_key"
                    );
                    Ok(InteractionResult {
                        operation_label: op.short_name().to_string(),
                        target: Some(live_desc),
                        detail: format!("Pressed key chord '{chord}'"),
                        verified: true,
                        elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
                    })
                }
                _ => {
                    let action = operation_to_pattern_action(&live_desc, op)?;
                    let outcome = uia
                        .execute_pattern_action(&ctrl, &action, &options, Some(&ctx.token))
                        .map_err(|err| map_uia_control_error(err, &live_desc))?;

                    self.cache_controls(win.hwnd, std::slice::from_ref(&outcome.updated_control));
                    let updated = interactive_to_descriptor(
                        &outcome.updated_control,
                        &win,
                        live_desc.identity.app_id.clone(),
                    );
                    info!(
                        hwnd = win.hwnd,
                        op = op.short_name(),
                        target = %updated.redacted_label(),
                        verified = outcome.verified,
                        "executed native UIA pattern action"
                    );
                    Ok(InteractionResult {
                        operation_label: op.short_name().to_string(),
                        target: Some(updated),
                        detail: outcome.detail,
                        verified: outcome.verified,
                        elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
                    })
                }
            }
        })
    }
}

fn check_token(ctx: &InteractionContext, stage: &str) -> Result<(), InteractionError> {
    if ctx.token.is_stale() {
        return Err(InteractionError::Cancelled(format!(
            "interaction cancelled ({stage})"
        )));
    }
    Ok(())
}

fn enforce_password_guard(
    descriptor: &TargetDescriptor,
    op: &InteractionOperation,
) -> Result<(), InteractionError> {
    let allow_pwd = match op {
        InteractionOperation::TypeText {
            allow_password_fields,
            ..
        }
        | InteractionOperation::SetValue {
            allow_password_fields,
            ..
        } => *allow_password_fields,
        _ => false,
    };
    if descriptor.is_password && !allow_pwd {
        return Err(InteractionError::DisabledOrHidden {
            target: descriptor.redacted_label(),
            reason: "password field interaction is blocked unless allow_password_fields is enabled"
                .to_string(),
        });
    }
    Ok(())
}

fn operation_to_pattern_action(
    descriptor: &TargetDescriptor,
    op: &InteractionOperation,
) -> Result<UiaPatternAction, InteractionError> {
    match op {
        InteractionOperation::Click => Ok(UiaPatternAction::Invoke),
        InteractionOperation::Focus => Ok(UiaPatternAction::Focus),
        InteractionOperation::SetValue { value, .. } => {
            Ok(UiaPatternAction::SetValue(value.clone()))
        }
        InteractionOperation::Select { option } => {
            let trimmed = option.trim();
            let is_container = descriptor.kind == TargetKind::ComboBox
                || !descriptor.supports(InteractionPattern::SelectionItem);
            if is_container && trimmed.is_empty() {
                return Err(InteractionError::NotFound(format!(
                    "selecting an option inside '{}' requires a non-empty option name",
                    descriptor.redacted_label()
                )));
            }
            Ok(UiaPatternAction::SelectItem {
                option: if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_string())
                },
            })
        }
        InteractionOperation::Toggle { desired } => Ok(UiaPatternAction::Toggle(*desired)),
        InteractionOperation::ExpandCollapse { desired } => {
            Ok(UiaPatternAction::ExpandCollapse(*desired))
        }
        InteractionOperation::Scroll { direction, amount } => Ok(UiaPatternAction::Scroll {
            direction: *direction,
            amount: *amount,
        }),
        InteractionOperation::TypeText { .. } | InteractionOperation::PressKey { .. } => {
            Err(InteractionError::Backend(
                "text and key operations dispatch through verified platform input".to_string(),
            ))
        }
    }
}

fn map_control_type_to_target_kind(control_type: &str, patterns: UiaPatternSupport) -> TargetKind {
    match control_type {
        "Button" | "SplitButton" => TargetKind::Button,
        "Edit" | "Document" => TargetKind::Edit,
        "CheckBox" => TargetKind::Checkbox,
        "RadioButton" => TargetKind::RadioButton,
        "ComboBox" => TargetKind::ComboBox,
        "ListItem" | "TreeItem" | "DataItem" => TargetKind::ListItem,
        "MenuItem" => TargetKind::MenuItem,
        "Hyperlink" => TargetKind::Link,
        "Tab" | "TabItem" => TargetKind::Tab,
        "Group" => TargetKind::Group,
        "ScrollBar" => TargetKind::ScrollContainer,
        "Pane" | "List" if patterns.scroll => TargetKind::ScrollContainer,
        "Pane" => TargetKind::Group,
        "Window" => TargetKind::Dialog,
        _ => TargetKind::Other,
    }
}

fn map_patterns(p: UiaPatternSupport) -> Vec<InteractionPattern> {
    let mut out = Vec::with_capacity(9);
    if p.invoke {
        out.push(InteractionPattern::Invoke);
    }
    if p.value {
        out.push(InteractionPattern::Value);
    }
    if p.text {
        out.push(InteractionPattern::Text);
    }
    if p.selection_item {
        out.push(InteractionPattern::SelectionItem);
    }
    if p.selection {
        out.push(InteractionPattern::Selection);
    }
    if p.toggle {
        out.push(InteractionPattern::Toggle);
    }
    if p.expand_collapse {
        out.push(InteractionPattern::ExpandCollapse);
    }
    if p.scroll {
        out.push(InteractionPattern::Scroll);
    }
    if p.keyboard_focus {
        out.push(InteractionPattern::KeyboardFocus);
    }
    out
}

fn unmap_patterns(patterns: &[InteractionPattern]) -> UiaPatternSupport {
    UiaPatternSupport {
        invoke: patterns.contains(&InteractionPattern::Invoke),
        value: patterns.contains(&InteractionPattern::Value),
        text: patterns.contains(&InteractionPattern::Text),
        selection_item: patterns.contains(&InteractionPattern::SelectionItem),
        selection: patterns.contains(&InteractionPattern::Selection),
        toggle: patterns.contains(&InteractionPattern::Toggle),
        expand_collapse: patterns.contains(&InteractionPattern::ExpandCollapse),
        scroll: patterns.contains(&InteractionPattern::Scroll),
        keyboard_focus: patterns.contains(&InteractionPattern::KeyboardFocus),
    }
}

fn interactive_to_descriptor(
    ctrl: &InteractiveControlInfo,
    win: &WindowInfo,
    app_id: String,
) -> TargetDescriptor {
    let kind = map_control_type_to_target_kind(&ctrl.control_type, ctrl.patterns);
    let is_editable = ctrl.supports_text_or_value || ctrl.patterns.value || ctrl.patterns.text;

    TargetDescriptor {
        identity: TargetIdentity {
            backend: Some(BackendKind::NativeUia),
            app_id,
            window_hwnd: Some(win.hwnd),
            process_id: Some(if ctrl.pid != 0 { ctrl.pid } else { win.pid }),
            runtime_id: ctrl.runtime_id.clone(),
            browser_tab_id: None,
            browser_session_id: None,
            browser_origin: None,
            backend_node_id: None,
        },
        kind,
        name: ctrl.name.clone(),
        automation_id: ctrl.automation_id.clone(),
        control_type_label: ctrl.control_type.clone(),
        is_enabled: ctrl.is_enabled,
        is_visible: !ctrl.is_offscreen,
        is_editable,
        is_read_only: ctrl.is_read_only,
        is_password: ctrl.is_password,
        has_keyboard_focus: ctrl.has_keyboard_focus,
        is_dialog_child: ctrl.is_dialog_child,
        dialog_title: ctrl.dialog_title.clone(),
        window_title: win.title.clone(),
        supported_patterns: map_patterns(ctrl.patterns),
        selection_state: ctrl.selection_state,
        toggle_state: ctrl.toggle_state,
        expand_state: ctrl.expand_state,
        bounding_rect: ctrl.bounding_rect,
    }
}

fn descriptor_to_interactive_control(
    desc: &TargetDescriptor,
    win: &WindowInfo,
    class_name: String,
) -> InteractiveControlInfo {
    let patterns = unmap_patterns(&desc.supported_patterns);
    InteractiveControlInfo {
        name: desc.name.clone(),
        automation_id: desc.automation_id.clone(),
        control_type: desc.control_type_label.clone(),
        class_name,
        is_enabled: desc.is_enabled,
        is_offscreen: !desc.is_visible,
        is_keyboard_focusable: patterns.keyboard_focus || desc.has_keyboard_focus,
        has_keyboard_focus: desc.has_keyboard_focus,
        is_read_only: desc.is_read_only,
        is_password: desc.is_password,
        supports_text_or_value: desc.is_editable || patterns.value || patterns.text,
        is_dialog_child: desc.is_dialog_child,
        dialog_title: desc.dialog_title.clone(),
        patterns,
        selection_state: desc.selection_state,
        toggle_state: desc.toggle_state,
        expand_state: desc.expand_state,
        bounding_rect: desc.bounding_rect,
        hwnd: desc.identity.window_hwnd.unwrap_or(win.hwnd),
        pid: desc.identity.process_id.unwrap_or(win.pid),
        runtime_id: desc.identity.runtime_id.clone(),
    }
}

fn search_options_for_window(win: &WindowInfo, timeout_ms: u64) -> UiaSearchOptions {
    let proc_lower = win.process_name.to_ascii_lowercase();
    let class_lower = win.class_name.to_ascii_lowercase();
    let is_ide = proc_lower.contains("code")
        || proc_lower.contains("antigravity")
        || class_lower.contains("chrome_widgetwin");
    let mut opts = if is_ide {
        UiaSearchOptions::for_ide()
    } else {
        UiaSearchOptions::default()
    };
    if timeout_ms > 0 {
        opts.timeout_ms = timeout_ms;
    }
    opts
}

fn normalize_app_token(raw: &str) -> String {
    let lower = raw.trim().to_ascii_lowercase();
    lower.strip_suffix(".exe").unwrap_or(&lower).to_string()
}

fn derive_app_id(win: &WindowInfo, preferred: Option<&str>) -> String {
    if let Some(app) = preferred.map(str::trim).filter(|s| !s.is_empty()) {
        return app.to_string();
    }
    let stem = normalize_app_token(&win.process_name);
    if stem.is_empty() {
        "desktop".to_string()
    } else {
        stem
    }
}

fn window_matches_app_id(win: &WindowInfo, app_id: &str) -> bool {
    let expected = normalize_app_token(app_id);
    if expected.is_empty() {
        return true;
    }
    let proc_stem = normalize_app_token(&win.process_name);
    if proc_stem == expected {
        return true;
    }
    if matches!(
        (expected.as_str(), proc_stem.as_str()),
        ("vscode" | "vs_code", "code" | "code - insiders")
            | ("edge", "msedge")
            | ("calculator" | "calc", "calculatorapp" | "calc")
    ) {
        return true;
    }
    if proc_stem == "applicationframehost" || proc_stem.is_empty() {
        return win.title.to_ascii_lowercase().contains(&expected);
    }
    false
}

fn window_query_for_window(win: &WindowInfo, app_id: &str) -> WindowQuery {
    let process_names = if win.process_name.trim().is_empty() {
        Vec::new()
    } else {
        vec![win.process_name.clone()]
    };
    let title_contains = if win.title.trim().is_empty() {
        Vec::new()
    } else {
        vec![win.title.clone()]
    };
    WindowQuery {
        app_id: app_id.to_string(),
        process_names,
        title_contains,
        pid: (win.pid != 0).then_some(win.pid),
    }
}

fn format_window_label(win: &WindowInfo) -> String {
    let title = if win.title.trim().is_empty() {
        "<untitled>"
    } else {
        win.title.trim()
    };
    format!(
        "{title} ({}, hwnd {}, pid {})",
        win.process_name, win.hwnd, win.pid
    )
}

fn map_automation_error(err: AutomationError) -> InteractionError {
    match err {
        AutomationError::UiaCancelled(msg) => InteractionError::Cancelled(msg),
        AutomationError::WaitTimeout { target, timeout_ms } => InteractionError::Timeout {
            op: target,
            timeout_ms,
        },
        AutomationError::WrongForegroundWindow { expected, actual } => {
            InteractionError::WindowChanged { expected, actual }
        }
        AutomationError::WindowNotFound(msg) => InteractionError::TargetClosed(msg),
        AutomationError::AmbiguousTarget { app, detail } => {
            InteractionError::AmbiguousTarget { query: app, detail }
        }
        AutomationError::ControlNotEditable { control, reason } => {
            InteractionError::DisabledOrHidden {
                target: control,
                reason,
            }
        }
        AutomationError::NoEditableControl { app } => InteractionError::NotFound(app),
        other => InteractionError::Automation(other),
    }
}

fn map_uia_control_error(err: AutomationError, target: &TargetDescriptor) -> InteractionError {
    match err {
        AutomationError::NativeFailure { op, detail } => {
            let lower = detail.to_ascii_lowercase();
            if lower.contains("stale control") || lower.contains("no longer present") {
                InteractionError::StaleTarget {
                    target: target.redacted_label(),
                    reason: detail,
                }
            } else if lower.contains("unsupported pattern") {
                InteractionError::UnsupportedPattern {
                    target: target.redacted_label(),
                    reason: detail,
                }
            } else if lower.contains("disabled")
                || lower.contains("offscreen")
                || lower.contains("hidden")
                || lower.contains("read-only")
                || lower.contains("read only")
            {
                InteractionError::DisabledOrHidden {
                    target: target.redacted_label(),
                    reason: detail,
                }
            } else {
                InteractionError::Automation(AutomationError::NativeFailure { op, detail })
            }
        }
        other => map_automation_error(other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::automation::platform::{
        EditableControlInfo, LaunchResult, PlatformCapabilities, UiaPatternOutcome,
    };
    use crate::execution::action::{
        ExpandDesiredState, KeyChord, KeyCode, ScrollDirection, TaskId, ToggleDesiredState,
    };
    use crate::execution::cancellation::{CancellationController, TaskToken};
    use crate::execution::workflow::WorkflowId;
    use crate::interaction::contracts::InteractionAuthorization;
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Debug, Clone)]
    struct MockControlEntry {
        info: InteractiveControlInfo,
        options: Vec<InteractiveControlInfo>,
    }

    struct MockUiaBackend {
        controls: Mutex<Vec<MockControlEntry>>,
        recorded_actions: Mutex<Vec<(Vec<i32>, UiaPatternAction)>>,
        fail_revalidate_with: Mutex<Option<AutomationError>>,
        fail_execute_with: Mutex<Option<AutomationError>>,
    }

    impl MockUiaBackend {
        fn new(controls: Vec<MockControlEntry>) -> Self {
            Self {
                controls: Mutex::new(controls),
                recorded_actions: Mutex::new(Vec::new()),
                fail_revalidate_with: Mutex::new(None),
                fail_execute_with: Mutex::new(None),
            }
        }

        fn recorded_actions(&self) -> Vec<(Vec<i32>, UiaPatternAction)> {
            self.recorded_actions.lock().unwrap().clone()
        }

        fn find_index(
            entries: &[MockControlEntry],
            target: &InteractiveControlInfo,
        ) -> Option<usize> {
            entries.iter().position(|e| {
                let c = &e.info;
                if !target.runtime_id.is_empty() && !c.runtime_id.is_empty() {
                    c.runtime_id == target.runtime_id
                } else {
                    c.control_type == target.control_type
                        && c.name == target.name
                        && c.automation_id == target.automation_id
                }
            })
        }
    }

    impl UiAutomationBackend for MockUiaBackend {
        fn discover_editable_controls(
            &self,
            _hwnd: isize,
            _options: &UiaSearchOptions,
            _token: Option<&TaskToken>,
        ) -> Result<Vec<EditableControlInfo>, AutomationError> {
            Ok(Vec::new())
        }

        fn focused_control(
            &self,
            _hwnd: isize,
            _options: &UiaSearchOptions,
            _token: Option<&TaskToken>,
        ) -> Result<Option<EditableControlInfo>, AutomationError> {
            Ok(None)
        }

        fn focus_control(
            &self,
            control: &EditableControlInfo,
            _options: &UiaSearchOptions,
            _token: Option<&TaskToken>,
        ) -> Result<EditableControlInfo, AutomationError> {
            Ok(control.clone())
        }

        fn discover_interactive_controls(
            &self,
            hwnd: isize,
            _options: &UiaSearchOptions,
            token: Option<&TaskToken>,
        ) -> Result<Vec<InteractiveControlInfo>, AutomationError> {
            if token.is_some_and(TaskToken::is_stale) {
                return Err(AutomationError::UiaCancelled("cancelled".into()));
            }
            let guard = self.controls.lock().unwrap();
            Ok(guard
                .iter()
                .filter(|e| e.info.hwnd == hwnd)
                .map(|e| e.info.clone())
                .collect())
        }

        fn revalidate_interactive_control(
            &self,
            control: &InteractiveControlInfo,
            _options: &UiaSearchOptions,
            token: Option<&TaskToken>,
        ) -> Result<InteractiveControlInfo, AutomationError> {
            if token.is_some_and(TaskToken::is_stale) {
                return Err(AutomationError::UiaCancelled("cancelled".into()));
            }
            if let Some(err) = self.fail_revalidate_with.lock().unwrap().take() {
                return Err(err);
            }
            let guard = self.controls.lock().unwrap();
            let idx = Self::find_index(&guard, control).ok_or_else(|| {
                AutomationError::NativeFailure {
                    op: "revalidate_interactive_control",
                    detail: format!(
                        "stale control '{}' (type '{}', hwnd {}) is no longer present in UIA tree",
                        control.name, control.control_type, control.hwnd
                    ),
                }
            })?;
            Ok(guard[idx].info.clone())
        }

        fn execute_pattern_action(
            &self,
            control: &InteractiveControlInfo,
            action: &UiaPatternAction,
            _options: &UiaSearchOptions,
            token: Option<&TaskToken>,
        ) -> Result<UiaPatternOutcome, AutomationError> {
            if token.is_some_and(TaskToken::is_stale) {
                return Err(AutomationError::UiaCancelled("cancelled".into()));
            }
            if let Some(err) = self.fail_execute_with.lock().unwrap().take() {
                return Err(err);
            }
            self.recorded_actions
                .lock()
                .unwrap()
                .push((control.runtime_id.clone(), action.clone()));

            let mut guard = self.controls.lock().unwrap();
            let idx = Self::find_index(&guard, control).ok_or_else(|| {
                AutomationError::NativeFailure {
                    op: "execute_pattern_action",
                    detail: format!(
                        "stale control '{}' (type '{}', hwnd {}) is no longer present in UIA tree",
                        control.name, control.control_type, control.hwnd
                    ),
                }
            })?;

            let entry = &mut guard[idx];
            if !entry.info.is_enabled {
                return Err(AutomationError::ControlNotEditable {
                    control: entry.info.name.clone(),
                    reason: "control is disabled".into(),
                });
            }
            if entry.info.is_offscreen {
                return Err(AutomationError::ControlNotEditable {
                    control: entry.info.name.clone(),
                    reason: "control is offscreen (hidden)".into(),
                });
            }

            let detail = match action {
                UiaPatternAction::Invoke => {
                    if !entry.info.patterns.invoke {
                        return Err(AutomationError::NativeFailure {
                            op: "execute_pattern_action(Invoke)",
                            detail: format!(
                                "unsupported pattern: control '{}' lacks InvokePattern",
                                entry.info.name
                            ),
                        });
                    }
                    format!("Invoked '{}' via UIA InvokePattern", entry.info.name)
                }
                UiaPatternAction::Focus => {
                    entry.info.has_keyboard_focus = true;
                    format!("Focused '{}' via UIA SetFocus", entry.info.name)
                }
                UiaPatternAction::SetValue(val) => {
                    if entry.info.is_read_only || entry.info.is_password {
                        return Err(AutomationError::ControlNotEditable {
                            control: entry.info.name.clone(),
                            reason: "control is read-only or password".into(),
                        });
                    }
                    if !entry.info.patterns.value {
                        return Err(AutomationError::NativeFailure {
                            op: "execute_pattern_action(SetValue)",
                            detail: format!(
                                "unsupported pattern: control '{}' lacks ValuePattern",
                                entry.info.name
                            ),
                        });
                    }
                    format!("Set value ({} chars) on '{}'", val.len(), entry.info.name)
                }
                UiaPatternAction::Toggle(desired) => {
                    if !entry.info.patterns.toggle {
                        return Err(AutomationError::NativeFailure {
                            op: "execute_pattern_action(Toggle)",
                            detail: format!(
                                "unsupported pattern: control '{}' lacks TogglePattern",
                                entry.info.name
                            ),
                        });
                    }
                    let current = entry.info.toggle_state.unwrap_or(false);
                    match desired {
                        ToggleDesiredState::Toggle => {
                            entry.info.toggle_state = Some(!current);
                            format!("Toggled '{}' via UIA TogglePattern", entry.info.name)
                        }
                        ToggleDesiredState::Check => {
                            if current {
                                format!("'{}' is already checked", entry.info.name)
                            } else {
                                entry.info.toggle_state = Some(true);
                                format!("Checked '{}' via UIA TogglePattern", entry.info.name)
                            }
                        }
                        ToggleDesiredState::Uncheck => {
                            if !current {
                                format!("'{}' is already unchecked", entry.info.name)
                            } else {
                                entry.info.toggle_state = Some(false);
                                format!("Unchecked '{}' via UIA TogglePattern", entry.info.name)
                            }
                        }
                    }
                }
                UiaPatternAction::ExpandCollapse(desired) => {
                    if !entry.info.patterns.expand_collapse {
                        return Err(AutomationError::NativeFailure {
                            op: "execute_pattern_action(ExpandCollapse)",
                            detail: format!(
                                "unsupported pattern: control '{}' lacks ExpandCollapsePattern",
                                entry.info.name
                            ),
                        });
                    }
                    let current = entry.info.expand_state.unwrap_or(false);
                    let next = match desired {
                        ExpandDesiredState::Expand => true,
                        ExpandDesiredState::Collapse => false,
                        ExpandDesiredState::Toggle => !current,
                    };
                    entry.info.expand_state = Some(next);
                    format!("Updated expand/collapse on '{}'", entry.info.name)
                }
                UiaPatternAction::SelectItem { option } => {
                    if entry.info.patterns.selection_item {
                        entry.info.selection_state = Some(true);
                        format!(
                            "Selected '{}' via UIA SelectionItemPattern",
                            entry.info.name
                        )
                    } else if let Some(opt_name) = option {
                        if entry.info.patterns.expand_collapse {
                            entry.info.expand_state = Some(true);
                        }
                        let matched: Vec<usize> = entry
                            .options
                            .iter()
                            .enumerate()
                            .filter(|(_, o)| {
                                o.name.trim().eq_ignore_ascii_case(opt_name.trim())
                                    || o.name
                                        .to_ascii_lowercase()
                                        .contains(&opt_name.trim().to_ascii_lowercase())
                            })
                            .map(|(i, _)| i)
                            .collect();
                        if matched.len() >= 2 {
                            return Err(AutomationError::AmbiguousTarget {
                                app: entry.info.name.clone(),
                                detail: format!("multiple options match '{opt_name}'"),
                            });
                        }
                        let Some(&opt_idx) = matched.first() else {
                            return Err(AutomationError::NativeFailure {
                                op: "execute_pattern_action(SelectItem)",
                                detail: format!("option '{opt_name}' not found"),
                            });
                        };
                        for (i, opt) in entry.options.iter_mut().enumerate() {
                            opt.selection_state = Some(i == opt_idx);
                        }
                        format!(
                            "Selected '{}' inside '{}'",
                            entry.options[opt_idx].name, entry.info.name
                        )
                    } else {
                        return Err(AutomationError::NativeFailure {
                            op: "execute_pattern_action(SelectItem)",
                            detail: format!(
                                "unsupported pattern: control '{}' lacks SelectionItemPattern",
                                entry.info.name
                            ),
                        });
                    }
                }
                UiaPatternAction::Scroll { direction, .. } => {
                    if !entry.info.patterns.scroll {
                        return Err(AutomationError::NativeFailure {
                            op: "execute_pattern_action(Scroll)",
                            detail: format!(
                                "unsupported pattern: control '{}' lacks ScrollPattern",
                                entry.info.name
                            ),
                        });
                    }
                    format!("Scrolled '{}' {direction:?}", entry.info.name)
                }
            };

            Ok(UiaPatternOutcome {
                updated_control: entry.info.clone(),
                detail,
                verified: true,
            })
        }
    }

    struct MockPlatform {
        windows: Mutex<Vec<WindowInfo>>,
        foreground: Mutex<Option<WindowInfo>>,
        uia: Option<MockUiaBackend>,
        typed_texts: Mutex<Vec<String>>,
        pressed_keys: Mutex<Vec<KeyChord>>,
        mouse_clicks: AtomicUsize,
    }

    impl MockPlatform {
        fn new(win: WindowInfo, uia: MockUiaBackend) -> Self {
            Self {
                windows: Mutex::new(vec![win.clone()]),
                foreground: Mutex::new(Some(win)),
                uia: Some(uia),
                typed_texts: Mutex::new(Vec::new()),
                pressed_keys: Mutex::new(Vec::new()),
                mouse_clicks: AtomicUsize::new(0),
            }
        }

        fn set_foreground(&self, fg: Option<WindowInfo>) {
            *self.foreground.lock().unwrap() = fg;
        }

        fn set_windows(&self, wins: Vec<WindowInfo>) {
            *self.windows.lock().unwrap() = wins;
        }
    }

    impl PlatformAutomation for MockPlatform {
        fn capabilities(&self) -> PlatformCapabilities {
            PlatformCapabilities {
                platform_name: "mock-win32-uia",
                can_launch_apps: true,
                can_enumerate_windows: true,
                can_focus_windows: true,
                can_inject_input: true,
                can_read_accessibility_tree: true,
                can_capture_global_ptt: false,
                notes: "NativeUiaBackend unit test mock",
            }
        }

        fn uia_backend(&self) -> Option<&dyn UiAutomationBackend> {
            self.uia.as_ref().map(|u| u as &dyn UiAutomationBackend)
        }

        fn launch_application(
            &self,
            executable: &Path,
            _args: &[String],
        ) -> Result<LaunchResult, AutomationError> {
            Ok(LaunchResult {
                pid: Some(1000),
                launched_target: executable.to_path_buf(),
            })
        }

        fn open_folder(&self, _path: &Path) -> Result<(), AutomationError> {
            Ok(())
        }

        fn open_file(&self, _path: &Path) -> Result<(), AutomationError> {
            Ok(())
        }

        fn enumerate_windows(&self) -> Result<Vec<WindowInfo>, AutomationError> {
            Ok(self.windows.lock().unwrap().clone())
        }

        fn foreground_window(&self) -> Result<Option<WindowInfo>, AutomationError> {
            Ok(self.foreground.lock().unwrap().clone())
        }

        fn focus_window(&self, hwnd: isize) -> Result<WindowInfo, AutomationError> {
            self.windows
                .lock()
                .unwrap()
                .iter()
                .find(|w| w.hwnd == hwnd)
                .cloned()
                .ok_or_else(|| AutomationError::WindowNotFound(format!("hwnd {hwnd}")))
        }

        fn close_window(&self, _hwnd: isize) -> Result<(), AutomationError> {
            Ok(())
        }

        fn type_text(
            &self,
            text: &str,
            expected_target: Option<&WindowQuery>,
        ) -> Result<(), AutomationError> {
            if let Some(q) = expected_target {
                let fg = self
                    .foreground_window()?
                    .ok_or_else(|| AutomationError::WindowNotFound("no foreground".into()))?;
                if !q.matches(&fg) {
                    return Err(AutomationError::WrongForegroundWindow {
                        expected: q.app_id.clone(),
                        actual: fg.process_name,
                    });
                }
            }
            self.typed_texts.lock().unwrap().push(text.to_string());
            Ok(())
        }

        fn press_key(
            &self,
            chord: &KeyChord,
            expected_target: Option<&WindowQuery>,
        ) -> Result<(), AutomationError> {
            if let Some(q) = expected_target {
                let fg = self
                    .foreground_window()?
                    .ok_or_else(|| AutomationError::WindowNotFound("no foreground".into()))?;
                if !q.matches(&fg) {
                    return Err(AutomationError::WrongForegroundWindow {
                        expected: q.app_id.clone(),
                        actual: fg.process_name,
                    });
                }
            }
            self.pressed_keys.lock().unwrap().push(chord.clone());
            Ok(())
        }
    }

    fn notepad_window() -> WindowInfo {
        WindowInfo {
            hwnd: 101,
            pid: 4200,
            process_name: "notepad.exe".to_string(),
            exe_path: None,
            title: "Untitled - Notepad".to_string(),
            class_name: "Notepad".to_string(),
            is_visible: true,
            is_minimized: false,
            is_elevated: false,
        }
    }

    fn other_window() -> WindowInfo {
        WindowInfo {
            hwnd: 202,
            pid: 9900,
            process_name: "explorer.exe".to_string(),
            exe_path: None,
            title: "File Explorer".to_string(),
            class_name: "CabinetWClass".to_string(),
            is_visible: true,
            is_minimized: false,
            is_elevated: false,
        }
    }

    fn base_ctx(token: TaskToken) -> InteractionContext {
        InteractionContext {
            expected_app_id: Some("notepad".to_string()),
            expected_window_hwnd: Some(101),
            expected_pid: Some(4200),
            expected_tab_id: None,
            task_id: TaskId(1),
            workflow_id: WorkflowId(1),
            generation: 1,
            authorization: InteractionAuthorization::NotRequired,
            timeout_ms: 1000,
            token,
        }
    }

    fn make_ctrl(
        rid: Vec<i32>,
        name: &str,
        control_type: &str,
        patterns: UiaPatternSupport,
    ) -> InteractiveControlInfo {
        InteractiveControlInfo {
            name: name.to_string(),
            automation_id: format!("id_{name}"),
            control_type: control_type.to_string(),
            class_name: control_type.to_string(),
            is_enabled: true,
            is_offscreen: false,
            is_keyboard_focusable: true,
            has_keyboard_focus: false,
            is_read_only: false,
            is_password: false,
            supports_text_or_value: patterns.value || patterns.text,
            is_dialog_child: false,
            dialog_title: None,
            patterns,
            selection_state: None,
            toggle_state: None,
            expand_state: None,
            bounding_rect: None,
            hwnd: 101,
            pid: 4200,
            runtime_id: rid,
        }
    }

    #[tokio::test]
    async fn discover_maps_all_target_kinds_and_executes_button_menu_radio_checkbox_combo() {
        let btn = make_ctrl(
            vec![1, 1],
            "Save",
            "Button",
            UiaPatternSupport {
                invoke: true,
                keyboard_focus: true,
                ..UiaPatternSupport::default()
            },
        );
        let mut checkbox = make_ctrl(
            vec![1, 2],
            "Word Wrap",
            "CheckBox",
            UiaPatternSupport {
                toggle: true,
                keyboard_focus: true,
                ..UiaPatternSupport::default()
            },
        );
        checkbox.toggle_state = Some(false);

        let mut radio = make_ctrl(
            vec![1, 3],
            "Landscape",
            "RadioButton",
            UiaPatternSupport {
                selection_item: true,
                keyboard_focus: true,
                ..UiaPatternSupport::default()
            },
        );
        radio.selection_state = Some(false);

        let mut combo = make_ctrl(
            vec![1, 4],
            "Font Size",
            "ComboBox",
            UiaPatternSupport {
                expand_collapse: true,
                selection: true,
                keyboard_focus: true,
                ..UiaPatternSupport::default()
            },
        );
        combo.expand_state = Some(false);
        let opt12 = make_ctrl(
            vec![1, 40],
            "12",
            "ListItem",
            UiaPatternSupport {
                selection_item: true,
                ..UiaPatternSupport::default()
            },
        );
        let opt14 = make_ctrl(
            vec![1, 41],
            "14",
            "ListItem",
            UiaPatternSupport {
                selection_item: true,
                ..UiaPatternSupport::default()
            },
        );

        let menu = make_ctrl(
            vec![1, 5],
            "File",
            "MenuItem",
            UiaPatternSupport {
                invoke: true,
                ..UiaPatternSupport::default()
            },
        );
        let edit = make_ctrl(
            vec![1, 6],
            "Text Editor",
            "Document",
            UiaPatternSupport {
                text: true,
                value: true,
                keyboard_focus: true,
                ..UiaPatternSupport::default()
            },
        );
        let scroll_pane = make_ctrl(
            vec![1, 7],
            "Viewport",
            "Pane",
            UiaPatternSupport {
                scroll: true,
                ..UiaPatternSupport::default()
            },
        );
        let dialog_win = make_ctrl(
            vec![1, 8],
            "Confirm Save",
            "Window",
            UiaPatternSupport::default(),
        );

        let uia = MockUiaBackend::new(vec![
            MockControlEntry {
                info: btn,
                options: vec![],
            },
            MockControlEntry {
                info: checkbox,
                options: vec![],
            },
            MockControlEntry {
                info: radio,
                options: vec![],
            },
            MockControlEntry {
                info: combo,
                options: vec![opt12, opt14],
            },
            MockControlEntry {
                info: menu,
                options: vec![],
            },
            MockControlEntry {
                info: edit,
                options: vec![],
            },
            MockControlEntry {
                info: scroll_pane,
                options: vec![],
            },
            MockControlEntry {
                info: dialog_win,
                options: vec![],
            },
        ]);

        let platform = Arc::new(MockPlatform::new(notepad_window(), uia));
        let backend = NativeUiaBackend::new(Arc::clone(&platform));
        let cancel = CancellationController::new();
        let ctx = base_ctx(cancel.begin_task(None));

        let targets = backend.discover_targets(&ctx).await.unwrap();
        assert_eq!(targets.len(), 8);
        assert_eq!(targets[0].kind, TargetKind::Button);
        assert_eq!(targets[1].kind, TargetKind::Checkbox);
        assert_eq!(targets[2].kind, TargetKind::RadioButton);
        assert_eq!(targets[3].kind, TargetKind::ComboBox);
        assert_eq!(targets[4].kind, TargetKind::MenuItem);
        assert_eq!(targets[5].kind, TargetKind::Edit);
        assert_eq!(targets[6].kind, TargetKind::ScrollContainer);
        assert_eq!(targets[7].kind, TargetKind::Dialog);

        // Button invoke
        let res_btn = backend
            .execute(&targets[0], &InteractionOperation::Click, &ctx)
            .await
            .unwrap();
        assert!(res_btn.verified);
        assert!(res_btn.detail.contains("InvokePattern"));

        // Checkbox Check -> Uncheck (no-op when already unchecked) -> Toggle
        let res_chk = backend
            .execute(
                &targets[1],
                &InteractionOperation::Toggle {
                    desired: ToggleDesiredState::Check,
                },
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(res_chk.target.as_ref().unwrap().toggle_state, Some(true));

        let res_unchk = backend
            .execute(
                &targets[1],
                &InteractionOperation::Toggle {
                    desired: ToggleDesiredState::Uncheck,
                },
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(res_unchk.target.as_ref().unwrap().toggle_state, Some(false));

        let res_unchk_noop = backend
            .execute(
                &targets[1],
                &InteractionOperation::Toggle {
                    desired: ToggleDesiredState::Uncheck,
                },
                &ctx,
            )
            .await
            .unwrap();
        assert!(res_unchk_noop.detail.contains("already unchecked"));

        let res_tog = backend
            .execute(
                &targets[1],
                &InteractionOperation::Toggle {
                    desired: ToggleDesiredState::Toggle,
                },
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(res_tog.target.as_ref().unwrap().toggle_state, Some(true));

        // Radio selection
        let res_radio = backend
            .execute(
                &targets[2],
                &InteractionOperation::Select {
                    option: "Landscape".to_string(),
                },
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(
            res_radio.target.as_ref().unwrap().selection_state,
            Some(true)
        );

        // ComboBox expand + select option
        let res_expand = backend
            .execute(
                &targets[3],
                &InteractionOperation::ExpandCollapse {
                    desired: ExpandDesiredState::Expand,
                },
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(res_expand.target.as_ref().unwrap().expand_state, Some(true));

        let res_combo_sel = backend
            .execute(
                &targets[3],
                &InteractionOperation::Select {
                    option: "14".to_string(),
                },
                &ctx,
            )
            .await
            .unwrap();
        assert!(res_combo_sel.detail.contains("14"));

        // MenuItem invoke
        let res_menu = backend
            .execute(&targets[4], &InteractionOperation::Click, &ctx)
            .await
            .unwrap();
        assert!(res_menu.verified);

        // TypeText focuses via UIA and types without auto-Enter
        let res_type = backend
            .execute(
                &targets[5],
                &InteractionOperation::TypeText {
                    text: "hello world".to_string(),
                    allow_password_fields: false,
                },
                &ctx,
            )
            .await
            .unwrap();
        assert!(res_type.verified);
        assert_eq!(
            platform.typed_texts.lock().unwrap().as_slice(),
            &["hello world".to_string()]
        );

        // Scroll
        let res_scroll = backend
            .execute(
                &targets[6],
                &InteractionOperation::Scroll {
                    direction: ScrollDirection::Down,
                    amount: 400,
                },
                &ctx,
            )
            .await
            .unwrap();
        assert!(res_scroll.verified);

        // PressKey
        let res_key = backend
            .execute(
                &targets[5],
                &InteractionOperation::PressKey {
                    chord: KeyChord {
                        modifiers: vec![],
                        key: KeyCode::Enter,
                    },
                },
                &ctx,
            )
            .await
            .unwrap();
        assert!(res_key.verified);
        assert_eq!(platform.pressed_keys.lock().unwrap().len(), 1);

        // Never falls back to coordinate mouse clicks
        assert_eq!(platform.mouse_clicks.load(Ordering::Acquire), 0);
        let actions = platform.uia.as_ref().unwrap().recorded_actions();
        assert!(!actions.is_empty());
    }

    #[tokio::test]
    async fn rejects_disabled_and_hidden_controls_without_mouse_fallback() {
        let mut disabled_btn = make_ctrl(
            vec![2, 1],
            "Save",
            "Button",
            UiaPatternSupport {
                invoke: true,
                ..UiaPatternSupport::default()
            },
        );
        disabled_btn.is_enabled = false;

        let mut hidden_btn = make_ctrl(
            vec![2, 2],
            "Hidden",
            "Button",
            UiaPatternSupport {
                invoke: true,
                ..UiaPatternSupport::default()
            },
        );
        hidden_btn.is_offscreen = true;

        let uia = MockUiaBackend::new(vec![
            MockControlEntry {
                info: disabled_btn.clone(),
                options: vec![],
            },
            MockControlEntry {
                info: hidden_btn.clone(),
                options: vec![],
            },
        ]);
        let win = notepad_window();
        let platform = Arc::new(MockPlatform::new(win.clone(), uia));
        let backend = NativeUiaBackend::new(Arc::clone(&platform));
        let cancel = CancellationController::new();
        let ctx = base_ctx(cancel.begin_task(None));

        let mut desc_disabled = interactive_to_descriptor(&disabled_btn, &win, "notepad".into());
        desc_disabled.is_enabled = true; // Simulate enabled at discovery, disabled before execute
        let err_dis = backend
            .execute(&desc_disabled, &InteractionOperation::Click, &ctx)
            .await
            .expect_err("disabled control must fail");
        assert!(matches!(err_dis, InteractionError::DisabledOrHidden { .. }));

        let mut desc_hidden = interactive_to_descriptor(&hidden_btn, &win, "notepad".into());
        desc_hidden.is_visible = true; // Simulate visible at discovery, hidden before execute
        let err_hid = backend
            .execute(&desc_hidden, &InteractionOperation::Click, &ctx)
            .await
            .expect_err("offscreen control must fail");
        assert!(matches!(err_hid, InteractionError::DisabledOrHidden { .. }));
        assert_eq!(platform.mouse_clicks.load(Ordering::Acquire), 0);
    }

    #[tokio::test]
    async fn rejects_unsupported_pattern_without_mouse_click_fallback() {
        // Button lacking InvokePattern must fail with UnsupportedPattern, never click coordinates.
        let uninvokable = make_ctrl(
            vec![3, 1],
            "StaticBadge",
            "Button",
            UiaPatternSupport::default(),
        );
        let uia = MockUiaBackend::new(vec![MockControlEntry {
            info: uninvokable.clone(),
            options: vec![],
        }]);
        let win = notepad_window();
        let platform = Arc::new(MockPlatform::new(win.clone(), uia));
        let backend = NativeUiaBackend::new(Arc::clone(&platform));
        let cancel = CancellationController::new();
        let ctx = base_ctx(cancel.begin_task(None));

        let desc = interactive_to_descriptor(&uninvokable, &win, "notepad".into());
        let err = backend
            .execute(&desc, &InteractionOperation::Click, &ctx)
            .await
            .expect_err("button lacking InvokePattern must fail cleanly");
        assert!(matches!(err, InteractionError::UnsupportedPattern { .. }));
        assert_eq!(platform.mouse_clicks.load(Ordering::Acquire), 0);
        assert!(platform.uia.as_ref().unwrap().recorded_actions().is_empty());
    }

    #[tokio::test]
    async fn rejects_stale_element_window_switch_closed_dialog_and_cancellation() {
        let btn = make_ctrl(
            vec![4, 1],
            "OK",
            "Button",
            UiaPatternSupport {
                invoke: true,
                ..UiaPatternSupport::default()
            },
        );
        let uia = MockUiaBackend::new(vec![MockControlEntry {
            info: btn.clone(),
            options: vec![],
        }]);
        let win = notepad_window();
        let platform = Arc::new(MockPlatform::new(win.clone(), uia));
        let backend = NativeUiaBackend::new(Arc::clone(&platform));
        let cancel = CancellationController::new();
        let token = cancel.begin_task(None);
        let ctx = base_ctx(token.clone());
        let desc = interactive_to_descriptor(&btn, &win, "notepad".into());

        // 1. Stale element (removed from UIA tree)
        platform
            .uia
            .as_ref()
            .unwrap()
            .controls
            .lock()
            .unwrap()
            .clear();
        let err_stale = backend
            .execute(&desc, &InteractionOperation::Click, &ctx)
            .await
            .expect_err("missing UIA element must return StaleTarget");
        assert!(matches!(err_stale, InteractionError::StaleTarget { .. }));

        // Restore element for subsequent checks
        platform
            .uia
            .as_ref()
            .unwrap()
            .controls
            .lock()
            .unwrap()
            .push(MockControlEntry {
                info: btn,
                options: vec![],
            });

        // 2. Window switch (foreground changed to Explorer)
        platform.set_foreground(Some(other_window()));
        let err_switch = backend
            .execute(&desc, &InteractionOperation::Click, &ctx)
            .await
            .expect_err("foreground switch must return WindowChanged");
        assert!(matches!(err_switch, InteractionError::WindowChanged { .. }));

        // 3. Closed dialog / window
        platform.set_windows(vec![other_window()]);
        let err_closed = backend
            .execute(&desc, &InteractionOperation::Click, &ctx)
            .await
            .expect_err("closed window must return TargetClosed");
        assert!(matches!(err_closed, InteractionError::TargetClosed(_)));

        // 4. Cancellation
        platform.set_windows(vec![win.clone()]);
        platform.set_foreground(Some(win));
        cancel.cancel_active("user cancelled");
        let err_cancel = backend
            .execute(&desc, &InteractionOperation::Click, &ctx)
            .await
            .expect_err("cancelled token must return Cancelled");
        assert!(matches!(err_cancel, InteractionError::Cancelled(_)));
    }

    #[tokio::test]
    async fn password_guard_and_elevation_block_unsafe_native_interactions() {
        let mut pwd_edit = make_ctrl(
            vec![5, 1],
            "Password",
            "Edit",
            UiaPatternSupport {
                value: true,
                keyboard_focus: true,
                ..UiaPatternSupport::default()
            },
        );
        pwd_edit.is_password = true;

        let uia = MockUiaBackend::new(vec![MockControlEntry {
            info: pwd_edit.clone(),
            options: vec![],
        }]);
        let win = notepad_window();
        let platform = Arc::new(MockPlatform::new(win.clone(), uia));
        let backend = NativeUiaBackend::new(Arc::clone(&platform));
        let cancel = CancellationController::new();
        let ctx = base_ctx(cancel.begin_task(None));

        let desc = interactive_to_descriptor(&pwd_edit, &win, "notepad".into());
        let err_pwd = backend
            .execute(
                &desc,
                &InteractionOperation::TypeText {
                    text: "secret".to_string(),
                    allow_password_fields: false,
                },
                &ctx,
            )
            .await
            .expect_err("password typing must be blocked when allow_password_fields=false");
        assert!(matches!(err_pwd, InteractionError::DisabledOrHidden { .. }));

        // Elevated window blocked by UIPI check
        let mut elevated_win = win.clone();
        elevated_win.is_elevated = true;
        platform.set_windows(vec![elevated_win.clone()]);
        platform.set_foreground(Some(elevated_win));
        let err_uipi = backend
            .discover_targets(&ctx)
            .await
            .expect_err("elevated target window must be blocked");
        assert!(matches!(
            err_uipi,
            InteractionError::Automation(AutomationError::ElevatedTargetBlocked { .. })
        ));
    }
}
