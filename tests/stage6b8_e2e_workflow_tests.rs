mod common;

use common::{MockPlatform, RecordedCall, build_test_registry, default_test_config};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use vca::automation::controls::{
    EditableControlValidator, EditableResolution, EditableTargetSelector,
};
use vca::automation::platform::{
    AutomationError, EditableControlInfo, InteractiveControlInfo, LaunchResult, PlatformAutomation,
    PlatformCapabilities, UiAutomationBackend, UiaPatternAction, UiaPatternOutcome,
    UiaPatternSupport, UiaSearchOptions, WindowInfo, WindowQuery,
};
use vca::automation::readiness::WindowReadinessTracker;
use vca::browser::{
    BrowserController, BrowserKind, BrowserTargetIdentity, CdpTransport, MockCdpTransport,
};
use vca::config::ReasoningConfig;
use vca::conversation::{AiDestination, ConversationMode};
use vca::execution::action::{ActionKind, ExecutionLifecycle, KeyChord, TaskId};
use vca::execution::cancellation::{CancellationController, TaskToken};
use vca::execution::result::TaskReport;
use vca::execution::workflow::WorkflowState;
use vca::planner::VcaSession;
use vca::reasoning::{
    ActionProposal, ProposalStatus, ProposedAction, ProposedActionKind, ProposedArguments,
    ReasoningCandidate, ReasoningContext, ReasoningError, ReasoningFuture, ReasoningHealth,
    ReasoningProvider, ReasoningRequest, ReasoningResponse, ReasoningTelemetry,
};

fn report_ok(report: &TaskReport) -> bool {
    !report.cancelled
        && report.blocked_reason.is_none()
        && report.confirmation_prompt.is_none()
        && !report.outcomes.is_empty()
        && report.outcomes.iter().all(|o| o.is_completed())
}

struct StatefulDesktopPlatform {
    inner: Arc<MockPlatform>,
    launch_delay_polls_before_window: AtomicUsize,
    launch_poll_count: AtomicUsize,
    fail_launch_app_substring: Mutex<Option<String>>,
    uia_controls: Mutex<Vec<InteractiveControlInfo>>,
    submit_ready_after_polls: AtomicUsize,
    submit_poll_count: AtomicUsize,
    steal_foreground_on_next_type: AtomicBool,
    drop_target_window_on_next_type: AtomicBool,
}

impl StatefulDesktopPlatform {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: MockPlatform::new(),
            launch_delay_polls_before_window: AtomicUsize::new(0),
            launch_poll_count: AtomicUsize::new(0),
            fail_launch_app_substring: Mutex::new(None),
            uia_controls: Mutex::new(Vec::new()),
            submit_ready_after_polls: AtomicUsize::new(0),
            submit_poll_count: AtomicUsize::new(0),
            steal_foreground_on_next_type: AtomicBool::new(false),
            drop_target_window_on_next_type: AtomicBool::new(false),
        })
    }

    fn seed_antigravity_controls(&self, hwnd: isize, pid: u32, submit_enabled_after_polls: usize) {
        self.submit_ready_after_polls
            .store(submit_enabled_after_polls, Ordering::SeqCst);
        self.submit_poll_count.store(0, Ordering::SeqCst);
        let prompt = InteractiveControlInfo {
            name: "Ask anything prompt".to_string(),
            automation_id: "antigravity-prompt-input".to_string(),
            control_type: "Edit".to_string(),
            class_name: "Chrome_WidgetWin_1".to_string(),
            is_enabled: true,
            is_offscreen: false,
            is_keyboard_focusable: true,
            has_keyboard_focus: false,
            is_read_only: false,
            is_password: false,
            supports_text_or_value: true,
            is_dialog_child: false,
            dialog_title: None,
            patterns: UiaPatternSupport {
                value: true,
                text: true,
                keyboard_focus: true,
                ..UiaPatternSupport::default()
            },
            selection_state: None,
            toggle_state: None,
            expand_state: None,
            bounding_rect: None,
            hwnd,
            pid,
            runtime_id: vec![hwnd as i32, 1],
        };
        let submit = InteractiveControlInfo {
            name: "Submit".to_string(),
            automation_id: "antigravity-submit-btn".to_string(),
            control_type: "Button".to_string(),
            class_name: "Chrome_WidgetWin_1".to_string(),
            is_enabled: submit_enabled_after_polls == 0,
            is_offscreen: false,
            is_keyboard_focusable: true,
            has_keyboard_focus: false,
            is_read_only: false,
            is_password: false,
            supports_text_or_value: false,
            is_dialog_child: false,
            dialog_title: None,
            patterns: UiaPatternSupport {
                invoke: true,
                keyboard_focus: true,
                ..UiaPatternSupport::default()
            },
            selection_state: None,
            toggle_state: None,
            expand_state: None,
            bounding_rect: None,
            hwnd,
            pid,
            runtime_id: vec![hwnd as i32, 2],
        };
        let mut guard = self.uia_controls.lock().unwrap();
        guard.retain(|c| c.hwnd != hwnd);
        guard.push(prompt);
        guard.push(submit);
    }

    fn seed_notepad_control(&self, hwnd: isize, pid: u32) {
        let edit = InteractiveControlInfo {
            name: "Text Editor".to_string(),
            automation_id: "RichEditD2DPT".to_string(),
            control_type: "Document".to_string(),
            class_name: "RichEditD2DPT".to_string(),
            is_enabled: true,
            is_offscreen: false,
            is_keyboard_focusable: true,
            has_keyboard_focus: true,
            is_read_only: false,
            is_password: false,
            supports_text_or_value: true,
            is_dialog_child: false,
            dialog_title: None,
            patterns: UiaPatternSupport {
                value: true,
                text: true,
                keyboard_focus: true,
                ..UiaPatternSupport::default()
            },
            selection_state: None,
            toggle_state: None,
            expand_state: None,
            bounding_rect: None,
            hwnd,
            pid,
            runtime_id: vec![hwnd as i32, 10],
        };
        let mut guard = self.uia_controls.lock().unwrap();
        guard.retain(|c| c.hwnd != hwnd);
        guard.push(edit);
    }
}

