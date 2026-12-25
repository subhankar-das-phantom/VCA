mod common;

use common::{MockPlatform, RecordedCall, build_test_registry, default_test_config};
use std::time::{Duration, Instant};
use vca::automation::platform::WindowInfo;
use vca::conversation::{AiDestination, ConversationState, TaskContext};
use vca::diagnostics::compute_stats_ms;
use vca::execution::action::{ActionKind, ExecutionLifecycle, TaskId};
use vca::execution::engine::ExecutionEngine;
use vca::execution::workflow::{WorkflowCoordinator, WorkflowState, WorkflowStepState};
use vca::intent::{DeterministicParser, ParsedIntent};
use vca::planner::VcaSession;
use vca::resolver::{ReferenceResolver, ResolutionResult};

// ---------------------------------------------------------------------------
// Scenario 1: Natural-language launch
// ---------------------------------------------------------------------------

#[test]
fn scenario_1_parses_polite_natural_language_launch() {
    let reg = build_test_registry(None);
    let ctx = TaskContext::default();

    for phrase in [
        "Hello, can you open Chrome?",
        "Hello, can you open the Chrome browser?",
    ] {
        let parsed = DeterministicParser::parse(phrase, false, &ctx, &reg, "chrome");
        let resolved = ReferenceResolver::resolve_intent(&parsed, &ctx, &reg, "chrome");
        assert!(
            matches!(
                &resolved,
                ResolutionResult::Resolved(cmd)
                    if cmd.actions == vec![ActionKind::OpenApplication {
                        app_id: "chrome".to_string(),
                        args: vec![],
                    }]
            ),
            "expected '{phrase}' to resolve to OpenApplication(chrome), got parsed={parsed:?}, resolved={resolved:?}"
        );
    }
}

#[tokio::test]
async fn scenario_1_session_executes_polite_natural_language_launch() {
    let platform = MockPlatform::new();
    let mut session = VcaSession::new(
        platform.clone(),
        default_test_config(),
        build_test_registry(None),
    );

    let report = session
        .handle_utterance("Hello, can you open Chrome?")
        .await
        .expect("polite Chrome launch should succeed");

    assert_eq!(report.outcomes.len(), 1);
    assert!(report.outcomes[0].is_completed());
    assert_eq!(session.context.active_app.as_deref(), Some("chrome"));
    assert_eq!(session.context.active_browser.as_deref(), Some("chrome"));

    let calls = platform.take_calls();
    assert_eq!(calls.len(), 1);
    assert!(matches!(
        &calls[0],
        RecordedCall::Launch { exe, args }
            if exe.to_string_lossy().contains("chrome.exe") && args.is_empty()
    ));
}

// ---------------------------------------------------------------------------
// Scenario 2: Compound workflow (ordered execution + WorkflowCoordinator states)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn scenario_2_compound_workflow_executes_in_order_with_coordinator_states() {
    let platform = MockPlatform::new();
    let reg = build_test_registry(None);
    let cfg = default_test_config();
    let ctx = TaskContext::default();

    let utterance = "Open Chrome and search for React documentation.";
    let parsed =
        DeterministicParser::parse(utterance, false, &ctx, &reg, &cfg.general.default_browser);
    let resolved =
        ReferenceResolver::resolve_intent(&parsed, &ctx, &reg, &cfg.general.default_browser);

    let cmd = match resolved {
        ResolutionResult::Resolved(cmd) => cmd,
        other => panic!("expected resolved compound command, got {other:?}"),
    };
    assert_eq!(
        cmd.actions,
        vec![
            ActionKind::OpenApplication {
                app_id: "chrome".to_string(),
                args: vec![],
            },
            ActionKind::SearchWeb {
                query: "React documentation".to_string(),
                browser_id: "chrome".to_string(),
            },
        ]
    );

    let engine = ExecutionEngine::new(platform.clone(), cfg.general, cfg.safety);
    let cancellation = vca::execution::cancellation::CancellationController::new();
    let token = cancellation.begin_task(None);
    let mut coordinator = WorkflowCoordinator::new();

    let plan = coordinator.plan_workflow(utterance, cmd.actions, cmd.supersedes_active, &token);
    assert_eq!(plan.state, WorkflowState::Pending);
    assert_eq!(plan.generation, token.generation);
    assert_eq!(plan.steps.len(), 2);
    assert_eq!(plan.steps[0].state, WorkflowStepState::Pending);
    assert_eq!(plan.steps[1].state, WorkflowStepState::Pending);

    let report = coordinator
        .execute_plan(&engine, TaskId(1), plan, &reg, &cancellation, &token)
        .await;

    assert_eq!(report.plan.state, WorkflowState::Completed);
    assert_eq!(report.resumable_from_step, None);
    assert!(coordinator.resumable_plan().is_none());
    assert_eq!(report.plan.steps[0].state, WorkflowStepState::Completed);
    assert_eq!(report.plan.steps[1].state, WorkflowStepState::Completed);
    assert_eq!(report.task_report.outcomes.len(), 2);

    let calls = platform.take_calls();
    assert_eq!(calls.len(), 2);
    assert!(matches!(
        &calls[0],
        RecordedCall::Launch { exe, args }
            if exe.to_string_lossy().contains("chrome.exe") && args.is_empty()
    ));
    assert!(matches!(
        &calls[1],
        RecordedCall::Launch { exe, args }
            if exe.to_string_lossy().contains("chrome.exe")
                && args.iter().any(|a| a.contains("React+documentation"))
    ));
}

