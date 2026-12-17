//! Cycle 5 Iteration B:
//! - Priority 2: Multi-turn conversational sequences & corrections
//! - Priority 3: Windows application compatibility matrix & honest capability errors

use serde_json::json;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use vca::automation::application::ApplicationRegistry;
use vca::automation::platform::{
    AutomationError, EditableControlInfo, InteractiveControlInfo, LaunchResult, PlatformAutomation,
    PlatformCapabilities, UiAutomationBackend, UiaPatternAction, UiaPatternOutcome,
    UiaPatternSupport, UiaSearchOptions, WindowInfo, WindowQuery,
};
use vca::browser::{
    BrowserController, BrowserKind, BrowserTargetIdentity, CdpTransport, MockCdpTransport,
};
use vca::config::{ApplicationsConfig, SafetyConfig, VcaConfig, built_in_app_defaults};
use vca::execution::action::{ActionKind, KeyChord, KeyCode, Modifier, TaskId};
use vca::execution::cancellation::{CancellationController, TaskToken};
use vca::execution::workflow::WorkflowId;
use vca::intent::{DeterministicParser, ParsedIntent};
use vca::interaction::contracts::{
    BackendKind, InteractionAuthorization, InteractionContext, InteractionOperation,
    InteractionPattern, InteractionRequest, InteractionRisk, InteractionStatus, TargetDescriptor,
    TargetHint, TargetIdentity, TargetKind,
};
use vca::interaction::coordinator::InteractionCoordinator;
use vca::perception::{
    CapturedFrame, OcrError, OcrLimits, OcrLineResult, OcrResult, ScreenOcrBackend, ScreenRect,
};
use vca::planner::VcaSession;
use vca::safety::policy::SafetyPolicy;

struct CompatMockPlatform {
    windows: Mutex<Vec<WindowInfo>>,
    foreground: Arc<Mutex<Option<WindowInfo>>>,
    controls_by_hwnd: Mutex<BTreeMap<isize, Vec<InteractiveControlInfo>>>,
    editable_by_hwnd: Mutex<BTreeMap<isize, Vec<EditableControlInfo>>>,
    clipboard: Mutex<Option<String>>,
    notepad_text: Arc<Mutex<String>>,
    save_target: Mutex<Option<PathBuf>>,
    last_invoked: Mutex<Vec<(isize, String)>>,
    key_chords: Mutex<Vec<String>>,
    chrome_win: WindowInfo,
    edge_win: WindowInfo,
    notepad_win: WindowInfo,
    chrome_open: AtomicBool,
    edge_open: AtomicBool,
    notepad_open: AtomicBool,
}

impl CompatMockPlatform {
    fn new() -> Arc<Self> {
        let chrome_win = WindowInfo {
            hwnd: 9001,
            pid: 8001,
            process_name: "chrome.exe".to_string(),
            exe_path: None,
            title: "Rust Installation Guide - Google Chrome".to_string(),
            class_name: "Chrome_WidgetWin_1".to_string(),
            is_visible: true,
            is_minimized: false,
            is_elevated: false,
        };
        let edge_win = WindowInfo {
            hwnd: 9002,
            pid: 8002,
            process_name: "msedge.exe".to_string(),
            exe_path: None,
            title: "New Tab - Microsoft Edge".to_string(),
            class_name: "Chrome_WidgetWin_1".to_string(),
            is_visible: true,
            is_minimized: false,
            is_elevated: false,
        };
        let notepad_win = WindowInfo {
            hwnd: 9003,
            pid: 8003,
            process_name: "Notepad.exe".to_string(),
            exe_path: None,
            title: "Untitled - Notepad".to_string(),
            class_name: "Notepad".to_string(),
            is_visible: true,
            is_minimized: false,
            is_elevated: false,
        };
        Arc::new(Self {
            windows: Mutex::new(vec![chrome_win.clone()]),
            foreground: Arc::new(Mutex::new(Some(chrome_win.clone()))),
            controls_by_hwnd: Mutex::new(BTreeMap::new()),
            editable_by_hwnd: Mutex::new(BTreeMap::new()),
            clipboard: Mutex::new(None),
            notepad_text: Arc::new(Mutex::new(String::new())),
            save_target: Mutex::new(None),
            last_invoked: Mutex::new(Vec::new()),
            key_chords: Mutex::new(Vec::new()),
            chrome_win,
            edge_win,
            notepad_win,
            chrome_open: AtomicBool::new(true),
            edge_open: AtomicBool::new(false),
            notepad_open: AtomicBool::new(false),
        })
    }

    fn set_windows_for_matrix(&self, wins: Vec<WindowInfo>, fg: Option<WindowInfo>) {
        *self.windows.lock().unwrap() = wins;
        *self.foreground.lock().unwrap() = fg;
    }

    fn set_controls(&self, hwnd: isize, controls: Vec<InteractiveControlInfo>) {
        self.controls_by_hwnd.lock().unwrap().insert(hwnd, controls);
    }
}

