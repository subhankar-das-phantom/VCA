mod common;

use common::{MockPlatform, RecordedCall, build_test_registry, default_test_config};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use vca::automation::controls::{
    EditableControlValidator, EditableResolution, EditableTargetSelector,
};
use vca::automation::ide::{IdeKind, IdePromptResolution, IdeTargetResolver};
use vca::automation::platform::{
    AutomationError, EditableControlInfo, LaunchResult, PlatformAutomation, PlatformCapabilities,
    UiAutomationBackend, UiaSearchOptions, WindowInfo, WindowQuery,
};
use vca::automation::readiness::WindowReadinessTracker;
use vca::automation::windows::uia::WindowsUiaWorker;
use vca::conversation::{
    ConversationMode, ConversationState, DictationSessionManager, DictationSessionState,
    DictationTarget,
};
use vca::diagnostics::compute_stats_ms;
use vca::execution::action::{
    ActionKind, ExecutionLifecycle, KeyChord, KeyCode, TaskId, VerificationStatus,
};
use vca::execution::cancellation::CancellationController;
use vca::execution::engine::ExecutionEngine;
use vca::intent::{DeterministicParser, ParsedIntent};
use vca::planner::VcaSession;

// ---------------------------------------------------------------------------
// Test fixtures & adversarial platform wrappers
// ---------------------------------------------------------------------------

fn make_window(
    hwnd: isize,
    pid: u32,
    process_name: &str,
    title: &str,
    is_elevated: bool,
) -> WindowInfo {
    WindowInfo {
        hwnd,
        pid,
        process_name: process_name.to_string(),
        exe_path: None,
        title: title.to_string(),
        class_name: "Chrome_WidgetWin_1".to_string(),
        is_visible: true,
        is_minimized: false,
        is_elevated,
    }
}

fn make_edit_control(
    name: &str,
    automation_id: &str,
    has_keyboard_focus: bool,
) -> EditableControlInfo {
    EditableControlInfo {
        name: name.to_string(),
        automation_id: automation_id.to_string(),
        control_type: "Edit".to_string(),
        class_name: "Edit".to_string(),
        is_enabled: true,
        is_offscreen: false,
        is_keyboard_focusable: true,
        has_keyboard_focus,
        is_read_only: false,
        is_password: false,
        supports_text_or_value: true,
        hwnd: 1001,
        pid: 4200,
        runtime_id: vec![42, 1001],
    }
}

/// Platform wrapper that simulates:
/// 1. Delayed window spawn on launch (so launch does NOT immediately put the window in foreground).
/// 2. Win32 UIPI elevation guard refusing input into elevated foreground windows.
struct GuardedMockPlatform {
    inner: Arc<MockPlatform>,
    delay_launch_window: AtomicBool,
}

impl GuardedMockPlatform {
    fn new(delay_launch_window: bool) -> Arc<Self> {
        Arc::new(Self {
            inner: MockPlatform::new(),
            delay_launch_window: AtomicBool::new(delay_launch_window),
        })
    }

    fn verify_not_elevated(&self) -> Result<(), AutomationError> {
        if let Some(fg) = self.inner.foreground_window()?
            && fg.is_elevated
        {
            let title = if fg.title.is_empty() {
                fg.process_name
            } else {
                fg.title
            };
            return Err(AutomationError::ElevatedTargetBlocked { title });
        }
        Ok(())
    }
}

impl PlatformAutomation for GuardedMockPlatform {
    fn capabilities(&self) -> PlatformCapabilities {
        self.inner.capabilities()
    }

    fn launch_application(
        &self,
        executable: &Path,
        args: &[String],
    ) -> Result<LaunchResult, AutomationError> {
        if self.delay_launch_window.load(Ordering::Acquire) {
            self.inner.calls.lock().unwrap().push(RecordedCall::Launch {
                exe: executable.to_path_buf(),
                args: args.to_vec(),
            });
            return Ok(LaunchResult {
                pid: Some(4200),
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
        self.verify_not_elevated()?;
        self.inner.type_text(text, expected_target)
    }

    fn press_key(
        &self,
        chord: &KeyChord,
        expected_target: Option<&WindowQuery>,
    ) -> Result<(), AutomationError> {
        self.verify_not_elevated()?;
        self.inner.press_key(chord, expected_target)
    }
}

// ---------------------------------------------------------------------------
// Test 1: Never type merely after launch (readiness + focus verification)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test1_readiness_waits_for_delayed_window_creation() {
    let platform = MockPlatform::new();
    let reg = build_test_registry(None);
    let chrome = reg.resolve_app("chrome").expect("chrome registered");
    let query = chrome.to_window_query(None);

    let cancellation = CancellationController::new();
    let token = cancellation.begin_task(None);

    let platform_bg = platform.clone();
    let spawner = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(60)).await;
        platform_bg.add_window(make_window(
            2001,
            5100,
            "chrome.exe",
            "New Tab - Google Chrome",
            false,
        ));
    });

    let verification = WindowReadinessTracker::wait_for_ready(&*platform, &query, 1500, 15, &token)
        .await
        .expect("delayed Chrome window should become ready");

    spawner.await.expect("spawner task completes");
    assert_eq!(verification.window.hwnd, 2001);
    assert_eq!(verification.window.process_name, "chrome.exe");
    assert!(
        verification.elapsed_ms >= 25.0,
        "expected readiness waiter to poll across delay, elapsed_ms={:.2}",
        verification.elapsed_ms
    );
}