#[tokio::test]
async fn scenario_2_session_compound_workflow_updates_context() {
    let platform = MockPlatform::new();
    let mut session = VcaSession::new(
        platform.clone(),
        default_test_config(),
        build_test_registry(None),
    );

    let report = session
        .handle_utterance("Open Chrome and search for React documentation.")
        .await
        .expect("compound workflow should succeed");

    assert_eq!(report.outcomes.len(), 2);
    assert!(report.outcomes.iter().all(|o| o.is_completed()));
    assert_eq!(session.context.active_browser.as_deref(), Some("chrome"));
    assert_eq!(
        session.context.active_query.as_deref(),
        Some("React documentation")
    );
    assert_eq!(session.state_machine.state(), ConversationState::Idle);
}

// ---------------------------------------------------------------------------
// Scenario 3: Correction ("Actually, use Edge instead." & "No, open VS Code instead.")
// ---------------------------------------------------------------------------

#[tokio::test]
async fn scenario_3_browser_correction_switches_to_edge_and_preserves_query() {
    let platform = MockPlatform::new();
    let mut session = VcaSession::new(
        platform.clone(),
        default_test_config(),
        build_test_registry(None),
    );

    session
        .handle_utterance("Open Chrome and search for React documentation.")
        .await
        .unwrap();
    let _ = platform.take_calls();

    let report = session
        .handle_utterance("Actually, use Edge instead.")
        .await
        .expect("browser correction should succeed");

    assert_eq!(report.outcomes.len(), 1);
    assert!(report.outcomes[0].is_completed());
    assert_eq!(session.context.active_browser.as_deref(), Some("edge"));
    assert_eq!(
        session.context.active_query.as_deref(),
        Some("React documentation")
    );

    let calls = platform.take_calls();
    assert_eq!(calls.len(), 1);
    assert!(matches!(
        &calls[0],
        RecordedCall::Launch { exe, args }
            if exe.to_string_lossy().contains("msedge.exe")
                && args.iter().any(|a| a.contains("React+documentation"))
    ));
}

#[tokio::test]
async fn scenario_3_app_correction_switches_to_vscode() {
    let platform = MockPlatform::new();
    let mut session = VcaSession::new(
        platform.clone(),
        default_test_config(),
        build_test_registry(None),
    );

    session.handle_utterance("Open Chrome.").await.unwrap();
    let _ = platform.take_calls();

    let report = session
        .handle_utterance("No, open VS Code instead.")
        .await
        .expect("non-browser app correction should succeed");

    assert_eq!(report.outcomes.len(), 1);
    assert!(report.outcomes[0].is_completed());
    assert_eq!(session.context.active_app.as_deref(), Some("vscode"));

    let calls = platform.take_calls();
    assert_eq!(calls.len(), 1);
    assert!(matches!(
        &calls[0],
        RecordedCall::Launch { exe, .. } if exe.to_string_lossy().contains("Code.exe")
    ));
}

// ---------------------------------------------------------------------------
// Scenario 4: Context reference ("Search React documentation." -> "Search the same thing on ChatGPT.")
// ---------------------------------------------------------------------------

