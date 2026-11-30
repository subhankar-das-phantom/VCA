mod common;

use common::{MockPlatform, RecordedCall, build_test_registry, default_test_config};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use vca::automation::platform::WindowInfo;
use vca::config::ReasoningConfig;
use vca::conversation::ConversationState;
use vca::execution::action::{ActionKind, ExecutionLifecycle};
use vca::planner::VcaSession;
use vca::reasoning::{
    ActionProposal, ProposalStatus, ProposedAction, ProposedActionKind, ProposedArguments,
    ReasoningCandidate, ReasoningError, ReasoningFuture, ReasoningHealth, ReasoningProvider,
    ReasoningRequest, ReasoningResponse, ReasoningTelemetry,
};
use vca::safety::{RiskLevel, SafetyPolicy};

type ScriptedResponse = Result<ActionProposal, ReasoningError>;

struct ScriptedReasoningProvider {
    config: ReasoningConfig,
    calls: AtomicUsize,
    requests: Mutex<Vec<ReasoningRequest>>,
    responses: Mutex<VecDeque<ScriptedResponse>>,
}

impl ScriptedReasoningProvider {
    fn new(responses: Vec<ScriptedResponse>) -> Arc<Self> {
        Arc::new(Self {
            config: ReasoningConfig {
                enabled: true,
                request_timeout_ms: 2_000,
                ..ReasoningConfig::default()
            },
            calls: AtomicUsize::new(0),
            requests: Mutex::new(Vec::new()),
            responses: Mutex::new(VecDeque::from(responses)),
        })
    }

    fn call_count(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    fn take_requests(&self) -> Vec<ReasoningRequest> {
        std::mem::take(&mut *self.requests.lock().unwrap())
    }
}

impl ReasoningProvider for ScriptedReasoningProvider {
    fn config(&self) -> &ReasoningConfig {
        &self.config
    }

    fn health(&self) -> ReasoningFuture<'_, ReasoningHealth> {
        Box::pin(async move {
            ReasoningHealth {
                available: true,
                ready: true,
                endpoint: Some("http://127.0.0.1:18080".to_string()),
                model_path: None,
                pid: Some(9001),
                last_error: None,
            }
        })
    }

    fn warm_up<'a>(
        &'a self,
        _token: &'a vca::execution::cancellation::TaskToken,
    ) -> ReasoningFuture<'a, Result<(), ReasoningError>> {
        Box::pin(async { Ok(()) })
    }

    fn propose_actions(
        &self,
        request: ReasoningRequest,
    ) -> ReasoningFuture<'_, Result<ReasoningResponse, ReasoningError>> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.requests.lock().unwrap().push(request);
            let next = self
                .responses
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| {
                    Err(ReasoningError::Transport(
                        "no scripted reasoning response queued".to_string(),
                    ))
                });
            match next {
                Ok(proposal) => {
                    let raw_output = serde_json::to_string(&proposal).unwrap_or_default();
                    Ok(ReasoningResponse {
                        candidate: ReasoningCandidate {
                            proposal,
                            raw_output,
                            prompt_tokens: Some(42),
                            completion_tokens: Some(18),
                        },
                        telemetry: ReasoningTelemetry {
                            cold_start_ms: None,
                            first_token_ms: Some(8.5),
                            total_ms: 19.0,
                            prompt_tokens: Some(42),
                            completion_tokens: Some(18),
                        },
                    })
                }
                Err(err) => Err(err),
            }
        })
    }

    fn shutdown(&self) -> ReasoningFuture<'_, Result<(), ReasoningError>> {
        Box::pin(async { Ok(()) })
    }
}

fn mock_window(hwnd: isize, pid: u32, process_name: &str, title: &str) -> WindowInfo {
    WindowInfo {
        hwnd,
        pid,
        process_name: process_name.to_string(),
        exe_path: None,
        title: title.to_string(),
        class_name: "MockWindow".to_string(),
        is_visible: true,
        is_minimized: false,
        is_elevated: false,
    }
}