impl UiAutomationBackend for StatefulDesktopPlatform {
    fn discover_editable_controls(
        &self,
        hwnd: isize,
        _options: &UiaSearchOptions,
        token: Option<&TaskToken>,
    ) -> Result<Vec<EditableControlInfo>, AutomationError> {
        if token.is_some_and(TaskToken::is_stale) {
            return Err(AutomationError::UiaCancelled(
                "UIA editable control discovery cancelled".to_string(),
            ));
        }
        let controls = self.uia_controls.lock().unwrap();
        Ok(controls
            .iter()
            .filter(|c| c.hwnd == hwnd && c.supports_text_or_value)
            .map(|c| EditableControlInfo {
                name: c.name.clone(),
                automation_id: c.automation_id.clone(),
                control_type: c.control_type.clone(),
                class_name: c.class_name.clone(),
                is_enabled: c.is_enabled,
                is_offscreen: c.is_offscreen,
                is_keyboard_focusable: c.is_keyboard_focusable,
                has_keyboard_focus: c.has_keyboard_focus,
                is_read_only: c.is_read_only,
                is_password: c.is_password,
                supports_text_or_value: c.supports_text_or_value,
                hwnd: c.hwnd,
                pid: c.pid,
                runtime_id: c.runtime_id.clone(),
            })
            .collect())
    }

    fn focused_control(
        &self,
        hwnd: isize,
        options: &UiaSearchOptions,
        token: Option<&TaskToken>,
    ) -> Result<Option<EditableControlInfo>, AutomationError> {
        Ok(self
            .discover_editable_controls(hwnd, options, token)?
            .into_iter()
            .find(|c| c.has_keyboard_focus))
    }

    fn focus_control(
        &self,
        control: &EditableControlInfo,
        _options: &UiaSearchOptions,
        token: Option<&TaskToken>,
    ) -> Result<EditableControlInfo, AutomationError> {
        if token.is_some_and(TaskToken::is_stale) {
            return Err(AutomationError::UiaCancelled(
                "UIA focus_control cancelled".to_string(),
            ));
        }
        let mut controls = self.uia_controls.lock().unwrap();
        for c in controls.iter_mut() {
            c.has_keyboard_focus = c.automation_id == control.automation_id;
        }
        let mut focused = control.clone();
        focused.has_keyboard_focus = true;
        Ok(focused)
    }

    fn discover_interactive_controls(
        &self,
        hwnd: isize,
        _options: &UiaSearchOptions,
        token: Option<&TaskToken>,
    ) -> Result<Vec<InteractiveControlInfo>, AutomationError> {
        if token.is_some_and(TaskToken::is_stale) {
            return Err(AutomationError::UiaCancelled(
                "UIA interactive control discovery cancelled".to_string(),
            ));
        }
        let needed = self.submit_ready_after_polls.load(Ordering::SeqCst);
        let count = self.submit_poll_count.fetch_add(1, Ordering::SeqCst) + 1;
        let mut controls = self.uia_controls.lock().unwrap();
        for c in controls.iter_mut() {
            if c.automation_id == "antigravity-submit-btn" && count >= needed {
                c.is_enabled = true;
            }
        }
        Ok(controls
            .iter()
            .filter(|c| c.hwnd == hwnd)
            .cloned()
            .collect())
    }

    fn revalidate_interactive_control(
        &self,
        control: &InteractiveControlInfo,
        options: &UiaSearchOptions,
        token: Option<&TaskToken>,
    ) -> Result<InteractiveControlInfo, AutomationError> {
        let list = self.discover_interactive_controls(control.hwnd, options, token)?;
        list.into_iter()
            .find(|c| c.runtime_id == control.runtime_id)
            .ok_or_else(|| AutomationError::ControlNotEditable {
                control: control.name.clone(),
                reason: "control vanished before revalidation".to_string(),
            })
    }