#[tokio::test]
async fn scenario_4_context_reference_reuses_query_on_chatgpt() {
    let platform = MockPlatform::new();
    let mut session = VcaSession::new(
        platform.clone(),
        default_test_config(),
        build_test_registry(None),
    );

    let first = session
        .handle_utterance("Search React documentation.")
        .await
        .unwrap();
    assert!(first.outcomes[0].is_completed());
    assert_eq!(
        session.context.active_query.as_deref(),
        Some("React documentation")
    );
    let _ = platform.take_calls();

    let follow_up = session
        .handle_utterance("Search the same thing on ChatGPT.")
        .await
        .expect("follow-up query reuse on ChatGPT should resolve and execute");

    assert!(follow_up.outcomes[0].is_completed());
    assert_eq!(
        session.context.active_destination,
        Some(AiDestination::ChatGpt)
    );
    assert_eq!(
        session.context.active_query.as_deref(),
        Some("React documentation")
    );

    let calls = platform.take_calls();
    assert_eq!(calls.len(), 1);
    assert!(matches!(
        &calls[0],
        RecordedCall::Launch { args, .. } if args.iter().any(|a| a.contains("chatgpt.com"))
    ));
}

#[test]
fn scenario_4_resolver_reuses_query_from_recorded_turn() {
    let reg = build_test_registry(None);
    let mut ctx = TaskContext::default();
    ctx.active_browser = Some("chrome".to_string());
    ctx.active_query = Some("React documentation".to_string());
    ctx.active_destination = Some(AiDestination::SearchEngine);
    ctx.record_turn(
        "Search React documentation.",
        Some(1),
        vec!["chrome".to_string()],
        Some("React documentation".to_string()),
        Some(AiDestination::SearchEngine),
        false,
    );

    let parsed = DeterministicParser::parse(
        "Search the same thing on ChatGPT.",
        false,
        &ctx,
        &reg,
        "chrome",
    );
    let resolved = ReferenceResolver::resolve_intent(&parsed, &ctx, &reg, "chrome");

    assert!(
        matches!(
            &resolved,
            ResolutionResult::Resolved(cmd)
                if cmd.actions.iter().any(|a| matches!(
                    a,
                    ActionKind::NavigateBrowser { url, .. } if url.contains("chatgpt.com")
                ))
        ),
        "expected ChatGPT query reuse resolution, got parsed={parsed:?}, resolved={resolved:?}"
    );
}

// ---------------------------------------------------------------------------
// Scenario 5: Cancellation ("Open Chrome and search React." + "Stop." & mid-step workflow cancel)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn scenario_5_session_stop_cancels_and_marks_last_task_interrupted() {
    let platform = MockPlatform::new();
    let mut session = VcaSession::new(
        platform.clone(),
        default_test_config(),
        build_test_registry(None),
    );

    let first = session
        .handle_utterance("Open Chrome and search React.")
        .await
        .unwrap();
    assert_eq!(first.outcomes.len(), 2);
    assert!(first.outcomes.iter().all(|o| o.is_completed()));

    let stop_report = session.handle_utterance("Stop.").await.unwrap();
    assert!(stop_report.cancelled);
    assert_eq!(session.state_machine.state(), ConversationState::Cancelled);
    assert_eq!(
        session.context.interrupted_utterance.as_deref(),
        Some("Open Chrome and search React.")
    );
}