#[tokio::test]
async fn test1_readiness_fails_cleanly_on_timeout_and_cancellation() {
    let platform = MockPlatform::new();
    let reg = build_test_registry(None);
    let query = reg
        .resolve_app("chrome")
        .expect("chrome registered")
        .to_window_query(None);

    let cancellation = CancellationController::new();
    let timeout_token = cancellation.begin_task(None);

    // 1. Timeout when window never appears.
    let timeout_err =
        WindowReadinessTracker::wait_for_ready(&*platform, &query, 60, 15, &timeout_token)
            .await
            .expect_err("missing window must return WaitTimeout");
    assert!(
        matches!(
            timeout_err,
            AutomationError::WaitTimeout { ref target, timeout_ms: 60 } if target == "chrome"
        ),
        "expected WaitTimeout for chrome, got {timeout_err:?}"
    );

    // 2. Stale/cancelled token before polling starts -> UiaCancelled.
    let stale_token = cancellation.begin_task(None);
    cancellation.cancel_active("user stop");
    let cancel_err =
        WindowReadinessTracker::wait_for_ready(&*platform, &query, 1000, 15, &stale_token)
            .await
            .expect_err("stale token must fail immediately with UiaCancelled");
    assert!(
        matches!(cancel_err, AutomationError::UiaCancelled(_)),
        "expected UiaCancelled, got {cancel_err:?}"
    );

    // 3. Cancellation mid-wait -> interrupts wait cleanly with UiaCancelled.
    let live_token = cancellation.begin_task(None);
    let cancel_clone = cancellation.clone();
    let canceller = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(35)).await;
        cancel_clone.cancel_active("mid-wait stop");
    });

    let t0 = Instant::now();
    let interrupted =
        WindowReadinessTracker::wait_for_ready(&*platform, &query, 2000, 20, &live_token)
            .await
            .expect_err("mid-wait cancellation must return UiaCancelled");
    canceller.await.expect("canceller task completes");
    assert!(matches!(interrupted, AutomationError::UiaCancelled(_)));
    assert!(
        t0.elapsed() < Duration::from_millis(800),
        "cancellation should abort promptly, took {:?}",
        t0.elapsed()
    );
}

#[tokio::test]
async fn test1_never_types_after_launch_when_foreground_mismatches() {
    let guarded = GuardedMockPlatform::new(true);
    let reg = build_test_registry(None);
    let cfg = default_test_config();

    // Another window (Notepad) holds foreground before/during Chrome launch.
    guarded.inner.add_window(make_window(
        3001,
        6100,
        "notepad.exe",
        "Untitled - Notepad",
        false,
    ));

    // Verify parser plans OpenApplication before TypeText for "Open Chrome and type hello".
    let parsed = DeterministicParser::parse(
        "Open Chrome and type hello world",
        false,
        &vca::conversation::TaskContext::default(),
        &reg,
        &cfg.general.default_browser,
    );
    match &parsed {
        ParsedIntent::Actions { actions, .. } => {
            let open_idx = actions
                .iter()
                .position(|a| matches!(a, ActionKind::OpenApplication { app_id, .. } if app_id == "chrome"))
                .expect("plan must include OpenApplication(chrome)");
            let type_idx = actions
                .iter()
                .position(
                    |a| matches!(a, ActionKind::TypeText { text, .. } if text == "hello world"),
                )
                .expect("plan must include TypeText");
            assert!(open_idx < type_idx, "launch must precede typing");
        }
        other => panic!("expected Actions for compound launch+type, got {other:?}"),
    }

    // Direct platform call rejects mismatched foreground with 0 keystrokes dispatched.
    let chrome_query = reg
        .resolve_app("chrome")
        .expect("chrome registered")
        .to_window_query(None);
    let direct_err = guarded
        .type_text("should never reach notepad", Some(&chrome_query))
        .expect_err("mismatched foreground must reject type_text");
    assert!(matches!(
        direct_err,
        AutomationError::WrongForegroundWindow { .. }
    ));

    // Engine execution: launch occurs, but TypeText is refused because Chrome is NOT ready/focused.
    let engine = ExecutionEngine::new(guarded.clone(), cfg.general, cfg.safety);
    let cancellation = CancellationController::new();
    let token = cancellation.begin_task(None);
    let actions = vec![
        ActionKind::OpenApplication {
            app_id: "chrome".to_string(),
            args: vec![],
        },
        ActionKind::TypeText {
            text: "hello world".to_string(),
            expected_app_id: Some("chrome".to_string()),
        },
    ];

    let report = engine
        .execute_plan(TaskId(101), actions, &reg, &cancellation, &token)
        .await;
    assert_eq!(report.outcomes.len(), 2);
    assert!(report.outcomes[0].is_completed());
    assert!(
        matches!(
            &report.outcomes[1].record.lifecycle,
            ExecutionLifecycle::Failed { error } if error.contains("foreground window mismatch")
        ),
        "expected foreground mismatch failure, got {:?}",
        report.outcomes[1].record.lifecycle
    );

    let calls = guarded.inner.take_calls();
    assert_eq!(calls.len(), 1);
    assert!(matches!(calls[0], RecordedCall::Launch { .. }));
    assert!(
        !calls
            .iter()
            .any(|c| matches!(c, RecordedCall::TypeText(_) | RecordedCall::PressKey(_))),
        "zero keystrokes may be dispatched when foreground mismatches: {calls:?}"
    );
}

// ---------------------------------------------------------------------------
// Test 2: Multiple plausible editable controls -> Ambiguity refusal
// ---------------------------------------------------------------------------

#[test]
fn test2_multiple_unfocused_controls_refuse_ambiguity_and_never_guess_first() {
    let ctrl_a = make_edit_control("Address Bar", "address-bar", false);
    let ctrl_b = make_edit_control("Search Box", "search-box", false);
    let controls = vec![ctrl_a.clone(), ctrl_b.clone()];

    // Unfocused with no hint -> MUST return Ambiguous (never pick candidate [0]).
    for prefer_focused in [true, false] {
        let selector = EditableTargetSelector {
            app_id: "chrome".to_string(),
            label_hint: None,
            prefer_focused,
            allow_password_fields: false,
        };
        let res = EditableControlValidator::resolve_candidates(&controls, &selector)
            .expect("validator should not error on ambiguity");
        match res {
            EditableResolution::Ambiguous { prompt, candidates } => {
                assert!(!prompt.is_empty());
                assert_eq!(candidates.len(), 2);
                assert_eq!(candidates[0].automation_id, "address-bar");
                assert_eq!(candidates[1].automation_id, "search-box");
            }
            other => panic!("expected Ambiguous (never guess first control), got {other:?}"),
        }
    }

    // Focusing candidate [1] (not [0]) resolves specifically to candidate [1].
    let mut focused_second = ctrl_b;
    focused_second.has_keyboard_focus = true;
    let controls_with_focus = vec![ctrl_a.clone(), focused_second.clone()];
    let focus_selector = EditableTargetSelector {
        app_id: "chrome".to_string(),
        label_hint: None,
        prefer_focused: true,
        allow_password_fields: false,
    };
    let resolved =
        EditableControlValidator::resolve_candidates(&controls_with_focus, &focus_selector)
            .expect("focused control should resolve");
    assert_eq!(resolved, EditableResolution::Selected(focused_second));

    // Unambiguous label hint: Wave 1 Agent C resolves to Selected("Search Box");
    // Wave 0 stub leaves label_hint unused and returns Ambiguous (never guesses wrong candidate).
    let hint_selector = EditableTargetSelector {
        app_id: "chrome".to_string(),
        label_hint: Some("Search Box".to_string()),
        prefer_focused: true,
        allow_password_fields: false,
    };
    let hint_res = EditableControlValidator::resolve_candidates(&controls, &hint_selector)
        .expect("hint resolution should succeed");
    match hint_res {
        EditableResolution::Selected(chosen) => {
            assert_eq!(chosen.automation_id, "search-box");
        }
        EditableResolution::Ambiguous { candidates, .. } => {
            assert_eq!(candidates.len(), 2);
        }
        EditableResolution::NoneFound { reason } => {
            panic!("should never return NoneFound for valid candidates: {reason}");
        }
    }
}