fn resolved_proposal(actions: Vec<ProposedAction>) -> ActionProposal {
    ActionProposal {
        status: ProposalStatus::Resolved,
        actions,
        clarification: None,
    }
}

#[tokio::test]
async fn deterministic_command_never_invokes_reasoning_provider() {
    let platform = MockPlatform::new();
    let provider =
        ScriptedReasoningProvider::new(vec![Ok(resolved_proposal(vec![ProposedAction {
            kind: ProposedActionKind::OpenApplication,
            target: Some("notepad".to_string()),
            arguments: ProposedArguments::default(),
        }]))]);

    let mut session = VcaSession::new(
        platform.clone(),
        default_test_config(),
        build_test_registry(None),
    )
    .with_reasoning(provider.clone());

    let report = session.handle_utterance("Open Chrome").await.unwrap();
    assert_eq!(report.outcomes.len(), 1);
    assert_eq!(
        report.outcomes[0].record.lifecycle,
        ExecutionLifecycle::Completed
    );
    assert_eq!(provider.call_count(), 0);
    assert!(provider.take_requests().is_empty());

    let calls = platform.take_calls();
    assert_eq!(calls.len(), 1);
    assert!(matches!(
        &calls[0],
        RecordedCall::Launch { exe, .. } if exe.to_string_lossy().contains("chrome.exe")
    ));
}

#[tokio::test]
async fn unknown_or_contextual_command_invokes_reasoning_once_and_executes_validated_action() {
    let platform = MockPlatform::new();
    let provider =
        ScriptedReasoningProvider::new(vec![Ok(resolved_proposal(vec![ProposedAction {
            kind: ProposedActionKind::OpenApplication,
            target: Some("vscode".to_string()),
            arguments: ProposedArguments::default(),
        }]))]);

    let mut session = VcaSession::new(
        platform.clone(),
        default_test_config(),
        build_test_registry(None),
    )
    .with_reasoning(provider.clone());
    session.context.push_recent_app("vscode");

    let report = session
        .handle_utterance("Open the editor I used earlier")
        .await
        .unwrap();

    assert_eq!(provider.call_count(), 1);
    let requests = provider.take_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].context.recent_apps, vec!["vscode".to_string()]);

    assert_eq!(report.outcomes.len(), 1);
    assert_eq!(
        report.outcomes[0].record.lifecycle,
        ExecutionLifecycle::Completed
    );
    assert_eq!(
        report.outcomes[0].record.kind,
        ActionKind::OpenApplication {
            app_id: "vscode".to_string(),
            args: Vec::new(),
        }
    );

    let calls = platform.take_calls();
    assert_eq!(calls.len(), 1);
    assert!(matches!(
        &calls[0],
        RecordedCall::Launch { exe, .. } if exe.to_string_lossy().contains("Code.exe")
    ));
}

#[tokio::test]
async fn compound_utterance_via_reasoning_executes_ordered_open_then_search_web() {
    let platform = MockPlatform::new();
    let provider = ScriptedReasoningProvider::new(vec![Ok(resolved_proposal(vec![
        ProposedAction {
            kind: ProposedActionKind::OpenApplication,
            target: Some("chrome".to_string()),
            arguments: ProposedArguments::default(),
        },
        ProposedAction {
            kind: ProposedActionKind::SearchWeb,
            target: None,
            arguments: ProposedArguments {
                query: Some("rust tokio named pipes".to_string()),
                browser_id: Some("chrome".to_string()),
                ..ProposedArguments::default()
            },
        },
    ]))]);

    let mut session = VcaSession::new(
        platform.clone(),
        default_test_config(),
        build_test_registry(None),
    )
    .with_reasoning(provider.clone());

    let report = session
        .handle_utterance(
            "Could you bring up the web viewer and find info on rust tokio named pipes",
        )
        .await
        .unwrap();

    assert_eq!(provider.call_count(), 1);
    assert_eq!(report.outcomes.len(), 2);
    assert_eq!(
        report.outcomes[0].record.kind,
        ActionKind::OpenApplication {
            app_id: "chrome".to_string(),
            args: Vec::new(),
        }
    );
    assert_eq!(
        report.outcomes[1].record.kind,
        ActionKind::SearchWeb {
            query: "rust tokio named pipes".to_string(),
            browser_id: "chrome".to_string(),
        }
    );
    assert!(
        report
            .outcomes
            .iter()
            .all(|o| o.record.lifecycle == ExecutionLifecycle::Completed)
    );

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
                && args.iter().any(|a| a.contains("rust+tokio+named+pipes") || a.contains("rust%20tokio%20named%20pipes"))
    ));
}