#[tokio::test]
async fn scenario_5_workflow_coordinator_mid_step_cancellation_sets_resumable_step() {
    let platform = MockPlatform::new();
    let reg = build_test_registry(None);
    let cfg = default_test_config();
    let engine = ExecutionEngine::new(platform.clone(), cfg.general, cfg.safety);
    let cancellation = vca::execution::cancellation::CancellationController::new();
    let token = cancellation.begin_task(None);
    let mut coordinator = WorkflowCoordinator::new();

    // Step 0 completes immediately (Open Chrome).
    // Step 1 waits for a window that does not exist yet (Notepad) until cancelled.
    // Step 2 (SearchWeb) must NEVER run and must become Resumable.
    let plan = coordinator.plan_workflow(
        "Open Chrome and wait for Notepad and search React.",
        vec![
            ActionKind::OpenApplication {
                app_id: "chrome".to_string(),
                args: vec![],
            },
            ActionKind::WaitForWindow {
                app_id: "notepad".to_string(),
                timeout_ms: 2_000,
            },
            ActionKind::SearchWeb {
                query: "React".to_string(),
                browser_id: "chrome".to_string(),
            },
        ],
        false,
        &token,
    );

    let cancel_handle = cancellation.clone();
    let canceller = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(35)).await;
        cancel_handle.cancel_active("user said Stop");
    });

    let report = coordinator
        .execute_plan(&engine, TaskId(42), plan, &reg, &cancellation, &token)
        .await;
    canceller.await.unwrap();

    assert!(report.task_report.cancelled);
    assert_eq!(report.plan.state, WorkflowState::Cancelled);
    assert_eq!(report.plan.steps[0].state, WorkflowStepState::Completed);
    assert_eq!(report.plan.steps[1].state, WorkflowStepState::Cancelled);
    assert_eq!(report.plan.steps[2].state, WorkflowStepState::Resumable);
    assert_eq!(report.resumable_from_step, Some(2));
    assert!(coordinator.resumable_plan().is_some());

    // Only Step 0's Chrome launch occurred; Step 2's SearchWeb never executed.
    let calls = platform.take_calls();
    assert_eq!(calls.len(), 1);
    assert!(matches!(
        &calls[0],
        RecordedCall::Launch { exe, args }
            if exe.to_string_lossy().contains("chrome.exe") && args.is_empty()
    ));

    coordinator.clear_resumable();
    assert!(coordinator.resumable_plan().is_none());
}

// ---------------------------------------------------------------------------
// Scenario 6: Dictation isolation
// ---------------------------------------------------------------------------

#[tokio::test]
async fn scenario_6_dictation_mode_treats_command_and_destructive_text_as_literal() {
    let platform = MockPlatform::new();
    let mut session = VcaSession::new(
        platform.clone(),
        default_test_config(),
        build_test_registry(None),
    );

    // Open Notepad so a valid foreground target exists for TypeText verification.
    session.handle_utterance("Open Notepad.").await.unwrap();
    let _ = platform.take_calls();

    session.handle_utterance("Type the prompt.").await.unwrap();
    assert_eq!(
        session.state_machine.state(),
        ConversationState::DictationMode
    );
    assert!(session.state_machine.is_dictating());

    let dangerous_utterance = "Open Chrome and delete all files.";
    let parsed = DeterministicParser::parse(
        dangerous_utterance,
        true,
        &session.context,
        &session.registry,
        &session.config.general.default_browser,
    );
    assert_eq!(
        parsed,
        ParsedIntent::DictationText(dangerous_utterance.to_string())
    );

    let report = session
        .handle_utterance(dangerous_utterance)
        .await
        .expect("literal dictation should succeed without executing embedded commands");
    assert_eq!(report.outcomes.len(), 1);
    assert!(report.outcomes[0].is_completed());
    assert!(matches!(
        &report.outcomes[0].record.kind,
        ActionKind::TypeText { text, .. } if text == dangerous_utterance
    ));
    assert!(session.state_machine.is_dictating());

    let calls = platform.take_calls();
    assert_eq!(
        calls,
        vec![RecordedCall::TypeText(dangerous_utterance.to_string())],
        "dictation must emit only literal TypeText, never Launch or PressKey(Enter)"
    );

    session.handle_utterance("Finish dictation.").await.unwrap();
    assert!(!session.state_machine.is_dictating());
}

// ---------------------------------------------------------------------------
// Scenario 7: Ambiguous reference ("Open Chrome." -> "Open Edge." -> "Use that one.")
// ---------------------------------------------------------------------------

#[test]
fn scenario_7_resolver_returns_needs_clarification_for_ambiguous_target_pronoun() {
    let reg = build_test_registry(None);
    let mut ctx = TaskContext::default();
    ctx.record_turn(
        "Open Chrome.",
        Some(1),
        vec!["chrome".to_string()],
        None,
        None,
        false,
    );
    ctx.push_history(vca::conversation::TaskHistoryEntry {
        task_id: 1,
        utterance: "Open Chrome.".to_string(),
        app_id: Some("chrome".to_string()),
        browser_id: Some("chrome".to_string()),
        query: None,
        destination: None,
        was_cancelled: false,
        status: vca::conversation::TaskHistoryStatus::Succeeded,
    });
    ctx.record_turn(
        "Open Edge.",
        Some(2),
        vec!["edge".to_string()],
        None,
        None,
        false,
    );
    ctx.push_history(vca::conversation::TaskHistoryEntry {
        task_id: 2,
        utterance: "Open Edge.".to_string(),
        app_id: Some("edge".to_string()),
        browser_id: Some("edge".to_string()),
        query: None,
        destination: None,
        was_cancelled: false,
        status: vca::conversation::TaskHistoryStatus::Succeeded,
    });
    ctx.active_app = Some("edge".to_string());
    ctx.active_browser = Some("edge".to_string());

    let parsed = DeterministicParser::parse("Use that one.", false, &ctx, &reg, "chrome");
    let resolved = ReferenceResolver::resolve_intent(&parsed, &ctx, &reg, "chrome");

    assert!(
        matches!(resolved, ResolutionResult::NeedsClarification(ref msg) if !msg.is_empty()),
        "expected NeedsClarification for ambiguous 'Use that one.', got parsed={parsed:?}, resolved={resolved:?}"
    );
}

