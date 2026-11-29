mod common;

use common::build_test_registry;
use vca::config::DictationConfig;
use vca::conversation::TaskContext;
use vca::execution::action::{ActionKind, KeyChord};
use vca::intent::{DeterministicParser, ParsedIntent};

#[test]
fn resolves_application_aliases_and_project_folders() {
    let tmp = tempfile::tempdir().unwrap();
    let reg = build_test_registry(Some(tmp.path()));
    let ctx = TaskContext::default();

    assert_eq!(
        DeterministicParser::parse("Open Chrome.", false, &ctx, &reg, "chrome"),
        ParsedIntent::Actions {
            actions: vec![ActionKind::OpenApplication {
                app_id: "chrome".to_string(),
                args: vec![],
            }],
            supersedes_active: false,
        }
    );

    assert_eq!(
        DeterministicParser::parse("Focus VS Code", false, &ctx, &reg, "chrome"),
        ParsedIntent::Actions {
            actions: vec![ActionKind::FocusApplication {
                app_id: "vscode".to_string(),
            }],
            supersedes_active: false,
        }
    );

    assert_eq!(
        DeterministicParser::parse(
            "Open my Bharat Billing project",
            false,
            &ctx,
            &reg,
            "chrome"
        ),
        ParsedIntent::Actions {
            actions: vec![ActionKind::OpenFolder {
                target: "bharat_billing".to_string(),
            }],
            supersedes_active: false,
        }
    );
}

#[test]
fn parses_compound_open_and_search_command() {
    let reg = build_test_registry(None);
    let ctx = TaskContext::default();

    let parsed = DeterministicParser::parse(
        "Open Chrome and search for today's gold rate.",
        false,
        &ctx,
        &reg,
        "chrome",
    );

    assert_eq!(
        parsed,
        ParsedIntent::Actions {
            actions: vec![
                ActionKind::OpenApplication {
                    app_id: "chrome".to_string(),
                    args: vec![],
                },
                ActionKind::SearchWeb {
                    query: "today's gold rate".to_string(),
                    browser_id: "chrome".to_string(),
                },
            ],
            supersedes_active: false,
        }
    );
}

#[test]
fn dictation_mode_treats_commands_as_literal_text_until_finish() {
    let reg = build_test_registry(None);
    let ctx = TaskContext::default();

    // Even command-like text must stay literal in dictation mode!
    let d1 = DeterministicParser::parse(
        "Open Chrome and delete my project folder",
        true,
        &ctx,
        &reg,
        "chrome",
    );
    assert_eq!(
        d1,
        ParsedIntent::DictationText("Open Chrome and delete my project folder".to_string())
    );

    let exit = DeterministicParser::parse("Finish dictation.", true, &ctx, &reg, "chrome");
    assert_eq!(
        exit,
        ParsedIntent::Actions {
            actions: vec![ActionKind::ExitDictation],
            supersedes_active: false,
        }
    );

    // When spoken exit is disabled, even "Finish dictation." stays literal so only Escape/hotkey exits.
    let no_spoken_exit = DictationConfig {
        allow_spoken_exit: false,
        ..Default::default()
    };
    let literal = DeterministicParser::parse_with_dictation(
        "Finish dictation.",
        true,
        &no_spoken_exit,
        &ctx,
        &reg,
        "chrome",
    );
    assert_eq!(
        literal,
        ParsedIntent::DictationText("Finish dictation.".to_string())
    );
}

#[test]
fn parses_key_chords() {
    let chord = KeyChord::parse("Ctrl+Shift+V").unwrap();
    assert_eq!(chord.modifiers.len(), 2);
    let reg = build_test_registry(None);
    let ctx = TaskContext::default();
    let parsed = DeterministicParser::parse("Press Ctrl+L", false, &ctx, &reg, "chrome");
    assert!(matches!(parsed, ParsedIntent::Actions { .. }));
}
