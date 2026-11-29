use crate::automation::platform::{
    AutomationError, EditableControlInfo, UiAutomationBackend, UiaSearchOptions,
};
use crate::execution::cancellation::TaskToken;
use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use uiautomation::patterns::{UITextPattern, UIValuePattern};
use uiautomation::types::{ControlType, Handle};
use uiautomation::{UIAutomation, UIElement};
use windows::Win32::Foundation::HWND;
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::UI::WindowsAndMessaging::{GetWindowThreadProcessId, IsWindow};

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

fn display_control_name(info: &EditableControlInfo) -> String {
    if !info.name.trim().is_empty() {
        info.name.clone()
    } else if !info.automation_id.trim().is_empty() {
        info.automation_id.clone()
    } else {
        format!("{} ({})", info.control_type, info.class_name)
    }
}

fn element_matches_target(elem: &UIElement, target: &EditableControlInfo) -> bool {
    if !target.runtime_id.is_empty()
        && let Ok(rid) = elem.get_runtime_id()
    {
        return rid == target.runtime_id;
    }

    let ctype = elem
        .get_control_type()
        .map(|c| format!("{c:?}"))
        .unwrap_or_default();
    let name = elem.get_name().unwrap_or_default();
    let aid = elem.get_automation_id().unwrap_or_default();
    let class = elem.get_classname().unwrap_or_default();

    ctype == target.control_type
        && name == target.name
        && aid == target.automation_id
        && class == target.class_name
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

fn extract_control_info(
    elem: &UIElement,
    fallback_hwnd: isize,
    fallback_pid: u32,
    focused_runtime_id: Option<&[i32]>,
) -> EditableControlInfo {
    let name = elem.get_name().unwrap_or_default();
    let automation_id = elem.get_automation_id().unwrap_or_default();
    let control_type = elem
        .get_control_type()
        .map(|c| format!("{c:?}"))
        .unwrap_or_else(|_| "Unknown".to_string());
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
    let supports_text_or_value = value_pat.is_some()
        || text_pat.is_some()
        || matches!(
            elem.get_control_type(),
            Ok(ControlType::Edit | ControlType::Document)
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

    EditableControlInfo {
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
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::cancellation::CancellationController;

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

        let dummy_ctrl = EditableControlInfo {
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
        };
        let focused_ctrl = worker.focus_control(&dummy_ctrl, &opts, Some(&token));
        assert!(matches!(
            focused_ctrl,
            Err(AutomationError::UiaCancelled(_))
        ));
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
    }
}