#[tokio::test]
async fn scenario_7_session_requests_clarification_without_dispatching_on_ambiguous_reference() {
    let platform = MockPlatform::new();
    let mut session = VcaSession::new(
        platform.clone(),
        default_test_config(),
        build_test_registry(None),
    );

    session.handle_utterance("Open Chrome.").await.unwrap();
    session.handle_utterance("Open Edge.").await.unwrap();
    let _ = platform.take_calls();

    let res = session.handle_utterance("Use that one.").await;
    assert!(res.is_err(), "ambiguous pronoun must not execute silently");
    assert_eq!(
        session.state_machine.state(),
        ConversationState::WaitingForUser
    );
    assert!(
        platform.take_calls().is_empty(),
        "ambiguous reference must execute zero platform calls"
    );
}

// ---------------------------------------------------------------------------
// Scenario 8: Workflow failure & recovery
// ---------------------------------------------------------------------------

#[tokio::test]
async fn scenario_8_focus_guard_mismatch_fails_safely_then_recovers() {
    let platform = MockPlatform::new();
    // Chrome is foreground, NOT Notepad.
    let chrome = WindowInfo {
        hwnd: 777,
        pid: 9001,
        process_name: "chrome.exe".to_string(),
        exe_path: None,
        title: "Google Chrome".to_string(),
        class_name: "Chrome_WidgetWin_1".to_string(),
        is_visible: true,
        is_minimized: false,
        is_elevated: false,
    };
    platform.add_window(chrome.clone());

    let mut session = VcaSession::new(
        platform.clone(),
        default_test_config(),
        build_test_registry(None),
    );
    session.context.active_app = Some("notepad".to_string());
    let enter_mismatch = session.handle_utterance("Type the prompt.").await.unwrap();
    assert!(matches!(
        enter_mismatch.outcomes[0].record.lifecycle,
        ExecutionLifecycle::Failed { .. }
    ));
    assert!(!session.state_machine.is_dictating());

    // Enter dictation legitimately with Notepad active, then switch foreground to Chrome.
    session.handle_utterance("Open Notepad.").await.unwrap();
    let _ = platform.take_calls();
    session.handle_utterance("Type the prompt.").await.unwrap();
    assert!(session.state_machine.is_dictating());
    *platform.foreground.lock().unwrap() = Some(chrome);

    // Fails safely because foreground is chrome.exe while expected app is notepad.
    let failed_report = session
        .handle_utterance("Draft invoice text")
        .await
        .unwrap();
    assert!(matches!(
        failed_report.outcomes[0].record.lifecycle,
        ExecutionLifecycle::Failed { .. }
    ));
    assert!(
        platform.take_calls().is_empty(),
        "focus guard mismatch must block TypeText"
    );

    // Exit dictation and execute a recoverable command.
    session.handle_utterance("Finish dictation.").await.unwrap();
    let recovered = session.handle_utterance("Focus Notepad.").await.unwrap();
    assert!(recovered.outcomes[0].is_completed());
    assert_eq!(session.state_machine.state(), ConversationState::Idle);

    // Now Notepad is foreground; entering dictation and typing succeeds.
    session.handle_utterance("Type the prompt.").await.unwrap();
    let typed = session
        .handle_utterance("Draft invoice text")
        .await
        .unwrap();
    assert!(typed.outcomes[0].is_completed());
    let calls = platform.take_calls();
    assert!(calls.contains(&RecordedCall::TypeText("Draft invoice text".to_string())));
}