// ---------------------------------------------------------------------------
// Test 3: Non-editable / disabled / offscreen / password / elevated UIPI refusal
// ---------------------------------------------------------------------------

#[test]
fn test3_rejects_readonly_disabled_offscreen_password_and_non_text_controls() {
    let mut readonly = make_edit_control("ReadOnly", "ro", true);
    readonly.is_read_only = true;

    let mut disabled = make_edit_control("Disabled", "dis", true);
    disabled.is_enabled = false;

    let mut offscreen = make_edit_control("Offscreen", "off", true);
    offscreen.is_offscreen = true;

    let mut password = make_edit_control("Password", "pwd", true);
    password.is_password = true;

    let mut non_text = make_edit_control("Button", "btn", true);
    non_text.supports_text_or_value = false;

    let selector = EditableTargetSelector {
        app_id: "notepad".to_string(),
        label_hint: None,
        prefer_focused: true,
        allow_password_fields: false,
    };

    for unsafe_ctrl in [&readonly, &disabled, &offscreen, &password, &non_text] {
        assert!(
            !EditableControlValidator::is_safe_editable(unsafe_ctrl, false),
            "control '{}' must be rejected as unsafe",
            unsafe_ctrl.name
        );
        let single_res = EditableControlValidator::resolve_candidates(
            std::slice::from_ref(unsafe_ctrl),
            &selector,
        )
        .expect("resolve_candidates returns NoneFound cleanly");
        assert!(
            matches!(single_res, EditableResolution::NoneFound { .. }),
            "expected NoneFound for '{}', got {single_res:?}",
            unsafe_ctrl.name
        );
    }

    // Combined unsafe list also yields NoneFound.
    let all_unsafe = vec![readonly, disabled, offscreen, password, non_text];
    let combined_res = EditableControlValidator::resolve_candidates(&all_unsafe, &selector)
        .expect("resolve_candidates returns NoneFound cleanly");
    assert!(matches!(combined_res, EditableResolution::NoneFound { .. }));
}

#[tokio::test]
async fn test3_rejects_elevated_uipi_target_with_zero_keystrokes() {
    let guarded = GuardedMockPlatform::new(false);
    let reg = build_test_registry(None);
    let cfg = default_test_config();

    // Elevated Administrator target window in foreground.
    guarded.inner.add_window(make_window(
        4001,
        8800,
        "notepad.exe",
        "Administrator: Notepad",
        true,
    ));

    let engine = ExecutionEngine::new(guarded.clone(), cfg.general, cfg.safety);
    let cancellation = CancellationController::new();
    let token = cancellation.begin_task(None);

    let type_outcome = engine
        .execute_single(
            TaskId(201),
            ActionKind::TypeText {
                text: "blocked uipi text".to_string(),
                expected_app_id: Some("notepad".to_string()),
            },
            &reg,
            &cancellation,
            &token,
        )
        .await;

    assert!(
        matches!(
            &type_outcome.record.lifecycle,
            ExecutionLifecycle::Failed { error } if error.contains("elevated") && error.contains("UIPI")
        ),
        "expected ElevatedTargetBlocked failure, got {:?}",
        type_outcome.record.lifecycle
    );
    assert!(matches!(
        &type_outcome.record.verification,
        VerificationStatus::Failed { .. }
    ));

    let submit_outcome = engine
        .execute_single(
            TaskId(202),
            ActionKind::SubmitPrompt {
                expected_app_id: Some("notepad".to_string()),
            },
            &reg,
            &cancellation,
            &token,
        )
        .await;
    assert!(matches!(
        &submit_outcome.record.lifecycle,
        ExecutionLifecycle::Failed { error } if error.contains("elevated") && error.contains("UIPI")
    ));

    assert!(
        guarded.inner.take_calls().is_empty(),
        "zero keystrokes may be sent to an elevated UIPI target"
    );
}

// ---------------------------------------------------------------------------
// Test 4: Antigravity IDE & VS Code prompt-field targeting workflow
// ---------------------------------------------------------------------------

