use crate::automation::platform::{
    AutomationError, EditableControlInfo, InteractiveControlInfo, UiAutomationBackend,
    UiaPatternSupport, UiaSearchOptions,
};
use crate::execution::cancellation::TaskToken;
use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use uiautomation::patterns::{
    UIExpandCollapsePattern, UIInvokePattern, UIScrollPattern, UISelectionItemPattern,
    UISelectionPattern, UITextPattern, UITogglePattern, UIValuePattern,
};
use uiautomation::types::{ControlType, ExpandCollapseState, Handle, ToggleState};
use uiautomation::{UIAutomation, UIElement};
use windows::Win32::Foundation::HWND;
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::UI::WindowsAndMessaging::{
    GW_ENABLEDPOPUP, GetWindow, GetWindowThreadProcessId, IsWindow, IsWindowVisible,
};

const UIA_QUEUE_CAPACITY: usize = 16;

enum UiaRequest {
    DiscoverEditable {
        hwnd: isize,
        options: UiaSearchOptions,
        token: Option<TaskToken>,
        deadline: Instant,
        reply: SyncSender<Result<Vec<EditableControlInfo>, AutomationError>>,
    },
    FocusedControl {
        hwnd: isize,
        options: UiaSearchOptions,
        token: Option<TaskToken>,
        deadline: Instant,
        reply: SyncSender<Result<Option<EditableControlInfo>, AutomationError>>,
    },
    FocusControl {
        control: EditableControlInfo,
        options: UiaSearchOptions,
        token: Option<TaskToken>,
        deadline: Instant,
        reply: SyncSender<Result<EditableControlInfo, AutomationError>>,
    },
    DiscoverInteractive {
        hwnd: isize,
        options: UiaSearchOptions,
        token: Option<TaskToken>,
        deadline: Instant,
        reply: SyncSender<Result<Vec<InteractiveControlInfo>, AutomationError>>,
    },
    RevalidateInteractive {
        control: InteractiveControlInfo,
        options: UiaSearchOptions,
        token: Option<TaskToken>,
        deadline: Instant,
        reply: SyncSender<Result<InteractiveControlInfo, AutomationError>>,
    },
}

struct ComStaGuard {
    initialized: bool,
}

impl ComStaGuard {
    fn initialize() -> Result<Self, AutomationError> {
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        if hr.is_ok() {
            Ok(Self { initialized: true })
        } else {
            Err(AutomationError::NativeFailure {
                op: "CoInitializeEx(COINIT_APARTMENTTHREADED)",
                detail: hr.message(),
            })
        }
    }
}

impl Drop for ComStaGuard {
    fn drop(&mut self) {
        if self.initialized {
            unsafe { CoUninitialize() };
        }
    }
}

/// Windows UI Automation backend strictly isolated to a dedicated COM STA OS worker thread (`vca-uia-sta`).
/// Bounded by depth, node count, deadlines, and `TaskToken` cancellation; never invoked on launch fast-path.
pub struct WindowsUiaWorker {
    tx: Mutex<Option<SyncSender<UiaRequest>>>,
    join: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for WindowsUiaWorker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WindowsUiaWorker")
            .field("active", &self.join.is_some())
            .finish()
    }
}

impl WindowsUiaWorker {
    /// Spawns the dedicated `COINIT_APARTMENTTHREADED` UIA worker thread and initializes `IUIAutomation`.
    pub fn new() -> Result<Self, AutomationError> {
        let (tx, rx) = mpsc::sync_channel::<UiaRequest>(UIA_QUEUE_CAPACITY);
        let (init_tx, init_rx) = mpsc::sync_channel::<Result<(), AutomationError>>(1);

        let join = std::thread::Builder::new()
            .name("vca-uia-sta".to_string())
            .spawn(move || run_sta_worker(rx, init_tx))
            .map_err(|e| AutomationError::NativeFailure {
                op: "spawn(vca-uia-sta)",
                detail: e.to_string(),
            })?;

        match init_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => Ok(Self {
                tx: Mutex::new(Some(tx)),
                join: Some(join),
            }),
            Ok(Err(err)) => {
                let _ = join.join();
                Err(err)
            }
            Err(_) => {
                drop(tx);
                let _ = join.join();
                Err(AutomationError::WaitTimeout {
                    target: "vca-uia-sta initialization".to_string(),
                    timeout_ms: 5000,
                })
            }
        }
    }

    fn enqueue_and_wait<T>(
        &self,
        timeout_ms: u64,
        token: Option<&TaskToken>,
        build_req: impl FnOnce(SyncSender<Result<T, AutomationError>>, Instant) -> UiaRequest,
    ) -> Result<T, AutomationError> {
        if token.is_some_and(TaskToken::is_stale) {
            return Err(AutomationError::UiaCancelled(
                "cancelled before UIA request".to_string(),
            ));
        }

        let effective_timeout_ms = timeout_ms.max(50);
        let deadline = Instant::now() + Duration::from_millis(effective_timeout_ms);
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        let req = build_req(reply_tx, deadline);

        let sender = {
            let guard = self.tx.lock().map_err(|_| AutomationError::NativeFailure {
                op: "UiaWorkerMutex",
                detail: "UIA worker mutex poisoned".to_string(),
            })?;
            guard
                .clone()
                .ok_or_else(|| AutomationError::NativeFailure {
                    op: "UiaWorkerSend",
                    detail: "UIA worker is shutting down".to_string(),
                })?
        };

        sender.try_send(req).map_err(|err| match err {
            TrySendError::Full(_) => AutomationError::NativeFailure {
                op: "UiaWorkerQueue",
                detail: "UIA worker request queue is full".to_string(),
            },
            TrySendError::Disconnected(_) => AutomationError::NativeFailure {
                op: "UiaWorkerQueue",
                detail: "UIA worker channel disconnected".to_string(),
            },
        })?;

        loop {
            if token.is_some_and(TaskToken::is_stale) {
                return Err(AutomationError::UiaCancelled(
                    "cancelled while waiting for UIA STA worker".to_string(),
                ));
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(AutomationError::WaitTimeout {
                    target: "Windows UI Automation STA query".to_string(),
                    timeout_ms: effective_timeout_ms,
                });
            }
            let slice = (deadline - now).min(Duration::from_millis(25));
            match reply_rx.recv_timeout(slice) {
                Ok(res) => return res,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(AutomationError::NativeFailure {
                        op: "UiaWorkerReply",
                        detail: "UIA STA worker terminated before replying".to_string(),
                    });
                }
            }
        }
    }
}

impl Drop for WindowsUiaWorker {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.tx.lock() {
            guard.take();
        }
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
    }
}

impl UiAutomationBackend for WindowsUiaWorker {
    fn discover_editable_controls(
        &self,
        hwnd: isize,
        options: &UiaSearchOptions,
        token: Option<&TaskToken>,
    ) -> Result<Vec<EditableControlInfo>, AutomationError> {
        let opts = *options;
        let tok = token.cloned();
        self.enqueue_and_wait(opts.timeout_ms, token, move |reply, deadline| {
            UiaRequest::DiscoverEditable {
                hwnd,
                options: opts,
                token: tok,
                deadline,
                reply,
            }
        })
    }