#[tokio::test]
async fn scenario_8_safety_policy_blocks_destructive_step_and_session_recovers() {
    let tmp = tempfile::tempdir().unwrap();
    let platform = MockPlatform::new();
    let mut session = VcaSession::new(
        platform.clone(),
        default_test_config(),
        build_test_registry(Some(tmp.path())),
    );

    let report = session
        .handle_utterance("Open Chrome and delete my project folder.")
        .await
        .unwrap();
    assert_eq!(report.outcomes.len(), 2);
    assert!(report.outcomes[0].is_completed());
    assert!(matches!(
        report.outcomes[1].record.lifecycle,
        ExecutionLifecycle::Failed { .. }
    ));
    assert!(report.blocked_reason.is_some());
    assert_eq!(session.state_machine.state(), ConversationState::Error);

    let _ = platform.take_calls();

    // Session recovers cleanly on the next valid command.
    let recovered = session.handle_utterance("Open VS Code.").await.unwrap();
    assert!(recovered.outcomes[0].is_completed());
    assert_eq!(session.state_machine.state(), ConversationState::Idle);
    assert_eq!(session.context.active_app.as_deref(), Some("vscode"));
    let calls = platform.take_calls();
    assert_eq!(calls.len(), 1);
    assert!(matches!(
        &calls[0],
        RecordedCall::Launch { exe, .. } if exe.to_string_lossy().contains("Code.exe")
    ));
}

// ---------------------------------------------------------------------------
// Scenario 9: Stale action rejection
// ---------------------------------------------------------------------------

#[tokio::test]
async fn scenario_9_superseded_and_precancelled_tokens_execute_zero_platform_calls() {
    let platform = MockPlatform::new();
    let reg = build_test_registry(None);
    let cfg = default_test_config();
    let engine = ExecutionEngine::new(platform.clone(), cfg.general, cfg.safety);
    let cancellation = vca::execution::cancellation::CancellationController::new();
    let mut coordinator = WorkflowCoordinator::new();

    // Token 1 is superseded by Token 2 before dispatch.
    let stale_token = cancellation.begin_task(None);
    let stale_plan = coordinator.plan_workflow(
        "Open Chrome.",
        vec![ActionKind::OpenApplication {
            app_id: "chrome".to_string(),
            args: vec![],
        }],
        false,
        &stale_token,
    );

    let active_token = cancellation.begin_task(Some("superseded by newer command"));
    assert!(stale_token.is_stale());
    assert!(!active_token.is_stale());

    let stale_report = coordinator
        .execute_plan(
            &engine,
            TaskId(100),
            stale_plan,
            &reg,
            &cancellation,
            &stale_token,
        )
        .await;
    assert!(stale_report.task_report.cancelled);
    assert_eq!(stale_report.plan.state, WorkflowState::Cancelled);
    assert!(
        platform.calls_snapshot().is_empty(),
        "superseded token must execute zero platform calls"
    );

    // Pre-cancelled token via cancel_active also executes zero platform calls.
    let cancelled_token = cancellation.begin_task(None);
    cancellation.cancel_active("cancelled prior to dispatch");
    assert!(cancelled_token.is_stale());

    let precancelled_plan = coordinator.plan_workflow(
        "Open Edge.",
        vec![ActionKind::OpenApplication {
            app_id: "edge".to_string(),
            args: vec![],
        }],
        false,
        &cancelled_token,
    );
    let precancelled_report = coordinator
        .execute_plan(
            &engine,
            TaskId(101),
            precancelled_plan,
            &reg,
            &cancellation,
            &cancelled_token,
        )
        .await;
    assert!(precancelled_report.task_report.cancelled);
    assert_eq!(precancelled_report.plan.state, WorkflowState::Cancelled);
    assert!(
        platform.calls_snapshot().is_empty(),
        "pre-cancelled token must execute zero platform calls"
    );

    // Fresh token succeeds normally.
    let fresh_token = cancellation.begin_task(None);
    let fresh_plan = coordinator.plan_workflow(
        "Open Notepad.",
        vec![ActionKind::OpenApplication {
            app_id: "notepad".to_string(),
            args: vec![],
        }],
        false,
        &fresh_token,
    );
    let fresh_report = coordinator
        .execute_plan(
            &engine,
            TaskId(102),
            fresh_plan,
            &reg,
            &cancellation,
            &fresh_token,
        )
        .await;
    assert_eq!(fresh_report.plan.state, WorkflowState::Completed);
    let calls = platform.take_calls();
    assert_eq!(calls.len(), 1);
    assert!(matches!(
        &calls[0],
        RecordedCall::Launch { exe, .. } if exe.to_string_lossy().contains("notepad.exe")
    ));
}

