use crate::automation::platform::{
    AutomationError, EditableControlInfo, InteractiveControlInfo, UiAutomationBackend,
    UiaPatternAction, UiaPatternOutcome, UiaPatternSupport, UiaSearchOptions,
};
use crate::execution::action::{ExpandDesiredState, ScrollDirection, ToggleDesiredState};
use crate::execution::cancellation::TaskToken;
use std::collections::{HashSet, VecDeque};
use std::sync::Mutex;
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use uiautomation::patterns::{
    UIExpandCollapsePattern, UIInvokePattern, UIScrollItemPattern, UIScrollPattern,
    UISelectionItemPattern, UISelectionPattern, UITextPattern, UITogglePattern, UIValuePattern,
};
use uiautomation::types::{ControlType, ExpandCollapseState, Handle, ScrollAmount, ToggleState};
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
    ExecutePattern {
        control: InteractiveControlInfo,
        action: UiaPatternAction,
        options: UiaSearchOptions,
        token: Option<TaskToken>,
        deadline: Instant,
        reply: SyncSender<Result<UiaPatternOutcome, AutomationError>>,
    },
    InspectText {
        hwnd: isize,
        max_chars: usize,
        options: UiaSearchOptions,
        token: Option<TaskToken>,
        deadline: Instant,
        reply: SyncSender<Result<Vec<String>, AutomationError>>,
    },
    InspectSelection {
        hwnd: isize,
        max_chars: usize,
        options: UiaSearchOptions,
        token: Option<TaskToken>,
        deadline: Instant,
        reply: SyncSender<Result<Option<String>, AutomationError>>,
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

    fn execute_pattern_action(
        &self,
        control: &InteractiveControlInfo,
        action: &UiaPatternAction,
        options: &UiaSearchOptions,
        token: Option<&TaskToken>,
    ) -> Result<UiaPatternOutcome, AutomationError> {
        let opts = *options;
        let tok = token.cloned();
        let ctrl = control.clone();
        let act = action.clone();
        self.enqueue_and_wait(opts.timeout_ms, token, move |reply, deadline| {
            UiaRequest::ExecutePattern {
                control: ctrl,
                action: act,
                options: opts,
                token: tok,
                deadline,
                reply,
            }
        })
    }

    fn inspect_window_text(
        &self,
        hwnd: isize,
        max_chars: usize,
        options: &UiaSearchOptions,
        token: Option<&TaskToken>,
    ) -> Result<Vec<String>, AutomationError> {
        let opts = *options;
        let tok = token.cloned();
        self.enqueue_and_wait(opts.timeout_ms, token, move |reply, deadline| {
            UiaRequest::InspectText {
                hwnd,
                max_chars,
                options: opts,
                token: tok,
                deadline,
                reply,
            }
        })
    }

    fn inspect_selected_text(
        &self,
        hwnd: isize,
        max_chars: usize,
        options: &UiaSearchOptions,
        token: Option<&TaskToken>,
    ) -> Result<Option<String>, AutomationError> {
        let opts = *options;
        let tok = token.cloned();
        self.enqueue_and_wait(opts.timeout_ms, token, move |reply, deadline| {
            UiaRequest::InspectSelection {
                hwnd,
                max_chars,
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
            UiaRequest::ExecutePattern {
                control,
                action,
                options,
                token,
                deadline,
                reply,
            } => {
                let res = handle_execute_pattern(
                    &uia,
                    &control,
                    &action,
                    &options,
                    token.as_ref(),
                    deadline,
                );
                let _ = reply.send(res);
            }
            UiaRequest::InspectText {
                hwnd,
                max_chars,
                options,
                token,
                deadline,
                reply,
            } => {
                let res =
                    handle_inspect_text(&uia, hwnd, max_chars, &options, token.as_ref(), deadline);
                let _ = reply.send(res);
            }
            UiaRequest::InspectSelection {
                hwnd,
                max_chars,
                options,
                token,
                deadline,
                reply,
            } => {
                let res = handle_inspect_selection(
                    &uia,
                    hwnd,
                    max_chars,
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

    if !verify_element_focus(uia, &elem) {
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

fn verify_element_focus(uia: &UIAutomation, elem: &UIElement) -> bool {
    elem.has_keyboard_focus().unwrap_or(false)
        || uia
            .get_focused_element()
            .ok()
            .and_then(|fg| uia.compare_elements(&fg, elem).ok())
            .unwrap_or(false)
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

struct LocatedInteractiveElement {
    elem: UIElement,
    raw_hwnd: HWND,
    win_pid: u32,
    walker: uiautomation::UITreeWalker,
    dialog_ctx: DialogContext,
}

fn locate_interactive_element(
    uia: &UIAutomation,
    target: &InteractiveControlInfo,
    options: &UiaSearchOptions,
    token: Option<&TaskToken>,
    deadline: Instant,
    op: &'static str,
) -> Result<LocatedInteractiveElement, AutomationError> {
    check_budget(token, deadline, options.timeout_ms, op)?;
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

    let max_depth = options.max_depth.max(1);
    let max_nodes = options.max_nodes.max(1);
    let mut queue = VecDeque::with_capacity(64);
    queue.push_back((root, 0usize, DialogContext::default()));

    let mut visited = 0usize;
    let mut matched: Option<(UIElement, DialogContext)> = None;
    let mut checked_enabled_popup = false;

    while let Some((elem, depth, dialog_ctx)) = queue.pop_front() {
        check_budget(token, deadline, options.timeout_ms, op)?;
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
            op,
        )?;
    }

    let (elem, dialog_ctx) = matched.ok_or_else(|| AutomationError::NativeFailure {
        op,
        detail: format!(
            "stale control '{}' (type '{}', hwnd {}) is no longer present in UIA tree",
            target.name, target.control_type, target.hwnd
        ),
    })?;

    if target.pid != 0
        && let Ok(elem_pid) = elem.get_process_id()
        && elem_pid != 0
        && elem_pid != target.pid
    {
        return Err(AutomationError::NativeFailure {
            op,
            detail: format!(
                "control '{}' belongs to PID {} instead of expected PID {}",
                target.name, elem_pid, target.pid
            ),
        });
    }

    Ok(LocatedInteractiveElement {
        elem,
        raw_hwnd,
        win_pid,
        walker,
        dialog_ctx,
    })
}

fn handle_inspect_text(
    uia: &UIAutomation,
    hwnd: isize,
    max_chars: usize,
    options: &UiaSearchOptions,
    token: Option<&TaskToken>,
    deadline: Instant,
) -> Result<Vec<String>, AutomationError> {
    const OP: &str = "inspect_window_text";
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

    let char_budget = max_chars.clamp(128, 32_768);
    let max_depth = options.max_depth.clamp(1, 10);
    let max_nodes = options.max_nodes.clamp(1, 300);

    let mut queue = VecDeque::with_capacity(64);
    queue.push_back((root, 0usize, DialogContext::default()));

    let mut visited = 0usize;
    let mut doc_chars = 0usize;
    let mut doc_snippets = Vec::new();
    let mut doc_seen: HashSet<String> = HashSet::new();
    let mut text_chars = 0usize;
    let mut text_snippets = Vec::new();
    let mut text_seen: HashSet<String> = HashSet::new();
    let mut fallback_chars = 0usize;
    let mut fallback_snippets = Vec::new();
    let mut fallback_seen: HashSet<String> = HashSet::new();
    let mut checked_enabled_popup = false;

    while let Some((elem, depth, dialog_ctx)) = queue.pop_front() {
        check_budget(token, deadline, options.timeout_ms, OP)?;
        visited += 1;
        if visited > max_nodes || doc_chars >= char_budget {
            break;
        }

        let is_root = depth == 0;
        if !is_root && elem.is_offscreen().unwrap_or(false) {
            continue;
        }

        let raw_control_type = elem.get_control_type().ok();
        if !is_root && is_ui_chrome_container(raw_control_type) {
            continue;
        }

        let is_password = elem.is_password().unwrap_or(false);
        let name = elem.get_name().unwrap_or_default();
        if !is_root
            && matches!(raw_control_type, Some(ControlType::Button))
            && is_caption_button_name(&name)
        {
            continue;
        }
        let class_name = elem.get_classname().unwrap_or_default();
        let auto_id = elem.get_automation_id().unwrap_or_default();
        if !is_root && is_ui_chrome_metadata_id(&auto_id, &class_name) {
            continue;
        }
        let uia_is_dialog = elem.is_dialog().unwrap_or(false);
        let (_, children_dialog_ctx) = next_dialog_context(
            &dialog_ctx,
            raw_control_type,
            &name,
            &class_name,
            uia_is_dialog,
            is_root,
        );

        if is_password {
            // Never query ValuePattern or TextPattern on password controls.
            if push_dedup_text_snippet(
                &mut doc_snippets,
                &mut doc_seen,
                &mut doc_chars,
                char_budget,
                "[password field redacted]",
            ) {
                break;
            }
        } else if !is_root {
            let is_doc_or_edit = matches!(
                raw_control_type,
                Some(ControlType::Document | ControlType::Edit)
            );
            let is_text_leaf = matches!(raw_control_type, Some(ControlType::Text));
            if is_doc_or_edit {
                let remaining = char_budget.saturating_sub(doc_chars);
                if remaining > 0 {
                    let mut extracted_text = false;
                    if let Ok(text_pat) = elem.get_pattern::<UITextPattern>()
                        && let Ok(range) = text_pat.get_document_range()
                        && let Ok(text_val) = range.get_text(remaining.min(16_384) as i32)
                        && !text_val.trim().is_empty()
                    {
                        extracted_text = true;
                        if push_dedup_text_snippet(
                            &mut doc_snippets,
                            &mut doc_seen,
                            &mut doc_chars,
                            char_budget,
                            &text_val,
                        ) {
                            break;
                        }
                    }

                    if !extracted_text
                        && let Ok(val_pat) = elem.get_pattern::<UIValuePattern>()
                        && let Ok(val) = val_pat.get_value()
                        && !val.trim().is_empty()
                    {
                        extracted_text = true;
                        if push_dedup_text_snippet(
                            &mut doc_snippets,
                            &mut doc_seen,
                            &mut doc_chars,
                            char_budget,
                            &val,
                        ) {
                            break;
                        }
                    }

                    if !extracted_text && !name.trim().is_empty() && fallback_chars < char_budget {
                        let _ = push_dedup_text_snippet(
                            &mut fallback_snippets,
                            &mut fallback_seen,
                            &mut fallback_chars,
                            char_budget,
                            &name,
                        );
                    }
                }
            } else if is_text_leaf && doc_snippets.is_empty() && text_chars < char_budget {
                let remaining = char_budget.saturating_sub(text_chars);
                if remaining > 0 {
                    let mut got_text = false;
                    if let Ok(text_pat) = elem.get_pattern::<UITextPattern>()
                        && let Ok(range) = text_pat.get_document_range()
                        && let Ok(text_val) = range.get_text(remaining.min(4096) as i32)
                        && !text_val.trim().is_empty()
                    {
                        got_text = true;
                        let _ = push_dedup_text_snippet(
                            &mut text_snippets,
                            &mut text_seen,
                            &mut text_chars,
                            char_budget,
                            &text_val,
                        );
                    }
                    if !got_text && !name.trim().is_empty() {
                        let _ = push_dedup_text_snippet(
                            &mut text_snippets,
                            &mut text_seen,
                            &mut text_chars,
                            char_budget,
                            &name,
                        );
                    }
                }
            } else if doc_snippets.is_empty() && fallback_chars < char_budget {
                if !name.trim().is_empty() {
                    let _ = push_dedup_text_snippet(
                        &mut fallback_snippets,
                        &mut fallback_seen,
                        &mut fallback_chars,
                        char_budget,
                        &name,
                    );
                }

                let remaining = char_budget.saturating_sub(fallback_chars);
                if remaining > 0 {
                    let mut extracted_text = false;
                    if let Ok(text_pat) = elem.get_pattern::<UITextPattern>()
                        && let Ok(range) = text_pat.get_document_range()
                        && let Ok(text_val) = range.get_text(remaining.min(4096) as i32)
                        && !text_val.trim().is_empty()
                    {
                        extracted_text = true;
                        let _ = push_dedup_text_snippet(
                            &mut fallback_snippets,
                            &mut fallback_seen,
                            &mut fallback_chars,
                            char_budget,
                            &text_val,
                        );
                    }

                    if !extracted_text
                        && let Ok(val_pat) = elem.get_pattern::<UIValuePattern>()
                        && let Ok(val) = val_pat.get_value()
                    {
                        let _ = push_dedup_text_snippet(
                            &mut fallback_snippets,
                            &mut fallback_seen,
                            &mut fallback_chars,
                            char_budget,
                            &val,
                        );
                    }
                }
            }
        }

        if depth >= max_depth
            || matches!(
                raw_control_type,
                Some(ControlType::ScrollBar | ControlType::Separator)
            )
        {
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

    if !doc_snippets.is_empty() {
        Ok(doc_snippets)
    } else if !text_snippets.is_empty() {
        Ok(text_snippets)
    } else {
        Ok(fallback_snippets)
    }
}

fn is_ui_chrome_metadata_id(auto_id: &str, class_name: &str) -> bool {
    let id_l = auto_id.to_ascii_lowercase();
    let cls_l = class_name.to_ascii_lowercase();
    id_l.contains("statusbar")
        || id_l.contains("titlebar")
        || id_l.contains("tabview")
        || id_l.contains("tabbar")
        || cls_l.contains("statusbar")
        || cls_l.contains("titlebar")
        || cls_l.contains("tabview")
}

fn is_ui_chrome_container(control_type: Option<ControlType>) -> bool {
    matches!(
        control_type,
        Some(
            ControlType::TitleBar
                | ControlType::MenuBar
                | ControlType::Menu
                | ControlType::MenuItem
                | ControlType::ToolBar
                | ControlType::ToolTip
                | ControlType::ScrollBar
                | ControlType::Separator
                | ControlType::StatusBar
                | ControlType::Thumb
        )
    )
}

fn is_caption_button_name(name: &str) -> bool {
    let low = name.trim().to_ascii_lowercase();
    matches!(
        low.as_str(),
        "minimize" | "maximize" | "restore" | "restore down" | "close" | "system"
    )
}

fn push_dedup_text_snippet(
    snippets: &mut Vec<String>,
    seen: &mut HashSet<String>,
    total_chars: &mut usize,
    max_chars: usize,
    raw: &str,
) -> bool {
    let normalized_newlines = if raw.contains('\r') {
        std::borrow::Cow::Owned(raw.replace("\r\n", "\n").replace('\r', "\n"))
    } else {
        std::borrow::Cow::Borrowed(raw)
    };
    for raw_line in normalized_newlines.lines() {
        if *total_chars >= max_chars {
            return true;
        }
        let collapsed = raw_line.split_whitespace().collect::<Vec<_>>().join(" ");
        if collapsed.is_empty() {
            continue;
        }
        let key = collapsed.to_ascii_lowercase();
        if !seen.insert(key) {
            continue;
        }
        let remaining = max_chars.saturating_sub(*total_chars);
        let clipped: String = collapsed.chars().take(remaining).collect();
        if clipped.is_empty() {
            return true;
        }
        *total_chars += clipped.chars().count();
        snippets.push(clipped);
    }
    *total_chars >= max_chars
}

fn read_selection_from_elem(
    elem: &UIElement,
    max_chars: usize,
) -> Result<Option<String>, AutomationError> {
    if elem.is_password().unwrap_or(false) {
        return Err(AutomationError::ControlNotEditable {
            control: "[password field]".to_string(),
            reason: "selected text cannot be extracted from password fields".to_string(),
        });
    }
    let Ok(text_pat) = elem.get_pattern::<UITextPattern>() else {
        return Ok(None);
    };
    let Ok(ranges) = text_pat.get_selection() else {
        return Ok(None);
    };
    let cap = max_chars.clamp(64, 32_768);
    let mut parts = Vec::new();
    let mut total = 0usize;
    for range in ranges {
        if total >= cap {
            break;
        }
        let rem = cap.saturating_sub(total).min(4096) as i32;
        if let Ok(seg) = range.get_text(rem) {
            let clean = seg.trim_end_matches('\0').trim();
            if !clean.is_empty() {
                let clipped: String = clean.chars().take(cap.saturating_sub(total)).collect();
                total += clipped.chars().count();
                parts.push(clipped);
            }
        }
    }
    if parts.is_empty() {
        Ok(None)
    } else {
        Ok(Some(parts.join("\n")))
    }
}

fn handle_inspect_selection(
    uia: &UIAutomation,
    hwnd: isize,
    max_chars: usize,
    options: &UiaSearchOptions,
    token: Option<&TaskToken>,
    deadline: Instant,
) -> Result<Option<String>, AutomationError> {
    const OP: &str = "inspect_selected_text";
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

    if let Ok(focused) = uia.get_focused_element()
        && element_belongs_to_window(&walker, &focused, hwnd, win_pid)
        && let Some(sel) = read_selection_from_elem(&focused, max_chars)?
    {
        return Ok(Some(sel));
    }

    let max_depth = options.max_depth.clamp(1, 10);
    let max_nodes = options.max_nodes.clamp(1, 250);
    let mut queue = VecDeque::with_capacity(48);
    queue.push_back((root, 0usize, DialogContext::default()));
    let mut visited = 0usize;
    let mut checked_enabled_popup = false;

    while let Some((elem, depth, dialog_ctx)) = queue.pop_front() {
        check_budget(token, deadline, options.timeout_ms, OP)?;
        visited += 1;
        if visited > max_nodes {
            break;
        }
        let is_root = depth == 0;
        if !is_root && elem.is_offscreen().unwrap_or(false) {
            continue;
        }
        if elem.is_password().unwrap_or(false) {
            continue;
        }
        if let Some(sel) = read_selection_from_elem(&elem, max_chars)? {
            return Ok(Some(sel));
        }

        let raw_control_type = elem.get_control_type().ok();
        let name = elem.get_name().unwrap_or_default();
        let class_name = elem.get_classname().unwrap_or_default();
        let uia_is_dialog = elem.is_dialog().unwrap_or(false);
        let (_, children_dialog_ctx) = next_dialog_context(
            &dialog_ctx,
            raw_control_type,
            &name,
            &class_name,
            uia_is_dialog,
            is_root,
        );
        if depth >= max_depth
            || matches!(
                raw_control_type,
                Some(ControlType::ScrollBar | ControlType::Separator)
            )
        {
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

    Ok(None)
}

fn handle_revalidate_interactive(
    uia: &UIAutomation,
    target: &InteractiveControlInfo,
    options: &UiaSearchOptions,
    token: Option<&TaskToken>,
    deadline: Instant,
) -> Result<InteractiveControlInfo, AutomationError> {
    const OP: &str = "revalidate_interactive_control";
    let located = locate_interactive_element(uia, target, options, token, deadline, OP)?;
    let focused_runtime = uia
        .get_focused_element()
        .ok()
        .filter(|el| element_belongs_to_window(&located.walker, el, target.hwnd, located.win_pid))
        .and_then(|el| el.get_runtime_id().ok());

    Ok(extract_interactive_control_info(
        &located.elem,
        target.hwnd,
        located.win_pid,
        focused_runtime.as_deref(),
        located.dialog_ctx,
        None,
    ))
}

#[allow(clippy::too_many_arguments)]
fn handle_execute_pattern(
    uia: &UIAutomation,
    control: &InteractiveControlInfo,
    action: &UiaPatternAction,
    options: &UiaSearchOptions,
    token: Option<&TaskToken>,
    deadline: Instant,
) -> Result<UiaPatternOutcome, AutomationError> {
    const OP: &str = "execute_pattern_action";
    let located = locate_interactive_element(uia, control, options, token, deadline, OP)?;

    let focused_runtime_before = uia
        .get_focused_element()
        .ok()
        .filter(|el| element_belongs_to_window(&located.walker, el, control.hwnd, located.win_pid))
        .and_then(|el| el.get_runtime_id().ok());

    let before = extract_interactive_control_info(
        &located.elem,
        control.hwnd,
        located.win_pid,
        focused_runtime_before.as_deref(),
        located.dialog_ctx.clone(),
        None,
    );
    let label = display_interactive_name(&before);

    if !before.is_enabled {
        return Err(AutomationError::ControlNotEditable {
            control: label,
            reason: "control is disabled".to_string(),
        });
    }
    if before.is_offscreen {
        return Err(AutomationError::ControlNotEditable {
            control: label,
            reason: "control is offscreen (hidden)".to_string(),
        });
    }

    let (detail, verified) = match action {
        UiaPatternAction::Invoke => execute_invoke_pattern(&located.elem, &before, &label)?,
        UiaPatternAction::Focus => execute_focus_pattern(uia, &located.elem, &label)?,
        UiaPatternAction::SetValue(val) => {
            execute_set_value_pattern(&located.elem, &before, &label, val)?
        }
        UiaPatternAction::SelectItem { option } => execute_select_item_pattern(
            uia,
            &located.walker,
            &located.elem,
            located.raw_hwnd,
            located.win_pid,
            &before,
            &label,
            option.as_deref(),
            options,
            token,
            deadline,
        )?,
        UiaPatternAction::Toggle(desired) => {
            execute_toggle_pattern(&located.elem, &label, *desired)?
        }
        UiaPatternAction::ExpandCollapse(desired) => {
            execute_expand_collapse_pattern(&located.elem, &label, *desired)?
        }
        UiaPatternAction::Scroll { direction, amount } => {
            execute_scroll_pattern(&located.elem, &label, *direction, *amount)?
        }
    };

    let focused_runtime_after = uia
        .get_focused_element()
        .ok()
        .filter(|el| element_belongs_to_window(&located.walker, el, control.hwnd, located.win_pid))
        .and_then(|el| el.get_runtime_id().ok());

    let updated_control = extract_interactive_control_info(
        &located.elem,
        control.hwnd,
        located.win_pid,
        focused_runtime_after.as_deref(),
        located.dialog_ctx,
        None,
    );

    Ok(UiaPatternOutcome {
        updated_control,
        detail,
        verified,
    })
}

fn execute_invoke_pattern(
    elem: &UIElement,
    before: &InteractiveControlInfo,
    label: &str,
) -> Result<(String, bool), AutomationError> {
    if let Ok(pat) = elem.get_pattern::<UIInvokePattern>() {
        pat.invoke().map_err(|e| AutomationError::NativeFailure {
            op: "UIInvokePattern::invoke",
            detail: e.to_string(),
        })?;
        return Ok((format!("Invoked '{label}' via UIA InvokePattern"), true));
    }

    let ctype = elem.get_control_type().ok();
    if matches!(
        ctype,
        Some(ControlType::TabItem | ControlType::RadioButton | ControlType::ListItem)
    ) && let Ok(sel_pat) = elem.get_pattern::<UISelectionItemPattern>()
    {
        return select_item_and_verify(&sel_pat, label);
    }

    if matches!(ctype, Some(ControlType::CheckBox))
        && let Ok(toggle_pat) = elem.get_pattern::<UITogglePattern>()
    {
        toggle_pat
            .toggle()
            .map_err(|e| AutomationError::NativeFailure {
                op: "UITogglePattern::toggle",
                detail: e.to_string(),
            })?;
        return Ok((format!("Toggled '{label}' via UIA TogglePattern"), true));
    }

    if matches!(ctype, Some(ControlType::ComboBox))
        && let Ok(expand_pat) = elem.get_pattern::<UIExpandCollapsePattern>()
    {
        expand_pat
            .expand()
            .map_err(|e| AutomationError::NativeFailure {
                op: "UIExpandCollapsePattern::expand",
                detail: e.to_string(),
            })?;
        return Ok((
            format!("Expanded '{label}' via UIA ExpandCollapsePattern"),
            true,
        ));
    }

    Err(AutomationError::NativeFailure {
        op: "execute_pattern_action(Invoke)",
        detail: format!(
            "unsupported pattern: control '{label}' (type '{}') lacks InvokePattern or compatible native fallback",
            before.control_type
        ),
    })
}

fn select_item_and_verify(
    sel_pat: &UISelectionItemPattern,
    label: &str,
) -> Result<(String, bool), AutomationError> {
    sel_pat
        .select()
        .map_err(|e| AutomationError::NativeFailure {
            op: "UISelectionItemPattern::select",
            detail: e.to_string(),
        })?;
    let verified = match sel_pat.is_selected() {
        Ok(true) => true,
        Ok(false) => {
            return Err(AutomationError::NativeFailure {
                op: "UISelectionItemPattern::is_selected",
                detail: format!("selection did not take effect on '{label}'"),
            });
        }
        Err(_) => false,
    };
    Ok((
        format!("Selected '{label}' via UIA SelectionItemPattern"),
        verified,
    ))
}

fn execute_focus_pattern(
    uia: &UIAutomation,
    elem: &UIElement,
    label: &str,
) -> Result<(String, bool), AutomationError> {
    elem.set_focus()
        .map_err(|e| AutomationError::FocusVerificationFailed {
            title: format!("{label} ({e})"),
        })?;
    if !verify_element_focus(uia, elem) {
        return Err(AutomationError::FocusVerificationFailed {
            title: label.to_string(),
        });
    }
    Ok((format!("Focused '{label}' via UIA SetFocus"), true))
}

fn execute_set_value_pattern(
    elem: &UIElement,
    before: &InteractiveControlInfo,
    label: &str,
    val: &str,
) -> Result<(String, bool), AutomationError> {
    if before.is_read_only {
        return Err(AutomationError::ControlNotEditable {
            control: label.to_string(),
            reason: "control is read-only".to_string(),
        });
    }
    if before.is_password {
        return Err(AutomationError::ControlNotEditable {
            control: "[password field]".to_string(),
            reason: "password field cannot be modified via UIA SetValue".to_string(),
        });
    }

    let val_pat =
        elem.get_pattern::<UIValuePattern>()
            .map_err(|_| AutomationError::NativeFailure {
                op: "execute_pattern_action(SetValue)",
                detail: format!(
                    "unsupported pattern: control '{label}' (type '{}') lacks ValuePattern",
                    before.control_type
                ),
            })?;

    if val_pat.is_readonly().unwrap_or(false) {
        return Err(AutomationError::ControlNotEditable {
            control: label.to_string(),
            reason: "control is read-only".to_string(),
        });
    }

    val_pat
        .set_value(val)
        .map_err(|e| AutomationError::NativeFailure {
            op: "UIValuePattern::set_value",
            detail: e.to_string(),
        })?;

    let verified = val_pat
        .get_value()
        .map(|actual| actual == val)
        .unwrap_or(true);
    Ok((
        format!("Set value on '{label}' via UIA ValuePattern"),
        verified,
    ))
}

#[allow(clippy::too_many_arguments)]
fn execute_select_item_pattern(
    uia: &UIAutomation,
    walker: &uiautomation::UITreeWalker,
    elem: &UIElement,
    raw_hwnd: HWND,
    win_pid: u32,
    before: &InteractiveControlInfo,
    label: &str,
    option: Option<&str>,
    options: &UiaSearchOptions,
    token: Option<&TaskToken>,
    deadline: Instant,
) -> Result<(String, bool), AutomationError> {
    const OP: &str = "execute_pattern_action(SelectItem)";

    if let Ok(sel_item) = elem.get_pattern::<UISelectionItemPattern>() {
        if let Some(opt_text) = option.map(str::trim).filter(|s| !s.is_empty()) {
            let opt_lower = opt_text.to_ascii_lowercase();
            let matches_self = before.name.trim().eq_ignore_ascii_case(opt_text)
                || before.automation_id.trim().eq_ignore_ascii_case(opt_text)
                || before.name.trim().to_ascii_lowercase().contains(&opt_lower);
            if !matches_self {
                return Err(AutomationError::NativeFailure {
                    op: OP,
                    detail: format!("option '{opt_text}' does not match selection item '{label}'"),
                });
            }
        }
        return select_item_and_verify(&sel_item, label);
    }

    let ctype = elem.get_control_type().ok();
    let is_container = matches!(
        ctype,
        Some(ControlType::ComboBox | ControlType::List | ControlType::Tab)
    ) || before.patterns.selection
        || before.patterns.expand_collapse;

    if !is_container {
        return Err(AutomationError::NativeFailure {
            op: OP,
            detail: format!(
                "unsupported pattern: control '{label}' (type '{}') lacks SelectionItemPattern",
                before.control_type
            ),
        });
    }

    let opt_text = option
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AutomationError::NativeFailure {
            op: OP,
            detail: format!(
                "selecting inside container '{label}' requires a non-empty option name"
            ),
        })?;

    if let Ok(expand_pat) = elem.get_pattern::<UIExpandCollapsePattern>()
        && matches!(expand_pat.get_state(), Ok(ExpandCollapseState::Collapsed))
    {
        expand_pat
            .expand()
            .map_err(|e| AutomationError::NativeFailure {
                op: "UIExpandCollapsePattern::expand",
                detail: e.to_string(),
            })?;
    }

    let mut candidates: Vec<(UIElement, String)> = Vec::new();
    let mut queue = VecDeque::new();
    queue.push_back((elem.clone(), 0usize));

    let max_depth = options.max_depth.clamp(1, 8);
    let max_nodes = options.max_nodes.max(1);
    let mut visited = 0usize;
    let mut checked_popup = false;

    while let Some((cur, depth)) = queue.pop_front() {
        check_budget(token, deadline, options.timeout_ms, OP)?;
        visited += 1;
        if visited > max_nodes {
            break;
        }

        if depth > 0 && cur.get_pattern::<UISelectionItemPattern>().is_ok() {
            let item_name = cur.get_name().unwrap_or_default();
            if !item_name.trim().is_empty() {
                candidates.push((cur.clone(), item_name));
            }
        }

        if depth >= max_depth {
            continue;
        }

        if let Ok(first_child) = walker.get_first_child(&cur) {
            let mut cursor = Some(first_child);
            while let Some(child) = cursor {
                if visited + queue.len() >= max_nodes {
                    break;
                }
                check_budget(token, deadline, options.timeout_ms, OP)?;
                let next = walker.get_next_sibling(&child).ok();
                queue.push_back((child, depth + 1));
                cursor = next;
            }
        }

        if depth == 0 && !checked_popup && matches!(ctype, Some(ControlType::ComboBox)) {
            checked_popup = true;
            if let Some(popup_elem) = enabled_popup_element(uia, raw_hwnd, win_pid) {
                queue.push_back((popup_elem, 1));
            }
        }
    }

    let names: Vec<String> = candidates.iter().map(|(_, n)| n.clone()).collect();
    let matched_idx = resolve_unique_option_index(&names, opt_text, label)?;
    let (chosen_elem, chosen_name) = &candidates[matched_idx];

    if !chosen_elem.is_enabled().unwrap_or(true) {
        return Err(AutomationError::ControlNotEditable {
            control: chosen_name.clone(),
            reason: "option is disabled".to_string(),
        });
    }

    if let Ok(scroll_item) = chosen_elem.get_pattern::<UIScrollItemPattern>() {
        let _ = scroll_item.scroll_into_view();
    }

    let sel_pat = chosen_elem
        .get_pattern::<UISelectionItemPattern>()
        .map_err(|e| AutomationError::NativeFailure {
            op: "UISelectionItemPattern",
            detail: e.to_string(),
        })?;
    let (detail, verified) = select_item_and_verify(&sel_pat, chosen_name)?;
    Ok((format!("{detail} inside '{label}'"), verified))
}

fn resolve_unique_option_index(
    names: &[String],
    opt_text: &str,
    container_label: &str,
) -> Result<usize, AutomationError> {
    let opt_trimmed = opt_text.trim();
    let opt_lower = opt_trimmed.to_ascii_lowercase();

    let exact_indices: Vec<usize> = names
        .iter()
        .enumerate()
        .filter(|(_, n)| n.trim().eq_ignore_ascii_case(opt_trimmed))
        .map(|(i, _)| i)
        .collect();

    if exact_indices.len() >= 2 {
        let matched_labels = exact_indices
            .iter()
            .take(5)
            .map(|&i| format!("'{}'", names[i].trim()))
            .collect::<Vec<_>>()
            .join(", ");
        return Err(AutomationError::AmbiguousTarget {
            app: container_label.to_string(),
            detail: format!("multiple options match '{opt_trimmed}': {matched_labels}"),
        });
    }
    if let Some(&idx) = exact_indices.first() {
        return Ok(idx);
    }

    let partial_indices: Vec<usize> = names
        .iter()
        .enumerate()
        .filter(|(_, n)| n.trim().to_ascii_lowercase().contains(&opt_lower))
        .map(|(i, _)| i)
        .collect();

    if partial_indices.len() >= 2 {
        let matched_labels = partial_indices
            .iter()
            .take(5)
            .map(|&i| format!("'{}'", names[i].trim()))
            .collect::<Vec<_>>()
            .join(", ");
        return Err(AutomationError::AmbiguousTarget {
            app: container_label.to_string(),
            detail: format!("multiple options match '{opt_trimmed}': {matched_labels}"),
        });
    }
    if let Some(&idx) = partial_indices.first() {
        return Ok(idx);
    }

    Err(AutomationError::NativeFailure {
        op: "execute_pattern_action(SelectItem)",
        detail: format!("no option matching '{opt_trimmed}' found in '{container_label}'"),
    })
}

fn toggle_state_matches_desired(state: ToggleState, desired: ToggleDesiredState) -> bool {
    match desired {
        ToggleDesiredState::Check => state == ToggleState::On,
        ToggleDesiredState::Uncheck => state == ToggleState::Off,
        ToggleDesiredState::Toggle => true,
    }
}

fn execute_toggle_pattern(
    elem: &UIElement,
    label: &str,
    desired: ToggleDesiredState,
) -> Result<(String, bool), AutomationError> {
    let toggle_pat =
        elem.get_pattern::<UITogglePattern>()
            .map_err(|_| AutomationError::NativeFailure {
                op: "execute_pattern_action(Toggle)",
                detail: format!("unsupported pattern: control '{label}' lacks TogglePattern"),
            })?;

    let initial = toggle_pat
        .get_toggle_state()
        .map_err(|e| AutomationError::NativeFailure {
            op: "UITogglePattern::get_toggle_state",
            detail: e.to_string(),
        })?;

    match desired {
        ToggleDesiredState::Toggle => {
            toggle_pat
                .toggle()
                .map_err(|e| AutomationError::NativeFailure {
                    op: "UITogglePattern::toggle",
                    detail: e.to_string(),
                })?;
            let after = toggle_pat.get_toggle_state().ok();
            let verified = after.is_none_or(|s| s != initial);
            Ok((format!("Toggled '{label}' via UIA TogglePattern"), verified))
        }
        ToggleDesiredState::Check | ToggleDesiredState::Uncheck => {
            if toggle_state_matches_desired(initial, desired) {
                let verb = if desired == ToggleDesiredState::Check {
                    "checked"
                } else {
                    "unchecked"
                };
                return Ok((format!("'{label}' is already {verb}"), true));
            }
            for _ in 0..2 {
                toggle_pat
                    .toggle()
                    .map_err(|e| AutomationError::NativeFailure {
                        op: "UITogglePattern::toggle",
                        detail: e.to_string(),
                    })?;
                if let Ok(state) = toggle_pat.get_toggle_state()
                    && toggle_state_matches_desired(state, desired)
                {
                    let verb = if desired == ToggleDesiredState::Check {
                        "Checked"
                    } else {
                        "Unchecked"
                    };
                    return Ok((format!("{verb} '{label}' via UIA TogglePattern"), true));
                }
            }
            Err(AutomationError::NativeFailure {
                op: "UITogglePattern::toggle",
                detail: format!("control '{label}' did not reach desired state {desired:?}"),
            })
        }
    }
}

fn execute_expand_collapse_pattern(
    elem: &UIElement,
    label: &str,
    desired: ExpandDesiredState,
) -> Result<(String, bool), AutomationError> {
    let expand_pat = elem.get_pattern::<UIExpandCollapsePattern>().map_err(|_| {
        AutomationError::NativeFailure {
            op: "execute_pattern_action(ExpandCollapse)",
            detail: format!("unsupported pattern: control '{label}' lacks ExpandCollapsePattern"),
        }
    })?;

    let initial = expand_pat
        .get_state()
        .map_err(|e| AutomationError::NativeFailure {
            op: "UIExpandCollapsePattern::get_state",
            detail: e.to_string(),
        })?;

    if initial == ExpandCollapseState::LeafNode {
        return Err(AutomationError::NativeFailure {
            op: "UIExpandCollapsePattern::get_state",
            detail: format!(
                "unsupported pattern: control '{label}' is a LeafNode and cannot expand or collapse"
            ),
        });
    }

    match desired {
        ExpandDesiredState::Expand => {
            if initial == ExpandCollapseState::Expanded {
                return Ok((format!("'{label}' is already expanded"), true));
            }
            expand_pat
                .expand()
                .map_err(|e| AutomationError::NativeFailure {
                    op: "UIExpandCollapsePattern::expand",
                    detail: e.to_string(),
                })?;
            let verified = expand_pat
                .get_state()
                .map(|s| {
                    matches!(
                        s,
                        ExpandCollapseState::Expanded | ExpandCollapseState::PartiallyExpanded
                    )
                })
                .unwrap_or(true);
            Ok((
                format!("Expanded '{label}' via UIA ExpandCollapsePattern"),
                verified,
            ))
        }
        ExpandDesiredState::Collapse => {
            if initial == ExpandCollapseState::Collapsed {
                return Ok((format!("'{label}' is already collapsed"), true));
            }
            expand_pat
                .collapse()
                .map_err(|e| AutomationError::NativeFailure {
                    op: "UIExpandCollapsePattern::collapse",
                    detail: e.to_string(),
                })?;
            let verified = expand_pat
                .get_state()
                .map(|s| s == ExpandCollapseState::Collapsed)
                .unwrap_or(true);
            Ok((
                format!("Collapsed '{label}' via UIA ExpandCollapsePattern"),
                verified,
            ))
        }
        ExpandDesiredState::Toggle => {
            if initial == ExpandCollapseState::Collapsed {
                expand_pat
                    .expand()
                    .map_err(|e| AutomationError::NativeFailure {
                        op: "UIExpandCollapsePattern::expand",
                        detail: e.to_string(),
                    })?;
            } else {
                expand_pat
                    .collapse()
                    .map_err(|e| AutomationError::NativeFailure {
                        op: "UIExpandCollapsePattern::collapse",
                        detail: e.to_string(),
                    })?;
            }
            let verified = expand_pat.get_state().map(|s| s != initial).unwrap_or(true);
            Ok((
                format!("Toggled expand/collapse on '{label}' via UIA ExpandCollapsePattern"),
                verified,
            ))
        }
    }
}

fn map_scroll_amounts(direction: ScrollDirection, amount: i32) -> (ScrollAmount, ScrollAmount) {
    let large = amount.unsigned_abs() >= 200;
    match direction {
        ScrollDirection::Up => (
            ScrollAmount::NoAmount,
            if large {
                ScrollAmount::LargeDecrement
            } else {
                ScrollAmount::SmallDecrement
            },
        ),
        ScrollDirection::Down => (
            ScrollAmount::NoAmount,
            if large {
                ScrollAmount::LargeIncrement
            } else {
                ScrollAmount::SmallIncrement
            },
        ),
        ScrollDirection::Left => (
            if large {
                ScrollAmount::LargeDecrement
            } else {
                ScrollAmount::SmallDecrement
            },
            ScrollAmount::NoAmount,
        ),
        ScrollDirection::Right => (
            if large {
                ScrollAmount::LargeIncrement
            } else {
                ScrollAmount::SmallIncrement
            },
            ScrollAmount::NoAmount,
        ),
    }
}

fn execute_scroll_pattern(
    elem: &UIElement,
    label: &str,
    direction: ScrollDirection,
    amount: i32,
) -> Result<(String, bool), AutomationError> {
    let scroll_pat =
        elem.get_pattern::<UIScrollPattern>()
            .map_err(|_| AutomationError::NativeFailure {
                op: "execute_pattern_action(Scroll)",
                detail: format!("unsupported pattern: control '{label}' lacks ScrollPattern"),
            })?;

    let (h_amount, v_amount) = map_scroll_amounts(direction, amount);
    scroll_pat
        .scroll(h_amount, v_amount)
        .map_err(|e| AutomationError::NativeFailure {
            op: "UIScrollPattern::scroll",
            detail: e.to_string(),
        })?;

    Ok((
        format!("Scrolled '{label}' {direction:?} via UIA ScrollPattern"),
        true,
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

fn format_control_label(
    name: &str,
    automation_id: &str,
    control_type: &str,
    class_name: &str,
) -> String {
    if !name.trim().is_empty() {
        name.to_string()
    } else if !automation_id.trim().is_empty() {
        automation_id.to_string()
    } else {
        format!("{control_type} ({class_name})")
    }
}

fn display_control_name(info: &EditableControlInfo) -> String {
    format_control_label(
        &info.name,
        &info.automation_id,
        &info.control_type,
        &info.class_name,
    )
}

fn display_interactive_name(info: &InteractiveControlInfo) -> String {
    if info.is_password {
        "[password field]".to_string()
    } else {
        format_control_label(
            &info.name,
            &info.automation_id,
            &info.control_type,
            &info.class_name,
        )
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

    let bounding_rect = elem.get_bounding_rectangle().ok().and_then(|r| {
        let sr = crate::perception::ScreenRect::from_ltrb(
            r.get_left(),
            r.get_top(),
            r.get_right(),
            r.get_bottom(),
        );
        (!sr.is_empty()).then_some(sr)
    });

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
        bounding_rect,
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

        let executed = worker.execute_pattern_action(
            &interactive_ctrl,
            &UiaPatternAction::Invoke,
            &opts,
            Some(&token),
        );
        assert!(matches!(executed, Err(AutomationError::UiaCancelled(_))));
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

        let err_exec = worker
            .execute_pattern_action(&target, &UiaPatternAction::Invoke, &opts, None)
            .expect_err("HWND 0 should fail cleanly for pattern execution");
        assert!(matches!(err_exec, AutomationError::WindowNotFound(_)));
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

    #[test]
    fn pattern_helpers_map_scroll_toggle_and_option_ambiguity_cleanly() {
        assert_eq!(
            map_scroll_amounts(ScrollDirection::Down, 400),
            (ScrollAmount::NoAmount, ScrollAmount::LargeIncrement)
        );
        assert_eq!(
            map_scroll_amounts(ScrollDirection::Up, 50),
            (ScrollAmount::NoAmount, ScrollAmount::SmallDecrement)
        );
        assert_eq!(
            map_scroll_amounts(ScrollDirection::Left, 300),
            (ScrollAmount::LargeDecrement, ScrollAmount::NoAmount)
        );
        assert_eq!(
            map_scroll_amounts(ScrollDirection::Right, 1),
            (ScrollAmount::SmallIncrement, ScrollAmount::NoAmount)
        );

        assert!(toggle_state_matches_desired(
            ToggleState::On,
            ToggleDesiredState::Check
        ));
        assert!(!toggle_state_matches_desired(
            ToggleState::Indeterminate,
            ToggleDesiredState::Check
        ));
        assert!(toggle_state_matches_desired(
            ToggleState::Off,
            ToggleDesiredState::Uncheck
        ));
        assert!(!toggle_state_matches_desired(
            ToggleState::Indeterminate,
            ToggleDesiredState::Uncheck
        ));

        let opts = vec![
            "Portrait".to_string(),
            "Landscape".to_string(),
            "Landscape Narrow".to_string(),
        ];
        // Exact case-insensitive match wins over partial prefix match.
        assert_eq!(
            resolve_unique_option_index(&opts, "landscape", "Orientation").unwrap(),
            1
        );
        assert_eq!(
            resolve_unique_option_index(&opts, "PORTRAIT", "Orientation").unwrap(),
            0
        );

        // Ambiguous partial match (>= 2) fails cleanly.
        let ambig = vec!["Option A".to_string(), "Option B".to_string()];
        let err = resolve_unique_option_index(&ambig, "option", "List")
            .expect_err("ambiguous options must not pick first");
        assert!(matches!(err, AutomationError::AmbiguousTarget { .. }));
    }

    #[test]
    fn push_dedup_text_snippet_deduplicates_and_enforces_char_budget() {
        let mut snippets = Vec::new();
        let mut seen = HashSet::new();
        let mut total = 0usize;

        assert!(push_dedup_text_snippet(
            &mut snippets,
            &mut seen,
            &mut total,
            32,
            "  Build failed:\r\n  error[E0308]: mismatched types\r\n  build failed:  "
        ));
        assert_eq!(
            snippets,
            vec!["Build failed:", "error[E0308]: misma"]
                .into_iter()
                .map(String::from)
                .collect::<Vec<_>>()
        );
        // Budget reached exact 32-char limit without duplicating "Build failed:".
        assert_eq!(total, 32);
        assert!(push_dedup_text_snippet(
            &mut snippets,
            &mut seen,
            &mut total,
            32,
            "Ignored overflow line"
        ));
        assert_eq!(snippets.len(), 2);
    }

    #[test]
    fn stage_d_cr_delimited_multiline_and_chrome_filters_behave_cleanly() {
        let mut snippets = Vec::new();
        let mut seen = HashSet::new();
        let mut total = 0usize;
        assert!(!push_dedup_text_snippet(
            &mut snippets,
            &mut seen,
            &mut total,
            1000,
            "Line one.\rLine two.\r\nLine two.\rLine three."
        ));
        assert_eq!(snippets, vec!["Line one.", "Line two.", "Line three."]);

        assert!(is_ui_chrome_container(Some(ControlType::TitleBar)));
        assert!(is_ui_chrome_container(Some(ControlType::MenuBar)));
        assert!(is_ui_chrome_container(Some(ControlType::ToolBar)));
        assert!(is_ui_chrome_container(Some(ControlType::StatusBar)));
        assert!(is_ui_chrome_container(Some(ControlType::ScrollBar)));
        assert!(!is_ui_chrome_container(Some(ControlType::Document)));
        assert!(!is_ui_chrome_container(Some(ControlType::Edit)));
        assert!(is_caption_button_name("Minimize"));
        assert!(is_caption_button_name(" close "));
        assert!(!is_caption_button_name("Save"));
    }
}