#[tokio::test]
async fn ambiguous_target_from_reasoning_enters_waiting_for_user_without_execution() {
    let platform = MockPlatform::new();
    let provider = ScriptedReasoningProvider::new(vec![Ok(ActionProposal {
        status: ProposalStatus::NeedsClarification,
        actions: Vec::new(),
        clarification: Some("Did you mean Visual Studio Code or Antigravity IDE?".to_string()),
    })]);

    let mut session = VcaSession::new(
        platform.clone(),
        default_test_config(),
        build_test_registry(None),
    )
    .with_reasoning(provider.clone());

    let err = session
        .handle_utterance("Please pull up the spreadsheet app")
        .await
        .unwrap_err();

    assert_eq!(provider.call_count(), 1);
    assert!(err.contains("Visual Studio Code"));
    assert_eq!(
        session.state_machine.state(),
        ConversationState::WaitingForUser
    );
    assert!(platform.take_calls().is_empty());
}

#[tokio::test]
async fn dictation_mode_never_invokes_reasoning_and_types_literal_text_only() {
    let platform = MockPlatform::new();
    platform.add_window(mock_window(201, 5100, "notepad.exe", "Untitled - Notepad"));

    let provider =
        ScriptedReasoningProvider::new(vec![Ok(resolved_proposal(vec![ProposedAction {
            kind: ProposedActionKind::OpenApplication,
            target: Some("chrome".to_string()),
            arguments: ProposedArguments::default(),
        }]))]);

    let mut session = VcaSession::new(
        platform.clone(),
        default_test_config(),
        build_test_registry(None),
    )
    .with_reasoning(provider.clone());
    session.context.active_app = Some("notepad".to_string());

    session.handle_utterance("Type the prompt.").await.unwrap();
    assert!(session.state_machine.is_dictating());
    assert_eq!(provider.call_count(), 0);

    for dictated in [
        "open chrome and delete everything",
        "please pull up the spreadsheet app",
    ] {
        let report = session.handle_utterance(dictated).await.unwrap();
        assert_eq!(report.outcomes.len(), 1);
        assert_eq!(
            report.outcomes[0].record.lifecycle,
            ExecutionLifecycle::Completed
        );
        assert!(matches!(
            &report.outcomes[0].record.kind,
            ActionKind::TypeText { text, .. } if text == dictated
        ));
    }

    assert_eq!(provider.call_count(), 0);
    assert!(session.state_machine.is_dictating());
    assert_eq!(
        platform.take_calls(),
        vec![
            RecordedCall::TypeText("open chrome and delete everything".to_string()),
            RecordedCall::TypeText("please pull up the spreadsheet app".to_string()),
        ]
    );
}