#[test]
fn test4_ide_classification_and_prompt_control_resolution() {
    let agy_win = make_window(
        5001,
        9001,
        "Antigravity IDE.exe",
        "VCA - Antigravity",
        false,
    );
    let agy_short_win = make_window(5002, 9002, "Antigravity.exe", "Workspace", false);
    let vscode_win = make_window(
        5003,
        9003,
        "Code.exe",
        "main.rs - Visual Studio Code",
        false,
    );
    let notepad_win = make_window(5004, 9004, "notepad.exe", "notes.txt - Notepad", false);
    let chrome_win = make_window(5005, 9005, "chrome.exe", "GitHub - Google Chrome", false);
    let edge_win = make_window(
        5006,
        9006,
        "msedge.exe",
        "Documentation - Microsoft Edge",
        false,
    );

    assert_eq!(
        IdeTargetResolver::classify_window(&agy_win),
        Some(IdeKind::Antigravity)
    );
    assert_eq!(
        IdeTargetResolver::classify_window(&agy_short_win),
        Some(IdeKind::Antigravity)
    );
    assert_eq!(
        IdeTargetResolver::classify_window(&vscode_win),
        Some(IdeKind::VsCode)
    );
    assert_eq!(
        IdeTargetResolver::classify_window(&notepad_win),
        Some(IdeKind::Notepad)
    );
    assert_eq!(
        IdeTargetResolver::classify_window(&chrome_win),
        None,
        "Chrome must NOT be misclassified as an IDE target"
    );
    assert_eq!(
        IdeTargetResolver::classify_window(&edge_win),
        None,
        "Edge must NOT be misclassified as an IDE target"
    );

    // Multiple unfocused editor inputs -> Ambiguous.
    let chat_prompt = make_edit_control("Chat Prompt", "chat-prompt", false);
    let quick_open = make_edit_control("Quick Open", "quick-open", false);
    let ambiguous = IdeTargetResolver::resolve_prompt_control(
        IdeKind::Antigravity,
        &[chat_prompt.clone(), quick_open.clone()],
    );
    assert!(
        matches!(ambiguous, IdePromptResolution::Ambiguous { ref candidates, .. } if candidates.len() == 2),
        "expected Ambiguous when multiple editor inputs are unfocused, got {ambiguous:?}"
    );

    // Focused VS Code chat prompt -> Selected.
    let mut focused_chat = chat_prompt;
    focused_chat.has_keyboard_focus = true;
    let selected = IdeTargetResolver::resolve_prompt_control(
        IdeKind::VsCode,
        &[quick_open, focused_chat.clone()],
    );
    assert_eq!(selected, IdePromptResolution::Selected(focused_chat));

    // No safe editable controls -> NotFound.
    let mut ro = make_edit_control("Output Log", "output", false);
    ro.is_read_only = true;
    let not_found = IdeTargetResolver::resolve_prompt_control(IdeKind::VsCode, &[ro]);
    assert!(matches!(not_found, IdePromptResolution::NotFound(_)));
}

#[tokio::test]
async fn test4_antigravity_and_vscode_prompt_targeting_session_workflow() {
    let platform = MockPlatform::new();
    platform.add_window(make_window(
        5100,
        9100,
        "Antigravity IDE.exe",
        "VCA - Antigravity IDE",
        false,
    ));
    platform.add_window(make_window(
        5101,
        9101,
        "Code.exe",
        "VCA - Visual Studio Code",
        false,
    ));

    let reg = build_test_registry(None);
    let mut session = VcaSession::new(platform.clone(), default_test_config(), reg);

    let focus_rep = session
        .handle_utterance("Focus Antigravity")
        .await
        .expect("focus Antigravity succeeds");
    assert!(focus_rep.outcomes[0].is_completed());
    assert_eq!(session.context.active_app.as_deref(), Some("antigravity"));

    let fg = platform
        .foreground_window()
        .expect("fg query succeeds")
        .expect("Antigravity is foreground");
    assert_eq!(
        IdeTargetResolver::classify_window(&fg),
        Some(IdeKind::Antigravity)
    );

    let sole_prompt = make_edit_control("Ask Antigravity", "agy-chat-input", true);
    assert_eq!(
        IdeTargetResolver::resolve_prompt_control(IdeKind::Antigravity, &[sole_prompt]),
        IdePromptResolution::Selected(make_edit_control("Ask Antigravity", "agy-chat-input", true))
    );

    session
        .handle_utterance("Type the prompt")
        .await
        .expect("enter dictation");
    let dictated = session
        .handle_utterance("Add bounded UIA target validation tests")
        .await
        .expect("dictate into Antigravity");
    assert!(dictated.outcomes[0].is_completed());
    assert!(session.state_machine.is_dictating());

    let calls = platform.take_calls();
    assert!(calls.contains(&RecordedCall::FocusWindow(5100)));
    assert!(calls.contains(&RecordedCall::TypeText(
        "Add bounded UIA target validation tests".to_string()
    )));
    assert!(
        !calls.iter().any(|c| matches!(c, RecordedCall::PressKey(_))),
        "must not auto-submit while typing into IDE prompt: {calls:?}"
    );
}

// ---------------------------------------------------------------------------
// Test 5: Dictation mode literal isolation + no auto-submit + explicit submit
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test5_dictation_mode_literal_isolation_and_explicit_submit() {
    let platform = MockPlatform::new();
    let reg = build_test_registry(None);
    let mut session = VcaSession::new(platform.clone(), default_test_config(), reg);

    // 1. Open Antigravity, then enter DictationMode ("Type the prompt").
    let open_rep = session
        .handle_utterance("Open Antigravity")
        .await
        .expect("open Antigravity succeeds");
    assert!(open_rep.outcomes[0].is_completed());
    assert_eq!(session.context.active_app.as_deref(), Some("antigravity"));

    let enter_rep = session
        .handle_utterance("Type the prompt")
        .await
        .expect("enter dictation succeeds");
    assert!(enter_rep.outcomes[0].is_completed());
    assert!(session.state_machine.is_dictating());
    assert_eq!(
        session.state_machine.state(),
        ConversationState::DictationMode
    );
    assert_eq!(session.state_machine.mode(), ConversationMode::Dictation);
    let _ = platform.take_calls();

    // 2. Dictate command-like & destructive phrases: MUST become literal TypeText only!
    let adversarial_segments = [
        "Open Chrome",
        "Run command calc.exe",
        "Delete all project files",
        "Submit the prompt",
    ];
    for segment in adversarial_segments {
        let rep = session
            .handle_utterance(segment)
            .await
            .expect("dictated segment executes as literal TypeText");
        assert_eq!(rep.outcomes.len(), 1);
        assert!(rep.outcomes[0].is_completed());
        assert_eq!(
            rep.outcomes[0].record.kind,
            ActionKind::TypeText {
                text: segment.to_string(),
                expected_app_id: Some("antigravity".to_string()),
            }
        );
        assert!(
            session.state_machine.is_dictating(),
            "dictating '{segment}' must never exit DictationMode"
        );
    }

    let during_dictation = platform.take_calls();
    assert_eq!(
        during_dictation,
        vec![
            RecordedCall::TypeText("Open Chrome".to_string()),
            RecordedCall::TypeText("Run command calc.exe".to_string()),
            RecordedCall::TypeText("Delete all project files".to_string()),
            RecordedCall::TypeText("Submit the prompt".to_string()),
        ],
        "dictation must emit only literal TypeText with zero Launch/PressKey(Enter)"
    );

    // 3. Exit dictation cleanly: zero PressKey(Enter).
    let exit_rep = session
        .handle_utterance("Finish dictation")
        .await
        .expect("finish dictation succeeds");
    assert!(exit_rep.outcomes[0].is_completed());
    assert!(!session.state_machine.is_dictating());
    assert!(session.state_machine.is_idle());
    assert!(
        platform.take_calls().is_empty(),
        "exiting dictation must not dispatch Enter or any keystrokes"
    );

    // 4. Separate explicit "Submit the prompt" after exiting -> fires PressKey(Enter) ONLY now.
    let submit_rep = session
        .handle_utterance("Submit the prompt")
        .await
        .expect("explicit submit succeeds");
    assert!(submit_rep.outcomes[0].is_completed());
    assert_eq!(
        submit_rep.outcomes[0].record.kind,
        ActionKind::SubmitPrompt {
            expected_app_id: Some("antigravity".to_string()),
        }
    );
    let submit_calls = platform.take_calls();
    assert_eq!(
        submit_calls,
        vec![RecordedCall::PressKey(
            KeyChord {
                modifiers: vec![],
                key: KeyCode::Enter,
            }
            .to_string()
        )]
    );
}