    fn execute_pattern_action(
        &self,
        control: &InteractiveControlInfo,
        action: &UiaPatternAction,
        options: &UiaSearchOptions,
        token: Option<&TaskToken>,
    ) -> Result<UiaPatternOutcome, AutomationError> {
        let fresh = self.revalidate_interactive_control(control, options, token)?;
        if !fresh.is_enabled {
            return Err(AutomationError::ControlNotEditable {
                control: fresh.name.clone(),
                reason: "control disabled".to_string(),
            });
        }
        Ok(UiaPatternOutcome {
            updated_control: fresh,
            detail: format!("executed {action:?}"),
            verified: true,
        })
    }
}

impl PlatformAutomation for StatefulDesktopPlatform {
    fn capabilities(&self) -> PlatformCapabilities {
        self.inner.capabilities()
    }

    fn uia_backend(&self) -> Option<&dyn UiAutomationBackend> {
        Some(self)
    }

    fn launch_application(
        &self,
        executable: &Path,
        args: &[String],
    ) -> Result<LaunchResult, AutomationError> {
        if let Some(sub) = self.fail_launch_app_substring.lock().unwrap().as_ref()
            && executable
                .to_string_lossy()
                .to_ascii_lowercase()
                .contains(&sub.to_ascii_lowercase())
        {
            return Err(AutomationError::NativeFailure {
                op: "launch_application",
                detail: format!("simulated launch failure for {}", executable.display()),
            });
        }

        let delay = self.launch_delay_polls_before_window.load(Ordering::SeqCst);
        if delay > 0 {
            self.inner.calls.lock().unwrap().push(RecordedCall::Launch {
                exe: executable.to_path_buf(),
                args: args.to_vec(),
            });
            return Ok(LaunchResult {
                pid: Some(4201),
                launched_target: executable.to_path_buf(),
            });
        }

        self.inner.launch_application(executable, args)
    }

    fn open_folder(&self, path: &Path) -> Result<(), AutomationError> {
        self.inner.open_folder(path)
    }

    fn open_file(&self, path: &Path) -> Result<(), AutomationError> {
        self.inner.open_file(path)
    }

    fn enumerate_windows(&self) -> Result<Vec<WindowInfo>, AutomationError> {
        let delay = self.launch_delay_polls_before_window.load(Ordering::SeqCst);
        if delay > 0 {
            let poll = self.launch_poll_count.fetch_add(1, Ordering::SeqCst) + 1;
            if poll >= delay {
                self.launch_delay_polls_before_window
                    .store(0, Ordering::SeqCst);
                let win = WindowInfo {
                    hwnd: 2000,
                    pid: 4201,
                    process_name: "Antigravity IDE.exe".to_string(),
                    exe_path: Some(PathBuf::from(r"C:\MockApps\Antigravity IDE.exe")),
                    title: "Antigravity IDE".to_string(),
                    class_name: "Chrome_WidgetWin_1".to_string(),
                    is_visible: true,
                    is_minimized: false,
                    is_elevated: false,
                };
                self.inner.add_window(win);
            }
        }
        self.inner.enumerate_windows()
    }

    fn foreground_window(&self) -> Result<Option<WindowInfo>, AutomationError> {
        self.inner.foreground_window()
    }

    fn focus_window(&self, hwnd: isize) -> Result<WindowInfo, AutomationError> {
        self.inner.focus_window(hwnd)
    }

    fn close_window(&self, hwnd: isize) -> Result<(), AutomationError> {
        self.inner.close_window(hwnd)
    }

    fn type_text(
        &self,
        text: &str,
        expected_target: Option<&WindowQuery>,
    ) -> Result<(), AutomationError> {
        if self
            .drop_target_window_on_next_type
            .swap(false, Ordering::SeqCst)
        {
            self.inner.windows.lock().unwrap().clear();
            *self.inner.foreground.lock().unwrap() = None;
        } else if self
            .steal_foreground_on_next_type
            .swap(false, Ordering::SeqCst)
        {
            self.inner.add_window(WindowInfo {
                hwnd: 9999,
                pid: 9999,
                process_name: "outlook.exe".to_string(),
                exe_path: None,
                title: "Email Security Inbox".to_string(),
                class_name: "rctrl_renwnd32".to_string(),
                is_visible: true,
                is_minimized: false,
                is_elevated: false,
            });
        }
        self.inner.type_text(text, expected_target)
    }

    fn press_key(
        &self,
        chord: &KeyChord,
        expected_target: Option<&WindowQuery>,
    ) -> Result<(), AutomationError> {
        self.inner.press_key(chord, expected_target)
    }
}