    fn focused_control(
        &self,
        hwnd: isize,
        options: &UiaSearchOptions,
        token: Option<&TaskToken>,
    ) -> Result<Option<EditableControlInfo>, AutomationError> {
        let opts = *options;
        let tok = token.cloned();
        self.enqueue_and_wait(opts.timeout_ms, token, move |reply, deadline| {
            UiaRequest::FocusedControl {
                hwnd,
                options: opts,
                token: tok,
                deadline,
                reply,
            }
        })
    }

    fn focus_control(
        &self,
        control: &EditableControlInfo,
        options: &UiaSearchOptions,
        token: Option<&TaskToken>,
    ) -> Result<EditableControlInfo, AutomationError> {
        let opts = *options;
        let tok = token.cloned();
        let ctrl = control.clone();
        self.enqueue_and_wait(opts.timeout_ms, token, move |reply, deadline| {
            UiaRequest::FocusControl {
                control: ctrl,
                options: opts,
                token: tok,
                deadline,
                reply,
            }
        })
    }

    fn discover_interactive_controls(
        &self,
        hwnd: isize,
        options: &UiaSearchOptions,
        token: Option<&TaskToken>,
    ) -> Result<Vec<InteractiveControlInfo>, AutomationError> {
        let opts = *options;
        let tok = token.cloned();
        self.enqueue_and_wait(opts.timeout_ms, token, move |reply, deadline| {
            UiaRequest::DiscoverInteractive {
                hwnd,
                options: opts,
                token: tok,
                deadline,
                reply,
            }
        })
    }

    fn revalidate_interactive_control(
        &self,
        control: &InteractiveControlInfo,
        options: &UiaSearchOptions,
        token: Option<&TaskToken>,
    ) -> Result<InteractiveControlInfo, AutomationError> {
        let opts = *options;
        let tok = token.cloned();
        let ctrl = control.clone();
        self.enqueue_and_wait(opts.timeout_ms, token, move |reply, deadline| {
            UiaRequest::RevalidateInteractive {
                control: ctrl,
                options: opts,
                token: tok,
                deadline,
                reply,
            }
        })
    }
}

fn run_sta_worker(rx: Receiver<UiaRequest>, init_tx: SyncSender<Result<(), AutomationError>>) {
    let _com = match ComStaGuard::initialize() {
        Ok(guard) => guard,
        Err(err) => {
            let _ = init_tx.send(Err(err));
            return;
        }
    };

    let uia = match UIAutomation::new_direct() {
        Ok(client) => client,
        Err(err) => {
            let _ = init_tx.send(Err(AutomationError::NativeFailure {
                op: "UIAutomation::new_direct",
                detail: err.to_string(),
            }));
            return;
        }
    };

    let _ = init_tx.send(Ok(()));

    while let Ok(req) = rx.recv() {
        match req {
            UiaRequest::DiscoverEditable {
                hwnd,
                options,
                token,
                deadline,
                reply,
            } => {
                let res = handle_discover_editable(&uia, hwnd, &options, token.as_ref(), deadline);
                let _ = reply.send(res);
            }
            UiaRequest::FocusedControl {
                hwnd,
                options,
                token,
                deadline,
                reply,
            } => {
                let res = handle_focused_control(&uia, hwnd, &options, token.as_ref(), deadline);
                let _ = reply.send(res);
            }
            UiaRequest::FocusControl {
                control,
                options,
                token,
                deadline,
                reply,
            } => {
                let res = handle_focus_control(&uia, &control, &options, token.as_ref(), deadline);
                let _ = reply.send(res);
            }
            UiaRequest::DiscoverInteractive {
                hwnd,
                options,
                token,
                deadline,
                reply,
            } => {
                let res =
                    handle_discover_interactive(&uia, hwnd, &options, token.as_ref(), deadline);
                let _ = reply.send(res);
            }
            UiaRequest::RevalidateInteractive {
                control,
                options,
                token,
                deadline,
                reply,
            } => {
                let res = handle_revalidate_interactive(
                    &uia,
                    &control,
                    &options,
                    token.as_ref(),
                    deadline,
                );
                let _ = reply.send(res);
            }
        }
    }
}

fn check_budget(
    token: Option<&TaskToken>,
    deadline: Instant,
    timeout_ms: u64,
    target: &str,
) -> Result<(), AutomationError> {
    if token.is_some_and(TaskToken::is_stale) {
        return Err(AutomationError::UiaCancelled(format!(
            "UIA {target} cancelled"
        )));
    }
    if Instant::now() >= deadline {
        return Err(AutomationError::WaitTimeout {
            target: target.to_string(),
            timeout_ms,
        });
    }
    Ok(())
}

fn validate_window_hwnd(hwnd: isize) -> Result<(HWND, u32), AutomationError> {
    if hwnd == 0 {
        return Err(AutomationError::WindowNotFound(
            "HWND 0 is invalid".to_string(),
        ));
    }
    let raw = HWND(hwnd as *mut core::ffi::c_void);
    if !unsafe { IsWindow(Some(raw)) }.as_bool() {
        return Err(AutomationError::WindowNotFound(format!(
            "HWND {hwnd} is no longer valid"
        )));
    }
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(raw, Some(&mut pid)) };
    Ok((raw, pid))
}

fn handle_discover_editable(
    uia: &UIAutomation,
    hwnd: isize,
    options: &UiaSearchOptions,
    token: Option<&TaskToken>,
    deadline: Instant,
) -> Result<Vec<EditableControlInfo>, AutomationError> {
    check_budget(
        token,
        deadline,
        options.timeout_ms,
        "discover_editable_controls",
    )?;
    let (raw_hwnd, win_pid) = validate_window_hwnd(hwnd)?;

    let root = uia
        .element_from_handle(Handle::from(raw_hwnd))
        .map_err(|e| AutomationError::NativeFailure {
            op: "element_from_handle",
            detail: e.to_string(),
        })?;
    let walker = uia
        .get_control_view_walker()
        .map_err(|e| AutomationError::NativeFailure {
            op: "get_control_view_walker",
            detail: e.to_string(),
        })?;

    let focused_elem = uia
        .get_focused_element()
        .ok()
        .filter(|el| element_belongs_to_window(&walker, el, hwnd, win_pid));
    let focused_runtime = focused_elem
        .as_ref()
        .and_then(|el| el.get_runtime_id().ok());

    let max_depth = options.max_depth.max(1);
    let max_nodes = options.max_nodes.max(1);
    let mut queue = VecDeque::with_capacity(32);
    queue.push_back((root, 0usize));

    let mut visited = 0usize;
    let mut results = Vec::new();
    let mut seen_rids: Vec<Vec<i32>> = Vec::new();

    if let Some(ref focused) = focused_elem
        && let Some(info) = inspect_if_editable(focused, hwnd, win_pid, focused_runtime.as_deref())
    {
        if !info.runtime_id.is_empty() {
            seen_rids.push(info.runtime_id.clone());
        }
        results.push(info);
    }

    while let Some((elem, depth)) = queue.pop_front() {
        check_budget(
            token,
            deadline,
            options.timeout_ms,
            "discover_editable_controls",
        )?;
        visited += 1;
        if visited > max_nodes {
            break;
        }

        if let Some(info) = inspect_if_editable(&elem, hwnd, win_pid, focused_runtime.as_deref())
            && (info.runtime_id.is_empty() || !seen_rids.contains(&info.runtime_id))
        {
            if !info.runtime_id.is_empty() {
                seen_rids.push(info.runtime_id.clone());
            }
            results.push(info);
        }

        if depth >= max_depth || should_prune_subtree(&elem) {
            continue;
        }

        if let Ok(first_child) = walker.get_first_child(&elem) {
            let mut cursor = Some(first_child);
            while let Some(child) = cursor {
                if visited + queue.len() >= max_nodes {
                    break;
                }
                check_budget(
                    token,
                    deadline,
                    options.timeout_ms,
                    "discover_editable_controls",
                )?;
                let next = walker.get_next_sibling(&child).ok();
                queue.push_back((child, depth + 1));
                cursor = next;
            }
        }
    }

    Ok(results)
}