#[test]
fn test5_dictation_session_manager_lifecycle() {
    let mut mgr = DictationSessionManager::new();
    assert_eq!(mgr.state(), DictationSessionState::Inactive);
    assert_eq!(mgr.target(), None);
    assert_eq!(mgr.segments_count(), 0);
    assert_eq!(mgr.total_chars(), 0);

    // Empty session finish returns to Inactive.
    let target = DictationTarget {
        app_id: Some("antigravity".to_string()),
        hwnd: Some(5100),
        control_name: Some("Chat Prompt".to_string()),
    };
    mgr.begin(Some(target.clone()));
    assert_eq!(mgr.state(), DictationSessionState::Active);
    assert_eq!(mgr.target(), Some(&target));
    mgr.record_literal_segment("");
    assert_eq!(mgr.segments_count(), 0);
    mgr.finish();
    assert_eq!(mgr.state(), DictationSessionState::Inactive);

    // Active session with segments -> ReadyForExplicitSubmit on finish.
    mgr.begin(Some(target));
    mgr.record_literal_segment("Open Chrome");
    mgr.record_literal_segment("Submit the prompt");
    assert_eq!(mgr.segments_count(), 2);
    assert_eq!(
        mgr.total_chars(),
        "Open Chrome".len() + "Submit the prompt".len()
    );
    mgr.finish();
    assert_eq!(mgr.state(), DictationSessionState::ReadyForExplicitSubmit);

    // Recording after finish must not alter counts.
    mgr.record_literal_segment("ignored after finish");
    assert_eq!(mgr.segments_count(), 2);

    // Cancel resets state, target, and counters.
    mgr.cancel();
    assert_eq!(mgr.state(), DictationSessionState::Inactive);
    assert_eq!(mgr.target(), None);
    assert_eq!(mgr.segments_count(), 0);
    assert_eq!(mgr.total_chars(), 0);
}

// ---------------------------------------------------------------------------
// Test 6: UIA COM backend cancellation & bounded performance smoke check
// ---------------------------------------------------------------------------

#[test]
fn test6_windows_uia_worker_cancellation_and_clean_drop() {
    let worker = WindowsUiaWorker::new().expect("WindowsUiaWorker should initialize cleanly");
    let opts = UiaSearchOptions::default();
    assert!(opts.timeout_ms > 0);
    assert!(opts.max_depth > 0);
    assert!(opts.max_nodes > 0);

    let cancellation = CancellationController::new();
    let stale_token = cancellation.begin_task(None);
    cancellation.cancel_active("uia cancelled before query");
    assert!(stale_token.is_stale());

    let discover_err = worker
        .discover_editable_controls(0, &opts, Some(&stale_token))
        .expect_err("stale token must cancel discover_editable_controls");
    assert!(matches!(discover_err, AutomationError::UiaCancelled(_)));

    let focused_err = worker
        .focused_control(0, &opts, Some(&stale_token))
        .expect_err("stale token must cancel focused_control");
    assert!(matches!(focused_err, AutomationError::UiaCancelled(_)));

    let sample_ctrl = make_edit_control("Prompt", "prompt-1", false);
    let focus_err = worker
        .focus_control(&sample_ctrl, &opts, Some(&stale_token))
        .expect_err("stale token must cancel focus_control");
    assert!(matches!(focus_err, AutomationError::UiaCancelled(_)));

    drop(worker);
}

#[test]
fn test6_validator_and_ide_resolver_bounded_latency_smoke() {
    let agy_win = make_window(
        7001,
        9701,
        "Antigravity IDE.exe",
        "VCA - Antigravity",
        false,
    );
    let mut controls: Vec<EditableControlInfo> = (0..18)
        .map(|idx| {
            let mut c = make_edit_control(&format!("Field {idx}"), &format!("field-{idx}"), false);
            if idx % 3 == 0 {
                c.is_read_only = true;
            } else if idx % 3 == 1 {
                c.is_enabled = false;
            } else {
                c.is_offscreen = true;
            }
            c
        })
        .collect();
    controls.push(make_edit_control("Chat Prompt", "chat-prompt", true));
    controls.push(make_edit_control("Search", "search-box", false));

    let selector = EditableTargetSelector {
        app_id: "antigravity".to_string(),
        label_hint: None,
        prefer_focused: true,
        allow_password_fields: false,
    };

    let mut samples_ms = Vec::with_capacity(200);
    for _ in 0..200 {
        let t0 = Instant::now();
        let res = EditableControlValidator::resolve_candidates(&controls, &selector)
            .expect("resolve_candidates succeeds");
        assert!(matches!(res, EditableResolution::Selected(_)));

        let kind = IdeTargetResolver::classify_window(&agy_win).expect("classifies Antigravity");
        let ide_res = IdeTargetResolver::resolve_prompt_control(kind, &controls);
        assert!(matches!(ide_res, IdePromptResolution::Selected(_)));

        samples_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
    }

    let stats = compute_stats_ms(&samples_ms).expect("200 samples produce stats");
    assert_eq!(stats.count, 200);
    assert!(
        stats.p95_ms < 5.0,
        "editable validation + IDE resolution p95 must be < 5 ms, got {:.4} ms",
        stats.p95_ms
    );
}