fn configure_stateful_cdp_transport() -> Arc<MockCdpTransport> {
    let transport = Arc::new(MockCdpTransport::new());
    let tabs = Arc::new(Mutex::new(vec![
        json!({
            "targetId": "tab-gemini",
            "type": "page",
            "title": "Gemini",
            "url": "https://gemini.google.com/app",
            "attached": true
        }),
        json!({
            "targetId": "tab-github",
            "type": "page",
            "title": "GitHub Repository",
            "url": "https://github.com/trending",
            "attached": false
        }),
    ]));
    let active_tab = Arc::new(Mutex::new("tab-gemini".to_string()));
    let dynamic_poll_count = Arc::new(AtomicUsize::new(0));

    let tabs_c = Arc::clone(&tabs);
    let active_c = Arc::clone(&active_tab);
    let polls_c = Arc::clone(&dynamic_poll_count);

    let tabs_d = Arc::clone(&tabs);
    let active_d = Arc::clone(&active_tab);

    transport.set_handler(move |_sid, method, params| match method {
        "Target.getTargets" => {
            let list = tabs_c.lock().unwrap().clone();
            Ok(json!({ "targetInfos": list }))
        }
        "Target.attachToTarget" => {
            let id = params
                .get("targetId")
                .and_then(|v| v.as_str())
                .unwrap_or("tab-gemini");
            *active_c.lock().unwrap() = id.to_string();
            Ok(json!({ "sessionId": format!("sess-{id}") }))
        }
        "Target.activateTarget" => {
            let id = params
                .get("targetId")
                .and_then(|v| v.as_str())
                .unwrap_or("tab-gemini");
            *active_c.lock().unwrap() = id.to_string();
            Ok(json!({}))
        }
        "Page.navigate" => {
            let url = params
                .get("url")
                .and_then(|v| v.as_str())
                .unwrap_or("https://example.com");
            let act = active_c.lock().unwrap().clone();
            let mut list = tabs_c.lock().unwrap();
            for t in list.iter_mut() {
                if t.get("targetId").and_then(|v| v.as_str()) == Some(act.as_str()) {
                    t["url"] = json!(url);
                }
            }
            Ok(json!({ "frameId": "main" }))
        }
        "Page.getNavigationHistory" => {
            let act = active_c.lock().unwrap().clone();
            let list = tabs_c.lock().unwrap();
            let url = list
                .iter()
                .find(|t| t.get("targetId").and_then(|v| v.as_str()) == Some(act.as_str()))
                .and_then(|t| t.get("url").and_then(|v| v.as_str()))
                .unwrap_or("https://example.com");
            Ok(json!({
                "currentIndex": 0,
                "entries": [{ "id": 1, "url": url, "title": "Loaded Page" }]
            }))
        }
        "Accessibility.getFullAXTree" => {
            let poll = polls_c.fetch_add(1, Ordering::SeqCst) + 1;
            let act = active_d.lock().unwrap().clone();
            let current_url = tabs_d
                .lock()
                .unwrap()
                .iter()
                .find(|t| t.get("targetId").and_then(|v| v.as_str()) == Some(act.as_str()))
                .and_then(|t| t.get("url").and_then(|v| v.as_str()))
                .unwrap_or("")
                .to_string();
            let mut nodes = if current_url.contains("google.com/search") {
                vec![json!({
                    "nodeId": "ax-1",
                    "backendDOMNodeId": 101,
                    "role": { "type": "role", "value": "searchbox" },
                    "name": { "type": "computedString", "value": "Search" },
                    "ignored": false
                })]
            } else {
                vec![json!({
                    "nodeId": "ax-3",
                    "backendDOMNodeId": 103,
                    "role": { "type": "role", "value": "textbox" },
                    "name": { "type": "computedString", "value": "Ask a prompt" },
                    "ignored": false
                })]
            };
            if poll >= 2 {
                nodes.push(json!({
                    "nodeId": "ax-2",
                    "backendDOMNodeId": 102,
                    "role": { "type": "role", "value": "button" },
                    "name": { "type": "computedString", "value": "Dynamic Submit" },
                    "ignored": false
                }));
            }
            Ok(json!({ "nodes": nodes }))
        }
        "DOM.getDocument" => {
            let act = active_d.lock().unwrap().clone();
            let current_url = tabs_d
                .lock()
                .unwrap()
                .iter()
                .find(|t| t.get("targetId").and_then(|v| v.as_str()) == Some(act.as_str()))
                .and_then(|t| t.get("url").and_then(|v| v.as_str()))
                .unwrap_or("https://gemini.google.com/app")
                .to_string();
            let input_node = if current_url.contains("google.com/search") {
                json!({
                    "nodeId": 101,
                    "backendNodeId": 101,
                    "nodeType": 1,
                    "localName": "input",
                    "nodeName": "INPUT",
                    "frameId": "main",
                    "documentURL": current_url,
                    "attributes": ["type", "search", "aria-label", "Search"]
                })
            } else {
                json!({
                    "nodeId": 103,
                    "backendNodeId": 103,
                    "nodeType": 1,
                    "localName": "textarea",
                    "nodeName": "TEXTAREA",
                    "frameId": "main",
                    "documentURL": current_url,
                    "attributes": ["aria-label", "Ask a prompt", "placeholder", "Ask a prompt"]
                })
            };
            Ok(json!({
                "root": {
                    "nodeId": 1,
                    "backendNodeId": 1,
                    "nodeType": 9,
                    "nodeName": "#document",
                    "documentURL": current_url,
                    "frameId": "main",
                    "children": [
                        input_node,
                        {
                            "nodeId": 102,
                            "backendNodeId": 102,
                            "nodeType": 1,
                            "localName": "button",
                            "nodeName": "BUTTON",
                            "frameId": "main",
                            "documentURL": current_url,
                            "attributes": ["aria-label", "Dynamic Submit"]
                        }
                    ]
                }
            }))
        }
        "DOM.focus"
        | "DOM.resolveNode"
        | "DOM.getBoxModel"
        | "Input.insertText"
        | "Input.dispatchMouseEvent"
        | "Input.dispatchKeyEvent"
        | "Runtime.enable"
        | "Page.enable"
        | "DOM.enable"
        | "Accessibility.enable" => Ok(json!({
            "model": { "content": [10.0, 10.0, 110.0, 10.0, 110.0, 40.0, 10.0, 40.0] }
        })),
        _ => Ok(json!({})),
    });

    transport
}