fn handle_focused_control(
    uia: &UIAutomation,
    hwnd: isize,
    options: &UiaSearchOptions,
    token: Option<&TaskToken>,
    deadline: Instant,
) -> Result<Option<EditableControlInfo>, AutomationError> {
    check_budget(token, deadline, options.timeout_ms, "focused_control")?;
    let (_raw_hwnd, win_pid) = validate_window_hwnd(hwnd)?;

    let walker = uia
        .get_control_view_walker()
        .map_err(|e| AutomationError::NativeFailure {
            op: "get_control_view_walker",
            detail: e.to_string(),
        })?;

    let Ok(focused) = uia.get_focused_element() else {
        return Ok(None);
    };
    if !element_belongs_to_window(&walker, &focused, hwnd, win_pid) {
        return Ok(None);
    }

    let focused_rid = focused.get_runtime_id().ok();
    Ok(Some(extract_control_info(
        &focused,
        hwnd,
        win_pid,
        focused_rid.as_deref(),
    )))
}

fn handle_focus_control(
    uia: &UIAutomation,
    target: &EditableControlInfo,
    options: &UiaSearchOptions,
    token: Option<&TaskToken>,
    deadline: Instant,
) -> Result<EditableControlInfo, AutomationError> {
    check_budget(token, deadline, options.timeout_ms, "focus_control")?;
    let (raw_hwnd, win_pid) = validate_window_hwnd(target.hwnd)?;

    let root = uia
        .element_from_handle(Handle::from(raw_hwnd))
        .map_err(|e| AutomationError::NativeFailure {
            op: "element_from_handle",
            detail: e.to_string(),
        })?;
    let walker = uia
        .get_control_view_walker()
        .map_err(|e| AutomationError::NativeFailure {
            op: "get_control_view_walker",
            detail: e.to_string(),
        })?;

    let max_depth = options.max_depth.max(1);
    let max_nodes = options.max_nodes.max(1);
    let mut queue = VecDeque::with_capacity(32);
    queue.push_back((root, 0usize));

    let mut visited = 0usize;
    let mut matched: Option<UIElement> = None;

    while let Some((elem, depth)) = queue.pop_front() {
        check_budget(token, deadline, options.timeout_ms, "focus_control")?;
        visited += 1;
        if visited > max_nodes {
            break;
        }

        if element_matches_target(&elem, target) {
            matched = Some(elem);
            break;
        }

        if depth >= max_depth {
            continue;
        }

        if let Ok(first_child) = walker.get_first_child(&elem) {
            let mut cursor = Some(first_child);
            while let Some(child) = cursor {
                if visited + queue.len() >= max_nodes {
                    break;
                }
                check_budget(token, deadline, options.timeout_ms, "focus_control")?;
                let next = walker.get_next_sibling(&child).ok();
                queue.push_back((child, depth + 1));
                cursor = next;
            }
        }
    }

    let elem = matched.ok_or_else(|| AutomationError::NoEditableControl {
        app: format!("hwnd {}", target.hwnd),
    })?;

    let info_before = extract_control_info(&elem, target.hwnd, win_pid, None);
    if !info_before.is_enabled {
        return Err(AutomationError::ControlNotEditable {
            control: display_control_name(&info_before),
            reason: "control is disabled".to_string(),
        });
    }
    if info_before.is_offscreen {
        return Err(AutomationError::ControlNotEditable {
            control: display_control_name(&info_before),
            reason: "control is offscreen".to_string(),
        });
    }
    if info_before.is_read_only {
        return Err(AutomationError::ControlNotEditable {
            control: display_control_name(&info_before),
            reason: "control is read-only".to_string(),
        });
    }

    elem.set_focus()
        .map_err(|e| AutomationError::FocusVerificationFailed {
            title: format!("{} ({e})", display_control_name(&info_before)),
        })?;

    let has_focus = elem.has_keyboard_focus().unwrap_or(false)
        || uia
            .get_focused_element()
            .ok()
            .and_then(|fg| uia.compare_elements(&fg, &elem).ok())
            .unwrap_or(false);

    if !has_focus {
        return Err(AutomationError::FocusVerificationFailed {
            title: display_control_name(&info_before),
        });
    }

    let focused_rid = elem.get_runtime_id().ok();
    Ok(extract_control_info(
        &elem,
        target.hwnd,
        win_pid,
        focused_rid.as_deref(),
    ))
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct DialogContext {
    is_dialog_child: bool,
    dialog_title: Option<String>,
}

struct ExtractedBaseControl {
    editable: EditableControlInfo,
    raw_control_type: Option<ControlType>,
    has_value_pattern: bool,
    has_text_pattern: bool,
}

fn handle_discover_interactive(
    uia: &UIAutomation,
    hwnd: isize,
    options: &UiaSearchOptions,
    token: Option<&TaskToken>,
    deadline: Instant,
) -> Result<Vec<InteractiveControlInfo>, AutomationError> {
    const OP: &str = "discover_interactive_controls";
    check_budget(token, deadline, options.timeout_ms, OP)?;
    let (raw_hwnd, win_pid) = validate_window_hwnd(hwnd)?;

    let root = uia
        .element_from_handle(Handle::from(raw_hwnd))
        .map_err(|e| AutomationError::NativeFailure {
            op: "element_from_handle",
            detail: e.to_string(),
        })?;
    let walker = uia
        .get_control_view_walker()
        .map_err(|e| AutomationError::NativeFailure {
            op: "get_control_view_walker",
            detail: e.to_string(),
        })?;

    let focused_elem = uia
        .get_focused_element()
        .ok()
        .filter(|el| element_belongs_to_window(&walker, el, hwnd, win_pid));
    let focused_runtime = focused_elem
        .as_ref()
        .and_then(|el| el.get_runtime_id().ok());

    let max_depth = options.max_depth.max(1);
    let max_nodes = options.max_nodes.max(1);
    let mut queue = VecDeque::with_capacity(64);
    queue.push_back((root, 0usize, DialogContext::default()));

    let mut visited = 0usize;
    let mut results = Vec::new();
    let mut seen_rids: Vec<Vec<i32>> = Vec::new();
    let mut checked_enabled_popup = false;

    while let Some((elem, depth, dialog_ctx)) = queue.pop_front() {
        check_budget(token, deadline, options.timeout_ms, OP)?;
        visited += 1;
        if visited > max_nodes {
            break;
        }

        let is_root = depth == 0;
        let raw_control_type = elem.get_control_type().ok();
        let name = elem.get_name().unwrap_or_default();
        let class_name = elem.get_classname().unwrap_or_default();
        let uia_is_dialog = elem.is_dialog().unwrap_or(false);
        let is_dialog = is_dialog_container(raw_control_type, &class_name, uia_is_dialog, is_root);
        let (elem_dialog_ctx, children_dialog_ctx) = next_dialog_context(
            &dialog_ctx,
            raw_control_type,
            &name,
            &class_name,
            uia_is_dialog,
            is_root,
        );

        let prechecked_scroll = if matches!(
            raw_control_type,
            Some(ControlType::Pane | ControlType::Window)
        ) {
            Some(elem.get_pattern::<UIScrollPattern>().is_ok())
        } else {
            None
        };

        let temp_patterns = UiaPatternSupport {
            scroll: prechecked_scroll.unwrap_or(false),
            ..UiaPatternSupport::default()
        };

        if is_supported_interactive_control(
            raw_control_type,
            &name,
            &temp_patterns,
            is_dialog,
            is_root,
        ) {
            let info = extract_interactive_control_info(
                &elem,
                hwnd,
                win_pid,
                focused_runtime.as_deref(),
                elem_dialog_ctx,
                prechecked_scroll,
            );
            if info.runtime_id.is_empty() || !seen_rids.contains(&info.runtime_id) {
                if !info.runtime_id.is_empty() {
                    seen_rids.push(info.runtime_id.clone());
                }
                results.push(info);
            }
        }

        if depth >= max_depth || should_prune_interactive_subtree(raw_control_type) {
            continue;
        }

        enqueue_children_with_popup_fallback(
            uia,
            &walker,
            &elem,
            raw_hwnd,
            win_pid,
            depth,
            max_nodes,
            visited,
            &mut queue,
            &children_dialog_ctx,
            &mut checked_enabled_popup,
            token,
            deadline,
            options.timeout_ms,
            OP,
        )?;
    }

    if let Some(ref focused) = focused_elem {
        let focused_rid = focused_runtime.as_deref().unwrap_or(&[]);
        let already_seen = !focused_rid.is_empty() && seen_rids.iter().any(|r| r == focused_rid);
        if !already_seen {
            let raw_control_type = focused.get_control_type().ok();
            let name = focused.get_name().unwrap_or_default();
            let class_name = focused.get_classname().unwrap_or_default();
            let uia_is_dialog = focused.is_dialog().unwrap_or(false);
            let is_dialog =
                is_dialog_container(raw_control_type, &class_name, uia_is_dialog, false);
            let prechecked_scroll = if matches!(
                raw_control_type,
                Some(ControlType::Pane | ControlType::Window)
            ) {
                Some(focused.get_pattern::<UIScrollPattern>().is_ok())
            } else {
                None
            };
            let temp_patterns = UiaPatternSupport {
                scroll: prechecked_scroll.unwrap_or(false),
                ..UiaPatternSupport::default()
            };
            if is_supported_interactive_control(
                raw_control_type,
                &name,
                &temp_patterns,
                is_dialog,
                false,
            ) {
                let dialog_ctx = infer_dialog_context_from_ancestors(&walker, focused, hwnd);
                let info = extract_interactive_control_info(
                    focused,
                    hwnd,
                    win_pid,
                    focused_runtime.as_deref(),
                    dialog_ctx,
                    prechecked_scroll,
                );
                results.push(info);
            }
        }
    }

    Ok(results)
}

fn handle_revalidate_interactive(
    uia: &UIAutomation,
    target: &InteractiveControlInfo,
    options: &UiaSearchOptions,
    token: Option<&TaskToken>,
    deadline: Instant,
) -> Result<InteractiveControlInfo, AutomationError> {
    const OP: &str = "revalidate_interactive_control";
    check_budget(token, deadline, options.timeout_ms, OP)?;
    let (raw_hwnd, win_pid) = validate_window_hwnd(target.hwnd)?;
    if target.pid != 0 && win_pid != 0 && win_pid != target.pid {
        return Err(AutomationError::WindowNotFound(format!(
            "HWND {} now belongs to PID {} instead of expected PID {}",
            target.hwnd, win_pid, target.pid
        )));
    }

    let root = uia
        .element_from_handle(Handle::from(raw_hwnd))
        .map_err(|e| AutomationError::NativeFailure {
            op: "element_from_handle",
            detail: e.to_string(),
        })?;
    let walker = uia
        .get_control_view_walker()
        .map_err(|e| AutomationError::NativeFailure {
            op: "get_control_view_walker",
            detail: e.to_string(),
        })?;

    let focused_runtime = uia
        .get_focused_element()
        .ok()
        .filter(|el| element_belongs_to_window(&walker, el, target.hwnd, win_pid))
        .and_then(|el| el.get_runtime_id().ok());

    let max_depth = options.max_depth.max(1);
    let max_nodes = options.max_nodes.max(1);
    let mut queue = VecDeque::with_capacity(64);
    queue.push_back((root, 0usize, DialogContext::default()));

    let mut visited = 0usize;
    let mut matched: Option<(UIElement, DialogContext)> = None;
    let mut checked_enabled_popup = false;

    while let Some((elem, depth, dialog_ctx)) = queue.pop_front() {
        check_budget(token, deadline, options.timeout_ms, OP)?;
        visited += 1;
        if visited > max_nodes {
            break;
        }

        let is_root = depth == 0;
        let raw_control_type = elem.get_control_type().ok();
        let name = elem.get_name().unwrap_or_default();
        let class_name = elem.get_classname().unwrap_or_default();
        let uia_is_dialog = elem.is_dialog().unwrap_or(false);
        let (elem_dialog_ctx, children_dialog_ctx) = next_dialog_context(
            &dialog_ctx,
            raw_control_type,
            &name,
            &class_name,
            uia_is_dialog,
            is_root,
        );

        if element_matches_interactive_target(&elem, target) {
            let final_ctx = if elem_dialog_ctx.is_dialog_child {
                elem_dialog_ctx
            } else {
                infer_dialog_context_from_ancestors(&walker, &elem, target.hwnd)
            };
            matched = Some((elem, final_ctx));
            break;
        }

        if depth >= max_depth || should_prune_interactive_subtree(raw_control_type) {
            continue;
        }

        enqueue_children_with_popup_fallback(
            uia,
            &walker,
            &elem,
            raw_hwnd,
            win_pid,
            depth,
            max_nodes,
            visited,
            &mut queue,
            &children_dialog_ctx,
            &mut checked_enabled_popup,
            token,
            deadline,
            options.timeout_ms,
            OP,
        )?;
    }

    let (elem, dialog_ctx) = matched.ok_or_else(|| AutomationError::NativeFailure {
        op: OP,
        detail: format!(
            "stale control '{}' (type '{}', hwnd {}) is no longer present in UIA tree",
            target.name, target.control_type, target.hwnd
        ),
    })?;

    Ok(extract_interactive_control_info(
        &elem,
        target.hwnd,
        win_pid,
        focused_runtime.as_deref(),
        dialog_ctx,
        None,
    ))
}

#[allow(clippy::too_many_arguments)]
fn enqueue_children_with_popup_fallback(
    uia: &UIAutomation,
    walker: &uiautomation::UITreeWalker,
    elem: &UIElement,
    raw_hwnd: HWND,
    win_pid: u32,
    depth: usize,
    max_nodes: usize,
    visited: usize,
    queue: &mut VecDeque<(UIElement, usize, DialogContext)>,
    children_dialog_ctx: &DialogContext,
    checked_enabled_popup: &mut bool,
    token: Option<&TaskToken>,
    deadline: Instant,
    timeout_ms: u64,
    op: &str,
) -> Result<(), AutomationError> {
    let is_root = depth == 0;
    let mut root_children_for_popup_check = Vec::new();
    if let Ok(first_child) = walker.get_first_child(elem) {
        let mut cursor = Some(first_child);
        while let Some(child) = cursor {
            if visited + queue.len() >= max_nodes {
                break;
            }
            check_budget(token, deadline, timeout_ms, op)?;
            let next = walker.get_next_sibling(&child).ok();
            if is_root && !*checked_enabled_popup {
                root_children_for_popup_check.push(child.clone());
            }
            queue.push_back((child, depth + 1, children_dialog_ctx.clone()));
            cursor = next;
        }
    }

    if is_root && !*checked_enabled_popup {
        *checked_enabled_popup = true;
        if let Some(popup_elem) = enabled_popup_element(uia, raw_hwnd, win_pid) {
            let already_child = root_children_for_popup_check
                .iter()
                .any(|c| uia.compare_elements(c, &popup_elem).unwrap_or(false));
            if !already_child && visited + queue.len() < max_nodes {
                let popup_title = non_empty_trimmed(&popup_elem.get_name().unwrap_or_default());
                queue.push_back((
                    popup_elem,
                    1,
                    DialogContext {
                        is_dialog_child: true,
                        dialog_title: popup_title,
                    },
                ));
            }
        }
    }
    Ok(())
}

fn enabled_popup_element(uia: &UIAutomation, owner_hwnd: HWND, win_pid: u32) -> Option<UIElement> {
    let popup = unsafe { GetWindow(owner_hwnd, GW_ENABLEDPOPUP) }.ok()?;
    if popup.0.is_null() || popup == owner_hwnd || !unsafe { IsWindowVisible(popup) }.as_bool() {
        return None;
    }
    let mut popup_pid = 0u32;
    unsafe { GetWindowThreadProcessId(popup, Some(&mut popup_pid)) };
    if win_pid != 0 && popup_pid != 0 && popup_pid != win_pid {
        return None;
    }
    uia.element_from_handle(Handle::from(popup)).ok()
}

fn non_empty_trimmed(s: &str) -> Option<String> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn is_dialog_class(class_name: &str) -> bool {
    let trimmed = class_name.trim();
    trimmed == "#32770" || trimmed.to_ascii_lowercase().contains("dialog")
}

fn is_dialog_container(
    control_type: Option<ControlType>,
    class_name: &str,
    uia_is_dialog: bool,
    is_root: bool,
) -> bool {
    if uia_is_dialog || is_dialog_class(class_name) {
        return true;
    }
    !is_root && matches!(control_type, Some(ControlType::Window))
}

fn next_dialog_context(
    current: &DialogContext,
    control_type: Option<ControlType>,
    name: &str,
    class_name: &str,
    uia_is_dialog: bool,
    is_root: bool,
) -> (DialogContext, DialogContext) {
    if is_root {
        if is_dialog_container(control_type, class_name, uia_is_dialog, true) {
            let title = non_empty_trimmed(name);
            let child_ctx = DialogContext {
                is_dialog_child: true,
                dialog_title: title.clone(),
            };
            let self_ctx = DialogContext {
                is_dialog_child: false,
                dialog_title: title,
            };
            return (self_ctx, child_ctx);
        }
        return (DialogContext::default(), DialogContext::default());
    }

    if is_dialog_container(control_type, class_name, uia_is_dialog, false) {
        let title = non_empty_trimmed(name).or_else(|| current.dialog_title.clone());
        let ctx = DialogContext {
            is_dialog_child: true,
            dialog_title: title,
        };
        return (ctx.clone(), ctx);
    }

    (current.clone(), current.clone())
}

fn infer_dialog_context_from_ancestors(
    walker: &uiautomation::UITreeWalker,
    elem: &UIElement,
    root_hwnd: isize,
) -> DialogContext {
    let mut cur = elem.clone();
    for _ in 0..16 {
        let Ok(parent) = walker.get_parent(&cur) else {
            break;
        };
        let parent_hwnd = parent
            .get_native_window_handle()
            .ok()
            .map(|h| HWND::from(h).0 as isize)
            .unwrap_or(0);
        let is_root = parent_hwnd != 0 && parent_hwnd == root_hwnd;
        let control_type = parent.get_control_type().ok();
        let class_name = parent.get_classname().unwrap_or_default();
        let uia_is_dialog = parent.is_dialog().unwrap_or(false);
        if is_dialog_container(control_type, &class_name, uia_is_dialog, is_root) {
            let name = parent.get_name().unwrap_or_default();
            return DialogContext {
                is_dialog_child: true,
                dialog_title: non_empty_trimmed(&name),
            };
        }
        if is_root {
            break;
        }
        cur = parent;
    }
    DialogContext::default()
}

fn is_supported_interactive_control(
    control_type: Option<ControlType>,
    name: &str,
    patterns: &UiaPatternSupport,
    is_dialog: bool,
    is_root: bool,
) -> bool {
    match control_type {
        Some(
            ControlType::Button
            | ControlType::Edit
            | ControlType::Document
            | ControlType::CheckBox
            | ControlType::RadioButton
            | ControlType::ComboBox
            | ControlType::ListItem
            | ControlType::MenuItem
            | ControlType::Hyperlink
            | ControlType::TabItem
            | ControlType::Tab
            | ControlType::Group
            | ControlType::ScrollBar
            | ControlType::List
            | ControlType::SplitButton
            | ControlType::TreeItem
            | ControlType::DataItem
            | ControlType::Slider
            | ControlType::Spinner,
        ) => true,
        Some(ControlType::Pane) => patterns.scroll || !name.trim().is_empty() || is_dialog,
        Some(ControlType::Window) => !is_root || is_dialog || patterns.scroll,
        _ => false,
    }
}

fn should_prune_interactive_subtree(control_type: Option<ControlType>) -> bool {
    matches!(
        control_type,
        Some(ControlType::Thumb | ControlType::Separator | ControlType::Image)
    )
}

fn map_toggle_state(state: ToggleState) -> bool {
    state == ToggleState::On
}

fn map_expand_state(state: ExpandCollapseState) -> bool {
    matches!(
        state,
        ExpandCollapseState::Expanded | ExpandCollapseState::PartiallyExpanded
    )
}

fn display_control_name(info: &EditableControlInfo) -> String {
    if !info.name.trim().is_empty() {
        info.name.clone()
    } else if !info.automation_id.trim().is_empty() {
        info.automation_id.clone()
    } else {
        format!("{} ({})", info.control_type, info.class_name)
    }
}

#[allow(clippy::too_many_arguments)]
fn identity_matches(
    target_rid: &[i32],
    elem_rid: Option<&[i32]>,
    target_type: &str,
    elem_type: &str,
    target_name: &str,
    elem_name: &str,
    target_aid: &str,
    elem_aid: &str,
    target_class: &str,
    elem_class: &str,
) -> bool {
    if !target_rid.is_empty()
        && let Some(rid) = elem_rid
        && !rid.is_empty()
    {
        return rid == target_rid;
    }

    elem_type == target_type
        && elem_name == target_name
        && elem_aid == target_aid
        && elem_class == target_class
}

fn element_matches_identity(
    elem: &UIElement,
    runtime_id: &[i32],
    control_type: &str,
    name: &str,
    automation_id: &str,
    class_name: &str,
) -> bool {
    let elem_rid = if runtime_id.is_empty() {
        None
    } else {
        elem.get_runtime_id().ok()
    };
    if !runtime_id.is_empty()
        && let Some(ref rid) = elem_rid
        && !rid.is_empty()
    {
        return rid == runtime_id;
    }

    let ctype = elem
        .get_control_type()
        .map(|c| format!("{c:?}"))
        .unwrap_or_default();
    let elem_name = elem.get_name().unwrap_or_default();
    let aid = elem.get_automation_id().unwrap_or_default();
    let class = elem.get_classname().unwrap_or_default();

    identity_matches(
        runtime_id,
        elem_rid.as_deref(),
        control_type,
        &ctype,
        name,
        &elem_name,
        automation_id,
        &aid,
        class_name,
        &class,
    )
}

fn element_matches_target(elem: &UIElement, target: &EditableControlInfo) -> bool {
    element_matches_identity(
        elem,
        &target.runtime_id,
        &target.control_type,
        &target.name,
        &target.automation_id,
        &target.class_name,
    )
}

fn element_matches_interactive_target(elem: &UIElement, target: &InteractiveControlInfo) -> bool {
    element_matches_identity(
        elem,
        &target.runtime_id,
        &target.control_type,
        &target.name,
        &target.automation_id,
        &target.class_name,
    )
}

fn element_belongs_to_window(
    walker: &uiautomation::UITreeWalker,
    elem: &UIElement,
    hwnd: isize,
    win_pid: u32,
) -> bool {
    if win_pid != 0
        && let Ok(pid) = elem.get_process_id()
        && pid == win_pid
    {
        return true;
    }
    if let Ok(native) = elem.get_native_window_handle() {
        let raw_native = HWND::from(native).0 as isize;
        if raw_native == hwnd {
            return true;
        }
    }

    let mut cur = elem.clone();
    for _ in 0..64 {
        let Ok(parent) = walker.get_parent(&cur) else {
            break;
        };
        if win_pid != 0
            && let Ok(pid) = parent.get_process_id()
            && pid == win_pid
        {
            return true;
        }
        if let Ok(native) = parent.get_native_window_handle()
            && (HWND::from(native).0 as isize) == hwnd
        {
            return true;
        }
        cur = parent;
    }
    false
}

fn should_prune_subtree(elem: &UIElement) -> bool {
    matches!(
        elem.get_control_type(),
        Ok(ControlType::MenuBar
            | ControlType::Menu
            | ControlType::MenuItem
            | ControlType::TitleBar
            | ControlType::StatusBar
            | ControlType::ScrollBar
            | ControlType::Thumb
            | ControlType::Separator
            | ControlType::Image)
    )
}

fn inspect_if_editable(
    elem: &UIElement,
    hwnd: isize,
    win_pid: u32,
    focused_runtime_id: Option<&[i32]>,
) -> Option<EditableControlInfo> {
    let control_type = elem.get_control_type().ok()?;
    let value_pat = elem.get_pattern::<UIValuePattern>().ok();
    let text_pat = elem.get_pattern::<UITextPattern>().ok();

    let is_candidate_type = matches!(
        control_type,
        ControlType::Edit | ControlType::Document | ControlType::ComboBox
    ) || (value_pat.is_some()
        && !matches!(
            control_type,
            ControlType::Text
                | ControlType::Button
                | ControlType::Window
                | ControlType::TitleBar
                | ControlType::MenuBar
                | ControlType::MenuItem
                | ControlType::ScrollBar
                | ControlType::StatusBar
                | ControlType::Image
        ));

    if !is_candidate_type {
        return None;
    }

    let info = extract_control_info(elem, hwnd, win_pid, focused_runtime_id);
    if matches!(control_type, ControlType::ComboBox) && value_pat.is_none() {
        return None;
    }
    let _ = text_pat;
    Some(info)
}

fn extract_base_control(
    elem: &UIElement,
    fallback_hwnd: isize,
    fallback_pid: u32,
    focused_runtime_id: Option<&[i32]>,
) -> ExtractedBaseControl {
    let name = elem.get_name().unwrap_or_default();
    let automation_id = elem.get_automation_id().unwrap_or_default();
    let raw_control_type = elem.get_control_type().ok();
    let control_type = raw_control_type
        .map(|c| format!("{c:?}"))
        .unwrap_or_else(|| "Unknown".to_string());
    let class_name = elem.get_classname().unwrap_or_default();
    let is_enabled = elem.is_enabled().unwrap_or(false);
    let is_offscreen = elem.is_offscreen().unwrap_or(false);
    let is_keyboard_focusable = elem.is_keyboard_focusable().unwrap_or(false);
    let runtime_id = elem.get_runtime_id().unwrap_or_default();
    let has_keyboard_focus = elem.has_keyboard_focus().unwrap_or(false)
        || (!runtime_id.is_empty() && focused_runtime_id == Some(runtime_id.as_slice()));

    let value_pat = elem.get_pattern::<UIValuePattern>().ok();
    let text_pat = elem.get_pattern::<UITextPattern>().ok();
    let is_read_only = value_pat
        .as_ref()
        .and_then(|vp| vp.is_readonly().ok())
        .unwrap_or(false);
    let is_password = elem.is_password().unwrap_or(false);
    let has_value_pattern = value_pat.is_some();
    let has_text_pattern = text_pat.is_some();
    let supports_text_or_value = has_value_pattern
        || has_text_pattern
        || matches!(
            raw_control_type,
            Some(ControlType::Edit | ControlType::Document)
        );

    let elem_hwnd = elem
        .get_native_window_handle()
        .ok()
        .map(|h| HWND::from(h).0 as isize)
        .filter(|&h| h != 0)
        .unwrap_or(fallback_hwnd);
    let pid = elem
        .get_process_id()
        .ok()
        .filter(|&p| p != 0)
        .unwrap_or(fallback_pid);

    ExtractedBaseControl {
        editable: EditableControlInfo {
            name,
            automation_id,
            control_type,
            class_name,
            is_enabled,
            is_offscreen,
            is_keyboard_focusable,
            has_keyboard_focus,
            is_read_only,
            is_password,
            supports_text_or_value,
            hwnd: elem_hwnd,
            pid,
            runtime_id,
        },
        raw_control_type,
        has_value_pattern,
        has_text_pattern,
    }
}

fn extract_control_info(
    elem: &UIElement,
    fallback_hwnd: isize,
    fallback_pid: u32,
    focused_runtime_id: Option<&[i32]>,
) -> EditableControlInfo {
    extract_base_control(elem, fallback_hwnd, fallback_pid, focused_runtime_id).editable
}

fn extract_interactive_control_info(
    elem: &UIElement,
    fallback_hwnd: isize,
    fallback_pid: u32,
    focused_runtime_id: Option<&[i32]>,
    dialog_ctx: DialogContext,
    prechecked_scroll: Option<bool>,
) -> InteractiveControlInfo {
    let base = extract_base_control(elem, fallback_hwnd, fallback_pid, focused_runtime_id);
    let _ = base.raw_control_type;

    let invoke = elem.get_pattern::<UIInvokePattern>().is_ok();
    let sel_item_pat = elem.get_pattern::<UISelectionItemPattern>().ok();
    let selection = elem.get_pattern::<UISelectionPattern>().is_ok();
    let toggle_pat = elem.get_pattern::<UITogglePattern>().ok();
    let expand_pat = elem.get_pattern::<UIExpandCollapsePattern>().ok();
    let scroll = prechecked_scroll.unwrap_or_else(|| elem.get_pattern::<UIScrollPattern>().is_ok());

    let selection_state = sel_item_pat.as_ref().and_then(|p| p.is_selected().ok());
    let toggle_state = toggle_pat
        .as_ref()
        .and_then(|p| p.get_toggle_state().ok())
        .map(map_toggle_state);
    let expand_state = expand_pat
        .as_ref()
        .and_then(|p| p.get_state().ok())
        .map(map_expand_state);

    let patterns = UiaPatternSupport {
        invoke,
        value: base.has_value_pattern,
        text: base.has_text_pattern,
        selection_item: sel_item_pat.is_some(),
        selection,
        toggle: toggle_pat.is_some(),
        expand_collapse: expand_pat.is_some(),
        scroll,
        keyboard_focus: base.editable.is_keyboard_focusable || base.editable.has_keyboard_focus,
    };

    InteractiveControlInfo {
        name: base.editable.name,
        automation_id: base.editable.automation_id,
        control_type: base.editable.control_type,
        class_name: base.editable.class_name,
        is_enabled: base.editable.is_enabled,
        is_offscreen: base.editable.is_offscreen,
        is_keyboard_focusable: base.editable.is_keyboard_focusable,
        has_keyboard_focus: base.editable.has_keyboard_focus,
        is_read_only: base.editable.is_read_only,
        is_password: base.editable.is_password,
        supports_text_or_value: base.editable.supports_text_or_value,
        is_dialog_child: dialog_ctx.is_dialog_child,
        dialog_title: dialog_ctx.dialog_title,
        patterns,
        selection_state,
        toggle_state,
        expand_state,
        hwnd: base.editable.hwnd,
        pid: base.editable.pid,
        runtime_id: base.editable.runtime_id,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::cancellation::CancellationController;

    fn dummy_editable() -> EditableControlInfo {
        EditableControlInfo {
            name: "Edit".to_string(),
            automation_id: String::new(),
            control_type: "Edit".to_string(),
            class_name: "Edit".to_string(),
            is_enabled: true,
            is_offscreen: false,
            is_keyboard_focusable: true,
            has_keyboard_focus: false,
            is_read_only: false,
            is_password: false,
            supports_text_or_value: true,
            hwnd: 1,
            pid: 1,
            runtime_id: Vec::new(),
        }
    }

    #[test]
    fn uia_sta_worker_initializes_and_joins_cleanly_on_drop() {
        let worker = WindowsUiaWorker::new().expect("COM STA UIA worker should initialize");
        drop(worker);
    }

    #[test]
    fn uia_sta_worker_rejects_stale_cancellation_tokens_immediately() {
        let worker = WindowsUiaWorker::new().expect("COM STA UIA worker should initialize");
        let cancel = CancellationController::new();
        let token = cancel.begin_task(None);
        cancel.cancel_active("user stop");

        let opts = UiaSearchOptions::default();
        let disc = worker.discover_editable_controls(1, &opts, Some(&token));
        assert!(matches!(disc, Err(AutomationError::UiaCancelled(_))));

        let focused = worker.focused_control(1, &opts, Some(&token));
        assert!(matches!(focused, Err(AutomationError::UiaCancelled(_))));

        let dummy_ctrl = dummy_editable();
        let focused_ctrl = worker.focus_control(&dummy_ctrl, &opts, Some(&token));
        assert!(matches!(
            focused_ctrl,
            Err(AutomationError::UiaCancelled(_))
        ));

        let disc_interactive = worker.discover_interactive_controls(1, &opts, Some(&token));
        assert!(matches!(
            disc_interactive,
            Err(AutomationError::UiaCancelled(_))
        ));

        let interactive_ctrl = InteractiveControlInfo::from_editable(&dummy_ctrl);
        let revalidated =
            worker.revalidate_interactive_control(&interactive_ctrl, &opts, Some(&token));
        assert!(matches!(revalidated, Err(AutomationError::UiaCancelled(_))));
    }

    #[test]
    fn uia_sta_worker_returns_window_not_found_for_invalid_hwnd() {
        let worker = WindowsUiaWorker::new().expect("COM STA UIA worker should initialize");
        let opts = UiaSearchOptions {
            timeout_ms: 500,
            max_depth: 4,
            max_nodes: 32,
        };
        let err = worker
            .discover_editable_controls(0, &opts, None)
            .expect_err("HWND 0 should fail cleanly");
        assert!(matches!(err, AutomationError::WindowNotFound(_)));

        let err_interactive = worker
            .discover_interactive_controls(0, &opts, None)
            .expect_err("HWND 0 should fail cleanly for interactive discovery");
        assert!(matches!(
            err_interactive,
            AutomationError::WindowNotFound(_)
        ));

        let mut target = InteractiveControlInfo::from_editable(&dummy_editable());
        target.hwnd = 0;
        let err_reval = worker
            .revalidate_interactive_control(&target, &opts, None)
            .expect_err("HWND 0 should fail cleanly for revalidation");
        assert!(matches!(err_reval, AutomationError::WindowNotFound(_)));
    }

    #[test]
    fn toggle_and_expand_state_helpers_map_enums_accurately() {
        assert!(!map_toggle_state(ToggleState::Off));
        assert!(map_toggle_state(ToggleState::On));
        assert!(!map_toggle_state(ToggleState::Indeterminate));

        assert!(!map_expand_state(ExpandCollapseState::Collapsed));
        assert!(map_expand_state(ExpandCollapseState::Expanded));
        assert!(map_expand_state(ExpandCollapseState::PartiallyExpanded));
        assert!(!map_expand_state(ExpandCollapseState::LeafNode));
    }

    #[test]
    fn interactive_control_filter_and_menu_pruning_rules_match_contract() {
        let no_patterns = UiaPatternSupport::default();
        let scroll_patterns = UiaPatternSupport {
            scroll: true,
            ..UiaPatternSupport::default()
        };

        for ct in [
            ControlType::Button,
            ControlType::Edit,
            ControlType::Document,
            ControlType::CheckBox,
            ControlType::RadioButton,
            ControlType::ComboBox,
            ControlType::ListItem,
            ControlType::MenuItem,
            ControlType::Hyperlink,
            ControlType::TabItem,
            ControlType::Tab,
            ControlType::Group,
            ControlType::ScrollBar,
            ControlType::List,
        ] {
            assert!(
                is_supported_interactive_control(Some(ct), "", &no_patterns, false, false),
                "{ct:?} should be supported"
            );
        }

        // Pane is only discovered when scrollable, named, or a dialog.
        assert!(!is_supported_interactive_control(
            Some(ControlType::Pane),
            "   ",
            &no_patterns,
            false,
            false
        ));
        assert!(is_supported_interactive_control(
            Some(ControlType::Pane),
            "Viewport",
            &no_patterns,
            false,
            false
        ));
        assert!(is_supported_interactive_control(
            Some(ControlType::Pane),
            "",
            &scroll_patterns,
            false,
            false
        ));
        assert!(is_supported_interactive_control(
            Some(ControlType::Pane),
            "",
            &no_patterns,
            true,
            false
        ));

        // Root top-level Window is excluded unless it is a dialog or scrollable,
        // while nested child Windows are included as dialog/subwindow containers.
        assert!(!is_supported_interactive_control(
            Some(ControlType::Window),
            "Notepad",
            &no_patterns,
            false,
            true
        ));
        assert!(is_supported_interactive_control(
            Some(ControlType::Window),
            "Notepad",
            &no_patterns,
            false,
            false
        ));
        assert!(is_supported_interactive_control(
            Some(ControlType::Window),
            "Confirm Save",
            &no_patterns,
            true,
            true
        ));

        // Decorative/non-interactive elements should not be emitted.
        assert!(!is_supported_interactive_control(
            Some(ControlType::Text),
            "Label",
            &no_patterns,
            false,
            false
        ));

        // Menus and scrollbars must NOT be pruned during interactive discovery.
        assert!(!should_prune_interactive_subtree(Some(
            ControlType::MenuBar
        )));
        assert!(!should_prune_interactive_subtree(Some(ControlType::Menu)));
        assert!(!should_prune_interactive_subtree(Some(
            ControlType::MenuItem
        )));
        assert!(!should_prune_interactive_subtree(Some(
            ControlType::ScrollBar
        )));
        assert!(should_prune_interactive_subtree(Some(
            ControlType::Separator
        )));
    }

    #[test]
    fn dialog_context_tracks_win32_and_nested_content_dialogs() {
        // Normal root window does not mark main toolbar buttons as dialog children.
        let (root_self, root_children) = next_dialog_context(
            &DialogContext::default(),
            Some(ControlType::Window),
            "Untitled - Notepad",
            "Notepad",
            false,
            true,
        );
        assert!(!root_self.is_dialog_child);
        assert!(!root_children.is_dialog_child);
        assert_eq!(root_children.dialog_title, None);

        // Nested ContentDialog / child Window ("Notepad" Save dialog) activates dialog context.
        let (dlg_self, dlg_children) = next_dialog_context(
            &root_children,
            Some(ControlType::Window),
            "Notepad",
            "PopupWindow",
            true,
            false,
        );
        assert!(dlg_self.is_dialog_child);
        assert_eq!(dlg_self.dialog_title.as_deref(), Some("Notepad"));
        assert!(dlg_children.is_dialog_child);
        assert_eq!(dlg_children.dialog_title.as_deref(), Some("Notepad"));

        // Buttons inside the dialog inherit is_dialog_child + dialog_title.
        let (btn_ctx, _) = next_dialog_context(
            &dlg_children,
            Some(ControlType::Button),
            "Save",
            "Button",
            false,
            false,
        );
        assert!(btn_ctx.is_dialog_child);
        assert_eq!(btn_ctx.dialog_title.as_deref(), Some("Notepad"));

        // Standalone Win32 #32770 dialog as root marks children as dialog children.
        let (w32_self, w32_children) = next_dialog_context(
            &DialogContext::default(),
            Some(ControlType::Window),
            "Save As",
            "#32770",
            false,
            true,
        );
        assert!(!w32_self.is_dialog_child);
        assert_eq!(w32_self.dialog_title.as_deref(), Some("Save As"));
        assert!(w32_children.is_dialog_child);
        assert_eq!(w32_children.dialog_title.as_deref(), Some("Save As"));
    }

    #[test]
    fn identity_matching_prefers_runtime_id_and_falls_back_cleanly() {
        assert!(identity_matches(
            &[42, 100],
            Some(&[42, 100]),
            "Button",
            "Button",
            "Save",
            "Save",
            "SaveBtn",
            "OtherId",
            "Button",
            "Button",
        ));
        assert!(!identity_matches(
            &[42, 100],
            Some(&[42, 101]),
            "Button",
            "Button",
            "Save",
            "Save",
            "SaveBtn",
            "SaveBtn",
            "Button",
            "Button",
        ));
        // Empty runtime_id falls back to control_type + name + automation_id + class_name.
        assert!(identity_matches(
            &[],
            Some(&[42, 100]),
            "Button",
            "Button",
            "Save",
            "Save",
            "SaveBtn",
            "SaveBtn",
            "Button",
            "Button",
        ));
        assert!(!identity_matches(
            &[],
            None,
            "Button",
            "Button",
            "Save",
            "Cancel",
            "SaveBtn",
            "SaveBtn",
            "Button",
            "Button",
        ));
    }
}