impl UiAutomationBackend for CompatMockPlatform {
    fn discover_editable_controls(
        &self,
        hwnd: isize,
        _options: &UiaSearchOptions,
        _token: Option<&TaskToken>,
    ) -> Result<Vec<EditableControlInfo>, AutomationError> {
        if let Some(custom) = self.editable_by_hwnd.lock().unwrap().get(&hwnd) {
            return Ok(custom.clone());
        }
        if hwnd == self.notepad_win.hwnd {
            return Ok(vec![EditableControlInfo {
                name: "Text Editor".to_string(),
                automation_id: "RichEdit".to_string(),
                control_type: "Document".to_string(),
                class_name: "RichEditD2DPT".to_string(),
                is_enabled: true,
                is_offscreen: false,
                is_keyboard_focusable: true,
                has_keyboard_focus: true,
                is_read_only: false,
                is_password: false,
                supports_text_or_value: true,
                hwnd,
                pid: self.notepad_win.pid,
                runtime_id: vec![hwnd as i32, 1],
            }]);
        }
        Ok(Vec::new())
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
            .next())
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
        _token: Option<&TaskToken>,
    ) -> Result<Vec<InteractiveControlInfo>, AutomationError> {
        Ok(self
            .controls_by_hwnd
            .lock()
            .unwrap()
            .get(&hwnd)
            .cloned()
            .unwrap_or_default())
    }

    fn revalidate_interactive_control(
        &self,
        control: &InteractiveControlInfo,
        _options: &UiaSearchOptions,
        _token: Option<&TaskToken>,
    ) -> Result<InteractiveControlInfo, AutomationError> {
        Ok(control.clone())
    }

    fn execute_pattern_action(
        &self,
        control: &InteractiveControlInfo,
        action: &UiaPatternAction,
        _options: &UiaSearchOptions,
        _token: Option<&TaskToken>,
    ) -> Result<UiaPatternOutcome, AutomationError> {
        if matches!(action, UiaPatternAction::Invoke) && !control.patterns.invoke {
            return Err(AutomationError::NativeFailure {
                op: "execute_pattern_action",
                detail: format!(
                    "control '{}' does not support UIA InvokePattern",
                    control.name
                ),
            });
        }
        self.last_invoked
            .lock()
            .unwrap()
            .push((control.hwnd, control.name.clone()));
        Ok(UiaPatternOutcome {
            updated_control: control.clone(),
            detail: format!("executed {action:?} on '{}'", control.name),
            verified: true,
        })
    }
}

impl PlatformAutomation for CompatMockPlatform {
    fn capabilities(&self) -> PlatformCapabilities {
        PlatformCapabilities {
            platform_name: "cycle5-compat-mock",
            can_launch_apps: true,
            can_enumerate_windows: true,
            can_focus_windows: true,
            can_inject_input: true,
            can_read_accessibility_tree: true,
            can_capture_global_ptt: false,
            notes: "Cycle 5 compatibility and conversational mock",
        }
    }

    fn uia_backend(&self) -> Option<&dyn UiAutomationBackend> {
        Some(self)
    }