struct FlakyReasoningProvider {
    config: ReasoningConfig,
    fail_next: AtomicBool,
    stall_ms: AtomicUsize,
}

impl FlakyReasoningProvider {
    fn new(fail_next: bool, stall_ms: usize) -> Self {
        Self {
            config: ReasoningConfig {
                enabled: true,
                ..ReasoningConfig::default()
            },
            fail_next: AtomicBool::new(fail_next),
            stall_ms: AtomicUsize::new(stall_ms),
        }
    }
}

impl ReasoningProvider for FlakyReasoningProvider {
    fn config(&self) -> &ReasoningConfig {
        &self.config
    }

    fn health(&self) -> ReasoningFuture<'_, ReasoningHealth> {
        Box::pin(async {
            ReasoningHealth {
                available: !self.fail_next.load(Ordering::SeqCst),
                ready: !self.fail_next.load(Ordering::SeqCst),
                endpoint: Some("http://127.0.0.1:11434".to_string()),
                model_path: None,
                pid: None,
                last_error: None,
            }
        })
    }

    fn warm_up<'a>(
        &'a self,
        _token: &'a TaskToken,
    ) -> ReasoningFuture<'a, Result<(), ReasoningError>> {
        Box::pin(async { Ok(()) })
    }

    fn propose_actions(
        &self,
        request: ReasoningRequest,
    ) -> ReasoningFuture<'_, Result<ReasoningResponse, ReasoningError>> {
        Box::pin(async move {
            let stall = self.stall_ms.load(Ordering::SeqCst);
            if stall > 0 {
                let mut elapsed = 0usize;
                while elapsed < stall {
                    if request.token.is_stale() {
                        return Err(ReasoningError::Cancelled(
                            "cancelled during inference stall".to_string(),
                        ));
                    }
                    tokio::time::sleep(Duration::from_millis(15)).await;
                    elapsed += 15;
                }
            }
            if request.token.is_stale() {
                return Err(ReasoningError::Cancelled("token stale".to_string()));
            }
            if self.fail_next.swap(false, Ordering::SeqCst) {
                return Err(ReasoningError::Transport(
                    "simulated Ollama daemon unavailable".to_string(),
                ));
            }
            let _prompt =
                ReasoningContext::build_user_message(&request.utterance, &request.context);
            let proposal = ActionProposal {
                status: ProposalStatus::Resolved,
                actions: vec![ProposedAction {
                    kind: ProposedActionKind::OpenApplication,
                    target: Some("notepad".to_string()),
                    arguments: ProposedArguments::default(),
                }],
                clarification: None,
            };
            Ok(ReasoningResponse {
                candidate: ReasoningCandidate {
                    proposal,
                    raw_output: r#"{"status":"resolved","actions":[{"kind":"open_application","target":"notepad","arguments":{}}],"clarification":null}"#.to_string(),
                    prompt_tokens: Some(40),
                    completion_tokens: Some(15),
                },
                telemetry: ReasoningTelemetry {
                    cold_start_ms: None,
                    first_token_ms: Some(12.0),
                    total_ms: 25.0,
                    prompt_tokens: Some(40),
                    completion_tokens: Some(15),
                },
            })
        })
    }

    fn shutdown(&self) -> ReasoningFuture<'_, Result<(), ReasoningError>> {
        Box::pin(async { Ok(()) })
    }
}

