mod common;

use common::{MockPlatform, RecordedCall, build_test_registry, default_test_config};
use std::time::Duration;
use vca::conversation::ConversationState;
use vca::execution::action::{ActionKind, ExecutionLifecycle, TaskId};
use vca::execution::engine::ExecutionEngine;
use vca::planner::VcaSession;

#[tokio::test]
async fn test_g_stop_cancels_pending_wait_and_blocks_stale_actions() {
    let platform = MockPlatform::new();
    let reg = build_test_registry(None);
    let cfg = default_test_config();
    let mut session = VcaSession::new(platform.clone(), cfg.clone(), reg.clone());

    let engine = ExecutionEngine::new(platform.clone(), cfg.general, cfg.safety);
    let cancellation = session.cancellation.clone();

    // Begin Task 1 waiting for a window that doesn't exist yet, followed by a delayed action.
    let stale_token = cancellation.begin_task(None);
    let reg_clone = reg.clone();
    let cancel_clone = cancellation.clone();

    let handle = tokio::spawn(async move {
        engine
            .execute_plan(
                TaskId(1),
                vec![
                    ActionKind::WaitForWindow {
                        app_id: "chrome".to_string(),
                        timeout_ms: 2000,
                    },
                    ActionKind::OpenApplication {
                        app_id: "chrome".to_string(),
                        args: vec![],
                    },
                ],
                &reg_clone,
                &cancel_clone,
                &stale_token,
            )
            .await
    });

    tokio::time::sleep(Duration::from_millis(30)).await;

    // Test G: user says "Stop."
    let stop_report = session.handle_utterance("Stop.").await.unwrap();
    assert!(stop_report.cancelled);
    assert_eq!(session.state_machine.state(), ConversationState::Cancelled);

    let stale_report = handle.await.unwrap();
    assert!(stale_report.cancelled);
    assert!(matches!(
        stale_report.outcomes[0].record.lifecycle,
        ExecutionLifecycle::Cancelled { .. }
    ));

    // Prove stale OpenApplication NEVER executed!
    let calls = platform.calls_snapshot();
    assert!(
        !calls
            .iter()
            .any(|c| matches!(c, RecordedCall::Launch { .. })),
        "stale delayed action must never execute after cancellation"
    );
}