#[tokio::test]
async fn model_cannot_authorize_destructive_close_action_when_confirmation_required() {
    let platform = MockPlatform::new();
    platform.add_window(mock_window(301, 6100, "notepad.exe", "Notes - Notepad"));

    let mut cfg = default_test_config();
    cfg.safety.require_confirm_for_close = true;

    let provider =
        ScriptedReasoningProvider::new(vec![Ok(resolved_proposal(vec![ProposedAction {
            kind: ProposedActionKind::CloseApplication,
            target: Some("notepad".to_string()),
            arguments: ProposedArguments::default(),
        }]))]);

    let reg = build_test_registry(None);
    assert_eq!(
        SafetyPolicy::evaluate(
            &ActionKind::CloseApplication {
                app_id: "notepad".to_string()
            },
            &cfg.safety,
            &reg
        )
        .risk_level(),
        RiskLevel::Confirm
    );

    let mut session = VcaSession::new(platform.clone(), cfg, reg).with_reasoning(provider.clone());

    let report = session
        .handle_utterance("Please wrap up my notes window")
        .await
        .unwrap();

    assert_eq!(provider.call_count(), 1);
    assert!(report.confirmation_prompt.is_some());
    assert!(session.has_pending_confirmation());
    assert_eq!(
        session.state_machine.state(),
        ConversationState::WaitingForUser
    );
    assert!(
        platform.take_calls().is_empty(),
        "CloseApplication must NOT execute before explicit user confirmation"
    );

    let confirm_report = session.handle_utterance("yes").await.unwrap();
    assert_eq!(confirm_report.outcomes.len(), 1);
    assert_eq!(
        confirm_report.outcomes[0].record.lifecycle,
        ExecutionLifecycle::Completed
    );
    assert_eq!(platform.take_calls(), vec![RecordedCall::CloseWindow(301)]);
}

#[tokio::test]
async fn dependent_action_press_key_does_not_execute_when_type_text_prerequisite_fails() {
    let platform = MockPlatform::new();
    // Foreground window is Chrome, NOT Notepad.
    platform.add_window(mock_window(401, 7100, "chrome.exe", "Google Chrome"));

    let provider = ScriptedReasoningProvider::new(vec![Ok(resolved_proposal(vec![
        ProposedAction {
            kind: ProposedActionKind::TypeText,
            target: None,
            arguments: ProposedArguments {
                text: Some("sensitive query".to_string()),
                expected_app_id: Some("notepad".to_string()),
                ..ProposedArguments::default()
            },
        },
        ProposedAction {
            kind: ProposedActionKind::PressKey,
            target: None,
            arguments: ProposedArguments {
                key: Some("Enter".to_string()),
                expected_app_id: Some("notepad".to_string()),
                ..ProposedArguments::default()
            },
        },
    ]))]);

    let mut session = VcaSession::new(
        platform.clone(),
        default_test_config(),
        build_test_registry(None),
    )
    .with_reasoning(provider.clone());

    let report = session
        .handle_utterance("Put sensitive query into my notes and submit it")
        .await
        .unwrap();

    assert_eq!(provider.call_count(), 1);
    assert_eq!(report.outcomes.len(), 1);
    assert!(matches!(
        report.outcomes[0].record.lifecycle,
        ExecutionLifecycle::Failed { .. }
    ));
    assert!(matches!(
        report.outcomes[0].record.kind,
        ActionKind::TypeText { .. }
    ));

    let calls = platform.take_calls();
    assert!(
        calls.is_empty(),
        "neither TypeText nor dependent PressKey(Enter) may execute on foreground mismatch: {calls:?}"
    );
}