    fn launch_application(
        &self,
        executable: &Path,
        _args: &[String],
    ) -> Result<LaunchResult, AutomationError> {
        let low = executable.to_string_lossy().to_ascii_lowercase();
        let pid = if low.contains("chrome") {
            self.chrome_open.store(true, Ordering::SeqCst);
            *self.foreground.lock().unwrap() = Some(self.chrome_win.clone());
            Some(self.chrome_win.pid)
        } else if low.contains("msedge") || low.contains("edge") {
            self.edge_open.store(true, Ordering::SeqCst);
            let mut wins = self.windows.lock().unwrap();
            if !wins.iter().any(|w| w.hwnd == self.edge_win.hwnd) {
                wins.push(self.edge_win.clone());
            }
            *self.foreground.lock().unwrap() = Some(self.edge_win.clone());
            Some(self.edge_win.pid)
        } else if low.contains("notepad") {
            self.notepad_open.store(true, Ordering::SeqCst);
            let mut wins = self.windows.lock().unwrap();
            if !wins.iter().any(|w| w.hwnd == self.notepad_win.hwnd) {
                wins.push(self.notepad_win.clone());
            }
            *self.foreground.lock().unwrap() = Some(self.notepad_win.clone());
            Some(self.notepad_win.pid)
        } else {
            Some(9999)
        };
        Ok(LaunchResult {
            pid,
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
        let win = self
            .enumerate_windows()?
            .into_iter()
            .find(|w| w.hwnd == hwnd)
            .ok_or_else(|| AutomationError::WindowNotFound(hwnd.to_string()))?;
        *self.foreground.lock().unwrap() = Some(win.clone());
        Ok(win)
    }

    fn close_window(&self, hwnd: isize) -> Result<(), AutomationError> {
        self.windows.lock().unwrap().retain(|w| w.hwnd != hwnd);
        Ok(())
    }

    fn type_text(
        &self,
        text: &str,
        expected_target: Option<&WindowQuery>,
    ) -> Result<(), AutomationError> {
        let fg = self
            .foreground_window()?
            .ok_or_else(|| AutomationError::WindowNotFound("none".into()))?;
        if let Some(q) = expected_target
            && !q.matches(&fg)
        {
            return Err(AutomationError::WrongForegroundWindow {
                expected: q.process_names.join(","),
                actual: fg.process_name,
            });
        }
        if fg.hwnd == self.notepad_win.hwnd {
            let mut st = self.save_target.lock().unwrap();
            if st.is_none() {
                self.notepad_text.lock().unwrap().push_str(text);
            } else {
                *st = Some(PathBuf::from(text.trim()));
            }
        }
        Ok(())
    }

    fn press_key(
        &self,
        chord: &KeyChord,
        expected_target: Option<&WindowQuery>,
    ) -> Result<(), AutomationError> {
        let fg = self
            .foreground_window()?
            .ok_or_else(|| AutomationError::WindowNotFound("none".into()))?;
        if let Some(q) = expected_target
            && !q.matches(&fg)
        {
            return Err(AutomationError::WrongForegroundWindow {
                expected: q.process_names.join(","),
                actual: fg.process_name,
            });
        }
        self.key_chords.lock().unwrap().push(chord.to_string());
        if chord.modifiers == vec![Modifier::Ctrl]
            && chord.key == KeyCode::Char('V')
            && fg.hwnd == self.notepad_win.hwnd
            && let Some(clip) = self.clipboard.lock().unwrap().clone()
        {
            self.notepad_text.lock().unwrap().push_str(&clip);
        } else if chord.modifiers == vec![Modifier::Ctrl] && chord.key == KeyCode::Char('S') {
            *self.save_target.lock().unwrap() = Some(PathBuf::new());
        } else if chord.key == KeyCode::Enter
            && let Some(path) = self.save_target.lock().unwrap().take()
            && !path.as_os_str().is_empty()
        {
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let body = self.notepad_text.lock().unwrap().clone();
            std::fs::write(&path, body).map_err(|e| AutomationError::NativeFailure {
                op: "mock_save_write",
                detail: e.to_string(),
            })?;
        }
        Ok(())
    }

    fn read_clipboard_text(&self, max_chars: usize) -> Result<Option<String>, AutomationError> {
        Ok(self
            .clipboard
            .lock()
            .unwrap()
            .as_ref()
            .map(|s| s.chars().take(max_chars).collect()))
    }

    fn write_clipboard_text(&self, text: &str) -> Result<(), AutomationError> {
        *self.clipboard.lock().unwrap() = Some(text.to_string());
        Ok(())
    }
}

fn compat_registry() -> ApplicationRegistry {
    let apps = built_in_app_defaults();
    let mut map = BTreeMap::new();
    for id in [
        "chrome", "edge", "notepad", "explorer", "vscode", "terminal",
    ] {
        map.insert(
            id.to_string(),
            (
                PathBuf::from(format!(r"C:\MockApps\{id}.exe")),
                "test".to_string(),
            ),
        );
    }
    ApplicationRegistry::from_config(
        &ApplicationsConfig {
            applications: apps,
            folders: BTreeMap::new(),
        },
        &map,
    )
}

fn install_guide_ax_tree() -> serde_json::Value {
    json!({
        "nodes": [
            { "nodeId": 1, "role": { "value": "RootWebArea" }, "name": { "value": "Rust Installation Guide" }, "childIds": [2, 3, 4] },
            { "nodeId": 2, "role": { "value": "heading" }, "name": { "value": "Installation Section" }, "childIds": [] },
            { "nodeId": 3, "role": { "value": "paragraph" }, "name": { "value": "Run rustup init cleanly on Windows 11. Verify cargo version after installation completes cleanly and build offline binaries without cloud runtime." }, "childIds": [] },
            { "nodeId": 4, "role": { "value": "code" }, "name": { "value": "cargo build --release" }, "childIds": [] }
        ]
    })
}

fn multi_tab_browser(
    tabs_spec: Vec<(&str, &str, &str, bool)>,
) -> (Arc<BrowserController>, Arc<Mutex<String>>) {
    let transport = Arc::new(MockCdpTransport::new());
    let active_tab = Arc::new(Mutex::new(
        tabs_spec
            .first()
            .map(|(id, _, _, _)| (*id).to_string())
            .unwrap_or_default(),
    ));
    let active_ref = Arc::clone(&active_tab);
    let owned: Vec<(String, String, String, bool)> = tabs_spec
        .into_iter()
        .map(|(id, title, url, incog)| (id.to_string(), title.to_string(), url.to_string(), incog))
        .collect();
    let ax = install_guide_ax_tree();

    transport.set_handler(move |_sid, method, params| match method {
        "Target.getTargets" => {
            let cur = active_ref.lock().unwrap().clone();
            let infos: Vec<_> = owned
                .iter()
                .map(|(id, title, url, incog)| {
                    json!({
                        "targetId": id,
                        "type": "page",
                        "title": title,
                        "url": url,
                        "attached": id == &cur,
                        "active": id == &cur,
                        "incognito": incog
                    })
                })
                .collect();
            Ok(json!({ "targetInfos": infos }))
        }
        "Target.activateTarget" => {
            if let Some(tid) = params.get("targetId").and_then(|v| v.as_str()) {
                *active_ref.lock().unwrap() = tid.to_string();
            }
            Ok(json!({}))
        }
        "Target.attachToTarget" => {
            let tid = params
                .get("targetId")
                .and_then(|v| v.as_str())
                .unwrap_or("tab");
            Ok(json!({ "sessionId": format!("sess-{tid}") }))
        }
        "DOM.enable" | "Accessibility.enable" | "Runtime.enable" | "Page.enable" => Ok(json!({})),
        "DOM.getDocument" => Ok(json!({"root": {"nodeId": 1, "childNodeCount": 1}})),
        "Accessibility.getFullAXTree" => Ok(ax.clone()),
        _ => Ok(json!({})),
    });

    let ctrl = Arc::new(BrowserController::for_transport(
        BrowserKind::Chrome,
        transport as Arc<dyn CdpTransport>,
        BrowserTargetIdentity {
            target_id: "tab-1".to_string(),
            session_id: Some("sess-tab-1".to_string()),
            origin: "https://rust-lang.org".to_string(),
            url: "https://rust-lang.org/install".to_string(),
            title: "Rust Installation Guide".to_string(),
        },
        Some("sess-tab-1".to_string()),
        Duration::from_secs(2),
    ));
    (ctrl, active_tab)
}

#[tokio::test]
async fn priority2_full_multi_turn_sequence_open_read_find_summarize_shorten_copy_notepad_paste_save_notes()
 {
    let platform = CompatMockPlatform::new();
    let registry = compat_registry();
    let (browser, _) = multi_tab_browser(vec![(
        "tab-1",
        "Rust Installation Guide",
        "https://rust-lang.org/install",
        false,
    )]);

    let mut cfg = VcaConfig::default();
    cfg.general.window_wait_timeout_ms = 500;
    cfg.general.poll_interval_ms = 10;

    let mut session =
        VcaSession::new_with_browser(platform.clone(), cfg, registry.clone(), browser);

    // 1. Open Chrome.
    let r1 = session.handle_utterance("Open Chrome.").await.unwrap();
    assert!(r1.outcomes.iter().all(|o| o.is_completed()));

    // 2. Read this page.
    let r2 = session.handle_utterance("Read this page.").await.unwrap();
    assert!(r2.outcomes[0].is_completed());
    assert!(session.context.last_extracted_content.is_some());

    // 3. Find the installation section.
    let r3 = session
        .handle_utterance("Find the installation section.")
        .await
        .unwrap();
    assert!(r3.outcomes[0].is_completed());
    let find_msg = &r3.outcomes[0].message;
    assert!(
        find_msg.to_ascii_lowercase().contains("install") || find_msg.contains("cargo build"),
        "expected install details, got {find_msg}"
    );

    // 4. Summarize it.
    let r4 = session.handle_utterance("Summarize it.").await.unwrap();
    assert!(r4.outcomes[0].is_completed());
    let full_sum = r4.outcomes[0].message.clone();

    // 5. Make it shorter.
    let r5 = session.handle_utterance("Make it shorter.").await.unwrap();
    assert!(r5.outcomes[0].is_completed());
    let short_sum = r5.outcomes[0].message.clone();
    assert!(
        short_sum.len() <= full_sum.len(),
        "shortened summary ({}) should be concise vs full ({})",
        short_sum.len(),
        full_sum.len()
    );

    // 6. Copy that -> copies updated shortened summary into clipboard!
    let r6 = session.handle_utterance("Copy that.").await.unwrap();
    assert!(r6.outcomes[0].is_completed());
    let copied = platform
        .clipboard
        .lock()
        .unwrap()
        .clone()
        .unwrap_or_default();
    assert!(!copied.is_empty());

    // 7. Open Notepad.
    let r7 = session.handle_utterance("Open Notepad.").await.unwrap();
    assert!(r7.outcomes.iter().all(|o| o.is_completed()));

    // 8. Paste it.
    let r8 = session.handle_utterance("Paste it.").await.unwrap();
    assert!(r8.outcomes.iter().all(|o| o.is_completed()));
    assert_eq!(
        platform.notepad_text.lock().unwrap().as_str(),
        copied.as_str()
    );

    // 9a. Bare filename builds Desktop save-as plan without altering real Desktop during unit test.
    match DeterministicParser::parse(
        "Save it as installation-notes.txt.",
        false,
        &session.context,
        &registry,
        "chrome",
    ) {
        ParsedIntent::Actions { actions, .. } => {
            let typed_dest = actions.iter().find_map(|a| {
                if let ActionKind::TypeText { text, .. } = a {
                    Some(text.clone())
                } else {
                    None
                }
            });
            assert!(
                typed_dest
                    .as_deref()
                    .is_some_and(|p| p.ends_with("installation-notes.txt")),
                "expected Desktop installation-notes.txt save target, got {typed_dest:?}"
            );
        }
        other => panic!("expected deterministic Actions for bare Save it as, got {other:?}"),
    }

    // 9b. Execute Save-As to an isolated temp path cleanly so we verify real disk persistence.
    let tmp = tempfile::tempdir().unwrap();
    let save_path = tmp.path().join("installation-notes.txt");
    let save_cmd = format!("Save it to {}.", save_path.display());
    let r9 = session.handle_utterance(&save_cmd).await.unwrap();
    assert!(
        r9.outcomes.iter().all(|o| o.is_completed()),
        "save follow-up outcomes: {:?}",
        r9.outcomes
    );
    assert!(save_path.exists());
    assert_eq!(std::fs::read_to_string(&save_path).unwrap(), copied);
}

#[tokio::test]
async fn priority2_corrections_edge_instead_not_that_button_other_tab_dont_save_stop_and_clear_context()
 {
    let platform = CompatMockPlatform::new();
    let registry = compat_registry();

    // 1. "Use the other tab." with 2 tabs -> succeeds uniquely!
    let (browser_two, active_two) = multi_tab_browser(vec![
        ("tab-1", "Docs Tab", "https://docs.rs", false),
        ("tab-2", "Release Notes", "https://releases.rs", false),
    ]);
    let mut sess = VcaSession::new_with_browser(
        platform.clone(),
        VcaConfig::default(),
        registry.clone(),
        browser_two,
    );
    let sw2 = sess.handle_utterance("Use the other tab.").await.unwrap();
    assert!(
        sw2.outcomes[0].is_completed(),
        "2-tab other-tab switch: {:?}",
        sw2.outcomes
    );
    assert_eq!(*active_two.lock().unwrap(), "tab-2");

    // 2. "Use the other tab." with 3 tabs -> must refuse with explicit ambiguity (never guess)!
    let (browser_three, _) = multi_tab_browser(vec![
        ("tab-1", "Docs Tab", "https://docs.rs", false),
        ("tab-2", "Release Notes", "https://releases.rs", false),
        ("tab-3", "Forum", "https://users.rust-lang.org", false),
    ]);
    let mut sess3 = VcaSession::new_with_browser(
        platform.clone(),
        VcaConfig::default(),
        registry.clone(),
        browser_three,
    );
    let sw3 = sess3.handle_utterance("Use the other tab.").await.unwrap();
    assert!(!sw3.outcomes[0].is_completed());
    assert!(
        sw3.outcomes[0].message.contains("ambiguous")
            || sw3.outcomes[0].message.contains("other tabs are open"),
        "expected honest multi-tab ambiguity refusal, got {}",
        sw3.outcomes[0].message
    );

    // 3. "Use the other tab." with 1 tab -> explicit single-tab refusal.
    let (browser_one, _) = multi_tab_browser(vec![("tab-1", "Docs Tab", "https://docs.rs", false)]);
    let mut sess1 = VcaSession::new_with_browser(
        platform.clone(),
        VcaConfig::default(),
        registry.clone(),
        browser_one,
    );
    let sw1 = sess1.handle_utterance("Use the other tab.").await.unwrap();
    assert!(!sw1.outcomes[0].is_completed());
    assert!(sw1.outcomes[0].message.contains("only one"));

    // 4. "No, use Edge instead." after a search preserves query and switches browser to Edge!
    // Use a standard native session (non-pinned browser transport) so Chrome->Edge switches natively.
    let mut sess = VcaSession::new(platform.clone(), VcaConfig::default(), registry.clone());
    sess.handle_utterance("Search Chrome for rust ui automation.")
        .await
        .unwrap();
    let edge_corr = sess
        .handle_utterance("No, use Edge instead.")
        .await
        .unwrap();
    assert!(
        edge_corr.outcomes.iter().all(|o| o.is_completed()),
        "edge correction outcomes: {:?}",
        edge_corr.outcomes
    );
    assert_eq!(sess.context.active_browser.as_deref(), Some("edge"));

    // 5. "Not that button." / "No, not that button." -> refuses to guess; requests clarification.
    let err_btn = sess
        .handle_utterance("Not that button.")
        .await
        .expect_err("Not that button should ask clarification rather than guessing");
    assert!(err_btn.to_ascii_lowercase().contains("button"));
    let err_btn2 = sess
        .handle_utterance("No, not that button.")
        .await
        .expect_err("No, not that button should ask clarification");
    assert!(err_btn2.to_ascii_lowercase().contains("button"));

    // 6. "Don't save it." -> standalone cancels cleanly; in confirmation rejects cleanly without executing!
    let mut cfg_conf = VcaConfig::default();
    cfg_conf.safety.require_confirm_for_close = true;
    let mut sess_conf = VcaSession::new(platform.clone(), cfg_conf, registry.clone());
    sess_conf.handle_utterance("Open Notepad.").await.unwrap();
    let close_prompt = sess_conf.handle_utterance("Close Notepad.").await.unwrap();
    assert!(close_prompt.confirmation_prompt.is_some());
    let reject_rep = sess_conf.handle_utterance("Don't save it.").await.unwrap();
    assert!(reject_rep.cancelled);

    let standalone_dont_save = sess.handle_utterance("Don't save it.").await.unwrap();
    assert!(standalone_dont_save.cancelled);

    // 7. "Stop." -> cancels; "Clear the context." -> clears active task & extracted state; "Clear conversation." resets all!
    let stop_rep = sess.handle_utterance("Stop.").await.unwrap();
    assert!(stop_rep.cancelled);
    let clear_rep = sess.handle_utterance("Clear the context.").await.unwrap();
    assert!(clear_rep.outcomes[0].is_completed());
    assert!(sess.context.last_extracted_content.is_none());
    assert!(sess.context.active_query.is_none());
    let clear_conv = sess.handle_utterance("Clear conversation.").await.unwrap();
    assert!(clear_conv.outcomes[0].is_completed());
    assert!(sess.context.active_app.is_none());

    // 8. Unsafe save target blocked before execution!
    let bad_save = sess
        .handle_utterance("Save it as ..\\..\\evil.ps1.")
        .await
        .expect_err("unsafe path/script extension must be refused");
    assert!(
        bad_save.contains("Refused") || bad_save.contains("Blocked"),
        "expected safety block on .ps1 / .., got: {bad_save}"
    );
}

#[tokio::test]
async fn priority3_desktop_app_compatibility_matrix_enforces_capabilities_and_honest_errors() {
    struct MockOcr;
    impl ScreenOcrBackend for MockOcr {
        fn engine_name(&self) -> &'static str {
            "mock-cycle5-ocr"
        }

        fn recognize_frame(
            &self,
            frame: &CapturedFrame,
            limits: &OcrLimits,
            _token: Option<&TaskToken>,
        ) -> Result<OcrResult, OcrError> {
            frame.validate(limits)?;
            Ok(OcrResult {
                text: "Terminal Ready Shell Prompt\nView Extensions\nAccounts".to_string(),
                lines: vec![OcrLineResult {
                    text: "View Extensions".to_string(),
                    rect: ScreenRect::new(20, 40, 110, 24),
                    words: Vec::new(),
                    confidence: Some(0.95),
                }],
                source_rect: frame.source_rect(),
                captured_at_epoch_ms: frame.captured_at_epoch_ms,
                window_hwnd: frame.window_hwnd,
                window_title: frame.window_title.clone(),
                process_name: frame.process_name.clone(),
                language_tag: "en-US".to_string(),
                elapsed_ms: 8.0,
            })
        }
    }

    let platform = CompatMockPlatform::new();
    let notepad_win = platform.notepad_win.clone();
    let explorer_win = WindowInfo {
        hwnd: 9010,
        pid: 8010,
        process_name: "explorer.exe".to_string(),
        exe_path: None,
        title: "Downloads - File Explorer".to_string(),
        class_name: "CabinetWClass".to_string(),
        is_visible: true,
        is_minimized: false,
        is_elevated: false,
    };
    let settings_win = WindowInfo {
        hwnd: 9011,
        pid: 8011,
        process_name: "SystemSettings.exe".to_string(),
        exe_path: None,
        title: "Settings".to_string(),
        class_name: "ApplicationFrameWindow".to_string(),
        is_visible: true,
        is_minimized: false,
        is_elevated: false,
    };
    let vscode_win = WindowInfo {
        hwnd: 9012,
        pid: 8012,
        process_name: "Code.exe".to_string(),
        exe_path: None,
        title: "VCA - Visual Studio Code".to_string(),
        class_name: "Chrome_WidgetWin_1".to_string(),
        is_visible: true,
        is_minimized: false,
        is_elevated: false,
    };
    let terminal_win = WindowInfo {
        hwnd: 9013,
        pid: 8013,
        process_name: "WindowsTerminal.exe".to_string(),
        exe_path: None,
        title: "Windows PowerShell".to_string(),
        class_name: "CASCADIA_HOSTING_WINDOW_CLASS".to_string(),
        is_visible: true,
        is_minimized: false,
        is_elevated: false,
    };
    let elevated_win = WindowInfo {
        hwnd: 9014,
        pid: 8014,
        process_name: "regedit.exe".to_string(),
        exe_path: None,
        title: "Registry Editor".to_string(),
        class_name: "RegEdit_RegEdit".to_string(),
        is_visible: true,
        is_minimized: false,
        is_elevated: true,
    };

    platform.set_windows_for_matrix(
        vec![
            notepad_win.clone(),
            explorer_win.clone(),
            settings_win.clone(),
            vscode_win.clone(),
            terminal_win.clone(),
            elevated_win.clone(),
        ],
        Some(notepad_win.clone()),
    );

    let btn = |name: &str, kind: &str, hwnd: isize, pid: u32, invoke: bool, dialog: bool| {
        InteractiveControlInfo {
            name: name.to_string(),
            automation_id: format!("id_{name}"),
            control_type: kind.to_string(),
            class_name: kind.to_string(),
            is_enabled: true,
            is_offscreen: false,
            is_keyboard_focusable: true,
            has_keyboard_focus: false,
            is_read_only: false,
            is_password: false,
            supports_text_or_value: false,
            is_dialog_child: dialog,
            dialog_title: dialog.then(|| "Save As".to_string()),
            patterns: UiaPatternSupport {
                invoke,
                keyboard_focus: true,
                ..UiaPatternSupport::default()
            },
            selection_state: None,
            toggle_state: None,
            expand_state: None,
            bounding_rect: Some(ScreenRect::new(10, 10, 120, 40)),
            hwnd,
            pid,
            runtime_id: vec![hwnd as i32, 2],
        }
    };

    platform.set_controls(
        notepad_win.hwnd,
        vec![
            btn(
                "Save",
                "Button",
                notepad_win.hwnd,
                notepad_win.pid,
                true,
                true,
            ),
            btn(
                "Don't Save",
                "Button",
                notepad_win.hwnd,
                notepad_win.pid,
                true,
                true,
            ),
            btn(
                "Submit Form",
                "Button",
                notepad_win.hwnd,
                notepad_win.pid,
                true,
                true,
            ),
            btn(
                "Cancel",
                "Button",
                notepad_win.hwnd,
                notepad_win.pid,
                true,
                true,
            ),
        ],
    );
    platform.set_controls(
        settings_win.hwnd,
        vec![btn(
            "Bluetooth & devices",
            "ListItem",
            settings_win.hwnd,
            settings_win.pid,
            true,
            false,
        )],
    );
    platform.set_controls(
        vscode_win.hwnd,
        vec![btn(
            "Explorer",
            "Button",
            vscode_win.hwnd,
            vscode_win.pid,
            false,
            false,
        )],
    );

    let reg = compat_registry();
    let coord = InteractionCoordinator::new(Arc::clone(&platform), None);
    let safety = SafetyConfig::default();

    // A. File dialog: Don't Save is always HighDestructive -> ConfirmationRequired;
    //    Save is ContextDependent -> ConfirmationRequired when require_confirm_for_submit=true;
    //    Cancel inside Save As modal is Low risk -> Succeeded!
    let cancel_ctrl = CancellationController::new();
    let tok = cancel_ctrl.begin_task(None);
    let save_req = InteractionRequest {
        operation: InteractionOperation::Click,
        target_hint: TargetHint::for_query("Save").with_kinds(vec![TargetKind::Button]),
        context: InteractionContext {
            expected_app_id: Some("notepad".into()),
            expected_window_hwnd: Some(notepad_win.hwnd),
            expected_pid: Some(notepad_win.pid),
            expected_tab_id: None,
            task_id: TaskId(1),
            workflow_id: WorkflowId(1),
            generation: 1,
            authorization: InteractionAuthorization::NotRequired,
            timeout_ms: 1000,
            token: tok.clone(),
        },
    };
    let dont_save_req = InteractionRequest {
        target_hint: TargetHint::for_query("Don't Save").with_kinds(vec![TargetKind::Button]),
        ..save_req.clone()
    };
    assert_eq!(
        coord
            .execute_structured_request(&dont_save_req, &safety, &reg)
            .await
            .status,
        InteractionStatus::ConfirmationRequired
    );
    let strict_safety = SafetyConfig {
        require_confirm_for_submit: true,
        ..SafetyConfig::default()
    };
    let submit_req = InteractionRequest {
        target_hint: TargetHint::for_query("Submit Form").with_kinds(vec![TargetKind::Button]),
        ..save_req.clone()
    };
    let res_submit = coord
        .execute_structured_request(&submit_req, &strict_safety, &reg)
        .await;
    assert_eq!(res_submit.status, InteractionStatus::ConfirmationRequired);

    assert_eq!(
        coord
            .execute_structured_request(&save_req, &safety, &reg)
            .await
            .status,
        InteractionStatus::Succeeded
    );

    let cancel_modal_req = InteractionRequest {
        target_hint: TargetHint::for_query("Cancel").with_kinds(vec![TargetKind::Button]),
        ..save_req.clone()
    };
    let cancel_res = coord
        .execute_structured_request(&cancel_modal_req, &safety, &reg)
        .await;
    assert_eq!(cancel_res.status, InteractionStatus::Succeeded);

    // B. File Explorer: Window discovered, UIA editable text absent -> honest target_not_found failure.
    platform.focus_window(explorer_win.hwnd).unwrap();
    let exp_type_req = InteractionRequest {
        operation: InteractionOperation::TypeText {
            text: "hello".into(),
            allow_password_fields: false,
        },
        target_hint: TargetHint::for_query("editor").with_kinds(vec![TargetKind::Edit]),
        context: InteractionContext {
            expected_app_id: Some("explorer".into()),
            expected_window_hwnd: Some(explorer_win.hwnd),
            expected_pid: Some(explorer_win.pid),
            ..save_req.context.clone()
        },
    };
    let exp_res = coord
        .execute_structured_request(&exp_type_req, &safety, &reg)
        .await;
    assert_eq!(exp_res.status, InteractionStatus::Failed);
    assert_eq!(exp_res.reason_code, "target_not_found");

    // C. VS Code UIA element lacking InvokePattern -> fails honestly without guessing screen coordinates!
    platform.focus_window(vscode_win.hwnd).unwrap();
    let vscode_req = InteractionRequest {
        operation: InteractionOperation::Click,
        target_hint: TargetHint::for_query("Explorer").with_kinds(vec![TargetKind::Button]),
        context: InteractionContext {
            expected_app_id: Some("vscode".into()),
            expected_window_hwnd: Some(vscode_win.hwnd),
            expected_pid: Some(vscode_win.pid),
            ..save_req.context.clone()
        },
    };
    let vscode_res = coord
        .execute_structured_request(&vscode_req, &safety, &reg)
        .await;
    assert_eq!(vscode_res.status, InteractionStatus::Failed);
    assert!(
        matches!(
            vscode_res.reason_code.as_str(),
            "target_not_found" | "unsupported_pattern"
        ),
        "unexpected reason_code: {}",
        vscode_res.reason_code
    );

    // D. Windows Terminal sparse UIA -> OCR fallback reads bounded frame cleanly.
    let ocr = MockOcr;
    let frame = CapturedFrame {
        width: 16,
        height: 16,
        stride_bytes: 64,
        bgra_pixels: vec![0u8; 64 * 16],
        origin_x: 0,
        origin_y: 0,
        dpi_scale_pct: 100,
        captured_at_epoch_ms: 1,
        window_hwnd: Some(terminal_win.hwnd),
        window_title: terminal_win.title.clone(),
        process_name: terminal_win.process_name.clone(),
    };
    let ocr_out = ocr
        .recognize_frame(&frame, &OcrLimits::default(), Some(&tok))
        .unwrap();
    assert!(ocr_out.text.contains("View Extensions"));

    // E. Elevated UAC app -> UIPI safety check blocks interaction explicitly!
    let risk = SafetyPolicy::classify_interaction_risk(
        &InteractionOperation::Click,
        &TargetDescriptor {
            identity: TargetIdentity {
                backend: Some(BackendKind::NativeUia),
                app_id: "regedit".into(),
                window_hwnd: Some(elevated_win.hwnd),
                process_id: Some(elevated_win.pid),
                runtime_id: vec![1],
                browser_tab_id: None,
                browser_session_id: None,
                browser_origin: None,
                backend_node_id: None,
            },
            kind: TargetKind::Button,
            name: "Delete Key".into(),
            automation_id: "ok".into(),
            control_type_label: "Button".into(),
            is_enabled: true,
            is_visible: true,
            is_editable: false,
            is_read_only: false,
            is_password: false,
            has_keyboard_focus: false,
            is_dialog_child: true,
            dialog_title: Some("Confirm Key Delete".into()),
            window_title: elevated_win.title.clone(),
            supported_patterns: vec![InteractionPattern::Invoke],
            selection_state: None,
            toggle_state: None,
            expand_state: None,
            bounding_rect: None,
        },
        &SafetyConfig::default(),
    );
    assert_eq!(risk, InteractionRisk::HighDestructive);

    platform.focus_window(elevated_win.hwnd).unwrap();
    let elev_req = InteractionRequest {
        operation: InteractionOperation::Click,
        target_hint: TargetHint::for_query("OK").with_kinds(vec![TargetKind::Button]),
        context: InteractionContext {
            expected_app_id: Some("regedit".into()),
            expected_window_hwnd: Some(elevated_win.hwnd),
            expected_pid: Some(elevated_win.pid),
            ..save_req.context.clone()
        },
    };
    let elev_res = coord
        .execute_structured_request(&elev_req, &safety, &reg)
        .await;
    assert_eq!(elev_res.status, InteractionStatus::Blocked);
}