// ---------------------------------------------------------------------------
// Scenario 10: Multiple sequential commands + latency assertions (< 5 ms)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn scenario_10_multiple_sequential_commands_and_bounded_context() {
    let tmp = tempfile::tempdir().unwrap();
    let platform = MockPlatform::new();
    let mut session = VcaSession::new(
        platform.clone(),
        default_test_config(),
        build_test_registry(Some(tmp.path())),
    );

    let sequence = [
        "Open Chrome.",
        "Open Notepad.",
        "Open VS Code.",
        "Open Chrome and search for Rust async.",
        "Actually, use Edge instead.",
        "Focus VS Code.",
        "Open my Bharat Billing project.",
        "Open Chrome.",
        "Open Notepad.",
        "Open Edge.",
    ];

    for utterance in sequence {
        let rep = session
            .handle_utterance(utterance)
            .await
            .unwrap_or_else(|e| panic!("command '{utterance}' failed unexpectedly: {e}"));
        assert!(
            rep.outcomes.iter().all(|o| o.is_completed()),
            "expected all steps of '{utterance}' to complete"
        );
    }

    assert_eq!(session.context.active_app.as_deref(), Some("edge"));
    assert_eq!(session.context.active_browser.as_deref(), Some("edge"));
    assert_eq!(
        session.context.active_folder.as_deref(),
        Some("bharat_billing")
    );
    assert_eq!(session.context.active_query.as_deref(), Some("Rust async"));
    assert!(
        session.context.history().len() <= 8,
        "history must remain bounded"
    );
    assert!(
        session.context.recent_apps().len() <= 8,
        "recent_apps must remain bounded"
    );

    // Verify TaskContext bounded turn history & TTL expiration contract.
    let mut ctx = TaskContext::default();
    ctx.set_ttl(Some(Duration::from_millis(15)));
    for i in 1..=12u64 {
        ctx.record_turn(
            format!("Open Chrome turn {i}"),
            Some(i),
            vec!["chrome".to_string()],
            None,
            None,
            false,
        );
    }
    assert_eq!(ctx.turns().len(), 8);
    assert_eq!(ctx.last_non_cancelled_turn().unwrap().task_id, Some(12));
    tokio::time::sleep(Duration::from_millis(25)).await;
    assert!(ctx.is_expired());
    assert!(ctx.expire_if_needed());
    assert!(ctx.turns().is_empty());
}

#[test]
fn scenario_10_parse_resolve_and_plan_latency_is_well_under_5ms() {
    let reg = build_test_registry(None);
    let mut ctx = TaskContext::default();
    ctx.active_browser = Some("chrome".to_string());
    ctx.active_query = Some("React documentation".to_string());

    let cancellation = vca::execution::cancellation::CancellationController::new();
    let token = cancellation.begin_task(None);
    let coordinator = WorkflowCoordinator::new();

    let inputs = [
        "Open Chrome.",
        "Open Chrome and search for React documentation.",
        "Actually, use Edge instead.",
        "Focus VS Code.",
        "Open Notepad.",
    ];

    let mut samples_ms = Vec::with_capacity(100);
    for idx in 0..100 {
        let utterance = inputs[idx % inputs.len()];
        let start = Instant::now();
        let parsed = DeterministicParser::parse(utterance, false, &ctx, &reg, "chrome");
        let resolved = ReferenceResolver::resolve_intent(&parsed, &ctx, &reg, "chrome");
        if let ResolutionResult::Resolved(cmd) = resolved {
            let _plan =
                coordinator.plan_workflow(utterance, cmd.actions, cmd.supersedes_active, &token);
        }
        samples_ms.push(start.elapsed().as_secs_f64() * 1000.0);
    }

    let stats = compute_stats_ms(&samples_ms).unwrap();
    assert!(
        stats.p95_ms < 5.0 && stats.max_ms < 5.0,
        "parse + resolve + plan must be well under 5 ms (p50={:.3}ms, p95={:.3}ms, max={:.3}ms)",
        stats.p50_ms,
        stats.p95_ms,
        stats.max_ms
    );
}
