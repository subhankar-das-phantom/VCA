mod common;

use common::{MockPlatform, RecordedCall, build_test_registry, default_test_config};
use vca::conversation::ConversationState;
use vca::planner::VcaSession;

#[tokio::test]
async fn test_a_and_b_open_chrome_and_search() {
    let platform = MockPlatform::new();
    let mut session = VcaSession::new(
        platform.clone(),
        default_test_config(),
        build_test_registry(None),
    );

    // Test A: Open Chrome
    let rep_a = session.handle_utterance("Open Chrome.").await.unwrap();
    assert!(rep_a.outcomes[0].is_completed());
    assert_eq!(session.context.active_browser.as_deref(), Some("chrome"));

    // Test B: Open Chrome and search gold rate today
    let _ = platform.take_calls();
    let rep_b = session
        .handle_utterance("Open Chrome and search gold rate today.")
        .await
        .unwrap();
    assert_eq!(rep_b.outcomes.len(), 2);
    let calls = platform.take_calls();
    assert!(matches!(
        &calls[1],
        RecordedCall::Launch { exe, args }
            if exe.to_string_lossy().contains("chrome.exe")
                && args.iter().any(|a| a.contains("gold+rate+today"))
    ));
}

#[tokio::test]
async fn test_c_browser_correction_preserves_query_and_uses_edge() {
    let platform = MockPlatform::new();
    let mut session = VcaSession::new(
        platform.clone(),
        default_test_config(),
        build_test_registry(None),
    );

    session
        .handle_utterance("Open Chrome and search gold rate today.")
        .await
        .unwrap();
    let _ = platform.take_calls();

    // Test C: "No, use Edge instead."
    let rep = session
        .handle_utterance("No, use Edge instead.")
        .await
        .unwrap();
    assert!(rep.outcomes[0].is_completed());
    assert_eq!(session.context.active_browser.as_deref(), Some("edge"));
    assert_eq!(
        session.context.active_query.as_deref(),
        Some("gold rate today")
    );

    let calls = platform.take_calls();
    assert_eq!(calls.len(), 1);
    assert!(matches!(
        &calls[0],
        RecordedCall::Launch { exe, args }
            if exe.to_string_lossy().contains("msedge.exe")
                && args.iter().any(|a| a.contains("gold+rate+today"))
    ));
}

#[tokio::test]
async fn test_d_ai_destination_switch_reuses_previous_question() {
    let platform = MockPlatform::new();
    let mut session = VcaSession::new(
        platform.clone(),
        default_test_config(),
        build_test_registry(None),
    );

    session
        .handle_utterance("Ask Gemini today's silver rate.")
        .await
        .unwrap();
    assert_eq!(
        session.context.active_query.as_deref(),
        Some("today's silver rate")
    );
    let _ = platform.take_calls();

    // Test D: "Actually, use ChatGPT."
    session
        .handle_utterance("Actually, use ChatGPT.")
        .await
        .unwrap();
    assert_eq!(
        session.context.active_query.as_deref(),
        Some("today's silver rate")
    );
    let calls = platform.take_calls();
    assert!(matches!(
        &calls[0],
        RecordedCall::Launch { args, .. } if args.iter().any(|a| a.contains("chatgpt.com"))
    ));
}

#[tokio::test]
async fn test_e_and_f_dictation_never_auto_submits_until_explicit_submit() {
    let platform = MockPlatform::new();
    let mut session = VcaSession::new(
        platform.clone(),
        default_test_config(),
        build_test_registry(None),
    );

    // Test E
    session.handle_utterance("Open Antigravity.").await.unwrap();
    session.handle_utterance("Type the prompt.").await.unwrap();
    assert_eq!(
        session.state_machine.state(),
        ConversationState::DictationMode
    );

    session
        .handle_utterance("Build a responsive React dashboard.")
        .await
        .unwrap();
    // Still in DictationMode and NO Enter key sent!
    assert!(session.state_machine.is_dictating());

    session.handle_utterance("Finish dictation.").await.unwrap();
    assert!(!session.state_machine.is_dictating());

    let calls_before_submit = platform.take_calls();
    assert!(calls_before_submit.contains(&RecordedCall::TypeText(
        "Build a responsive React dashboard.".to_string()
    )));
    assert!(
        !calls_before_submit
            .iter()
            .any(|c| matches!(c, RecordedCall::PressKey(k) if k.contains("Enter"))),
        "Dictation must NEVER automatically submit!"
    );

    // Test F: explicit submit
    session
        .handle_utterance("Submit the prompt.")
        .await
        .unwrap();
    let calls_after_submit = platform.take_calls();
    assert!(
        calls_after_submit
            .iter()
            .any(|c| matches!(c, RecordedCall::PressKey(k) if k == "Enter"))
    );
}