#[tokio::test]
async fn stage6b8_15_required_desktop_and_browser_e2e_workflows() {
    let temp_project =
        std::env::temp_dir().join(format!("vca-stage6b8-project-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&temp_project);

    let platform = StatefulDesktopPlatform::new();
    let registry = build_test_registry(Some(&temp_project));
    let mut desktop_session = VcaSession::new(
        Arc::clone(&platform),
        default_test_config(),
        registry.clone(),
    );

    // 1. Open Chrome (OS launcher path)
    let r1 = desktop_session
        .handle_utterance("open chrome")
        .await
        .unwrap();
    assert!(report_ok(&r1), "r1 failed: {r1:?}");
    assert_eq!(
        desktop_session.context.active_app.as_deref(),
        Some("chrome")
    );
    assert!(matches!(
        platform.inner.take_calls().as_slice(),
        [RecordedCall::Launch { .. }]
    ));

    // 2. Correct Chrome to Edge
    let r2 = desktop_session
        .handle_utterance("open edge instead")
        .await
        .unwrap();
    assert!(report_ok(&r2), "r2 failed: {r2:?}");
    assert_eq!(desktop_session.context.active_app.as_deref(), Some("edge"));
    assert_eq!(
        desktop_session.context.active_browser.as_deref(),
        Some("edge")
    );

    // 3. Correct an application name (open notepad -> open vs code instead)
    let r3a = desktop_session
        .handle_utterance("open notepad")
        .await
        .unwrap();
    assert!(report_ok(&r3a));
    let r3b = desktop_session
        .handle_utterance("open vs code instead")
        .await
        .unwrap();
    assert!(report_ok(&r3b));
    assert_eq!(
        desktop_session.context.active_app.as_deref(),
        Some("vscode")
    );

    // 5. Open configured project directory
    let _ = platform.inner.take_calls();
    let r5 = desktop_session
        .handle_utterance("open my bharat billing project")
        .await
        .unwrap();
    assert!(report_ok(&r5));
    assert!(matches!(
        platform.inner.take_calls().as_slice(),
        [RecordedCall::OpenFolder(p)] if p == &temp_project
    ));

    // 6. Launch an IDE & 7. Wait for IDE readiness (delayed window creation)
    platform
        .launch_delay_polls_before_window
        .store(2, Ordering::SeqCst);
    let r6 = desktop_session
        .handle_utterance("open antigravity")
        .await
        .unwrap();
    assert!(report_ok(&r6));
    let wait_cancel = CancellationController::new();
    let wait_tok = wait_cancel.begin_task(None);
    let ide_query = desktop_session
        .registry
        .get_app("antigravity")
        .unwrap()
        .to_window_query(Some(4201));
    let readiness = WindowReadinessTracker::wait_for_ready_and_focus(
        platform.as_ref(),
        &ide_query,
        2_000,
        25,
        &wait_tok,
    )
    .await
    .unwrap();
    assert_eq!(readiness.window.process_name, "Antigravity IDE.exe");
    let ide_hwnd = readiness.window.hwnd;
    let ide_pid = readiness.window.pid;

    // 8. Enter text into a verified prompt & 9. Wait for a submit control
    platform.seed_antigravity_controls(ide_hwnd, ide_pid, 2);
    let uia = platform.uia_backend().unwrap();
    let editable = uia
        .discover_editable_controls(ide_hwnd, &UiaSearchOptions::for_ide(), Some(&wait_tok))
        .unwrap();
    let selector = EditableTargetSelector {
        app_id: "antigravity".to_string(),
        label_hint: None,
        prefer_focused: false,
        allow_password_fields: false,
    };
    let validated = EditableControlValidator::resolve_candidates(&editable, &selector).unwrap();
    let focused = match validated {
        EditableResolution::Selected(c) => uia
            .focus_control(&c, &UiaSearchOptions::for_ide(), Some(&wait_tok))
            .unwrap(),
        other => panic!("expected unique Antigravity prompt control, got {other:?}"),
    };
    assert!(focused.has_keyboard_focus);

    let submit_ctrl = loop {
        let ctrls = uia
            .discover_interactive_controls(ide_hwnd, &UiaSearchOptions::for_ide(), Some(&wait_tok))
            .unwrap();
        let sub = ctrls
            .into_iter()
            .find(|c| c.automation_id == "antigravity-submit-btn")
            .unwrap();
        if sub.is_enabled {
            break sub;
        }
    };
    assert!(submit_ctrl.is_enabled);

    // 10. Enter text without auto-submitting, then submit ONLY after explicit instruction
    let _ = platform.inner.take_calls();
    let r10_type = desktop_session
        .handle_utterance("open antigravity and type build the billing dashboard")
        .await
        .unwrap();
    assert!(report_ok(&r10_type), "r10_type failed: {r10_type:?}");
    let typed_calls = platform.inner.take_calls();
    assert!(
        typed_calls
            .iter()
            .any(|c| matches!(c, RecordedCall::TypeText(t) if t == "build the billing dashboard")),
        "expected prompt text typed: {typed_calls:?}"
    );
    assert!(
        !typed_calls
            .iter()
            .any(|c| matches!(c, RecordedCall::PressKey(k) if k.contains("Enter"))),
        "must NEVER auto-submit without explicit user instruction: {typed_calls:?}"
    );

    let r10_submit = desktop_session.handle_utterance("submit").await.unwrap();
    assert!(desktop_session.has_pending_confirmation() || report_ok(&r10_submit));
    if desktop_session.has_pending_confirmation() {
        let tok = desktop_session.pending_confirmation_token().unwrap();
        let conf_res = desktop_session
            .authorize_confirmation_with_token("yes", &tok)
            .await
            .unwrap();
        assert!(report_ok(&conf_res));
        assert!(
            platform
                .inner
                .take_calls()
                .iter()
                .any(|c| matches!(c, RecordedCall::PressKey(_)))
        );
    }

    // 14. Cancel an active workflow cleanly & 15b. Recover after failing reasoning provider
    let (wf_plan, _) = desktop_session.workflows.begin_workflow(
        "open chrome and search rust",
        vec![
            ActionKind::OpenApplication {
                app_id: "chrome".to_string(),
                args: Vec::new(),
            },
            ActionKind::SearchWeb {
                query: "rust".to_string(),
                browser_id: "chrome".to_string(),
            },
        ],
        true,
        &desktop_session.cancellation,
    );
    let r14 = desktop_session.handle_utterance("stop").await.unwrap();
    assert!(r14.cancelled);
    let entry = desktop_session
        .workflows
        .history()
        .iter()
        .rev()
        .find(|e| e.workflow_id == wf_plan.id)
        .unwrap();
    assert_eq!(entry.state, WorkflowState::Cancelled);

    let flaky_provider = Arc::new(FlakyReasoningProvider::new(true, 0));
    desktop_session.set_reasoning_provider(Some(flaky_provider));
    let det_during_fail = desktop_session
        .handle_utterance("open chrome")
        .await
        .unwrap();
    assert!(report_ok(&det_during_fail));

    // Browser workflows (4, 11, 12, 13, 15a) via BrowserController + stateful CDP transport
    let cdp_transport = configure_stateful_cdp_transport();
    let browser = Arc::new(BrowserController::for_transport(
        BrowserKind::Chrome,
        Arc::clone(&cdp_transport) as Arc<dyn CdpTransport>,
        BrowserTargetIdentity {
            target_id: "tab-gemini".to_string(),
            session_id: Some("sess-tab-gemini".to_string()),
            origin: "https://gemini.google.com".to_string(),
            url: "https://gemini.google.com/app".to_string(),
            title: "Gemini".to_string(),
        },
        Some("sess-tab-gemini".to_string()),
        Duration::from_secs(2),
    ));
    let mut browser_session = VcaSession::new_with_browser(
        Arc::clone(&platform),
        default_test_config(),
        registry,
        Arc::clone(&browser),
    );

    // 4. Search for a topic
    let r4 = browser_session
        .handle_utterance("search for today's gold price")
        .await
        .unwrap();
    assert!(report_ok(&r4), "r4 failed: {r4:?}");
    assert_eq!(
        browser_session.context.active_query.as_deref(),
        Some("today's gold price")
    );

    // 11. Switch Gemini to ChatGPT
    let r11a = browser_session
        .handle_utterance("ask gemini today's gold price")
        .await
        .unwrap();
    assert!(report_ok(&r11a), "r11a failed: {r11a:?}");
    assert_eq!(
        browser_session.context.active_destination,
        Some(AiDestination::Gemini)
    );
    let r11b = browser_session
        .handle_utterance("open chatgpt instead")
        .await
        .unwrap();
    assert!(report_ok(&r11b), "r11b failed: {r11b:?}");
    assert_eq!(
        browser_session.context.active_destination,
        Some(AiDestination::ChatGpt)
    );
    assert_eq!(
        browser_session.context.active_query.as_deref(),
        Some("today's gold price")
    );

    // 12. Switch browser tabs
    let r12 = browser_session
        .handle_utterance("switch tab to GitHub")
        .await
        .unwrap();
    assert!(report_ok(&r12), "r12 failed: {r12:?}");
    let snap = browser.session_snapshot().await.unwrap();
    assert_eq!(snap.active_tab_id.as_deref(), Some("tab-github"));

    // 13. Discover dynamic page elements (appears on 2nd poll of AX tree)
    let found_dynamic = browser
        .wait_for_element("Dynamic Submit", 2_000, &wait_tok)
        .await
        .unwrap();
    assert_eq!(
        found_dynamic
            .matched_element
            .as_ref()
            .map(|e| e.name.as_str()),
        Some("Dynamic Submit")
    );

    // 15a. Recover from browser disconnect
    cdp_transport.set_state(vca::browser::BrowserConnectionState::Disconnected);
    assert!(browser.read_page(500, &wait_tok).await.is_err());
    cdp_transport.set_state(vca::browser::BrowserConnectionState::Connected);
    assert!(browser.read_page(500, &wait_tok).await.is_ok());

    let _ = std::fs::remove_dir_all(&temp_project);
}

#[tokio::test]
async fn stage6b8_edge_cases_dictation_failures_foreground_theft_and_cancellations() {
    let platform = StatefulDesktopPlatform::new();
    let registry = build_test_registry(None);
    let mut session = VcaSession::new(Arc::clone(&platform), default_test_config(), registry);

    // Edge 1: Dictation isolation (open notepad first so verified foreground + UIA control exists)
    assert!(report_ok(
        &session.handle_utterance("open notepad").await.unwrap()
    ));
    let np_win = platform.inner.foreground_window().unwrap().unwrap();
    platform.seed_notepad_control(np_win.hwnd, np_win.pid);
    let _ = platform.inner.take_calls();
    let d_on = session.handle_utterance("start dictation").await.unwrap();
    assert!(report_ok(&d_on));
    assert_eq!(session.state_machine.mode(), ConversationMode::Dictation);
    let _ = platform.inner.take_calls();
    let d_cmd = session
        .handle_utterance("open chrome and delete everything")
        .await
        .unwrap();
    assert!(report_ok(&d_cmd), "d_cmd failed: {d_cmd:?}");
    let dict_calls = platform.inner.take_calls();
    assert!(
        dict_calls
            .iter()
            .all(|c| matches!(c, RecordedCall::TypeText(_))),
        "dictation mode must never launch apps or press Enter: {dict_calls:?}"
    );
    let d_off = session.handle_utterance("stop dictation").await.unwrap();
    assert!(report_ok(&d_off));
    assert_ne!(session.state_machine.mode(), ConversationMode::Dictation);

    // Edge 2: Multi-turn corrections (chrome -> edge -> vscode)
    assert!(report_ok(
        &session.handle_utterance("open chrome").await.unwrap()
    ));
    assert!(report_ok(
        &session.handle_utterance("open edge instead").await.unwrap()
    ));
    assert_eq!(session.context.active_app.as_deref(), Some("edge"));
    assert!(report_ok(
        &session
            .handle_utterance("open vscode instead")
            .await
            .unwrap()
    ));
    assert_eq!(session.context.active_app.as_deref(), Some("vscode"));

    // Edge 3: Application launch failure & recovery
    *platform.fail_launch_app_substring.lock().unwrap() = Some("notepad".to_string());
    let fail_res = session.handle_utterance("open notepad").await.unwrap();
    assert!(!report_ok(&fail_res));
    *platform.fail_launch_app_substring.lock().unwrap() = None;
    let rec_res = session.handle_utterance("open notepad").await.unwrap();
    assert!(report_ok(&rec_res));

    // Edge 4: Foreground-window change mid-execution blocks typing
    platform
        .steal_foreground_on_next_type
        .store(true, Ordering::SeqCst);
    let fg_tok = session.cancellation.begin_task(None);
    let fg_fail = session
        .engine
        .execute_plan(
            TaskId(701),
            vec![ActionKind::TypeText {
                text: "sensitive text".to_string(),
                expected_app_id: Some("notepad".to_string()),
            }],
            &session.registry,
            &session.cancellation,
            &fg_tok,
        )
        .await;
    assert!(matches!(
        fg_fail.outcomes[0].record.lifecycle,
        ExecutionLifecycle::Failed { .. }
    ));

    // Edge 5: Target disappearance before typing blocks keystrokes
    let _ = session.handle_utterance("open notepad").await.unwrap();
    platform
        .drop_target_window_on_next_type
        .store(true, Ordering::SeqCst);
    let gone_tok = session.cancellation.begin_task(None);
    let gone_res = session
        .engine
        .execute_plan(
            TaskId(702),
            vec![ActionKind::TypeText {
                text: "orphan typing".to_string(),
                expected_app_id: Some("notepad".to_string()),
            }],
            &session.registry,
            &session.cancellation,
            &gone_tok,
        )
        .await;
    assert!(matches!(
        gone_res.outcomes[0].record.lifecycle,
        ExecutionLifecycle::Failed { .. }
    ));

    // Edge 6: WaitForWindow timeout fails cleanly within bounded time
    let cancel = CancellationController::new();
    let tok = cancel.begin_task(None);
    let missing_query = WindowQuery {
        app_id: "missing_app".to_string(),
        process_names: vec!["never_spawns.exe".to_string()],
        title_contains: Vec::new(),
        pid: None,
    };
    let timeout_res = WindowReadinessTracker::wait_for_ready_and_focus(
        platform.as_ref(),
        &missing_query,
        80,
        20,
        &tok,
    )
    .await;
    assert!(matches!(
        timeout_res,
        Err(AutomationError::WaitTimeout { .. })
    ));

    // Edge 7: Cancellation during LLM inference discards late response
    let slow_provider = Arc::new(FlakyReasoningProvider::new(false, 500));
    let cancel_ctrl = CancellationController::new();
    let inf_tok = cancel_ctrl.begin_task(None);
    let req_tok = inf_tok.clone();
    let cancel_clone = cancel_ctrl.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(30)).await;
        cancel_clone.cancel_active("cancelled during inference");
    });
    let inf_res = slow_provider
        .propose_actions(ReasoningRequest {
            utterance: "do something ambiguous".to_string(),
            context: Default::default(),
            token: req_tok,
            timeout: Duration::from_secs(2),
        })
        .await;
    assert!(matches!(inf_res, Err(ReasoningError::Cancelled(_))));

    // Edge 8: Cancellation during UI Automation aborts cleanly
    let cancel_win = platform
        .inner
        .foreground_window()
        .unwrap()
        .unwrap_or(WindowInfo {
            hwnd: 1000,
            pid: 4200,
            process_name: "notepad.exe".to_string(),
            exe_path: None,
            title: "Notepad".to_string(),
            class_name: "Notepad".to_string(),
            is_visible: true,
            is_minimized: false,
            is_elevated: false,
        });
    platform.seed_antigravity_controls(cancel_win.hwnd, cancel_win.pid, 0);
    let uia_tok = cancel_ctrl.begin_task(None);
    cancel_ctrl.cancel_active("cancelled during UIA");
    let uia_err = platform
        .uia_backend()
        .unwrap()
        .discover_editable_controls(
            cancel_win.hwnd,
            &UiaSearchOptions::for_ide(),
            Some(&uia_tok),
        )
        .unwrap_err();
    assert!(matches!(uia_err, AutomationError::UiaCancelled(_)));
}