// ---------------------------------------------------------------------------
// Test 7: Interactive ambiguity clarification & explicit FocusControl recovery
// ---------------------------------------------------------------------------

struct AmbiguousUiaBackend {
    controls: std::sync::Mutex<Vec<EditableControlInfo>>,
}

impl UiAutomationBackend for AmbiguousUiaBackend {
    fn discover_editable_controls(
        &self,
        _hwnd: isize,
        _options: &UiaSearchOptions,
        _token: Option<&vca::execution::cancellation::TaskToken>,
    ) -> Result<Vec<EditableControlInfo>, AutomationError> {
        Ok(self.controls.lock().unwrap().clone())
    }

    fn focused_control(
        &self,
        _hwnd: isize,
        _options: &UiaSearchOptions,
        _token: Option<&vca::execution::cancellation::TaskToken>,
    ) -> Result<Option<EditableControlInfo>, AutomationError> {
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
        target: &EditableControlInfo,
        _options: &UiaSearchOptions,
        _token: Option<&vca::execution::cancellation::TaskToken>,
    ) -> Result<EditableControlInfo, AutomationError> {
        let mut guard = self.controls.lock().unwrap();
        let mut updated = None;
        for ctrl in guard.iter_mut() {
            let matched = ctrl.name == target.name && ctrl.control_type == target.control_type;
            ctrl.has_keyboard_focus = matched;
            if matched {
                updated = Some(ctrl.clone());
            }
        }
        updated.ok_or_else(|| AutomationError::FocusVerificationFailed {
            title: target.name.clone(),
        })
    }
}

struct MultiControlMockPlatform {
    inner: Arc<MockPlatform>,
    uia: AmbiguousUiaBackend,
}

impl MultiControlMockPlatform {
    fn new_chrome_new_tab() -> Arc<Self> {
        let inner = MockPlatform::new();
        let search_icon = EditableControlInfo {
            control_type: "Document".to_string(),
            ..make_edit_control("Search icon", "ntp-doc", false)
        };
        let omnibox = make_edit_control("Address and search bar", "omnibox", false);
        let ask_google = EditableControlInfo {
            control_type: "ComboBox".to_string(),
            ..make_edit_control("Ask Google", "ask-google", false)
        };
        Arc::new(Self {
            inner,
            uia: AmbiguousUiaBackend {
                controls: std::sync::Mutex::new(vec![search_icon, omnibox, ask_google]),
            },
        })
    }
}

impl PlatformAutomation for MultiControlMockPlatform {
    fn capabilities(&self) -> PlatformCapabilities {
        let mut caps = self.inner.capabilities();
        caps.can_read_accessibility_tree = true;
        caps
    }

    fn launch_application(
        &self,
        executable: &Path,
        args: &[String],
    ) -> Result<LaunchResult, AutomationError> {
        self.inner.launch_application(executable, args)
    }

    fn open_folder(&self, path: &Path) -> Result<(), AutomationError> {
        self.inner.open_folder(path)
    }

    fn open_file(&self, path: &Path) -> Result<(), AutomationError> {
        self.inner.open_file(path)
    }

    fn enumerate_windows(&self) -> Result<Vec<WindowInfo>, AutomationError> {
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
        self.inner.type_text(text, expected_target)
    }

    fn press_key(
        &self,
        chord: &KeyChord,
        expected_target: Option<&WindowQuery>,
    ) -> Result<(), AutomationError> {
        self.inner.press_key(chord, expected_target)
    }

    fn uia_backend(&self) -> Option<&dyn UiAutomationBackend> {
        Some(&self.uia)
    }
}

#[tokio::test]
async fn test7_ambiguous_controls_request_clarification_then_resume_typing_and_enter() {
    let platform = MultiControlMockPlatform::new_chrome_new_tab();
    let reg = build_test_registry(Some(&std::env::temp_dir()));
    let mut session = VcaSession::new(platform.clone(), default_test_config(), reg);

    // 1. Ambiguous Chrome New Tab refuses to guess and enters WaitingForUser.
    let first = session
        .handle_utterance("Open Chrome then type what's the gold rate today then press enter")
        .await
        .expect("workflow returns ambiguity report cleanly");
    assert_eq!(
        session.state_machine.state(),
        ConversationState::WaitingForUser
    );
    let last_outcome = first.outcomes.last().expect("has TypeText failure");
    assert!(
        last_outcome
            .message
            .contains("multiple plausible editable controls")
    );
    let pre_calls = platform.inner.take_calls();
    assert!(
        !pre_calls
            .iter()
            .any(|c| matches!(c, RecordedCall::TypeText(_) | RecordedCall::PressKey(_))),
        "must not type or press Enter before target field clarification"
    );

    // 2. Naming the field clarifies unambiguously, focuses it, types, and presses Enter.
    let resumed = session
        .handle_utterance("address bar")
        .await
        .expect("clarification resumes pending actions cleanly");
    assert!(
        resumed.outcomes.iter().all(|o| o.is_completed()),
        "resumed clarification steps must all succeed: {:?}",
        resumed.outcomes
    );
    assert_eq!(session.state_machine.state(), ConversationState::Idle);
    let calls = platform.inner.take_calls();
    assert!(
        calls.contains(&RecordedCall::TypeText(
            "what's the gold rate today".to_string()
        )),
        "expected clarified TypeText call, got {:?}",
        calls
    );
    assert!(
        calls.contains(&RecordedCall::PressKey("Enter".to_string())),
        "expected trailing PressKey(Enter) call, got {:?}",
        calls
    );
}