#[tokio::test]
async fn confirmation_is_bound_to_generation_and_target_and_invalidated_on_supersede_or_cancel() {
    // 1. Wrong generation / cancelled token rejects confirmation.
    {
        let platform = MockPlatform::new();
        platform.add_window(mock_window(501, 8100, "notepad.exe", "Notes - Notepad"));

        let mut cfg = default_test_config();
        cfg.safety.require_confirm_for_close = true;

        let provider =
            ScriptedReasoningProvider::new(vec![Ok(resolved_proposal(vec![ProposedAction {
                kind: ProposedActionKind::CloseApplication,
                target: Some("notepad".to_string()),
                arguments: ProposedArguments::default(),
            }]))]);

        let mut session = VcaSession::new(platform.clone(), cfg, build_test_registry(None))
            .with_reasoning(provider);

        let report = session
            .handle_utterance("Please shut down my notes window")
            .await
            .unwrap();
        assert!(report.confirmation_prompt.is_some());

        let token1 = session.pending_confirmation_token().unwrap();
        let (_wf_id, gen1) = session.pending_confirmation_generation().unwrap();
        assert_eq!(token1.generation, gen1);

        // Superseding with a newer generation makes an unmatched token invalid.
        let newer_token = session.cancellation.begin_task(Some("new task"));
        assert!(newer_token.generation > gen1);

        let err_wrong_gen = session
            .authorize_confirmation_with_token("yes", &newer_token)
            .await
            .unwrap_err();
        assert!(err_wrong_gen.contains("stale") || err_wrong_gen.contains("generation"));
        assert!(platform.take_calls().is_empty());

        // Original token is now stale too and cannot authorize.
        let err_stale = session
            .authorize_confirmation_with_token("yes", &token1)
            .await
            .unwrap_err();
        assert!(err_stale.contains("stale"));
        assert!(platform.take_calls().is_empty());
    }

    // 2. Issuing a superseding command invalidates pending confirmation.
    {
        let platform = MockPlatform::new();
        platform.add_window(mock_window(502, 8200, "notepad.exe", "Notes - Notepad"));

        let mut cfg = default_test_config();
        cfg.safety.require_confirm_for_close = true;

        let provider =
            ScriptedReasoningProvider::new(vec![Ok(resolved_proposal(vec![ProposedAction {
                kind: ProposedActionKind::CloseApplication,
                target: Some("notepad".to_string()),
                arguments: ProposedArguments::default(),
            }]))]);

        let mut session = VcaSession::new(platform.clone(), cfg, build_test_registry(None))
            .with_reasoning(provider);

        session
            .handle_utterance("Please shut down my notes window")
            .await
            .unwrap();
        let old_token = session.pending_confirmation_token().unwrap();
        assert!(session.has_pending_confirmation());

        // Supersede by issuing a deterministic command instead of confirming.
        session.handle_utterance("Open Chrome").await.unwrap();
        assert!(!session.has_pending_confirmation());
        assert!(old_token.is_stale());

        let calls = platform.take_calls();
        assert!(
            !calls
                .iter()
                .any(|c| matches!(c, RecordedCall::CloseWindow(_)))
        );
        assert!(
            session
                .authorize_confirmation_with_token("yes", &old_token)
                .await
                .is_err()
        );
        assert!(platform.take_calls().is_empty());
    }

    // 3. Target window switching or closing invalidates confirmation before execution.
    {
        let platform = MockPlatform::new();
        let notepad = mock_window(503, 8300, "notepad.exe", "Notes - Notepad");
        let chrome = mock_window(504, 8301, "chrome.exe", "Google Chrome");
        platform.add_window(chrome.clone());
        platform.add_window(notepad.clone());

        let mut cfg = default_test_config();
        cfg.safety.require_confirm_for_close = true;

        let provider =
            ScriptedReasoningProvider::new(vec![Ok(resolved_proposal(vec![ProposedAction {
                kind: ProposedActionKind::CloseApplication,
                target: Some("notepad".to_string()),
                arguments: ProposedArguments::default(),
            }]))]);

        let mut session = VcaSession::new(platform.clone(), cfg, build_test_registry(None))
            .with_reasoning(provider);

        session
            .handle_utterance("Please shut down my notes window")
            .await
            .unwrap();
        let token = session.pending_confirmation_token().unwrap();

        // Foreground switches to Chrome -> confirmation refuses to close Notepad while unfocused.
        *platform.foreground.lock().unwrap() = Some(chrome);
        let switch_err = session
            .authorize_confirmation_with_token("yes", &token)
            .await
            .unwrap_err();
        assert!(switch_err.contains("foreground switched"));
        assert!(platform.take_calls().is_empty());

        // Original Notepad window closes -> confirmation is permanently invalidated.
        platform
            .windows
            .lock()
            .unwrap()
            .retain(|w| w.hwnd != notepad.hwnd);
        let closed_err = session
            .authorize_confirmation_with_token("yes", &token)
            .await
            .unwrap_err();
        assert!(closed_err.contains("closed"));
        assert!(!session.has_pending_confirmation());
        assert!(platform.take_calls().is_empty());
    }
}
