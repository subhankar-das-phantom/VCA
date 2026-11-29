mod common;

use common::{MockPlatform, RecordedCall, build_test_registry, default_test_config};
use std::path::PathBuf;
use vca::config::SafetyConfig;
use vca::execution::action::{ActionKind, ExecutionLifecycle};
use vca::planner::VcaSession;
use vca::safety::{RiskLevel, SafetyPolicy};

#[test]
fn classifies_safe_confirm_and_blocked_actions() {
    let tmp = tempfile::tempdir().unwrap();
    let reg = build_test_registry(Some(tmp.path()));
    let cfg = SafetyConfig::default();

    assert_eq!(
        SafetyPolicy::evaluate(
            &ActionKind::OpenApplication {
                app_id: "chrome".to_string(),
                args: vec![]
            },
            &cfg,
            &reg
        )
        .risk_level(),
        RiskLevel::Safe
    );

    assert_eq!(
        SafetyPolicy::evaluate(
            &ActionKind::DeletePath {
                target: "my Bharat Billing project".to_string(),
            },
            &cfg,
            &reg
        )
        .risk_level(),
        RiskLevel::Blocked
    );

    assert_eq!(
        SafetyPolicy::evaluate(
            &ActionKind::DeletePath {
                target: "temp_note.txt".to_string(),
            },
            &cfg,
            &reg
        )
        .risk_level(),
        RiskLevel::Confirm
    );

    assert_eq!(
        SafetyPolicy::evaluate(
            &ActionKind::RunShellCommand {
                command: "rm -rf /".to_string(),
            },
            &cfg,
            &reg
        )
        .risk_level(),
        RiskLevel::Blocked
    );

    assert_eq!(
        SafetyPolicy::evaluate(
            &ActionKind::OverwriteFile {
                path: PathBuf::from("important.txt"),
            },
            &cfg,
            &reg
        )
        .risk_level(),
        RiskLevel::Confirm
    );
}

#[tokio::test]
async fn test_h_open_chrome_proceeds_while_delete_project_folder_is_stopped() {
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

    // Step 1 (Open Chrome) succeeded; Step 2 (Delete project folder) was stopped by safety policy!
    assert_eq!(report.outcomes.len(), 2);
    assert_eq!(
        report.outcomes[0].record.lifecycle,
        ExecutionLifecycle::Completed
    );
    assert!(matches!(
        report.outcomes[1].record.lifecycle,
        ExecutionLifecycle::Failed { .. }
    ));
    assert!(report.blocked_reason.is_some());

    // Verify lifecycle history followed Created -> Planned -> Validated -> Dispatched -> Executing -> Verifying -> Completed for Step 1.
    assert_eq!(
        report.outcomes[0].record.lifecycle_history,
        vec![
            ExecutionLifecycle::Created,
            ExecutionLifecycle::Planned,
            ExecutionLifecycle::Validated,
            ExecutionLifecycle::Dispatched,
            ExecutionLifecycle::Executing,
            ExecutionLifecycle::Verifying,
            ExecutionLifecycle::Completed,
        ]
    );

    let calls = platform.take_calls();
    assert_eq!(calls.len(), 1);
    assert!(matches!(
        &calls[0],
        RecordedCall::Launch { exe, .. } if exe.to_string_lossy().contains("chrome.exe")
    ));
}

#[tokio::test]
async fn refuses_to_send_keystrokes_when_foreground_target_mismatches() {
    let platform = MockPlatform::new();
    // Simulate Chrome being in foreground instead of Antigravity.
    platform.add_window(vca::automation::platform::WindowInfo {
        hwnd: 99,
        pid: 1234,
        process_name: "chrome.exe".to_string(),
        exe_path: None,
        title: "Google Chrome".to_string(),
        class_name: "Chrome_WidgetWin_1".to_string(),
        is_visible: true,
        is_minimized: false,
        is_elevated: false,
    });

    let mut session = VcaSession::new(
        platform.clone(),
        default_test_config(),
        build_test_registry(None),
    );
    session.context.active_app = Some("antigravity".to_string());
    let enter_err = session.handle_utterance("Type the prompt.").await.unwrap();
    assert!(matches!(
        enter_err.outcomes[0].record.lifecycle,
        ExecutionLifecycle::Failed { .. }
    ));
    assert!(!session.state_machine.is_dictating());

    let report = session
        .handle_utterance("type Sensitive text that must not go to Chrome")
        .await
        .unwrap();

    assert!(matches!(
        report.outcomes[0].record.lifecycle,
        ExecutionLifecycle::Failed { .. }
    ));
    assert!(
        platform.take_calls().is_empty(),
        "must NEVER inject keyboard input into the wrong foreground window!"
    );
}