#[tokio::test]
async fn test7_explicit_focus_control_and_cancel_clarification() {
    let platform = MultiControlMockPlatform::new_chrome_new_tab();
    let reg = build_test_registry(Some(&std::env::temp_dir()));
    let mut session = VcaSession::new(platform.clone(), default_test_config(), reg);

    // Cancel during WaitingForUser clears pending typing cleanly.
    let _ = session
        .handle_utterance("Open Chrome then type hello world then press enter")
        .await
        .unwrap();
    assert_eq!(
        session.state_machine.state(),
        ConversationState::WaitingForUser
    );
    let _ = platform.inner.take_calls();

    let cancelled = session.handle_utterance("cancel").await.unwrap();
    assert!(cancelled.cancelled);
    let cancel_calls = platform.inner.take_calls();
    assert!(
        !cancel_calls
            .iter()
            .any(|c| matches!(c, RecordedCall::TypeText(_) | RecordedCall::PressKey(_)))
    );

    // Single-shot explicit focus target inside compound command works directly.
    let platform2 = MultiControlMockPlatform::new_chrome_new_tab();
    let mut session2 = VcaSession::new(
        platform2.clone(),
        default_test_config(),
        build_test_registry(Some(&std::env::temp_dir())),
    );
    let direct = session2
        .handle_utterance(
            "Open Chrome then focus the address bar then type rust lang then press enter",
        )
        .await
        .unwrap();
    assert!(
        direct.outcomes.iter().all(|o| o.is_completed()),
        "explicit focus-control chain should succeed: {:?}",
        direct.outcomes
    );
    let calls2 = platform2.inner.take_calls();
    assert!(calls2.contains(&RecordedCall::TypeText("rust lang".to_string())));
    assert!(calls2.contains(&RecordedCall::PressKey("Enter".to_string())));
}

// ---------------------------------------------------------------------------
// Test 8: Phase 4A Hardening (1.1 conditional stop, 1.2 identity, 1.3 cancel/stale)
// ---------------------------------------------------------------------------

struct CloseWindowAfterTypePlatform {
    inner: Arc<MockPlatform>,
    uia: AmbiguousUiaBackend,
    close_on_type: AtomicBool,
}

impl CloseWindowAfterTypePlatform {
    fn new_notepad_closing_on_type() -> Arc<Self> {
        let inner = MockPlatform::new();
        let text_editor = EditableControlInfo {
            control_type: "Document".to_string(),
            ..make_edit_control("Text editor", "text-editor", true)
        };
        Arc::new(Self {
            inner,
            uia: AmbiguousUiaBackend {
                controls: std::sync::Mutex::new(vec![text_editor]),
            },
            close_on_type: AtomicBool::new(true),
        })
    }
}

impl PlatformAutomation for CloseWindowAfterTypePlatform {
    fn capabilities(&self) -> PlatformCapabilities {
        let mut caps = self.inner.capabilities();
        caps.can_read_accessibility_tree = true;
        caps
    }
    fn launch_application(
        &self,
        executable: &Path,
        args: &[String],
    ) -> Result<LaunchResult, AutomationError> {
        self.inner.launch_application(executable, args)
    }
    fn open_folder(&self, path: &Path) -> Result<(), AutomationError> {
        self.inner.open_folder(path)
    }
    fn open_file(&self, path: &Path) -> Result<(), AutomationError> {
        self.inner.open_file(path)
    }
    fn enumerate_windows(&self) -> Result<Vec<WindowInfo>, AutomationError> {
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
        self.inner.type_text(text, expected_target)?;
        if self.close_on_type.swap(false, Ordering::AcqRel) {
            // Simulate target window closing right after TypeText and add an unrelated fallback Notepad
            // with a different PID/HWND so only pinned identity prevents Enter from firing.
            self.inner.windows.lock().unwrap().clear();
            let decoy = make_window(9999, 8888, "notepad.exe", "Other Notepad", false);
            self.inner.add_window(decoy);
        }
        Ok(())
    }
    fn press_key(
        &self,
        chord: &KeyChord,
        expected_target: Option<&WindowQuery>,
    ) -> Result<(), AutomationError> {
        self.inner.press_key(chord, expected_target)
    }
    fn uia_backend(&self) -> Option<&dyn UiAutomationBackend> {
        Some(&self.uia)
    }
}

#[tokio::test]
async fn test8_conditional_workflow_never_presses_enter_when_type_fails_or_window_closes() {
    // 1) When TypeText fails (e.g. target window closed / wrong foreground), PressKey(Enter) never executes.
    let platform = MultiControlMockPlatform::new_chrome_new_tab();
    let mut session = VcaSession::new(
        platform.clone(),
        default_test_config(),
        build_test_registry(Some(&std::env::temp_dir())),
    );
    let rep = session
        .handle_utterance("Open Chrome then type hello world then press enter")
        .await
        .unwrap();
    assert!(matches!(
        &rep.outcomes.last().unwrap().record.lifecycle,
        ExecutionLifecycle::Failed { .. }
    ));
    let calls = platform.inner.take_calls();
    assert!(
        !calls.iter().any(|c| matches!(c, RecordedCall::PressKey(_))),
        "PressKey(Enter) must never execute when TypeText failed: {calls:?}"
    );

    // 2) Even if original window closes between TypeText and PressKey(Enter) while a decoy window of the
    //    same process exists, pinned HWND+PID verification blocks PressKey(Enter).
    let closing_platform = CloseWindowAfterTypePlatform::new_notepad_closing_on_type();
    let mut session2 = VcaSession::new(
        closing_platform.clone(),
        default_test_config(),
        build_test_registry(Some(&std::env::temp_dir())),
    );
    let rep2 = session2
        .handle_utterance("Open Notepad then type hello world then press enter")
        .await
        .unwrap();
    let last2 = rep2.outcomes.last().expect("has outcome");
    assert!(
        matches!(&last2.record.lifecycle, ExecutionLifecycle::Failed { error } if error.contains("no longer open") || error.contains("WrongForegroundWindow")),
        "expected pinned window check to abort PressKey(Enter), got {last2:?}"
    );
    let calls2 = closing_platform.inner.take_calls();
    assert!(calls2.contains(&RecordedCall::TypeText("hello world".to_string())));
    assert!(
        !calls2
            .iter()
            .any(|c| matches!(c, RecordedCall::PressKey(_))),
        "Enter must NEVER fire into a replacement/decoy window: {calls2:?}"
    );
}

#[tokio::test]
async fn test8_clarification_enforces_window_identity_and_closed_abort() {
    let platform = MultiControlMockPlatform::new_chrome_new_tab();
    let reg = build_test_registry(Some(&std::env::temp_dir()));
    let mut session = VcaSession::new(platform.clone(), default_test_config(), reg);

    // Trigger ambiguity on Chrome -> enters WaitingForUser with pinned HWND/PID & token.
    let _ = session
        .handle_utterance("Open Chrome then type what is rust then press enter")
        .await
        .unwrap();
    assert_eq!(
        session.state_machine.state(),
        ConversationState::WaitingForUser
    );
    assert!(session.has_pending_clarification());
    let orig_token = session
        .pending_clarification_token()
        .expect("pending clarification stores TaskToken");
    assert!(!orig_token.is_stale());
    let chrome_win = platform
        .inner
        .foreground_window()
        .unwrap()
        .expect("chrome is foreground");
    let _ = platform.inner.take_calls();

    // Scenario C: Switch foreground to Notepad while Chrome clarification is pending.
    let notepad_win = make_window(7777, 9777, "notepad.exe", "Untitled - Notepad", false);
    platform.inner.add_window(notepad_win);

    let err_switched = session
        .handle_utterance("address bar")
        .await
        .expect_err("must refuse clarification when user switched to another app");
    assert!(err_switched.contains("foreground switched away"));
    assert_eq!(
        session.state_machine.state(),
        ConversationState::WaitingForUser
    );
    assert!(session.has_pending_clarification());
    assert!(
        platform.inner.take_calls().is_empty(),
        "must NOT focus or type into Notepad when clarification was pending for Chrome"
    );

    // Switch foreground back to original Chrome HWND+PID -> clarification safely resumes!
    *platform.inner.foreground.lock().unwrap() = Some(chrome_win);
    let resumed = session
        .handle_utterance("address bar")
        .await
        .expect("refocusing original window allows clarification resume");
    assert!(resumed.outcomes.iter().all(|o| o.is_completed()));
    let calls = platform.inner.take_calls();
    assert!(calls.contains(&RecordedCall::TypeText("what is rust".to_string())));
    assert!(calls.contains(&RecordedCall::PressKey("Enter".to_string())));

    // Scenario D: Close Chrome while clarification is pending -> must abort cleanly.
    for ctrl in platform.uia.controls.lock().unwrap().iter_mut() {
        ctrl.has_keyboard_focus = false;
    }
    let _ = session
        .handle_utterance("Open Chrome then type second query then press enter")
        .await
        .unwrap();
    assert!(session.has_pending_clarification());
    let _ = platform.inner.take_calls();

    // Simulate user closing Chrome window.
    platform.inner.windows.lock().unwrap().clear();
    *platform.inner.foreground.lock().unwrap() = None;

    let err_closed = session
        .handle_utterance("address bar")
        .await
        .expect_err("closing target window must abort pending clarification");
    assert!(err_closed.contains("was closed before clarification"));
    assert!(!session.has_pending_clarification());
    assert!(platform.inner.take_calls().is_empty());
}

#[tokio::test]
async fn test8_stale_token_and_superseding_command_during_clarification() {
    let platform = MultiControlMockPlatform::new_chrome_new_tab();
    let reg = build_test_registry(Some(&std::env::temp_dir()));
    let mut session = VcaSession::new(platform.clone(), default_test_config(), reg);

    // 1) Cancellation via Ctrl+Shift+Escape invalidates pending clarification token cleanly.
    let _ = session
        .handle_utterance("Open Chrome then type test cancel then press enter")
        .await
        .unwrap();
    let tok1 = session
        .pending_clarification_token()
        .expect("token captured");
    session.cancellation.cancel_active("Ctrl+Shift+Escape");
    assert!(tok1.is_stale());

    let stale_err = session
        .resume_clarification_with_token("address bar", &tok1)
        .await
        .expect_err("stale token after cancel must be rejected");
    assert!(stale_err.contains("stale or cancelled"));
    assert!(!session.has_pending_clarification());

    // 2) New command replacing waiting clarification supersedes old workflow & invalidates its token.
    let _ = platform.inner.take_calls();
    let _ = session
        .handle_utterance("Open Chrome then type superseded query then press enter")
        .await
        .unwrap();
    let tok2 = session
        .pending_clarification_token()
        .expect("token2 captured");
    assert!(!tok2.is_stale());

    // User issues a new command ("Open Notepad") instead of naming Chrome's control.
    let replaced = session
        .handle_utterance("Open Notepad")
        .await
        .expect("new command runs cleanly");
    assert!(replaced.outcomes[0].is_completed());
    assert!(
        tok2.is_stale(),
        "superseded clarification token must be stale"
    );
    assert!(!session.has_pending_clarification());

    let stale_err2 = session
        .resume_clarification_with_token("address bar", &tok2)
        .await
        .expect_err("superseded token cannot resume old clarification");
    assert!(stale_err2.contains("stale or cancelled"));

    let calls = platform.inner.take_calls();
    assert!(
        !calls
            .iter()
            .any(|c| matches!(c, RecordedCall::TypeText(_) | RecordedCall::PressKey(_))),
        "stale workflow typing must never execute after replacement: {calls:?}"
    );
}

#[tokio::test]
async fn test8_failed_enter_dictation_never_traps_session_in_dictation_mode() {
    let platform = MultiControlMockPlatform::new_chrome_new_tab();
    let reg = build_test_registry(Some(&std::env::temp_dir()));
    let mut session = VcaSession::new(platform.clone(), default_test_config(), reg);

    // Context targets Chrome, but user is focused on Notepad when saying "Type the prompt".
    session.handle_utterance("Open Chrome").await.unwrap();
    let notepad = make_window(8888, 9888, "notepad.exe", "Untitled - Notepad", false);
    platform.inner.add_window(notepad);

    let failed_enter = session.handle_utterance("Type the prompt").await.unwrap();
    assert!(matches!(
        failed_enter.outcomes[0].record.lifecycle,
        ExecutionLifecycle::Failed { .. }
    ));
    assert!(
        !session.state_machine.is_dictating(),
        "failed EnterDictation must NOT enter DictationMode"
    );

    // Repeating "Type the prompt" is refused while target verification failed (never treated as
    // literal DictationText and never entering DictationMode).
    let retry_err = session
        .handle_utterance("Type the prompt")
        .await
        .expect_err("EnterDictation must remain refused after failed target verification");
    let retry_err_lower = retry_err.to_ascii_lowercase();
    assert!(
        retry_err_lower.contains("verification failed")
            && retry_err_lower.contains("start dictation"),
        "expected unverified dictation refusal, got: {retry_err}"
    );
    assert!(!session.state_machine.is_dictating());
    assert!(
        !platform
            .inner
            .take_calls()
            .iter()
            .any(|c| matches!(c, RecordedCall::TypeText(_))),
        "refused EnterDictation must execute zero TypeText calls"
    );
}
