use crate::automation::application::{ApplicationRegistry, RegisteredApp, RegisteredFolder};
use crate::config::{DictationConfig, ResponseStyle};
use crate::conversation::{AiDestination, TaskContext};
use crate::execution::action::{
    ActionKind, ClipboardHistoryOp, DictationEditOp, ExpandDesiredState, KeyChord,
    MonitorDirection, ScrollDirection, ToggleDesiredState, TtsControlOp, WindowLayoutOp,
};

/// Contextual reference or correction shape detected by the deterministic parser.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReferenceKind {
    /// E.g., "Actually, use Edge instead", "No, open VS Code instead", "Change the target to Notepad"
    Correction { replacement: String },
    /// E.g., "Search the same thing on ChatGPT", "Ask Gemini the same question"
    ReuseQuery {
        destination: Option<AiDestination>,
        target_phrase: Option<String>,
    },
    /// E.g., "Do the same", "Repeat that", "Do that again"
    RepeatLast,
    /// E.g., "Use that one", "Open that application", "Focus that app", "Close it"
    TargetPronoun {
        action_hint: Option<String>,
        raw_target: String,
    },
    /// E.g., "Summarize it", "Summarize that"
    SummarizeLast,
    /// E.g., "Summarize this", "Summarize this document"
    SummarizeActiveDocument,
    /// E.g., "Make it shorter", "Shorten the summary", "Brief summary"
    ShortenSummary,
    /// E.g., "Read that", "Read it", "Read this"
    ReadLast,
    /// E.g., "Copy the important points", "Copy the summary", "Copy that"
    CopyPoints,
    /// E.g., "Copy the commands", "Copy install commands"
    CopyCommands,
    /// E.g., "Find the installation instructions", "Find Rust steps on this page"
    FindInContent { query: String },
    /// E.g., "Write this in Notepad" -> check ambiguity / extracted text in VcaSession.
    PrepareWriteInApp { app_id: String },
}

/// Structured output from the deterministic command router (Layer 1 & Layer 2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParsedIntent {
    /// One or more deterministic actions ready for safety validation & planning.
    Actions {
        actions: Vec<ActionKind>,
        supersedes_active: bool,
    },
    /// Literal dictation text (produced only when `ConversationStateMachine::is_dictating()`).
    DictationText(String),
    /// Context correction replacing the browser while preserving the previous query/destination.
    SwitchBrowser { new_browser: String },
    /// Context correction replacing the AI destination while preserving the previous query.
    SwitchDestination { new_destination: AiDestination },
    /// Follow-up reference or correction delegated to `ReferenceResolver`.
    ReferenceRequest { kind: ReferenceKind, raw: String },
    /// Explicitly clears transient task/extracted context or full conversation history.
    ClearContext { include_history: bool },
    /// Explicit clarification prompt when reference/command is ambiguous.
    NeedsClarification { message: String },
    /// Replay previous interrupted or active task.
    ContinueLastTask,
    /// Unresolved command (falls back to Phase 6 optional local model or helpful message).
    Unresolved { raw: String },
}

/// Zero-LLM deterministic fast-path parser and context correction resolver.
pub struct DeterministicParser;

impl DeterministicParser {
    /// Parses spoken/typed input with default dictation exit phrase configuration.
    pub fn parse(
        input: &str,
        is_dictating: bool,
        context: &TaskContext,
        registry: &ApplicationRegistry,
        default_browser: &str,
    ) -> ParsedIntent {
        Self::parse_with_dictation(
            input,
            is_dictating,
            &DictationConfig::default(),
            context,
            registry,
            default_browser,
        )
    }

    /// Parses spoken/typed input respecting active `DictationMode`, configurable exit phrases,
    /// and bounded `TaskContext`.
    pub fn parse_with_dictation(
        input: &str,
        is_dictating: bool,
        dictation_cfg: &DictationConfig,
        context: &TaskContext,
        registry: &ApplicationRegistry,
        default_browser: &str,
    ) -> ParsedIntent {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return ParsedIntent::Unresolved { raw: String::new() };
        }

        let norm = normalize_command(trimmed);

        // In DictationMode, Escape/hotkey is primary; spoken exit phrases are configurable.
        // All other text is strictly literal and NEVER stripped of fillers or interpreted as commands!
        if is_dictating {
            if dictation_cfg.allow_spoken_exit
                && is_configured_finish_phrase(&norm, &dictation_cfg.spoken_exit_phrases)
            {
                return ParsedIntent::Actions {
                    actions: vec![ActionKind::ExitDictation],
                    supersedes_active: false,
                };
            }
            if norm == "cancel dictation" || is_cancel_phrase(&norm) {
                return ParsedIntent::Actions {
                    actions: vec![ActionKind::CancelTask {
                        reason: "user cancelled dictation".to_string(),
                    }],
                    supersedes_active: true,
                };
            }
            if let Some(op) = parse_dictation_edit_op(&norm) {
                return ParsedIntent::Actions {
                    actions: vec![ActionKind::DictationEdit { op }],
                    supersedes_active: false,
                };
            }
            return ParsedIntent::DictationText(trimmed.to_string());
        }

        // Strip conversational/polite lead-ins only at command boundaries (never inside payloads).
        let cmd_stripped = strip_polite_prefixes(trimmed);
        let cmd_aliased = normalize_command_stt_aliases(cmd_stripped);
        let cmd_raw = cmd_aliased.as_str();
        let cmd_norm = normalize_command(cmd_raw);
        if cmd_norm.is_empty() {
            return ParsedIntent::Unresolved {
                raw: trimmed.to_string(),
            };
        }

        // Fast global stop / cancel check.
        if is_cancel_phrase(&norm) || is_cancel_phrase(&cmd_norm) {
            return ParsedIntent::Actions {
                actions: vec![ActionKind::CancelTask {
                    reason: format!("user requested '{trimmed}'"),
                }],
                supersedes_active: true,
            };
        }

        if is_continue_phrase(&cmd_norm) {
            return ParsedIntent::ContinueLastTask;
        }

        if is_repeat_last_phrase(&cmd_norm) {
            return ParsedIntent::ReferenceRequest {
                kind: ReferenceKind::RepeatLast,
                raw: trimmed.to_string(),
            };
        }

        // Context corrections, query reuse, and pronoun references.
        if let Some(intent) = try_parse_context_or_reference(
            trimmed,
            cmd_raw,
            &cmd_norm,
            context,
            registry,
            default_browser,
        ) {
            return intent;
        }

        // Structured multi-step desktop note + save + verify workflow ("Open Notepad, write a short development note, save it on my desktop, and tell me when it is done").
        if let Some(actions) = parse_create_and_save_note_command(&cmd_norm, cmd_raw) {
            return ParsedIntent::Actions {
                actions,
                supersedes_active: false,
            };
        }

        // Follow-up Save-As in the active editor ("Save it as installation-notes.txt" / "Save it as VCA-test.txt in my VCA Testing folder").
        let active_save_app = context
            .active_app
            .as_deref()
            .or_else(|| context.effective_live_app());
        if let Some(intent) =
            parse_standalone_save_as_intent(&cmd_norm, cmd_raw, active_save_app, registry)
        {
            return intent;
        }

        // Compound clauses split cleanly on ", and then " / " and then " / ", then " / " then " / " and "
        // while keeping "search for X and Y" and "type X and Y" intact.
        let clauses = split_compound_clauses(cmd_raw);
        if clauses.len() > 1 {
            let mut combined = Vec::new();
            let mut active_browser_in_chain =
                context.preferred_browser(default_browser).to_string();
            let mut active_app_in_chain = context.active_app.clone();

            for clause in clauses {
                if let Some(mut sub_actions) = parse_single_clause(
                    clause,
                    &active_browser_in_chain,
                    active_app_in_chain.as_deref(),
                    true,
                    context,
                    registry,
                ) {
                    for act in &sub_actions {
                        match act {
                            ActionKind::OpenApplication { app_id, .. }
                            | ActionKind::FocusApplication { app_id } => {
                                active_app_in_chain = Some(app_id.clone());
                                if is_browser_id(app_id) {
                                    active_browser_in_chain = app_id.clone();
                                }
                            }
                            ActionKind::NavigateBrowser { browser_id, .. }
                            | ActionKind::SearchWeb { browser_id, .. }
                            | ActionKind::BrowserNewTab { browser_id, .. }
                            | ActionKind::BrowserSwitchTab { browser_id, .. }
                            | ActionKind::BrowserSwitchOtherTab { browser_id } => {
                                active_browser_in_chain = browser_id.clone();
                                active_app_in_chain = Some(browser_id.clone());
                            }
                            ActionKind::ClickElement { target }
                                if target.eq_ignore_ascii_case("New chat") =>
                            {
                                active_app_in_chain
                                    .get_or_insert_with(|| active_browser_in_chain.clone());
                            }
                            _ => {}
                        }
                    }
                    combined.append(&mut sub_actions);
                } else {
                    return ParsedIntent::Unresolved {
                        raw: normalize_command_stt_aliases(trimmed),
                    };
                }
            }
            if !combined.is_empty() {
                let planned = ensure_readiness_before_input_actions(combined);
                return ParsedIntent::Actions {
                    actions: planned,
                    supersedes_active: false,
                };
            }
        }

        // Single-clause deterministic fast path.
        let browser = context.preferred_browser(default_browser);
        if let Some(actions) = parse_single_clause(
            cmd_raw,
            browser,
            context.active_app.as_deref(),
            false,
            context,
            registry,
        ) {
            return ParsedIntent::Actions {
                actions,
                supersedes_active: false,
            };
        }

        ParsedIntent::Unresolved {
            raw: normalize_command_stt_aliases(trimmed),
        }
    }
}

fn parse_single_clause(
    raw_clause: &str,
    active_browser: &str,
    active_app: Option<&str>,
    in_chain: bool,
    context: &TaskContext,
    registry: &ApplicationRegistry,
) -> Option<Vec<ActionKind>> {
    let clean_raw = strip_polite_prefixes(raw_clause.trim());
    let norm = normalize_command(clean_raw);
    if norm.is_empty() {
        return None;
    }

    if is_finish_dictation_phrase(&norm) {
        return Some(vec![ActionKind::ExitDictation]);
    }
    if matches!(norm.as_str(), "pause dictation" | "resume dictation")
        && let Some(op) = parse_dictation_edit_op(&norm)
    {
        return Some(vec![ActionKind::DictationEdit { op }]);
    }

    if let Some(actions) = parse_history_help_and_retry_command(&norm) {
        return Some(actions);
    }

    if let Some(actions) = parse_routine_command(&norm) {
        return Some(actions);
    }

    if let Some(actions) = parse_clipboard_productivity_command(&norm) {
        return Some(actions);
    }

    if let Some(actions) = parse_desktop_productivity_command(&norm, active_browser, registry) {
        return Some(actions);
    }

    if matches!(
        norm.as_str(),
        "type the prompt"
            | "type this prompt"
            | "type a prompt"
            | "type prompt"
            | "start dictation"
            | "begin dictation"
            | "dictate"
            | "start dictating"
    ) {
        return Some(vec![ActionKind::EnterDictation {
            target_app_id: active_app.map(str::to_string),
        }]);
    }

    if matches!(
        norm.as_str(),
        "submit" | "submit the prompt" | "submit prompt" | "send the prompt" | "send prompt"
    ) {
        return Some(vec![ActionKind::SubmitPrompt {
            expected_app_id: active_app.map(str::to_string),
        }]);
    }

    if let Some(rest) = strip_any_prefix(&norm, &["wait until ", "wait for "]) {
        let target_raw = rest
            .trim_end_matches(" is ready")
            .trim_end_matches(" loads")
            .trim_end_matches(" to load")
            .trim_end_matches(" to open")
            .trim_end_matches(" to start")
            .trim();
        let resolved_app = if matches!(target_raw, "it" | "that") {
            active_app.map(str::to_string)
        } else {
            resolve_app_target(target_raw, active_browser, registry).map(|a| a.id.clone())
        };
        if let Some(app_id) = resolved_app {
            return Some(vec![ActionKind::WaitForWindow {
                app_id,
                timeout_ms: 0,
            }]);
        }
    }

    // Safety-guarded destructive intents (so SafetyPolicy stops them explicitly!).
    if let Some(target) = strip_any_prefix(&norm, &["delete ", "remove ", "erase ", "wipe ", "rm "])
    {
        return Some(vec![ActionKind::DeletePath {
            target: target.trim().to_string(),
        }]);
    }

    // Keep shell command forms routing strictly to RunShellCommand BEFORE "run " app launch!
    if let Some(cmd) = strip_any_prefix(&norm, &["run command ", "execute shell ", "run shell "]) {
        return Some(vec![ActionKind::RunShellCommand {
            command: cmd.trim().to_string(),
        }]);
    }

    // AI destination prompts ("Ask Gemini <query>", "Ask ChatGPT <query>").
    if let Some((dest, rest_norm)) = parse_ask_ai_prefix(&norm) {
        let query = if is_reuse_query_phrase(rest_norm) {
            context.active_query.clone().unwrap_or_default()
        } else {
            let keywords: &[&str] = match dest {
                AiDestination::Gemini => &["gemini"],
                AiDestination::ChatGpt | AiDestination::SearchEngine => {
                    &["chatgpt", "chat gpt", "chat-gpt"]
                }
            };
            keywords
                .iter()
                .filter_map(|kw| extract_original_suffix(clean_raw, kw))
                .next()
                .unwrap_or_else(|| rest_norm.trim().to_string())
        };
        let query_opt = (!query.is_empty()).then_some(query.as_str());
        return Some(vec![ActionKind::NavigateBrowser {
            url: dest.url_for_query(query_opt),
            browser_id: active_browser.to_string(),
        }]);
    }
    if matches!(
        norm.as_str(),
        "ask gemini"
            | "ask chatgpt"
            | "ask chat gpt"
            | "open gemini"
            | "open chatgpt"
            | "open chat gpt"
    ) {
        let dest = if norm.contains("gemini") {
            AiDestination::Gemini
        } else {
            AiDestination::ChatGpt
        };
        return Some(vec![ActionKind::NavigateBrowser {
            url: dest.url_for_query(None),
            browser_id: active_browser.to_string(),
        }]);
    }

    // Browser history & page lifecycle ("go back", "go forward", "reload", "refresh page", "read the page").
    if matches!(
        norm.as_str(),
        "go back"
            | "back"
            | "navigate back"
            | "previous page"
            | "go back a page"
            | "go back one page"
            | "take me back"
            | "go back in chrome"
            | "go back in edge"
    ) {
        let browser = if norm.ends_with(" chrome") {
            "chrome"
        } else if norm.ends_with(" edge") {
            "edge"
        } else {
            active_browser
        };
        return Some(vec![ActionKind::BrowserNavigateBack {
            browser_id: browser.to_string(),
        }]);
    }
    if matches!(
        norm.as_str(),
        "go forward"
            | "forward"
            | "navigate forward"
            | "next page"
            | "go forward a page"
            | "go forward in chrome"
            | "go forward in edge"
    ) {
        let browser = if norm.ends_with(" chrome") {
            "chrome"
        } else if norm.ends_with(" edge") {
            "edge"
        } else {
            active_browser
        };
        return Some(vec![ActionKind::BrowserNavigateForward {
            browser_id: browser.to_string(),
        }]);
    }
    if matches!(
        norm.as_str(),
        "reload"
            | "reload page"
            | "reload the page"
            | "refresh"
            | "refresh page"
            | "refresh the page"
    ) {
        return Some(vec![ActionKind::BrowserReload {
            browser_id: active_browser.to_string(),
        }]);
    }
    if matches!(
        norm.as_str(),
        "read aloud"
            | "read this aloud"
            | "read it aloud"
            | "read that aloud"
            | "read out loud"
            | "read this out loud"
            | "read it out loud"
            | "read that out loud"
            | "read active window aloud"
            | "read the active window aloud"
            | "read this window aloud"
            | "read page aloud"
            | "read this page aloud"
            | "read the page aloud"
            | "speak this"
            | "speak it"
            | "read this to me"
            | "read it to me"
    ) {
        return Some(vec![ActionKind::ReadAloud { max_chars: 2500 }]);
    }
    if matches!(
        norm.as_str(),
        "stop reading"
            | "stop reading aloud"
            | "stop speaking"
            | "stop read aloud"
            | "cancel reading"
    ) {
        return Some(vec![ActionKind::ControlReadAloud {
            op: crate::execution::action::TtsControlOp::Stop,
        }]);
    }
    if matches!(
        norm.as_str(),
        "pause reading" | "pause reading aloud" | "pause speaking" | "pause read aloud"
    ) {
        return Some(vec![ActionKind::ControlReadAloud {
            op: crate::execution::action::TtsControlOp::Pause,
        }]);
    }
    if matches!(
        norm.as_str(),
        "continue reading"
            | "continue reading aloud"
            | "resume reading"
            | "resume reading aloud"
            | "resume speaking"
            | "keep reading"
    ) {
        return Some(vec![ActionKind::ControlReadAloud {
            op: TtsControlOp::Resume,
        }]);
    }
    if let Some(actions) = parse_tts_and_style_command(&norm) {
        return Some(actions);
    }
    if matches!(
        norm.as_str(),
        "read page"
            | "read the page"
            | "read this page"
            | "read that page"
            | "summarize page"
            | "summarize the page"
            | "summarize this page"
            | "summarize current page"
            | "read current page"
            | "what is on this page"
            | "what's on this page"
            | "whats on this page"
            | "what is on the page"
            | "what's on the page"
            | "whats on the page"
            | "what does this page say"
            | "find the error on this page"
            | "find errors on this page"
            | "find the error on the page"
            | "check this page for errors"
    ) {
        return Some(vec![ActionKind::ReadPage { max_chars: 4000 }]);
    }

    if matches!(
        norm.as_str(),
        "what is on my screen"
            | "what's on my screen"
            | "whats on my screen"
            | "what is displayed on my screen"
            | "what's displayed on my screen"
            | "whats displayed on my screen"
            | "what is on the screen"
            | "what's on the screen"
            | "whats on the screen"
            | "what is on screen"
            | "read screen"
            | "read my screen"
            | "read the screen"
            | "inspect screen"
            | "read window"
            | "read this window"
            | "read that window"
            | "read the window"
            | "read active window"
            | "read the active window"
            | "read current window"
            | "what is in this window"
            | "what's in this window"
            | "whats in this window"
            | "what does this window show"
            | "explain what this window is showing"
            | "explain what this application is showing"
    ) {
        return Some(vec![ActionKind::ReadActiveWindow {
            max_chars: 4000,
            focus_query: None,
        }]);
    }

    // Topic-first summarize phrasing (e.g. "The anti-gravity EXE that is currently open, can you summarise that?")
    if !norm.starts_with("summarize ")
        && !norm.contains("summarize it in ")
        && !norm.contains("summarize this in ")
        && let Some((before, after)) = norm.split_once("summarize ")
        && matches!(
            after.trim(),
            "that"
                | "this"
                | "it"
                | "that window"
                | "this window"
                | "the window"
                | "that app"
                | "this app"
                | "that page"
                | "this page"
        )
    {
        let cleaned_words: Vec<&str> = before
            .split_whitespace()
            .filter(|w| {
                !matches!(
                    *w,
                    "the"
                        | "this"
                        | "that"
                        | "current"
                        | "currently"
                        | "running"
                        | "open"
                        | "opened"
                        | "active"
                        | "my"
                        | "window"
                        | "app"
                        | "application"
                        | "exe"
                        | "is"
                        | "can"
                        | "you"
                        | "could"
                        | "would"
                        | "please"
                        | "of"
                        | "in"
                        | "for"
                )
            })
            .collect();
        let candidate_raw = cleaned_words.join(" ");
        let candidate = candidate_raw
            .strip_suffix(".exe")
            .unwrap_or(&candidate_raw)
            .trim();
        if !candidate.is_empty()
            && let Some(app) = registry.resolve_app(candidate)
        {
            let read_action = if is_browser_id(&app.id) {
                ActionKind::ReadPage { max_chars: 4000 }
            } else {
                ActionKind::ReadActiveWindow {
                    max_chars: 4000,
                    focus_query: None,
                }
            };
            return Some(vec![
                ActionKind::FocusApplication {
                    app_id: app.id.clone(),
                },
                read_action,
            ]);
        }
    }

    // Strip stray STT-captured utterance-start lead-in before polite summarize requests
    // (e.g., "The can you summarize the currently open notepad?"). Never match mid-sentence.
    let effective_summarize_norm = norm.strip_prefix("summarize ").or_else(|| {
        const LEAD_INS: &[&str] = &["", "the ", "a ", "an ", "hey ", "ok ", "okay ", "so "];
        const POLITE_PREFIXES: &[&str] = &[
            "can you summarize ",
            "could you summarize ",
            "would you summarize ",
            "please summarize ",
        ];
        for lead in LEAD_INS {
            if let Some(after_lead) = norm.strip_prefix(lead) {
                for prefix in POLITE_PREFIXES {
                    if let Some(after) = after_lead.strip_prefix(prefix) {
                        return Some(after);
                    }
                }
            }
        }
        None
    });
    if let Some(target_raw) = effective_summarize_norm
        && !norm.contains("summarize it in ")
        && !norm.contains("summarize this in ")
    {
        // Deterministic "summarize <app>" (e.g. "Can you summarise the currently running antigravity.exe?").
        let cleaned_words: Vec<&str> = target_raw
            .split_whitespace()
            .filter(|w| {
                !matches!(
                    *w,
                    "the"
                        | "this"
                        | "that"
                        | "current"
                        | "currently"
                        | "running"
                        | "open"
                        | "opened"
                        | "active"
                        | "my"
                        | "window"
                        | "app"
                        | "application"
                        | "exe"
                        | "of"
                        | "in"
                        | "for"
                )
            })
            .collect();
        let candidate_raw = cleaned_words.join(" ");
        let candidate = candidate_raw
            .strip_suffix(".exe")
            .unwrap_or(&candidate_raw)
            .trim();
        if !candidate.is_empty()
            && let Some(app) = registry.resolve_app(candidate)
        {
            let read_action = if is_browser_id(&app.id) {
                ActionKind::ReadPage { max_chars: 4000 }
            } else {
                ActionKind::ReadActiveWindow {
                    max_chars: 4000,
                    focus_query: None,
                }
            };
            return Some(vec![
                ActionKind::FocusApplication {
                    app_id: app.id.clone(),
                },
                read_action,
            ]);
        }
    }

    if matches!(
        norm.as_str(),
        "what is currently open"
            | "what's currently open"
            | "whats currently open"
            | "what is open"
            | "what's open"
            | "whats open"
            | "what is open right now"
            | "what's open right now"
            | "whats open right now"
            | "what window is open"
            | "what windows are open"
            | "what app is open"
            | "what app is currently open"
            | "what application is open"
            | "what application is currently open"
            | "what is currently active"
            | "what's currently active"
            | "whats currently active"
            | "what is active"
            | "what's active"
            | "whats active"
            | "which window is active"
            | "which app is active"
    ) {
        return Some(vec![ActionKind::InspectOpenContext]);
    }

    if matches!(
        norm.as_str(),
        "find the error in this window"
            | "find error in this window"
            | "find errors in this window"
            | "find the error on screen"
            | "find the error on my screen"
            | "check this window for errors"
            | "what is the error in this window"
            | "what's the error in this window"
            | "whats the error in this window"
    ) {
        return Some(vec![ActionKind::ReadActiveWindow {
            max_chars: 4000,
            focus_query: Some("error".to_string()),
        }]);
    }

    if matches!(
        norm.as_str(),
        "read clipboard"
            | "read the clipboard"
            | "read my clipboard"
            | "show clipboard"
            | "check clipboard"
            | "what is in my clipboard"
            | "what's in my clipboard"
            | "whats in my clipboard"
            | "what is on my clipboard"
            | "what's on my clipboard"
            | "whats on my clipboard"
    ) {
        return Some(vec![ActionKind::ReadClipboard { max_chars: 4000 }]);
    }

    if matches!(
        norm.as_str(),
        "paste"
            | "paste it"
            | "paste them"
            | "paste the summary"
            | "paste the points"
            | "paste clipboard"
    ) {
        return Some(vec![ActionKind::PressKey {
            chord: KeyChord {
                modifiers: vec![crate::execution::action::Modifier::Ctrl],
                key: crate::execution::action::KeyCode::Char('V'),
            },
            expected_app_id: active_app.map(str::to_string),
        }]);
    }

    if matches!(
        norm.as_str(),
        "read the currently selected text"
            | "read currently selected text"
            | "read the selected text"
            | "read selected text"
            | "what text is selected"
            | "whats selected"
            | "what is selected"
    ) {
        return Some(vec![ActionKind::ReadSelectedText { max_chars: 4000 }]);
    }

    if let Some(actions) = parse_prepare_summary_in_app_command(&norm, active_browser, registry) {
        return Some(actions);
    }

    if matches!(
        norm.as_str(),
        "read relevant information"
            | "read the relevant information"
            | "extract relevant information"
            | "read this documentation"
            | "read the documentation"
    ) {
        return Some(vec![ActionKind::ReadPage { max_chars: 4000 }]);
    }

    if let Some(actions) = parse_inspect_controls_command(&norm, active_browser, registry) {
        return Some(actions);
    }

    if let Some(actions) =
        parse_window_layout_command(&norm, active_browser, active_app, in_chain, registry)
    {
        return Some(actions);
    }

    // Browser scrolling ("scroll down", "scroll up", "scroll left", "scroll right", "scroll a little", "scroll further").
    if let Some(actions) = parse_browser_assistant_command(&norm, active_browser) {
        return Some(actions);
    }
    if let Some(rest) = strip_any_prefix(&norm, &["scroll "]) {
        let (dir, amount) = if rest.starts_with("down a little")
            || rest.starts_with("a little")
            || rest.starts_with("slightly")
        {
            (Some(ScrollDirection::Down), 180)
        } else if rest.starts_with("up a little") || rest.starts_with("up slightly") {
            (Some(ScrollDirection::Up), 180)
        } else if rest.starts_with("down further")
            || rest.starts_with("further")
            || rest.starts_with("more")
            || rest.starts_with("a lot")
        {
            (Some(ScrollDirection::Down), 750)
        } else if rest.starts_with("up further")
            || rest.starts_with("up more")
            || rest.starts_with("up a lot")
        {
            (Some(ScrollDirection::Up), 750)
        } else if rest.starts_with("down") {
            (Some(ScrollDirection::Down), 400)
        } else if rest.starts_with("up") {
            (Some(ScrollDirection::Up), 400)
        } else if rest.starts_with("left") {
            (Some(ScrollDirection::Left), 400)
        } else if rest.starts_with("right") {
            (Some(ScrollDirection::Right), 400)
        } else {
            (None, 400)
        };
        if let Some(direction) = dir {
            return Some(vec![ActionKind::Scroll { direction, amount }]);
        }
    }

    // Browser tab operations ("open a new tab", "open another tab", "open new tab to X", "switch to the X tab", "close tab").
    if matches!(
        norm.as_str(),
        "open a new tab" | "open new tab" | "new tab" | "open another tab" | "another tab"
    ) {
        return Some(vec![ActionKind::BrowserNewTab {
            browser_id: active_browser.to_string(),
            url: None,
        }]);
    }
    if let Some(browser_target) = strip_any_prefix(
        &norm,
        &[
            "open another tab in ",
            "open a new tab in ",
            "open new tab in ",
            "new tab in ",
        ],
    ) && let Some(app) = resolve_app_target(browser_target, active_browser, registry)
        && is_browser_id(&app.id)
    {
        return Some(vec![ActionKind::BrowserNewTab {
            browser_id: app.id.clone(),
            url: None,
        }]);
    }
    if let Some(rest) = strip_any_prefix(
        clean_raw.trim(),
        &[
            "open a new tab to ",
            "open new tab to ",
            "open a new tab for ",
            "open new tab for ",
        ],
    ) && let Some(url) = resolve_tab_navigation_url(rest)
    {
        return Some(vec![ActionKind::BrowserNewTab {
            browser_id: active_browser.to_string(),
            url: Some(url),
        }]);
    }
    if let Some(open_target) = strip_any_prefix(
        clean_raw.trim(),
        &["open ", "go to ", "navigate to ", "visit ", "launch "],
    ) && let Some(inner) =
        strip_trailing_ci(trim_trailing_sentence_punct(open_target), " in a new tab")
            .or_else(|| strip_trailing_ci(trim_trailing_sentence_punct(open_target), " in new tab"))
        && let Some(url) = resolve_tab_navigation_url(inner)
    {
        return Some(vec![ActionKind::BrowserNewTab {
            browser_id: active_browser.to_string(),
            url: Some(url),
        }]);
    }
    if let Some((new_chat_dest, _matched)) = parse_new_chat_phrase(&norm) {
        if let Some(dest) = new_chat_dest {
            return Some(vec![
                ActionKind::NavigateBrowser {
                    url: dest.url_for_query(None),
                    browser_id: active_browser.to_string(),
                },
                ActionKind::ClickElement {
                    target: "New chat".to_string(),
                },
            ]);
        }
        return Some(vec![ActionKind::ClickElement {
            target: "New chat".to_string(),
        }]);
    }
    if matches!(
        norm.as_str(),
        "don't save"
            | "dont save"
            | "don't save it"
            | "dont save it"
            | "do not save"
            | "do not save it"
    ) {
        return Some(vec![ActionKind::CancelTask {
            reason: "user requested not to save".to_string(),
        }]);
    }

    if matches!(
        norm.as_str(),
        "use the other tab"
            | "use other tab"
            | "switch to the other tab"
            | "switch to other tab"
            | "go to the other tab"
            | "go to other tab"
            | "other tab"
    ) {
        return Some(vec![ActionKind::BrowserSwitchOtherTab {
            browser_id: active_browser.to_string(),
        }]);
    }

    if matches!(
        norm.as_str(),
        "close tab" | "close the tab" | "close this tab" | "close current tab"
    ) {
        return Some(vec![ActionKind::BrowserCloseTab {
            browser_id: active_browser.to_string(),
            target: None,
        }]);
    }
    if let Some(inner) = strip_any_prefix(&norm, &["close the ", "close "])
        && let Some(tab_query) = inner.strip_suffix(" tab")
        && !tab_query.trim().is_empty()
    {
        return Some(vec![ActionKind::BrowserCloseTab {
            browser_id: active_browser.to_string(),
            target: Some(tab_query.trim().to_string()),
        }]);
    }
    if let Some(actions) = parse_numbered_selection_command(&norm, context) {
        return Some(actions);
    }

    if let Some(tab_query) = strip_any_prefix(&norm, &["switch tab to ", "switch tab "])
        && !tab_query.trim().is_empty()
    {
        let stripped = tab_query.strip_suffix(" tab").unwrap_or(tab_query).trim();
        if !stripped.is_empty() {
            return Some(vec![ActionKind::BrowserSwitchTab {
                browser_id: active_browser.to_string(),
                query: stripped.to_string(),
            }]);
        }
    }
    if let Some(tab_query) = strip_any_prefix(
        &norm,
        &[
            "switch to the ",
            "switch to ",
            "go to the ",
            "open the ",
            "activate the ",
            "focus the ",
        ],
    ) && let Some(stripped) = tab_query.strip_suffix(" tab")
        && !stripped.trim().is_empty()
        && !matches!(stripped.trim(), "new" | "another" | "other")
    {
        return Some(vec![ActionKind::BrowserSwitchTab {
            browser_id: active_browser.to_string(),
            query: stripped.trim().to_string(),
        }]);
    }

    // Explicit URL navigation ("go to github.com", "navigate to https://example.com", "open github.com").
    if let Some(url_raw) = strip_any_prefix(
        clean_raw.trim(),
        &["go to ", "navigate to ", "browse to ", "open ", "visit "],
    ) && let Some(url) = parse_web_url_candidate(url_raw)
        .or_else(|| well_known_site_url(&clean_target_phrase(&normalize_command(url_raw))))
    {
        return Some(vec![ActionKind::NavigateBrowser {
            url,
            browser_id: active_browser.to_string(),
        }]);
    }

    // Semantic click & ordinal result link actions ("click the search button", "open the first result").
    if let Some(click_target) = strip_any_prefix(
        clean_raw.trim(),
        &["click on ", "click ", "press button ", "tap "],
    ) {
        let target_full = strip_leading_the_article(trim_trailing_sentence_punct(click_target));
        let target_lower = target_full.to_ascii_lowercase();
        if let Some(idx) = target_lower.find(" type ") {
            let head = target_full[..idx].trim();
            let tail = target_full[idx + " type ".len()..]
                .trim()
                .trim_matches(['"', '\''])
                .trim();
            let head_lower = head.to_ascii_lowercase();
            if !head.is_empty()
                && !tail.is_empty()
                && (head_lower.ends_with(" bar")
                    || head_lower.ends_with(" box")
                    || head_lower.ends_with(" field")
                    || head_lower.ends_with(" input")
                    || head_lower.ends_with(" editor"))
            {
                return Some(vec![
                    ActionKind::ClickElement {
                        target: head.to_string(),
                    },
                    ActionKind::TypeText {
                        text: tail.to_string(),
                        expected_app_id: active_app.map(str::to_string),
                    },
                ]);
            }
        }
        if !target_full.is_empty() {
            return Some(vec![ActionKind::ClickElement {
                target: target_full,
            }]);
        }
    }
    if let Some(press_rest) = strip_any_prefix(clean_raw.trim(), &["press "]) {
        let trimmed_rest = trim_trailing_sentence_punct(press_rest).trim();
        if trimmed_rest.to_ascii_lowercase().ends_with(" button") {
            let target = strip_leading_the_article(trimmed_rest);
            if !target.is_empty() {
                return Some(vec![ActionKind::ClickElement { target }]);
            }
        }
    }
    if let Some(open_target) =
        strip_any_prefix(&norm, &["open the ", "open ", "click the ", "click "])
        && is_ordinal_browser_result_phrase(open_target)
    {
        return Some(vec![ActionKind::ClickElement {
            target: open_target.trim().to_string(),
        }]);
    }
    if let Some(open_elem_raw) = strip_any_prefix(clean_raw.trim(), &["open the ", "open "]) {
        let open_elem = trim_trailing_sentence_punct(open_elem_raw).trim();
        if is_browser_ui_element_phrase(open_elem) {
            return Some(vec![ActionKind::ClickElement {
                target: strip_leading_the_article(open_elem),
            }]);
        }
    }

    // Unified interactive control selection, toggle, and expand/collapse intents.
    if let Some(select_rest) = strip_any_prefix(clean_raw.trim(), &["select ", "choose ", "pick "])
    {
        let trimmed_rest = trim_trailing_sentence_punct(select_rest).trim();
        if !trimmed_rest.is_empty() {
            let (option, control) = split_option_and_control(trimmed_rest);
            if !option.is_empty() {
                return Some(vec![ActionKind::SelectOption {
                    control,
                    option,
                    expected_app_id: active_app.map(str::to_string),
                }]);
            }
        }
    }

    for (prefix, desired) in [
        ("check ", ToggleDesiredState::Check),
        ("uncheck ", ToggleDesiredState::Uncheck),
        ("toggle ", ToggleDesiredState::Toggle),
    ] {
        if let Some(raw_target) = strip_any_prefix(clean_raw.trim(), &[prefix]) {
            let target = strip_leading_the_article(trim_trailing_sentence_punct(raw_target));
            let target_norm = normalize_command(&target);
            if !target.is_empty()
                && !(desired == ToggleDesiredState::Check
                    && matches!(target_norm.as_str(), "models" | "speech models"))
            {
                return Some(vec![ActionKind::ToggleControl {
                    target,
                    desired,
                    expected_app_id: active_app.map(str::to_string),
                }]);
            }
        }
    }

    for (prefix, desired) in [
        ("expand ", ExpandDesiredState::Expand),
        ("collapse ", ExpandDesiredState::Collapse),
    ] {
        if let Some(raw_target) = strip_any_prefix(clean_raw.trim(), &[prefix]) {
            let target = strip_leading_the_article(trim_trailing_sentence_punct(raw_target));
            if !target.is_empty() {
                return Some(vec![ActionKind::ExpandCollapseControl {
                    target,
                    desired,
                    expected_app_id: active_app.map(str::to_string),
                }]);
            }
        }
    }

    // Browser semantic element locate/focus before SearchWeb's "find " ("find the search box").
    if let Some(elem_raw) = strip_any_prefix(clean_raw.trim(), &["find ", "locate ", "where is "]) {
        let elem_trimmed = trim_trailing_sentence_punct(elem_raw).trim();
        let elem_norm = elem_trimmed.to_ascii_lowercase();
        let kind_filter = ui_control_kind_from_phrase(&elem_norm);
        if is_browser_ui_element_phrase(elem_trimmed) && kind_filter.is_none() {
            return Some(vec![ActionKind::BrowserFocusElement {
                hint: elem_trimmed.to_string(),
                browser_id: Some(active_browser.to_string()),
            }]);
        }
        if let Some(kind) = kind_filter {
            let query_clean = strip_leading_the_article(elem_trimmed);
            return Some(vec![ActionKind::InspectControls {
                filter_kind: Some(kind),
                query: (!query_clean.is_empty()).then_some(query_clean),
                app_id: active_app.map(str::to_string),
            }]);
        }
    }

    // Web & AI-site search ("search for React documentation?", "search Chrome for X", "search X on chatgpt", "look up X", "find X", "browse for X").
    if let Some(query_part) = strip_any_prefix(
        clean_raw.trim(),
        &[
            "search for ",
            "browse for ",
            "look up ",
            "search ",
            "google ",
            "find ",
        ],
    ) {
        let query = trim_trailing_sentence_punct(query_part);
        if !query.is_empty() {
            if let Some((explicit_browser, browser_query)) =
                split_leading_browser_for_query(query, registry)
            {
                return Some(vec![ActionKind::SearchWeb {
                    query: browser_query,
                    browser_id: explicit_browser,
                }]);
            }
            if let Some((stripped_query, dest)) = split_ai_destination_suffix(query) {
                let q = stripped_query.trim();
                let q_opt = (!q.is_empty()).then_some(q);
                return Some(vec![ActionKind::NavigateBrowser {
                    url: dest.url_for_query(q_opt),
                    browser_id: active_browser.to_string(),
                }]);
            }
            return Some(vec![ActionKind::SearchWeb {
                query: query.to_string(),
                browser_id: active_browser.to_string(),
            }]);
        }
    }

    // Direct literal type command ("type hello world", "enter X into the active search field", "insert ...").
    if let Some(literal) = strip_any_prefix(
        clean_raw.trim(),
        &[
            "type the prompt ",
            "type this prompt ",
            "type a prompt ",
            "type prompt ",
            "type ",
            "insert ",
            "enter ",
        ],
    ) {
        let body = literal.trim().trim_start_matches([':', '-']).trim();
        let body_lower = body.to_ascii_lowercase();
        if let Some(into_idx) = body_lower.rfind(" into ") {
            let text_part = body[..into_idx].trim().trim_matches(['"', '\'']).trim();
            let raw_target = trim_trailing_sentence_punct(&body[into_idx + " into ".len()..]);
            let cleaned_target = strip_leading_the_article(raw_target)
                .strip_prefix("active ")
                .map(str::to_string)
                .unwrap_or_else(|| strip_leading_the_article(raw_target));
            let target_lower = cleaned_target.to_ascii_lowercase();
            let looks_like_field = [
                " field", " box", " bar", " input", " editor", " search", " prompt",
            ]
            .iter()
            .any(|sfx| target_lower.ends_with(sfx) || target_lower == sfx.trim());
            if !text_part.is_empty() && !cleaned_target.is_empty() && looks_like_field {
                return Some(vec![
                    ActionKind::ClickElement {
                        target: cleaned_target,
                    },
                    ActionKind::TypeText {
                        text: text_part.to_string(),
                        expected_app_id: active_app.map(str::to_string),
                    },
                ]);
            }
        }
        let text = body.to_string();
        if !text.is_empty() {
            return Some(vec![ActionKind::TypeText {
                text,
                expected_app_id: active_app.map(str::to_string),
            }]);
        }
    }

    // Append new line / second line ("write a second line saying ...", "add a line saying ...").
    if let Some(append_actions) =
        parse_append_line_clause(clean_raw, active_browser, active_app, context, registry)
    {
        return Some(append_actions);
    }

    // Explicit desktop write ("write in Notepad, <text>", "write in it, <text>", or bare "write <text>" when a text editor is active).
    if let Some(intent_actions) =
        parse_desktop_write_clause(clean_raw, active_browser, active_app, context, registry)
    {
        return Some(intent_actions);
    }

    // Explicit keyboard shortcuts ("press ctrl+l", "hit enter").
    if let Some(key_spec) = strip_any_prefix(&norm, &["press ", "hit "])
        && let Ok(chord) = KeyChord::parse(key_spec)
    {
        return Some(vec![ActionKind::PressKey {
            chord,
            expected_app_id: active_app.map(str::to_string),
        }]);
    }

    // Focus application ("focus vs code", "switch to edge", "activate notepad", "go to terminal", "bring X to front").
    if let Some(target) = extract_focus_target(&norm) {
        if in_chain
            && is_target_pronoun(target)
            && let Some(app_id) = active_app
        {
            return Some(vec![ActionKind::FocusApplication {
                app_id: app_id.to_string(),
            }]);
        }
        if let Some(dest) = parse_ai_destination_name(&clean_target_phrase(target)) {
            return Some(vec![ActionKind::NavigateBrowser {
                url: dest.url_for_query(None),
                browser_id: active_browser.to_string(),
            }]);
        }
        if let Some(site_url) = well_known_site_url(&clean_target_phrase(target)) {
            return Some(vec![ActionKind::NavigateBrowser {
                url: site_url,
                browser_id: active_browser.to_string(),
            }]);
        }
        if let Some(app) = resolve_app_target(target, active_browser, registry) {
            return Some(vec![ActionKind::FocusApplication {
                app_id: app.id.clone(),
            }]);
        }
        let clean_control =
            clean_target_phrase_preserve_case(&strip_leading_articles_norm(target.trim()));
        let is_go_to = norm.starts_with("go to ");
        let looks_like_short_control = in_chain
            && active_app.is_some()
            && !is_go_to
            && !clean_control.contains('"')
            && !clean_control.contains(',')
            && clean_control.split_whitespace().count() <= 3;
        if !clean_control.is_empty()
            && !is_target_pronoun(&clean_control.to_ascii_lowercase())
            && (is_explicit_control_phrase(&clean_control) || looks_like_short_control)
        {
            return Some(vec![ActionKind::FocusControl {
                label_hint: clean_control,
                expected_app_id: active_app.map(str::to_string),
            }]);
        }
    }

    // Close application ("close chrome", "quit notepad", "exit edge", "shut down chrome").
    if let Some(target) = strip_any_prefix(&norm, &["close ", "quit ", "exit ", "shut down "]) {
        if in_chain
            && is_target_pronoun(target)
            && let Some(app_id) = active_app
        {
            return Some(vec![ActionKind::CloseApplication {
                app_id: app_id.to_string(),
            }]);
        }
        if let Some(app) = resolve_app_target(target, active_browser, registry) {
            return Some(vec![ActionKind::CloseApplication {
                app_id: app.id.clone(),
            }]);
        }
    }

    // Incognito / InPrivate browser launch ("open incognito", "open chrome incognito", "open edge inprivate").
    if let Some((app_id, flag)) = parse_incognito_launch(&norm, active_browser) {
        return Some(vec![ActionKind::OpenApplication {
            app_id,
            args: vec![flag],
        }]);
    }

    // Open application OR registered project folder ("open chrome", "launch notepad", "fire up vs code", "bring up edge", "run notepad").
    if let Some(target) = strip_any_prefix(
        &norm,
        &[
            "open ",
            "launch ",
            "start ",
            "run ",
            "bring up ",
            "fire up ",
        ],
    ) {
        if let Some(folder) = resolve_folder_target(target, registry) {
            return Some(vec![ActionKind::OpenFolder {
                target: folder.id.clone(),
            }]);
        }
        if let Some(app) = resolve_app_target(target, active_browser, registry) {
            return Some(vec![ActionKind::OpenApplication {
                app_id: app.id.clone(),
                args: Vec::new(),
            }]);
        }
        if let Some(dest) = parse_ai_destination_name(&clean_target_phrase(target)) {
            return Some(vec![ActionKind::NavigateBrowser {
                url: dest.url_for_query(None),
                browser_id: active_browser.to_string(),
            }]);
        }
        if let Some(site_url) = well_known_site_url(&clean_target_phrase(target)) {
            return Some(vec![ActionKind::NavigateBrowser {
                url: site_url,
                browser_id: active_browser.to_string(),
            }]);
        }
        // Raw folder path fallback (e.g. "open folder D:\Projects\Demo")
        if let Some(raw_folder) =
            strip_any_prefix(clean_raw.trim(), &["open folder ", "open directory "])
        {
            let cleaned_path = trim_trailing_sentence_punct(raw_folder);
            if !cleaned_path.is_empty() {
                return Some(vec![ActionKind::OpenFolder {
                    target: cleaned_path.to_string(),
                }]);
            }
        }
    }

    // "use chatgpt" / "use gemini" outside correction/instead mode
    if let Some(target) = strip_any_prefix(&norm, &["use "]) {
        if let Some(dest) = parse_ai_destination_name(&clean_target_phrase(target)) {
            return Some(vec![ActionKind::NavigateBrowser {
                url: dest.url_for_query(None),
                browser_id: active_browser.to_string(),
            }]);
        }
        if let Some(site_url) = well_known_site_url(&clean_target_phrase(target)) {
            return Some(vec![ActionKind::NavigateBrowser {
                url: site_url,
                browser_id: active_browser.to_string(),
            }]);
        }
    }

    // Compound follow-ups on an AI chat / website tab opened earlier in the chain:
    // - "open chrome then chatgpt ..." (bare destination name without repeating "open")
    // - "... and ask it what day is today" / "... and tell it to summarize this"
    // Compound and Turn-2 follow-ups on an AI chat / website tab:
    // - "open chrome then chatgpt ..." (bare destination name without repeating "open")
    // - "... and ask it what day is today" / "... and tell it to summarize this"
    // - Standalone Turn 2: "ask it ...", "tell it ...", or "ask <prompt>" / "write <prompt>" while on ChatGPT/Gemini.
    let browser_context_available =
        active_app.is_some_and(is_browser_id) || is_browser_id(active_browser);
    let desktop_non_browser_active = if in_chain {
        active_app.is_some_and(|id| !is_browser_id(id))
    } else {
        active_app.is_some_and(|id| !is_browser_id(id))
            || context
                .effective_live_app()
                .is_some_and(|id| !is_browser_id(id))
    };
    if browser_context_available && !desktop_non_browser_active {
        if in_chain {
            let bare = clean_target_phrase(&norm);
            if let Some(dest) = parse_ai_destination_name(&bare) {
                return Some(vec![ActionKind::NavigateBrowser {
                    url: dest.url_for_query(None),
                    browser_id: active_browser.to_string(),
                }]);
            }
            if let Some(site_url) = well_known_site_url(&bare) {
                return Some(vec![ActionKind::NavigateBrowser {
                    url: site_url,
                    browser_id: active_browser.to_string(),
                }]);
            }
        }

        let in_ai_browser_context = matches!(
            context.active_destination,
            Some(AiDestination::Gemini | AiDestination::ChatGpt)
        );
        let raw_prompt_rest = strip_any_prefix(
            clean_raw.trim(),
            &[
                "ask it ",
                "ask it,",
                "tell it ",
                "tell it,",
                "prompt it ",
                "prompt it,",
                "ask that ",
                "ask that,",
                "tell that ",
                "tell that,",
            ],
        )
        .or_else(|| {
            if (in_chain && active_app.is_some_and(is_browser_id))
                || (!in_chain && in_ai_browser_context)
            {
                strip_any_prefix(
                    clean_raw.trim(),
                    &["ask ", "ask,", "prompt ", "prompt,", "write ", "write,"],
                )
            } else {
                None
            }
        });
        if let Some(raw_rest) = raw_prompt_rest {
            let trimmed_rest = trim_trailing_sentence_punct(raw_rest)
                .trim()
                .trim_start_matches([',', ':', '-', ';'])
                .trim();
            let without_to = strip_any_prefix(trimmed_rest, &["to "])
                .filter(|after| !after.trim().is_empty())
                .unwrap_or(trimmed_rest)
                .trim();
            let lower_rest = without_to.to_ascii_lowercase();
            let looks_ambiguous_alternative = lower_rest.contains(" or type ")
                || lower_rest.contains("\" or ")
                || lower_rest.contains("' or ");
            let prompt_norm = normalize_command(without_to);
            if !without_to.is_empty()
                && !looks_ambiguous_alternative
                && !is_reuse_query_phrase(&prompt_norm)
            {
                let target_browser = active_app
                    .filter(|id| is_browser_id(id))
                    .unwrap_or(active_browser)
                    .to_string();
                return Some(vec![
                    ActionKind::TypeText {
                        text: without_to.to_string(),
                        expected_app_id: Some(target_browser.clone()),
                    },
                    ActionKind::SubmitPrompt {
                        expected_app_id: Some(target_browser),
                    },
                ]);
            }
        }
    }

    None
}

fn is_desktop_editor_app_id(id: &str) -> bool {
    matches!(
        id.to_ascii_lowercase().as_str(),
        "notepad" | "wordpad" | "notepad++" | "vscode" | "cursor" | "windsurf" | "antigravity"
    )
}

fn clean_literal_write_payload(rest: &str) -> String {
    let trimmed = rest.trim().trim_start_matches([',', ':', ';', '-']).trim();
    let without_saying = strip_any_prefix(trimmed, &["saying ", "saying:", "saying,"])
        .unwrap_or(trimmed)
        .trim();
    without_saying.trim_matches(['"', '\'']).trim().to_string()
}

fn parse_pronoun_write_body(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let rest = strip_any_prefix(
        trimmed,
        &[
            "write in it ",
            "write in it,",
            "write in it:",
            "write into it ",
            "write into it,",
            "write into it:",
            "write here ",
            "write here,",
            "write here:",
            "write in here ",
            "write in here,",
            "write in here:",
            "write in this window ",
            "write in this window,",
            "write in this window:",
            "write in that window ",
            "write in that window,",
            "write in that window:",
            "write in the window ",
            "write in the window,",
            "write in the window:",
            "write in this ",
            "write in this,",
            "write in this:",
            "write in that ",
            "write in that,",
            "write in that:",
            "type in it ",
            "type in it,",
            "type in it:",
            "type into it ",
            "type into it,",
            "type into it:",
            "type here ",
            "type here,",
            "type here:",
            "type in this window ",
            "type in this window,",
            "type in that window ",
            "type in that window,",
        ],
    )?;
    let text = clean_literal_write_payload(rest);
    (!text.is_empty()).then_some(text)
}

fn parse_append_line_clause(
    clean_raw: &str,
    active_browser: &str,
    active_app: Option<&str>,
    context: &TaskContext,
    registry: &ApplicationRegistry,
) -> Option<Vec<ActionKind>> {
    use crate::execution::action::{KeyCode, Modifier};

    let trimmed = clean_raw.trim();
    const APPEND_PREFIXES: &[&str] = &[
        "write a second line saying ",
        "write the second line saying ",
        "write second line saying ",
        "write a new line saying ",
        "write new line saying ",
        "write a next line saying ",
        "write another line saying ",
        "add a second line saying ",
        "add the second line saying ",
        "add second line saying ",
        "add a new line saying ",
        "add new line saying ",
        "add another line saying ",
        "add a line saying ",
        "append a second line saying ",
        "append a new line saying ",
        "append a line saying ",
        "append line saying ",
        "append saying ",
        "write a second line:",
        "write a second line,",
        "write second line:",
        "write second line,",
        "write a new line:",
        "write a new line,",
        "write another line:",
        "write another line,",
        "add a second line:",
        "add a second line,",
        "add a new line:",
        "add a new line,",
        "add a line:",
        "add a line,",
        "new line saying ",
    ];

    let mut rest = strip_any_prefix(trimmed, APPEND_PREFIXES)?;
    let mut explicit_app: Option<String> = None;

    // Handle optional "in <app> saying ..." / "to <app> saying ...".
    if let Some(after_in) = strip_any_prefix(rest.trim(), &["in ", "to ", "into "]) {
        let lower_in = after_in.to_ascii_lowercase();
        for sep in [" saying ", ", ", ": "] {
            if let Some(idx) = lower_in.find(sep) {
                let candidate = normalize_command(&after_in[..idx]);
                if let Some(app) = resolve_app_target(&candidate, active_browser, registry) {
                    explicit_app = Some(app.id.clone());
                    rest = &after_in[idx + sep.len()..];
                    break;
                }
            }
        }
    }

    let text = clean_literal_write_payload(rest);
    if text.is_empty() {
        return None;
    }

    let target = explicit_app
        .or_else(|| active_app.map(str::to_string))
        .or_else(|| {
            context
                .active_input_target
                .as_ref()
                .map(|t| t.app_id.clone())
        })
        .or_else(|| {
            context
                .effective_live_app()
                .filter(|id| is_desktop_editor_app_id(id))
                .map(str::to_string)
        })?;

    Some(vec![
        ActionKind::FocusApplication {
            app_id: target.clone(),
        },
        ActionKind::PressKey {
            chord: KeyChord {
                modifiers: vec![Modifier::Ctrl],
                key: KeyCode::End,
            },
            expected_app_id: Some(target.clone()),
        },
        ActionKind::PressKey {
            chord: KeyChord {
                modifiers: Vec::new(),
                key: KeyCode::Enter,
            },
            expected_app_id: Some(target.clone()),
        },
        ActionKind::TypeText {
            text,
            expected_app_id: Some(target),
        },
    ])
}

fn parse_desktop_write_clause(
    clean_raw: &str,
    active_browser: &str,
    active_app: Option<&str>,
    context: &TaskContext,
    registry: &ApplicationRegistry,
) -> Option<Vec<ActionKind>> {
    let trimmed = clean_raw.trim();
    if let Some(text) = parse_pronoun_write_body(trimmed) {
        let target = active_app
            .map(str::to_string)
            .or_else(|| {
                context
                    .active_input_target
                    .as_ref()
                    .map(|t| t.app_id.clone())
            })
            .or_else(|| {
                context
                    .effective_live_app()
                    .filter(|id| is_desktop_editor_app_id(id))
                    .map(str::to_string)
            })?;
        return Some(vec![ActionKind::TypeText {
            text,
            expected_app_id: Some(target),
        }]);
    }

    // Explicit target app before text: "write in notepad, hello..." / "write into notepad: hello..."
    if let Some(after_verb) = strip_any_prefix(
        trimmed,
        &["write in ", "write into ", "type in ", "type into "],
    ) {
        for delim in [",", ":", ";"] {
            if let Some(idx) = after_verb.find(delim) {
                let candidate_app = normalize_command(&after_verb[..idx]);
                if let Some(app) = resolve_app_target(&candidate_app, active_browser, registry) {
                    let text = clean_literal_write_payload(&after_verb[idx + delim.len()..]);
                    if !text.is_empty() {
                        return Some(vec![ActionKind::TypeText {
                            text,
                            expected_app_id: Some(app.id.clone()),
                        }]);
                    }
                }
            }
        }
        // Space-separated "write in notepad saying <text>" or "write in notepad <text>"
        let lower_after = after_verb.to_ascii_lowercase();
        for sep in [" saying ", " "] {
            if let Some(pos) = lower_after.find(sep) {
                let candidate_app = normalize_command(&after_verb[..pos]);
                if let Some(app) = resolve_app_target(&candidate_app, active_browser, registry) {
                    let rest = &after_verb[pos + sep.len()..];
                    let text = clean_literal_write_payload(rest);
                    if !text.is_empty() {
                        return Some(vec![ActionKind::TypeText {
                            text,
                            expected_app_id: Some(app.id.clone()),
                        }]);
                    }
                }
            }
        }
    }

    // Bare "write <literal text>" ONLY when a known desktop text editor is already active
    // and the request is not a creative LLM composition prompt ("write a short sentence about...").
    let bare_editor = active_app
        .filter(|id| is_desktop_editor_app_id(id))
        .or_else(|| {
            context
                .effective_live_app()
                .filter(|id| is_desktop_editor_app_id(id))
        })?;
    let after_write = strip_any_prefix(trimmed, &["write ", "write,"])?;
    let text = clean_literal_write_payload(after_write);
    if text.is_empty() {
        return None;
    }
    let lower_text = text.to_ascii_lowercase();
    let looks_like_llm_composition = lower_text.starts_with("a short ")
        || lower_text.starts_with("a sentence ")
        || lower_text.starts_with("a note about ")
        || lower_text.starts_with("a paragraph ")
        || lower_text.starts_with("an email ")
        || lower_text.starts_with("a summary ")
        || lower_text.starts_with("a second line")
        || lower_text.starts_with("another line")
        || lower_text.starts_with("second line");
    if looks_like_llm_composition {
        return None;
    }
    Some(vec![ActionKind::TypeText {
        text,
        expected_app_id: Some(bare_editor.to_string()),
    }])
}

fn try_parse_context_or_reference(
    raw: &str,
    cmd_raw: &str,
    cmd_norm: &str,
    context: &TaskContext,
    registry: &ApplicationRegistry,
    default_browser: &str,
) -> Option<ParsedIntent> {
    // 0. Context-aware browser new tab vs non-browser active foreground ("Open another tab").
    if matches!(
        cmd_norm,
        "open another tab"
            | "another tab"
            | "open a new tab"
            | "open new tab"
            | "new tab"
            | "open a tab"
    ) {
        if let Some(live_app) = context.live_foreground_app.as_deref() {
            if is_browser_id(live_app) {
                return Some(ParsedIntent::Actions {
                    actions: vec![ActionKind::BrowserNewTab {
                        browser_id: live_app.to_string(),
                        url: None,
                    }],
                    supersedes_active: false,
                });
            }
            let live_label = registry
                .resolve_app(live_app)
                .map(|a| a.display_name.as_str())
                .unwrap_or(live_app);
            return Some(ParsedIntent::NeedsClarification {
                message: format!(
                    "{live_label} is currently active rather than a browser. Which browser should I open another tab in?"
                ),
            });
        }
        if context.live_foreground_is_vca {
            if let Some(fb) = context.live_fallback_window.as_ref() {
                if is_browser_id(&fb.app_id) {
                    return Some(ParsedIntent::Actions {
                        actions: vec![ActionKind::BrowserNewTab {
                            browser_id: fb.app_id.clone(),
                            url: None,
                        }],
                        supersedes_active: false,
                    });
                }
                let fb_label = registry
                    .resolve_app(&fb.app_id)
                    .map(|a| a.display_name.as_str())
                    .unwrap_or(&fb.app_id);
                return Some(ParsedIntent::NeedsClarification {
                    message: format!(
                        "{fb_label} is currently active rather than a browser. Which browser should I open another tab in?"
                    ),
                });
            }
        } else if let Some(active) = context.active_app.as_deref()
            && !is_browser_id(active)
        {
            let active_label = registry
                .resolve_app(active)
                .map(|a| a.display_name.as_str())
                .unwrap_or(active);
            return Some(ParsedIntent::NeedsClarification {
                message: format!(
                    "{active_label} is currently targeted rather than a browser. Which browser should I open another tab in?"
                ),
            });
        }
        let target_browser = context.preferred_browser(default_browser).to_string();
        return Some(ParsedIntent::Actions {
            actions: vec![ActionKind::BrowserNewTab {
                browser_id: target_browser,
                url: None,
            }],
            supersedes_active: false,
        });
    }

    // 0b. Pronoun write or append-line when no target exists at all ("Write in it, ...", "Write a second line saying ...").
    if (parse_pronoun_write_body(cmd_raw).is_some()
        || parse_append_line_clause(
            cmd_raw,
            default_browser,
            context.active_app.as_deref(),
            context,
            registry,
        )
        .is_some())
        && context.active_input_target.is_none()
        && context.active_app.is_none()
        && !context
            .effective_live_app()
            .is_some_and(is_desktop_editor_app_id)
    {
        return Some(ParsedIntent::NeedsClarification {
            message: "Which application should I write in?".to_string(),
        });
    }

    // 0c. Referential write into a named app ("Write this in Notepad." / "Write that in Notepad.").
    if let Some(target_app_raw) = strip_any_prefix(
        cmd_norm,
        &[
            "write this in ",
            "write that in ",
            "write this into ",
            "write that into ",
            "type this in ",
            "type that in ",
        ],
    ) {
        let app_phrase = clean_target_phrase(target_app_raw);
        if let Some(app) = resolve_app_target(&app_phrase, default_browser, registry) {
            return Some(ParsedIntent::ReferenceRequest {
                kind: ReferenceKind::PrepareWriteInApp {
                    app_id: app.id.clone(),
                },
                raw: raw.to_string(),
            });
        }
    }

    // 1. Explicit "use the other browser" / "switch browser".
    let corr_stripped_norm = strip_correction_leadin_norm(cmd_norm);
    if matches!(
        corr_stripped_norm,
        "use the other browser"
            | "switch browser"
            | "other browser"
            | "use another browser"
            | "switch to the other browser"
    ) {
        let next_browser = context.alternative_browser(default_browser).to_string();
        return Some(ParsedIntent::SwitchBrowser {
            new_browser: next_browser,
        });
    }

    // 2. "Ask Gemini/ChatGPT the same question" -> SwitchDestination (preserving active_query).
    if let Some((dest, rest)) = parse_ask_ai_prefix(cmd_norm)
        && is_reuse_query_phrase(rest)
    {
        return Some(ParsedIntent::SwitchDestination {
            new_destination: dest,
        });
    }

    // 3. "Search the same thing on ChatGPT", "Search the previous search on Edge", "Look up the same thing".
    if let Some(reuse) = try_parse_reuse_query(cmd_norm, registry) {
        return Some(ParsedIntent::ReferenceRequest {
            kind: reuse,
            raw: raw.to_string(),
        });
    }

    // 4. Explicit "Change the target to Notepad", "Replace it with VS Code".
    if let Some(replacement_raw) = strip_any_prefix(
        cmd_raw.trim(),
        &[
            "change the target to ",
            "change target to ",
            "change it to ",
            "change that to ",
            "switch the target to ",
            "switch target to ",
            "replace it with ",
            "replace that with ",
        ],
    ) {
        let trimmed_rep = trim_trailing_sentence_punct(replacement_raw);
        let without_instead = strip_trailing_ci(trimmed_rep, " instead").unwrap_or(trimmed_rep);
        let replacement = clean_target_phrase_preserve_case(without_instead);
        if !replacement.is_empty() {
            return Some(ParsedIntent::ReferenceRequest {
                kind: ReferenceKind::Correction { replacement },
                raw: raw.to_string(),
            });
        }
    }

    if matches!(
        cmd_norm,
        "not that button"
            | "no not that button"
            | "wrong button"
            | "thats the wrong button"
            | "that's the wrong button"
            | "not that one"
            | "no not that one"
    ) {
        return Some(ParsedIntent::NeedsClarification {
            message: "Understood — I won't use that control. Please name the exact button label you want, or ask 'what buttons are available'.".to_string(),
        });
    }

    // 5. Corrections with "no ..." / "actually ..." / "... instead".
    let has_correction_prefix = cmd_norm.starts_with("no ") || cmd_norm.starts_with("actually ");
    let has_instead_suffix = cmd_norm.ends_with(" instead");
    if has_correction_prefix || has_instead_suffix {
        let body_raw = strip_correction_raw(cmd_raw);
        let body_raw = strip_trailing_ci(trim_trailing_sentence_punct(body_raw), " instead")
            .unwrap_or_else(|| trim_trailing_sentence_punct(body_raw));
        let body_norm = normalize_command(body_raw);

        let (has_verb, candidate_raw) = strip_replacement_verb_raw(body_raw);
        let candidate_display = clean_target_phrase_preserve_case(candidate_raw);
        let candidate_norm = normalize_command(&candidate_display);

        if let Some(dest) = parse_ai_destination_name(&candidate_norm) {
            return Some(ParsedIntent::SwitchDestination {
                new_destination: dest,
            });
        }

        if let Some(url) = parse_web_url_candidate(&candidate_display) {
            let browser = context.preferred_browser(default_browser).to_string();
            return Some(ParsedIntent::Actions {
                actions: vec![ActionKind::NavigateBrowser {
                    url,
                    browser_id: browser,
                }],
                supersedes_active: true,
            });
        }

        if let Some(app) = resolve_app_target(&candidate_norm, default_browser, registry)
            && is_browser_id(&app.id)
            && (has_verb || has_instead_suffix || candidate_norm == normalize_command(&body_norm))
        {
            return Some(ParsedIntent::SwitchBrowser {
                new_browser: app.id.clone(),
            });
        }

        // Non-browser app correction or generic replacement -> ReferenceRequest::Correction.
        let is_known_target = !candidate_norm.is_empty()
            && (registry.resolve_app(&candidate_norm).is_some()
                || resolve_folder_target(&candidate_norm, registry).is_some());
        if !candidate_display.is_empty() && (has_verb || has_instead_suffix || is_known_target) {
            return Some(ParsedIntent::ReferenceRequest {
                kind: ReferenceKind::Correction {
                    replacement: candidate_display,
                },
                raw: raw.to_string(),
            });
        }
    }

    // 5b. Explicit context / conversation memory clearing.
    if matches!(
        cmd_norm,
        "clear context"
            | "clear task context"
            | "clear the context"
            | "clear the task context"
            | "clear current task"
            | "forget current task"
            | "forget the current task"
            | "reset context"
            | "reset task context"
    ) {
        return Some(ParsedIntent::ClearContext {
            include_history: false,
        });
    }
    if matches!(
        cmd_norm,
        "clear conversation"
            | "clear the conversation"
            | "clear conversation history"
            | "reset conversation"
            | "forget conversation"
            | "clear all context"
    ) {
        return Some(ParsedIntent::ClearContext {
            include_history: true,
        });
    }

    // 6. Content reading, section lookup, summary, and command/key-point clipboard copy.
    if matches!(cmd_norm, "read that" | "read it" | "read this") {
        return Some(ParsedIntent::ReferenceRequest {
            kind: ReferenceKind::ReadLast,
            raw: raw.to_string(),
        });
    }
    if matches!(
        cmd_norm,
        "summarize it"
            | "summarize that"
            | "summarize the content"
            | "give me a summary"
            | "what is the summary"
            | "whats the summary"
            | "what's the summary"
    ) {
        return Some(ParsedIntent::ReferenceRequest {
            kind: ReferenceKind::SummarizeLast,
            raw: raw.to_string(),
        });
    }
    if matches!(
        cmd_norm,
        "summarize this"
            | "summarize this document"
            | "summarize the document"
            | "summarize active document"
            | "summarize my document"
            | "summarize the text"
            | "summarize this window"
            | "summarize active window"
            | "summarize the window"
            | "summarize the active window"
            | "summarize current window"
            | "summarize what is in this window"
            | "summarize what's in this window"
            | "summarize whats in this window"
            | "summarize my screen"
            | "summarize the screen"
            | "summarize what is on my screen"
            | "summarize what's on my screen"
            | "summarize whats on my screen"
            | "give me a summary of this window"
            | "give me a summary of the window"
            | "give me a summary of this document"
    ) {
        return Some(ParsedIntent::ReferenceRequest {
            kind: ReferenceKind::SummarizeActiveDocument,
            raw: raw.to_string(),
        });
    }
    if matches!(
        cmd_norm,
        "make it shorter"
            | "make that shorter"
            | "make summary shorter"
            | "make the summary shorter"
            | "shorter"
            | "shorter summary"
            | "shorten it"
            | "shorten that"
            | "shorten the summary"
            | "brief summary"
            | "give me a shorter summary"
            | "summarize it concisely"
            | "summarize concisely"
    ) {
        return Some(ParsedIntent::ReferenceRequest {
            kind: ReferenceKind::ShortenSummary,
            raw: raw.to_string(),
        });
    }
    if matches!(
        cmd_norm,
        "copy the commands"
            | "copy commands"
            | "copy the command"
            | "copy command"
            | "copy those commands"
            | "copy the install commands"
            | "copy install commands"
            | "copy the installation commands"
            | "copy installation commands"
    ) {
        return Some(ParsedIntent::ReferenceRequest {
            kind: ReferenceKind::CopyCommands,
            raw: raw.to_string(),
        });
    }
    if matches!(
        cmd_norm,
        "copy the important points"
            | "copy important points"
            | "copy the key points"
            | "copy key points"
            | "copy the summary"
            | "copy summary"
            | "copy them"
            | "copy that"
    ) {
        return Some(ParsedIntent::ReferenceRequest {
            kind: ReferenceKind::CopyPoints,
            raw: raw.to_string(),
        });
    }
    if let Some(query) = extract_find_in_content_query(cmd_norm) {
        return Some(ParsedIntent::ReferenceRequest {
            kind: ReferenceKind::FindInContent { query },
            raw: raw.to_string(),
        });
    }

    // 7. Pronoun / ambiguous target references ("Use that one", "Open that application", "Focus it", "Close it").
    if let Some((action_hint, raw_target)) = extract_pronoun_reference(cmd_norm) {
        return Some(ParsedIntent::ReferenceRequest {
            kind: ReferenceKind::TargetPronoun {
                action_hint,
                raw_target,
            },
            raw: raw.to_string(),
        });
    }

    None
}

fn try_parse_reuse_query(cmd_norm: &str, registry: &ApplicationRegistry) -> Option<ReferenceKind> {
    let rest = strip_any_prefix(
        cmd_norm,
        &[
            "search for ",
            "browse for ",
            "look up ",
            "search ",
            "google ",
            "find ",
        ],
    )?;

    let (query_part, destination, target_phrase) =
        if let Some((q, dest, phrase)) = split_reuse_destination_suffix(rest, registry) {
            (q, dest, Some(phrase))
        } else {
            (rest.trim(), None, None)
        };

    if is_reuse_query_phrase(query_part) {
        Some(ReferenceKind::ReuseQuery {
            destination,
            target_phrase,
        })
    } else {
        None
    }
}

fn extract_find_in_content_query(cmd_norm: &str) -> Option<String> {
    if matches!(
        cmd_norm,
        "find the error on this page" | "find errors on this page" | "find the error on the page"
    ) {
        return None;
    }
    let rest = strip_any_prefix(
        cmd_norm,
        &["search this page for ", "search the page for ", "find "],
    )?
    .trim();
    if rest.is_empty()
        || split_ai_destination_suffix(rest).is_some()
        || rest.contains(" on google")
        || rest.contains("this window")
        || rest.contains("active window")
        || rest.contains("the window")
        || rest.contains("my screen")
        || rest.contains("the screen")
        || rest.contains("on screen")
        || is_browser_ui_element_phrase(rest)
        || ui_control_kind_from_phrase(rest).is_some()
    {
        return None;
    }
    let explicit_page_scope = [
        " on this page",
        " on the page",
        " in this page",
        " in the page",
        " in this document",
        " in the document",
        " in the docs",
        " in the documentation",
    ]
    .iter()
    .any(|suf| rest.ends_with(suf));
    let content_topic = [
        "installation",
        "install",
        "instructions",
        "command",
        "commands",
        "steps",
        "usage",
        "example",
        "examples",
        "release notes",
        "changelog",
        "section",
        "error",
        "errors",
        "warning",
    ]
    .iter()
    .any(|kw| rest.contains(kw));
    if !explicit_page_scope && !content_topic {
        return None;
    }
    let mut cleaned = rest.to_string();
    for suf in [
        " on this page",
        " on the page",
        " in this page",
        " in the page",
        " in this document",
        " in the document",
        " in the docs",
        " in the documentation",
    ] {
        if let Some(prefix) = cleaned.strip_suffix(suf) {
            cleaned = prefix.trim().to_string();
            break;
        }
    }
    let stripped = strip_leading_the_article(&cleaned);
    (!stripped.is_empty()).then_some(stripped)
}

fn split_reuse_destination_suffix<'a>(
    rest: &'a str,
    registry: &ApplicationRegistry,
) -> Option<(&'a str, Option<AiDestination>, String)> {
    for prep in [" on ", " in "] {
        if let Some(idx) = rest.rfind(prep) {
            let before = rest[..idx].trim();
            let after = rest[idx + prep.len()..].trim();
            let cleaned_after = clean_target_phrase(after);
            if matches!(cleaned_after.as_str(), "chatgpt" | "chat gpt") {
                return Some((before, Some(AiDestination::ChatGpt), "chatgpt".to_string()));
            }
            if cleaned_after == "gemini" {
                return Some((before, Some(AiDestination::Gemini), "gemini".to_string()));
            }
            if let Some(app) = resolve_app_target(after, "chrome", registry) {
                let dest = is_browser_id(&app.id).then_some(AiDestination::SearchEngine);
                return Some((before, dest, app.id.clone()));
            }
        }
    }
    None
}

fn extract_pronoun_reference(cmd_norm: &str) -> Option<(Option<String>, String)> {
    if let Some(target) = extract_focus_target(cmd_norm)
        && is_target_pronoun(target)
    {
        return Some((Some("focus".to_string()), target.to_string()));
    }

    if let Some(target) = strip_any_prefix(cmd_norm, &["close ", "quit ", "exit ", "shut down "])
        && is_target_pronoun(target.trim())
    {
        return Some((Some("close".to_string()), target.trim().to_string()));
    }

    if let Some(target) = strip_any_prefix(
        cmd_norm,
        &[
            "open ",
            "launch ",
            "start ",
            "run ",
            "bring up ",
            "fire up ",
        ],
    ) && is_target_pronoun(target.trim())
    {
        return Some((Some("open".to_string()), target.trim().to_string()));
    }

    if let Some(target) = strip_any_prefix(cmd_norm, &["use "])
        && is_target_pronoun(target.trim())
    {
        return Some((Some("use".to_string()), target.trim().to_string()));
    }

    if is_target_pronoun(cmd_norm) {
        return Some((None, cmd_norm.to_string()));
    }

    None
}

fn is_target_pronoun(target: &str) -> bool {
    matches!(
        target.trim(),
        "it" | "that"
            | "that one"
            | "that app"
            | "that application"
            | "that browser"
            | "that program"
            | "that folder"
            | "that project"
            | "this"
            | "this one"
            | "this app"
            | "this application"
            | "this browser"
            | "this program"
            | "this folder"
            | "this project"
            | "the app"
            | "the application"
            | "the program"
            | "the folder"
            | "the project"
            | "the same"
            | "the same one"
            | "the previous one"
            | "the last one"
            | "the other one"
            | "one"
    )
}

fn is_reuse_query_phrase(phrase: &str) -> bool {
    matches!(
        phrase.trim(),
        "the same thing"
            | "same thing"
            | "the same"
            | "the same query"
            | "same query"
            | "the same question"
            | "same question"
            | "the previous search"
            | "previous search"
            | "the previous query"
            | "previous query"
            | "the previous question"
            | "previous question"
            | "the last search"
            | "last search"
            | "the last query"
            | "last query"
            | "the last question"
            | "last question"
            | "that"
            | "it"
            | "that again"
            | "again"
    )
}

fn is_continue_phrase(norm: &str) -> bool {
    matches!(
        norm,
        "continue"
            | "continue where we left off"
            | "resume"
            | "resume last task"
            | "continue last task"
            | "pick up where we left off"
    )
}

fn is_repeat_last_phrase(norm: &str) -> bool {
    matches!(
        norm,
        "do the same"
            | "do the same thing"
            | "do that again"
            | "repeat that"
            | "repeat"
            | "run that again"
            | "do it again"
            | "same again"
    )
}

fn parse_ask_ai_prefix(norm: &str) -> Option<(AiDestination, &str)> {
    let raw_match = strip_any_prefix(norm, &["ask gemini ", "tell gemini ", "prompt gemini "])
        .map(|rest| (AiDestination::Gemini, rest))
        .or_else(|| {
            strip_any_prefix(
                norm,
                &[
                    "ask chatgpt ",
                    "ask chat gpt ",
                    "tell chatgpt ",
                    "tell chat gpt ",
                    "prompt chatgpt ",
                    "prompt chat gpt ",
                ],
            )
            .map(|rest| (AiDestination::ChatGpt, rest))
        });

    raw_match.map(|(dest, rest)| {
        let trimmed = rest.trim();
        let without_to = strip_any_prefix(trimmed, &["to "])
            .filter(|after| !after.trim().is_empty())
            .unwrap_or(trimmed);
        (dest, without_to.trim())
    })
}

fn strip_web_noun_suffix(raw: &str) -> &str {
    let mut cur = raw.trim();
    for suffix in [" website", " web site", " site", " page", " tab"] {
        if let Some(stripped) = cur.strip_suffix(suffix) {
            let trimmed = stripped.trim();
            if !trimmed.is_empty() {
                cur = trimmed;
                break;
            }
        }
    }
    cur
}

fn parse_ai_destination_name(norm: &str) -> Option<AiDestination> {
    match strip_web_noun_suffix(norm) {
        "gemini" | "google gemini" => Some(AiDestination::Gemini),
        "chatgpt" | "chat gpt" | "openai chatgpt" => Some(AiDestination::ChatGpt),
        _ => None,
    }
}

fn resolve_tab_navigation_url(raw: &str) -> Option<String> {
    if let Some(url) = parse_web_url_candidate(raw) {
        return Some(url);
    }
    let norm = clean_target_phrase(&normalize_command(raw));
    if let Some(dest) = parse_ai_destination_name(&norm) {
        return Some(dest.url_for_query(None));
    }
    well_known_site_url(&norm)
}

fn parse_new_chat_phrase(norm: &str) -> Option<(Option<AiDestination>, ())> {
    let trimmed = norm.trim();
    let mut base = trimmed;
    let mut dest_opt = None;
    for (suffix, dest) in [
        (" on chatgpt", AiDestination::ChatGpt),
        (" in chatgpt", AiDestination::ChatGpt),
        (" with chatgpt", AiDestination::ChatGpt),
        (" on chat gpt", AiDestination::ChatGpt),
        (" in chat gpt", AiDestination::ChatGpt),
        (" with chat gpt", AiDestination::ChatGpt),
        (" on gemini", AiDestination::Gemini),
        (" in gemini", AiDestination::Gemini),
        (" with gemini", AiDestination::Gemini),
    ] {
        if let Some(prefix) = trimmed.strip_suffix(suffix) {
            base = prefix.trim();
            dest_opt = Some(dest);
            break;
        }
    }
    if matches!(
        base,
        "new chat"
            | "start a new chat"
            | "start new chat"
            | "open a new chat"
            | "open new chat"
            | "fresh chat"
            | "start a fresh chat"
            | "create a new chat"
            | "create new chat"
    ) {
        Some((dest_opt, ()))
    } else {
        None
    }
}

fn parse_incognito_launch(norm: &str, active_browser: &str) -> Option<(String, String)> {
    let rest = strip_any_prefix(
        norm,
        &[
            "open an ",
            "open a ",
            "open ",
            "launch an ",
            "launch a ",
            "launch ",
            "start an ",
            "start a ",
            "start ",
            "run ",
            "bring up ",
            "fire up ",
            "switch to ",
            "new ",
        ],
    )?;

    let mut cur = rest.trim();
    loop {
        let before = cur;
        for prefix in ["a ", "an ", "the ", "new "] {
            if let Some(next) = cur.strip_prefix(prefix) {
                cur = next.trim();
            }
        }
        for suffix in [" window", " mode", " browser", " tab"] {
            if let Some(next) = cur.strip_suffix(suffix) {
                cur = next.trim();
            }
        }
        if cur == before {
            break;
        }
    }

    let flag_for = |browser_id: &str| -> String {
        if browser_id == "edge" {
            "-inprivate".to_string()
        } else {
            "--incognito".to_string()
        }
    };

    match cur {
        "incognito" | "private" => {
            let browser = if active_browser == "edge" {
                "edge"
            } else {
                "chrome"
            };
            Some((browser.to_string(), flag_for(browser)))
        }
        "chrome incognito"
        | "chrome in incognito"
        | "google chrome incognito"
        | "google chrome in incognito"
        | "incognito chrome"
        | "chrome private"
        | "chrome in private"
        | "browser incognito"
        | "browser in incognito" => Some(("chrome".to_string(), "--incognito".to_string())),
        "inprivate"
        | "in private"
        | "edge inprivate"
        | "edge in inprivate"
        | "edge in private"
        | "edge incognito"
        | "edge in incognito"
        | "microsoft edge inprivate"
        | "microsoft edge in private"
        | "microsoft edge incognito"
        | "inprivate edge" => Some(("edge".to_string(), "-inprivate".to_string())),
        _ => None,
    }
}

fn well_known_site_url(norm: &str) -> Option<String> {
    let url = match strip_web_noun_suffix(norm) {
        "github" | "git hub" => "https://github.com/",
        "youtube" | "you tube" => "https://www.youtube.com/",
        "gmail" | "g mail" => "https://mail.google.com/",
        "google" => "https://www.google.com/",
        "wikipedia" => "https://www.wikipedia.org/",
        "reddit" => "https://www.reddit.com/",
        "stackoverflow" | "stack overflow" => "https://stackoverflow.com/",
        "linkedin" => "https://www.linkedin.com/",
        _ => return None,
    };
    Some(url.to_string())
}

fn split_ai_destination_suffix(query: &str) -> Option<(&str, AiDestination)> {
    for (suffix, dest) in [
        (" on chatgpt", AiDestination::ChatGpt),
        (" on chat gpt", AiDestination::ChatGpt),
        (" in chatgpt", AiDestination::ChatGpt),
        (" in chat gpt", AiDestination::ChatGpt),
        (" on gemini", AiDestination::Gemini),
        (" in gemini", AiDestination::Gemini),
    ] {
        if let Some(prefix) = strip_trailing_ci(query, suffix) {
            return Some((prefix, dest));
        }
    }
    None
}

fn extract_focus_target(norm: &str) -> Option<&str> {
    if let Some(rest) = strip_any_prefix(norm, &["bring "]) {
        for suffix in [" to the front", " to front"] {
            if let Some(target) = rest.strip_suffix(suffix) {
                let t = target.trim();
                if !t.is_empty() {
                    return Some(t);
                }
            }
        }
    }
    strip_any_prefix(
        norm,
        &["focus on ", "focus ", "switch to ", "activate ", "go to "],
    )
    .map(str::trim)
    .filter(|t| !t.is_empty())
}

fn parse_create_and_save_note_command(norm: &str, raw: &str) -> Option<Vec<ActionKind>> {
    use crate::execution::action::{KeyCode, Modifier};

    if !(norm.contains("notepad")
        && norm.contains("save ")
        && (norm.contains("desktop") || norm.contains("save it to ") || norm.contains("save to ")))
    {
        return None;
    }

    let note_text = if let Some(idx) = norm.find("write ") {
        let after_write = raw[idx..]
            .split_once("save ")
            .or_else(|| raw[idx..].split_once("Save "))
            .map(|(head, _)| head)
            .unwrap_or(&raw[idx..]);
        let body = after_write
            .strip_prefix("write ")
            .or_else(|| after_write.strip_prefix("Write "))
            .unwrap_or(after_write)
            .trim()
            .trim_end_matches(" and")
            .trim_end_matches([',', ';', '.'])
            .trim();
        let body = body.strip_suffix(" and").map(str::trim).unwrap_or(body);
        let lower_body = body.to_ascii_lowercase();
        if lower_body.is_empty()
            || matches!(
                lower_body.as_str(),
                "a short development note" | "a development note" | "a note" | "a short note"
            )
        {
            "Development Note: VCA local-first task workflow check.".to_string()
        } else {
            body.trim_matches(['"', '\'']).to_string()
        }
    } else {
        "Development Note: VCA local-first task workflow check.".to_string()
    };

    let explicit_to_path = raw
        .to_ascii_lowercase()
        .rfind("save it to ")
        .map(|i| (i, "save it to ".len()))
        .or_else(|| {
            raw.to_ascii_lowercase()
                .rfind("save to ")
                .map(|i| (i, "save to ".len()))
        })
        .and_then(|(idx, prefix_len)| {
            let candidate = raw[idx + prefix_len..]
                .split(" and ")
                .next()
                .unwrap_or("")
                .trim()
                .trim_matches(['"', '\''])
                .trim_end_matches([',', ';', '.'])
                .trim();
            if candidate.is_empty()
                || candidate.contains("..")
                || candidate.chars().any(char::is_control)
            {
                return None;
            }
            let lower_p = candidate.to_ascii_lowercase();
            if lower_p.contains("\\windows")
                || lower_p.contains("\\system32")
                || lower_p.contains("\\program files")
            {
                return None;
            }
            let p = std::path::PathBuf::from(candidate);
            (p.is_absolute() && p.file_name().is_some()).then_some(p)
        });

    let save_path = if let Some(p) = explicit_to_path {
        p
    } else if norm.contains("desktop") {
        let filename = if let Some(as_idx) = norm.rfind(" as ") {
            let raw_name = norm[as_idx + 4..]
                .split(" and ")
                .next()
                .unwrap_or("")
                .trim();
            let safe: String = raw_name
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
                .take(48)
                .collect();
            if safe.is_empty() {
                "development_note.txt".to_string()
            } else if safe.ends_with(".txt") {
                safe
            } else {
                format!("{safe}.txt")
            }
        } else {
            "development_note.txt".to_string()
        };

        let desktop_dir = std::env::var_os("USERPROFILE")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .join("Desktop");
        desktop_dir.join(filename)
    } else {
        return None;
    };
    let save_path_text = save_path.display().to_string();

    Some(vec![
        ActionKind::OpenApplication {
            app_id: "notepad".to_string(),
            args: Vec::new(),
        },
        ActionKind::WaitForWindow {
            app_id: "notepad".to_string(),
            timeout_ms: 0,
        },
        ActionKind::FocusApplication {
            app_id: "notepad".to_string(),
        },
        ActionKind::TypeText {
            text: note_text,
            expected_app_id: Some("notepad".to_string()),
        },
        ActionKind::PressKey {
            chord: KeyChord {
                modifiers: vec![Modifier::Ctrl],
                key: KeyCode::Char('S'),
            },
            expected_app_id: Some("notepad".to_string()),
        },
        ActionKind::TypeText {
            text: save_path_text,
            expected_app_id: Some("notepad".to_string()),
        },
        ActionKind::PressKey {
            chord: KeyChord {
                modifiers: Vec::new(),
                key: KeyCode::Enter,
            },
            expected_app_id: Some("notepad".to_string()),
        },
        ActionKind::VerifyFileSaved {
            path: save_path,
            timeout_ms: 3000,
        },
    ])
}

fn resolve_safe_user_folder(
    folder_raw: &str,
    registry: &ApplicationRegistry,
) -> Option<std::path::PathBuf> {
    let trimmed = folder_raw
        .trim()
        .trim_matches(['"', '\''])
        .trim_end_matches(['.', '!', '?', ';', ','])
        .trim();
    let lower = trimmed.to_ascii_lowercase();
    let cleaned = lower
        .strip_prefix("my ")
        .or_else(|| lower.strip_prefix("the "))
        .unwrap_or(&lower)
        .trim();
    let cleaned = cleaned
        .strip_suffix(" folder")
        .or_else(|| cleaned.strip_suffix(" directory"))
        .unwrap_or(cleaned)
        .trim();
    if cleaned.is_empty()
        || cleaned.contains("..")
        || cleaned.contains('\\')
        || cleaned.contains('/')
        || cleaned.contains(':')
        || cleaned.chars().any(char::is_control)
    {
        return None;
    }

    if let Some(reg_folder) = registry.resolve_folder(cleaned)
        && reg_folder.path.is_dir()
    {
        return Some(reg_folder.path.clone());
    }

    let user_profile = std::env::var_os("USERPROFILE")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    if matches!(cleaned, "desktop" | "my desktop") {
        return Some(user_profile.join("Desktop"));
    }
    if matches!(cleaned, "documents" | "document" | "my documents") {
        return Some(user_profile.join("Documents"));
    }
    if matches!(cleaned, "downloads" | "download" | "my downloads") {
        return Some(user_profile.join("Downloads"));
    }

    for base in [
        user_profile.clone(),
        user_profile.join("Desktop"),
        user_profile.join("Documents"),
        user_profile.join("Downloads"),
    ] {
        let Ok(entries) = std::fs::read_dir(&base) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir()
                && let Some(name) = path.file_name().and_then(|n| n.to_str())
                && name.eq_ignore_ascii_case(cleaned)
            {
                return Some(path);
            }
        }
    }
    None
}

fn split_save_filename_and_folder(tail_raw: &str) -> Option<(&str, &str)> {
    let lower = tail_raw.to_ascii_lowercase();
    for sep in [
        " in my ",
        " in the ",
        " into my ",
        " into the ",
        " to my ",
        " to the ",
    ] {
        if let Some(idx) = lower.rfind(sep) {
            let file = tail_raw[..idx].trim();
            let folder = tail_raw[idx + sep.len()..].trim();
            if !file.is_empty() && !folder.is_empty() {
                return Some((file, folder));
            }
        }
    }
    if let Some(idx) = lower.rfind(" in ") {
        let file = tail_raw[..idx].trim();
        let folder = tail_raw[idx + 4..].trim();
        if !file.is_empty() && !folder.is_empty() {
            return Some((file, folder));
        }
    }
    None
}

fn parse_standalone_save_as_intent(
    norm: &str,
    raw: &str,
    active_app: Option<&str>,
    registry: &ApplicationRegistry,
) -> Option<ParsedIntent> {
    use crate::execution::action::{KeyCode, Modifier};

    const PREFIXES: &[&str] = &[
        "save it on my desktop as ",
        "save it on desktop as ",
        "save it on my desktop to ",
        "save it on desktop to ",
        "save this on my desktop as ",
        "save this on desktop as ",
        "save file on desktop as ",
        "save it as ",
        "save this as ",
        "save file as ",
        "save note as ",
        "save as ",
        "save it to ",
        "save this to ",
        "save to ",
    ];

    let raw_lower = raw.trim().to_ascii_lowercase();
    let trimmed_raw = strip_polite_prefixes(raw.trim());
    let tail_raw =
        strip_any_prefix(trimmed_raw, PREFIXES).or_else(|| strip_any_prefix(norm, PREFIXES))?;
    let tail_raw = tail_raw
        .trim()
        .trim_end_matches(['.', '!', '?', ';', ','])
        .trim()
        .trim_matches(['"', '\''])
        .trim();

    let wants_desktop =
        raw_lower.contains("desktop") && split_save_filename_and_folder(tail_raw).is_none();
    if tail_raw.is_empty()
        || tail_raw.contains("..")
        || tail_raw.chars().any(char::is_control)
        || tail_raw
            .chars()
            .any(|c| matches!(c, '*' | '?' | '<' | '>' | '|'))
    {
        return Some(ParsedIntent::NeedsClarification {
            message: "Refused save path: please provide a clean file name without wildcards or '..' traversal.".to_string(),
        });
    }

    let (file_or_path_raw, resolved_folder) = if let Some((file_part, folder_part)) =
        split_save_filename_and_folder(tail_raw)
    {
        let folder_clean = folder_part.trim().trim_matches(['"', '\'']).trim();
        match resolve_safe_user_folder(folder_clean, registry) {
            Some(dir) => (file_part.trim(), Some(dir)),
            None => {
                return Some(ParsedIntent::NeedsClarification {
                    message: format!(
                        "Could not find folder '{folder_clean}' in registered folders or under your Desktop/Documents/Home directory. Provide a full folder path or create the folder first."
                    ),
                });
            }
        }
    } else {
        (tail_raw, None)
    };

    let lower_tail = file_or_path_raw.to_ascii_lowercase();
    if lower_tail.contains("\\windows")
        || lower_tail.contains("\\system32")
        || lower_tail.contains("\\program files")
        || [
            ".exe", ".bat", ".cmd", ".ps1", ".vbs", ".js", ".msi", ".dll",
        ]
        .iter()
        .any(|ext| lower_tail.ends_with(ext))
    {
        return Some(ParsedIntent::NeedsClarification {
            message: format!(
                "Blocked unsafe save target '{file_or_path_raw}'. Specify a text or document filename such as 'notes.txt'."
            ),
        });
    }

    let candidate_path = std::path::PathBuf::from(file_or_path_raw);
    let save_path = if let Some(dir) = resolved_folder {
        if file_or_path_raw.contains('\\')
            || file_or_path_raw.contains('/')
            || file_or_path_raw.contains(':')
        {
            return Some(ParsedIntent::NeedsClarification {
                message: format!(
                    "Please provide a clean filename instead of '{file_or_path_raw}' when specifying a folder."
                ),
            });
        }
        let filename = if file_or_path_raw.contains('.') {
            file_or_path_raw.to_string()
        } else {
            format!("{file_or_path_raw}.txt")
        };
        dir.join(filename)
    } else if candidate_path.is_absolute() && !wants_desktop {
        if candidate_path.file_name().is_none() {
            return Some(ParsedIntent::NeedsClarification {
                message: "Please include a filename in the save path.".to_string(),
            });
        }
        candidate_path
    } else if file_or_path_raw.contains('\\') || file_or_path_raw.contains('/') {
        return Some(ParsedIntent::NeedsClarification {
            message: format!(
                "For safety, relative folders aren't guessed ('{file_or_path_raw}'). Provide just a filename (saved to Desktop) or an explicit full path."
            ),
        });
    } else {
        let filename = if file_or_path_raw.contains('.') {
            file_or_path_raw.to_string()
        } else {
            format!("{file_or_path_raw}.txt")
        };
        let desktop_dir = std::env::var_os("USERPROFILE")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .join("Desktop");
        desktop_dir.join(filename)
    };

    match active_app {
        Some(app_id) if app_id.eq_ignore_ascii_case("notepad") => {}
        _ => {
            return Some(ParsedIntent::NeedsClarification {
                message: format!(
                    "Open or focus Notepad first so I know which document to save as '{}'.",
                    save_path.display()
                ),
            });
        }
    }

    let save_path_text = save_path.display().to_string();
    let actions = ensure_readiness_before_input_actions(vec![
        ActionKind::FocusApplication {
            app_id: "notepad".to_string(),
        },
        ActionKind::PressKey {
            chord: KeyChord {
                modifiers: vec![Modifier::Ctrl],
                key: KeyCode::Char('S'),
            },
            expected_app_id: Some("notepad".to_string()),
        },
        ActionKind::TypeText {
            text: save_path_text,
            expected_app_id: Some("notepad".to_string()),
        },
        ActionKind::PressKey {
            chord: KeyChord {
                modifiers: Vec::new(),
                key: KeyCode::Enter,
            },
            expected_app_id: Some("notepad".to_string()),
        },
        ActionKind::VerifyFileSaved {
            path: save_path,
            timeout_ms: 4000,
        },
    ]);

    Some(ParsedIntent::Actions {
        actions,
        supersedes_active: false,
    })
}

fn ui_control_kind_from_phrase(lower: &str) -> Option<crate::interaction::contracts::TargetKind> {
    use crate::interaction::contracts::TargetKind;
    let trimmed = lower.trim();
    if trimmed.ends_with(" button") || trimmed == "buttons" || trimmed == "button" {
        Some(TargetKind::Button)
    } else if trimmed.ends_with(" tab") || trimmed == "tabs" {
        Some(TargetKind::Tab)
    } else if trimmed.ends_with(" checkbox") || trimmed == "checkboxes" {
        Some(TargetKind::Checkbox)
    } else if trimmed.ends_with(" menu item") || trimmed.ends_with(" menu") {
        Some(TargetKind::MenuItem)
    } else if trimmed.ends_with(" link") || trimmed == "links" {
        Some(TargetKind::Link)
    } else if trimmed.ends_with(" panel") {
        Some(TargetKind::Group)
    } else {
        None
    }
}

fn split_leading_browser_for_query(
    query_raw: &str,
    registry: &ApplicationRegistry,
) -> Option<(String, String)> {
    let trimmed = query_raw.trim();
    let trimmed = strip_any_prefix(trimmed, &["on ", "in "]).unwrap_or(trimmed);
    let lower = trimmed.to_ascii_lowercase();
    let idx = lower.find(" for ")?;
    let head = trimmed[..idx].trim();
    let tail = trimmed[idx + " for ".len()..].trim();
    if head.is_empty() || tail.is_empty() {
        return None;
    }
    let head_norm = normalize_command(head);
    let app = registry.resolve_app(&head_norm)?;
    if is_browser_id(&app.id) {
        Some((app.id.clone(), tail.to_string()))
    } else {
        None
    }
}

fn parse_prepare_summary_in_app_command(
    norm: &str,
    active_browser: &str,
    registry: &ApplicationRegistry,
) -> Option<Vec<ActionKind>> {
    let target_raw = norm
        .strip_prefix("prepare a summary in ")
        .or_else(|| norm.strip_prefix("prepare summary in "))
        .or_else(|| norm.strip_prefix("prepare the summary in "))
        .or_else(|| norm.strip_prefix("write a summary in "))
        .or_else(|| norm.strip_prefix("write the summary in "))
        .or_else(|| norm.strip_prefix("summarize it in "))
        .or_else(|| norm.strip_prefix("summarize this in "))?
        .trim();
    let app = resolve_app_target(target_raw, active_browser, registry)?;
    let app_id = app.id.clone();
    Some(vec![
        ActionKind::OpenApplication {
            app_id: app_id.clone(),
            args: Vec::new(),
        },
        ActionKind::WaitForWindow {
            app_id: app_id.clone(),
            timeout_ms: 0,
        },
        ActionKind::FocusApplication {
            app_id: app_id.clone(),
        },
        ActionKind::PrepareSummaryInApp {
            target_app_id: app_id,
            max_points: 5,
        },
    ])
}

fn parse_inspect_controls_command(
    norm: &str,
    active_browser: &str,
    registry: &ApplicationRegistry,
) -> Option<Vec<ActionKind>> {
    use crate::interaction::contracts::TargetKind;

    let clean = norm
        .strip_prefix("tell me ")
        .or_else(|| norm.strip_prefix("show me "))
        .unwrap_or(norm)
        .trim();

    let (rest, filter_kind) = if let Some(r) = clean
        .strip_prefix("what buttons are available")
        .or_else(|| clean.strip_prefix("what buttons are"))
        .or_else(|| clean.strip_prefix("list buttons"))
        .or_else(|| clean.strip_prefix("list all buttons"))
    {
        (r.trim(), Some(TargetKind::Button))
    } else if let Some(r) = clean
        .strip_prefix("what controls are available")
        .or_else(|| clean.strip_prefix("what controls are"))
        .or_else(|| clean.strip_prefix("what elements are available"))
        .or_else(|| clean.strip_prefix("what elements are"))
        .or_else(|| clean.strip_prefix("list controls"))
    {
        (r.trim(), None)
    } else if let Some(r) = clean
        .strip_prefix("what tabs are available")
        .or_else(|| clean.strip_prefix("what tabs are open"))
        .or_else(|| clean.strip_prefix("what tabs are"))
    {
        (r.trim(), Some(TargetKind::Tab))
    } else if let Some(r) = clean
        .strip_prefix("what links are available")
        .or_else(|| clean.strip_prefix("what links are"))
    {
        (r.trim(), Some(TargetKind::Link))
    } else {
        let r = clean
            .strip_prefix("what fields are available")
            .or_else(|| clean.strip_prefix("what fields are"))
            .or_else(|| clean.strip_prefix("what inputs are"))?;
        (r.trim(), Some(TargetKind::Edit))
    };

    let app_id = if rest.is_empty()
        || matches!(
            rest,
            "in this window"
                | "in the window"
                | "in active window"
                | "in the active window"
                | "on this screen"
                | "on screen"
                | "on this page"
                | "on the page"
                | "here"
        ) {
        None
    } else {
        let target_app = rest
            .strip_prefix("in ")
            .or_else(|| rest.strip_prefix("on "))?;
        resolve_app_target(target_app, active_browser, registry).map(|app| app.id.clone())
    };

    Some(vec![ActionKind::InspectControls {
        filter_kind,
        query: None,
        app_id,
    }])
}

fn parse_window_layout_command(
    norm: &str,
    active_browser: &str,
    active_app: Option<&str>,
    in_chain: bool,
    registry: &ApplicationRegistry,
) -> Option<Vec<ActionKind>> {
    if matches!(
        norm,
        "minimize all" | "minimize all windows" | "show desktop" | "hide all windows"
    ) {
        return Some(vec![ActionKind::ManageWindow {
            app_id: None,
            layout: WindowLayoutOp::MinimizeAll,
        }]);
    }
    if matches!(
        norm,
        "maximize"
            | "maximize window"
            | "maximize the window"
            | "maximize this window"
            | "maximize active window"
            | "maximize current window"
    ) {
        return Some(vec![ActionKind::ManageWindow {
            app_id: None,
            layout: WindowLayoutOp::Maximize,
        }]);
    }
    if matches!(
        norm,
        "minimize"
            | "minimize window"
            | "minimize the window"
            | "minimize this window"
            | "minimize active window"
            | "minimize current window"
    ) {
        return Some(vec![ActionKind::ManageWindow {
            app_id: None,
            layout: WindowLayoutOp::Minimize,
        }]);
    }
    if matches!(
        norm,
        "restore" | "restore window" | "restore the window" | "unminimize" | "unminimize window"
    ) {
        return Some(vec![ActionKind::ManageWindow {
            app_id: None,
            layout: WindowLayoutOp::Restore,
        }]);
    }
    if matches!(
        norm,
        "snap left"
            | "snap window left"
            | "snap the window left"
            | "snap this window left"
            | "snap active window left"
            | "tile left"
            | "move window left"
    ) {
        return Some(vec![ActionKind::ManageWindow {
            app_id: None,
            layout: WindowLayoutOp::SnapLeft,
        }]);
    }
    if matches!(
        norm,
        "snap right"
            | "snap window right"
            | "snap the window right"
            | "snap this window right"
            | "snap active window right"
            | "tile right"
            | "move window right"
    ) {
        return Some(vec![ActionKind::ManageWindow {
            app_id: None,
            layout: WindowLayoutOp::SnapRight,
        }]);
    }

    let resolve_layout_target = |target: &str| -> Option<String> {
        let trimmed = target.trim();
        if in_chain
            && is_target_pronoun(trimmed)
            && let Some(app_id) = active_app
        {
            return Some(app_id.to_string());
        }
        resolve_app_target(trimmed, active_browser, registry).map(|app| app.id.clone())
    };

    for (prefix, layout) in [
        ("maximize ", WindowLayoutOp::Maximize),
        ("minimize ", WindowLayoutOp::Minimize),
        ("restore ", WindowLayoutOp::Restore),
        ("unminimize ", WindowLayoutOp::Restore),
    ] {
        if let Some(target) = norm.strip_prefix(prefix)
            && let Some(app_id) = resolve_layout_target(target)
        {
            return Some(vec![ActionKind::ManageWindow {
                app_id: Some(app_id),
                layout,
            }]);
        }
    }

    if let Some(rest) = norm.strip_prefix("snap ") {
        for (suffix, layout) in [
            (" to the left", WindowLayoutOp::SnapLeft),
            (" to left", WindowLayoutOp::SnapLeft),
            (" left", WindowLayoutOp::SnapLeft),
            (" to the right", WindowLayoutOp::SnapRight),
            (" to right", WindowLayoutOp::SnapRight),
            (" right", WindowLayoutOp::SnapRight),
        ] {
            if let Some(target) = rest.strip_suffix(suffix)
                && let Some(app_id) = resolve_layout_target(target)
            {
                return Some(vec![ActionKind::ManageWindow {
                    app_id: Some(app_id),
                    layout,
                }]);
            }
        }
    }

    None
}

fn resolve_app_target<'a>(
    raw_target: &str,
    active_browser: &str,
    registry: &'a ApplicationRegistry,
) -> Option<&'a RegisteredApp> {
    let norm = normalize_command(raw_target);
    let cleaned = clean_target_phrase(&norm);
    if cleaned.is_empty() {
        // Handle "open the browser" / "open browser" without letting "that browser" match!
        let without_articles = strip_leading_articles_norm(&norm);
        if without_articles == "browser" {
            return registry
                .resolve_app(active_browser)
                .or_else(|| registry.resolve_app("browser"));
        }
        return None;
    }

    registry
        .resolve_app(&cleaned)
        .or_else(|| registry.resolve_app(&norm))
}

fn resolve_folder_target<'a>(
    raw_target: &str,
    registry: &'a ApplicationRegistry,
) -> Option<&'a RegisteredFolder> {
    if let Some(folder) = registry.resolve_folder(raw_target) {
        return Some(folder);
    }

    let norm = normalize_command(raw_target);
    let cleaned = clean_folder_phrase(&norm);
    if cleaned.len() < 3 {
        return None;
    }

    let mut matches = registry.folders().filter(|folder| {
        let disp = clean_folder_phrase(&normalize_command(&folder.display_name));
        phrase_has_subsequence_or_word(&disp, &cleaned)
            || folder.aliases.iter().any(|alias| {
                let na = clean_folder_phrase(&normalize_command(alias));
                phrase_has_subsequence_or_word(&na, &cleaned)
            })
    });

    let first = matches.next()?;
    if matches.next().is_some() {
        // Ambiguous partial match across multiple folders; let clarification handle it.
        return None;
    }
    Some(first)
}

fn phrase_has_subsequence_or_word(haystack: &str, needle: &str) -> bool {
    if haystack.is_empty() || needle.is_empty() {
        return false;
    }
    if haystack == needle {
        return true;
    }
    let needle_words: Vec<&str> = needle.split_whitespace().collect();
    let haystack_words: Vec<&str> = haystack.split_whitespace().collect();
    haystack_words
        .windows(needle_words.len())
        .any(|win| win == needle_words.as_slice())
}

fn clean_target_phrase(norm: &str) -> String {
    clean_target_phrase_preserve_case(norm)
}

fn clean_folder_phrase(norm: &str) -> String {
    let words: Vec<&str> = norm
        .split_whitespace()
        .filter(|w| {
            !matches!(
                *w,
                "the" | "a" | "an" | "my" | "project" | "folder" | "directory" | "workspace"
            )
        })
        .collect();
    words.join(" ")
}

fn clean_target_phrase_preserve_case(raw: &str) -> String {
    let mut words: Vec<&str> = raw.split_whitespace().collect();
    while let Some(first) = words.first() {
        if matches!(
            first.to_ascii_lowercase().as_str(),
            "the" | "a" | "an" | "my"
        ) {
            words.remove(0);
        } else {
            break;
        }
    }
    if words.len() > 1
        && matches!(
            words[0].to_ascii_lowercase().as_str(),
            "app" | "application" | "program"
        )
    {
        words.remove(0);
    }
    while let Some(last) = words.last() {
        if matches!(
            last.to_ascii_lowercase().as_str(),
            "app" | "application" | "browser" | "program" | "please"
        ) {
            words.pop();
        } else {
            break;
        }
    }
    words.join(" ")
}

fn strip_leading_articles_norm(norm: &str) -> String {
    let mut words: Vec<&str> = norm.split_whitespace().collect();
    while let Some(first) = words.first() {
        if matches!(*first, "the" | "a" | "an" | "my") {
            words.remove(0);
        } else {
            break;
        }
    }
    words.join(" ")
}

fn strip_polite_prefixes(input: &str) -> &str {
    const FILLERS: &[&str] = &[
        "hey, vca",
        "hey vca",
        "i want you to",
        "i need you to",
        "go ahead and",
        "could you",
        "would you",
        "will you",
        "can you",
        "okay so",
        "ok so",
        "alright so",
        "please",
        "alright",
        "hello",
        "okay",
        "just",
        "well",
        "now",
        "hey",
        "hi",
        "so",
        "ok",
        "umm",
        "uhh",
        "erm",
        "uh",
        "um",
    ];

    let mut cur = input.trim_start();
    // Strip a stray STT-captured leading article ("The can you...", "A please...") only when
    // immediately followed by a polite request or command verb, preserving topic-first phrases
    // like "The anti-gravity EXE that is currently open, can you summarise that?".
    {
        let lower_initial = cur.to_ascii_lowercase();
        for stray in ["the ", "a ", "an ", "and ", "but ", "like "] {
            if let Some(after_stray) = lower_initial.strip_prefix(stray)
                && [
                    "can you ",
                    "could you ",
                    "would you ",
                    "will you ",
                    "please ",
                    "summarize ",
                    "summarise ",
                    "open ",
                    "close ",
                    "focus ",
                    "read ",
                    "what ",
                    "what's ",
                    "whats ",
                ]
                .iter()
                .any(|next| after_stray.starts_with(next))
            {
                cur = cur[stray.len()..].trim_start();
                break;
            }
        }
    }
    loop {
        let lower = cur.to_ascii_lowercase();
        let mut matched = false;
        for filler in FILLERS {
            if lower.starts_with(filler) {
                let rest = &cur[filler.len()..];
                if rest.is_empty() || rest.starts_with([' ', '\t', ',', ':', ';', '.', '!', '?']) {
                    cur = rest.trim_start_matches([' ', '\t', ',', ':', ';']);
                    matched = true;
                    break;
                }
            }
        }
        if !matched {
            break;
        }
    }
    cur
}

fn strip_correction_leadin_norm(norm: &str) -> &str {
    let mut cur = norm.trim();
    while let Some(rest) = strip_any_prefix(cur, &["no ", "actually ", "wait "]) {
        cur = rest.trim();
    }
    cur
}

fn strip_correction_raw(raw: &str) -> &str {
    let mut cur = raw.trim();
    loop {
        cur = strip_polite_prefixes(cur);
        let lower = cur.to_ascii_lowercase();
        let mut matched = false;
        for prefix in ["no", "actually", "wait"] {
            if lower.starts_with(prefix) {
                let rest = &cur[prefix.len()..];
                if rest.is_empty() || rest.starts_with([' ', '\t', ',', ':', ';']) {
                    cur = rest.trim_start_matches([' ', '\t', ',', ':', ';']);
                    matched = true;
                    break;
                }
            }
        }
        if !matched {
            break;
        }
    }
    strip_polite_prefixes(cur)
}

fn strip_replacement_verb_raw(raw: &str) -> (bool, &str) {
    let trimmed = raw.trim();
    if let Some(rest) = strip_any_prefix(
        trimmed,
        &[
            "switch to ",
            "launch ",
            "start ",
            "focus ",
            "go to ",
            "make it ",
            "open ",
            "use ",
            "run ",
            "ask ",
            "try ",
        ],
    ) {
        (true, rest.trim())
    } else {
        (false, trimmed)
    }
}

fn split_compound_clauses(input: &str) -> Vec<&str> {
    let clean = strip_polite_prefixes(input.trim());
    if clean.is_empty() {
        return Vec::new();
    }

    let lower = clean.to_ascii_lowercase();
    if starts_with_payload_verb(&lower) {
        if let Some((left, right)) = split_payload_followup(clean, &lower) {
            let mut out = vec![left];
            out.extend(split_compound_clauses(right));
            return out;
        }
        return vec![clean];
    }

    const DELIMS: &[&str] = &[
        ", and then ",
        " and then ",
        ", then ",
        " then ",
        ", and ",
        " and ",
    ];

    let mut best_match: Option<(usize, usize)> = None;
    for delim in DELIMS {
        if let Some(idx) = lower.find(delim) {
            let replace = match best_match {
                None => true,
                Some((best_idx, best_len)) => {
                    idx < best_idx || (idx == best_idx && delim.len() > best_len)
                }
            };
            if replace {
                best_match = Some((idx, delim.len()));
            }
        }
    }

    if let Some((idx, len)) = best_match {
        let left = clean[..idx].trim().trim_end_matches([',', ';']).trim();
        let right = clean[idx + len..].trim();
        if !left.is_empty() && !right.is_empty() {
            let mut out = split_compound_clauses(left);
            out.extend(split_compound_clauses(right));
            return out;
        }
    }

    if let Some((left, right)) = split_implicit_launch_action_boundary(clean, &lower) {
        let mut out = vec![left];
        out.extend(split_compound_clauses(right));
        return out;
    }

    // Moonshine STT often separates sequential commands with sentence periods or commas
    // (e.g. "Open Chrome. Open ChatGPT." or "Open Chrome, open ChatGPT.").
    for delim in [". ", "; ", ", "] {
        if let Some(idx) = lower.find(delim) {
            let left = clean[..idx].trim().trim_end_matches([',', ';', '.']).trim();
            let right = clean[idx + delim.len()..].trim();
            if !left.is_empty()
                && !right.is_empty()
                && starts_with_compound_command_verb(left)
                && starts_with_compound_command_verb(right)
            {
                let mut out = split_compound_clauses(left);
                out.extend(split_compound_clauses(right));
                return out;
            }
        }
    }

    vec![clean]
}

fn starts_with_compound_command_verb(raw: &str) -> bool {
    let norm = normalize_command(strip_polite_prefixes(raw));
    if matches!(
        norm.as_str(),
        "new chat"
            | "new tab"
            | "new incognito"
            | "new inprivate"
            | "maximize"
            | "minimize"
            | "restore"
            | "unminimize"
    ) {
        return true;
    }
    strip_any_prefix(
        &norm,
        &[
            "use ",
            "open ",
            "launch ",
            "start ",
            "run ",
            "bring up ",
            "fire up ",
            "close ",
            "quit ",
            "exit ",
            "shut down ",
            "focus ",
            "switch ",
            "go to ",
            "navigate ",
            "visit ",
            "search ",
            "google ",
            "look up ",
            "find ",
            "type ",
            "enter ",
            "ask ",
            "tell ",
            "prompt ",
            "click ",
            "press ",
            "hit ",
            "wait ",
            "scroll ",
            "select ",
            "check ",
            "uncheck ",
            "paste ",
            "copy ",
            "summarize ",
            "maximize ",
            "minimize ",
            "restore ",
            "unminimize ",
            "snap ",
            "tile ",
            "read ",
            "new chat ",
            "new tab ",
            "new incognito ",
            "new inprivate ",
        ],
    )
    .is_some()
}

fn split_payload_followup<'a>(clean: &'a str, lower: &str) -> Option<(&'a str, &'a str)> {
    // Preserve "type X and Y" / "search X and Y"; only split explicit sequential transitions
    // ("then" / "and then") when the trailing segment clearly starts a VCA follow-up command.
    for delim in [", and then ", " and then ", ", then ", " then "] {
        if let Some(idx) = lower.rfind(delim) {
            let left = clean[..idx].trim().trim_end_matches([',', ';']).trim();
            let right = clean[idx + delim.len()..].trim();
            if !left.is_empty() && !right.is_empty() && is_explicit_followup_command(right) {
                return Some((left, right));
            }
        }
    }
    None
}

fn is_explicit_followup_command(raw_right: &str) -> bool {
    let norm = normalize_command(strip_polite_prefixes(raw_right));
    if matches!(
        norm.as_str(),
        "submit" | "submit the prompt" | "submit prompt" | "send the prompt" | "send prompt"
    ) || is_finish_dictation_phrase(&norm)
    {
        return true;
    }
    if let Some(key_spec) = strip_any_prefix(&norm, &["press ", "hit "]) {
        return KeyChord::parse(key_spec).is_ok();
    }
    strip_any_prefix(
        &norm,
        &[
            "wait until ",
            "wait for ",
            "close ",
            "quit ",
            "exit ",
            "focus ",
            "switch to ",
        ],
    )
    .is_some()
}

fn split_implicit_launch_action_boundary<'a>(
    clean: &'a str,
    lower: &str,
) -> Option<(&'a str, &'a str)> {
    let starts_with_launch = [
        "open ",
        "launch ",
        "start ",
        "go to ",
        "navigate to ",
        "visit ",
        "focus ",
        "focus on ",
        "switch to ",
    ]
    .iter()
    .any(|p| lower.starts_with(p));
    if !starts_with_launch {
        return None;
    }

    const BOUNDARIES: &[&str] = &[
        " click on ",
        " click ",
        " tap ",
        " select ",
        " choose ",
        " check ",
        " uncheck ",
        " toggle ",
        " expand ",
        " collapse ",
        " scroll ",
        " type ",
        " insert ",
        " press ",
        " hit ",
    ];

    let mut earliest: Option<usize> = None;
    for marker in BOUNDARIES {
        if let Some(idx) = lower.find(marker)
            && idx > 0
        {
            earliest = Some(match earliest {
                Some(cur) => cur.min(idx),
                None => idx,
            });
        }
    }

    if let Some(idx) = earliest {
        let left = clean[..idx].trim();
        let right = clean[idx + 1..].trim();
        if !left.is_empty() && !right.is_empty() {
            return Some((left, right));
        }
    }
    None
}

/// Inserts asynchronous `WaitForWindow` and `FocusApplication` when an interactive input action
/// immediately follows `OpenApplication` for the same app without explicit readiness/focus steps.
pub(crate) fn ensure_readiness_before_input_actions(actions: Vec<ActionKind>) -> Vec<ActionKind> {
    let mut out = Vec::with_capacity(actions.len() + 2);
    let mut launched_unwaited_app: Option<String> = None;

    for action in actions {
        // Deduplicate immediately repeated OpenApplication for the same app when combining clauses
        // (e.g. "open notepad and prepare a summary in notepad").
        if let ActionKind::OpenApplication { app_id, .. } = &action
            && out.iter().any(|prev| {
                matches!(prev, ActionKind::OpenApplication { app_id: p_id, .. } if p_id == app_id)
            })
        {
            launched_unwaited_app.get_or_insert_with(|| app_id.clone());
            continue;
        }
        match &action {
            ActionKind::OpenApplication { app_id, .. } => {
                launched_unwaited_app = Some(app_id.clone());
            }
            ActionKind::WaitForWindow { app_id, .. } | ActionKind::FocusApplication { app_id }
                if launched_unwaited_app.as_deref() == Some(app_id.as_str()) =>
            {
                if matches!(action, ActionKind::FocusApplication { .. }) {
                    launched_unwaited_app = None;
                }
            }
            ActionKind::PrepareSummaryInApp { target_app_id, .. } => {
                if let Some(ref launched) = launched_unwaited_app
                    && target_app_id == launched
                {
                    let already_waited = out.iter().rev().any(|prev| {
                        matches!(prev, ActionKind::WaitForWindow { app_id, .. } if app_id == launched)
                    });
                    if !already_waited {
                        out.push(ActionKind::WaitForWindow {
                            app_id: launched.clone(),
                            timeout_ms: 0,
                        });
                    }
                    out.push(ActionKind::FocusApplication {
                        app_id: launched.clone(),
                    });
                    launched_unwaited_app = None;
                }
            }
            ActionKind::TypeText {
                expected_app_id, ..
            }
            | ActionKind::FocusControl {
                expected_app_id, ..
            }
            | ActionKind::ToggleControl {
                expected_app_id, ..
            }
            | ActionKind::SelectOption {
                expected_app_id, ..
            }
            | ActionKind::ExpandCollapseControl {
                expected_app_id, ..
            }
            | ActionKind::PressKey {
                expected_app_id, ..
            }
            | ActionKind::SubmitPrompt { expected_app_id }
            | ActionKind::EnterDictation {
                target_app_id: expected_app_id,
            } => {
                if let Some(ref launched) = launched_unwaited_app
                    && expected_app_id.as_deref() == Some(launched.as_str())
                {
                    let already_waited = out.iter().rev().any(|prev| {
                        matches!(prev, ActionKind::WaitForWindow { app_id, .. } if app_id == launched)
                    });
                    if !already_waited {
                        out.push(ActionKind::WaitForWindow {
                            app_id: launched.clone(),
                            timeout_ms: 0,
                        });
                    }
                    out.push(ActionKind::FocusApplication {
                        app_id: launched.clone(),
                    });
                    launched_unwaited_app = None;
                }
            }
            ActionKind::ClickElement { .. } | ActionKind::ReadActiveWindow { .. } => {
                if let Some(launched) = launched_unwaited_app.take() {
                    let already_waited = out.iter().rev().any(|prev| {
                        matches!(prev, ActionKind::WaitForWindow { app_id, .. } if app_id == &launched)
                    });
                    if !already_waited {
                        out.push(ActionKind::WaitForWindow {
                            app_id: launched.clone(),
                            timeout_ms: 0,
                        });
                    }
                    out.push(ActionKind::FocusApplication { app_id: launched });
                }
            }
            ActionKind::ManageWindow { app_id, .. } => {
                if let Some(ref launched) = launched_unwaited_app
                    && (app_id.as_deref() == Some(launched.as_str()) || app_id.is_none())
                {
                    let already_waited = out.iter().rev().any(|prev| {
                        matches!(prev, ActionKind::WaitForWindow { app_id, .. } if app_id == launched)
                    });
                    if !already_waited {
                        out.push(ActionKind::WaitForWindow {
                            app_id: launched.clone(),
                            timeout_ms: 0,
                        });
                    }
                    launched_unwaited_app = None;
                }
            }
            _ => {}
        }
        out.push(action);
    }

    out
}

fn starts_with_payload_verb(lower: &str) -> bool {
    [
        "search for ",
        "search ",
        "google ",
        "look up ",
        "find ",
        "browse for ",
        "type ",
        "insert ",
        "ask gemini ",
        "ask chatgpt ",
        "ask chat gpt ",
        "tell gemini ",
        "tell chatgpt ",
        "tell chat gpt ",
        "prompt gemini ",
        "prompt chatgpt ",
        "prompt chat gpt ",
        "run command ",
        "run shell ",
        "execute shell ",
    ]
    .iter()
    .any(|p| lower.starts_with(p))
}

fn is_browser_id(id: &str) -> bool {
    matches!(id, "chrome" | "edge" | "firefox")
}

fn is_explicit_control_phrase(phrase: &str) -> bool {
    let lower = phrase.to_ascii_lowercase();
    lower.split_whitespace().any(|w| {
        matches!(
            w,
            "bar" | "box" | "field" | "input" | "prompt" | "editor" | "omnibox" | "textarea"
        )
    })
}

fn is_finish_dictation_phrase(norm: &str) -> bool {
    matches!(
        norm,
        "finish dictation"
            | "stop dictation"
            | "end dictation"
            | "done dictating"
            | "exit dictation"
    )
}

fn is_configured_finish_phrase(norm: &str, phrases: &[String]) -> bool {
    phrases.iter().any(|p| normalize_command(p) == norm)
}

fn is_cancel_phrase(norm: &str) -> bool {
    matches!(
        norm,
        "stop"
            | "cancel"
            | "cancel that"
            | "cancel task"
            | "cancel workflow"
            | "abort"
            | "stop execution"
            | "nevermind"
            | "never mind"
    )
}

fn strip_leading_the_article(raw: &str) -> String {
    let mut cur = raw.trim();
    if let Some(rest) = strip_any_prefix(cur, &["the "]) {
        cur = rest.trim();
    }
    cur.to_string()
}

fn split_option_and_control(raw: &str) -> (String, Option<String>) {
    let trimmed = raw.trim();
    let lower = trimmed.to_ascii_lowercase();
    if let Some(idx) = lower.rfind(" in ") {
        let opt_raw = trimmed[..idx].trim();
        let ctrl_raw = trimmed[idx + 4..].trim();
        let option = strip_leading_the_article(opt_raw);
        let control = strip_leading_the_article(ctrl_raw);
        if !option.is_empty() && !control.is_empty() {
            return (option, Some(control));
        }
    }
    (strip_leading_the_article(trimmed), None)
}

fn normalize_command(raw: &str) -> String {
    raw.trim()
        .to_ascii_lowercase()
        .replace(',', " ")
        .trim_end_matches(['.', '!', '?'])
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Returns true if the normalized utterance asks to summarize the active page/window/document
/// (even when fast-path parsed directly into `ReadPage` or `ReadActiveWindow`).
pub fn is_summarize_utterance(raw: &str) -> bool {
    let aliased = normalize_command_stt_aliases(raw.trim());
    let stripped = strip_polite_prefixes(aliased.trim());
    let norm = normalize_command(stripped);
    if norm.is_empty() {
        return false;
    }
    if norm.starts_with("summarize it in ") || norm.starts_with("summarize this in ") {
        return false;
    }
    if matches!(
        norm.as_str(),
        "summarize page"
            | "summarize the page"
            | "summarize this page"
            | "summarize current page"
            | "summarize this window"
            | "summarize active window"
            | "summarize the window"
            | "summarize the active window"
            | "summarize current window"
            | "summarize it"
            | "summarize that"
            | "summarize this"
            | "summarize the content"
            | "summarize this document"
            | "summarize the document"
            | "summarize active document"
            | "summarize my document"
            | "summarize the text"
            | "summarize my screen"
            | "summarize the screen"
            | "summarize what is on my screen"
            | "summarize what's on my screen"
            | "summarize whats on my screen"
            | "summarize what is in this window"
            | "summarize what's in this window"
            | "summarize whats in this window"
            | "give me a summary"
            | "give me a summary of this window"
            | "give me a summary of the window"
            | "give me a summary of this document"
            | "give me a summary of the document"
            | "give me a summary of this page"
            | "give me a summary of the page"
            | "what is the summary"
            | "whats the summary"
            | "what's the summary"
    ) {
        return true;
    }
    if norm.starts_with("summarize ") {
        return true;
    }
    // Also recognize conversational multi-clause summarize requests (e.g.
    // "Uh currently antigravity is open, can you summarize this?"), while excluding
    // explicit "summarize it in <app>" / "summarize this in <app>" write flows.
    if norm.contains("summarize it in ") || norm.contains("summarize this in ") {
        return false;
    }
    const CONVERSATIONAL_PHRASES: &[&str] = &[
        "summarize this",
        "summarize that",
        "summarize it",
        "summarize the window",
        "summarize this window",
        "summarize active window",
        "summarize the active window",
        "summarize current window",
        "summarize this page",
        "summarize the page",
        "summarize current page",
        "summarize my screen",
        "summarize the screen",
        "summarize this document",
        "summarize the document",
        "give me a summary",
    ];
    CONVERSATIONAL_PHRASES.iter().any(|p| norm.contains(p))
}

/// Normalizes common local-STT phonetic mishearings of AI destination names
/// in CommandMode (never called during DictationMode).
pub fn normalize_command_stt_aliases(raw: &str) -> String {
    const REPLACEMENTS: &[(&str, &str)] = &[
        ("jammy-nine", "gemini"),
        ("jammy nine", "gemini"),
        ("jemmy-nine", "gemini"),
        ("jemmy nine", "gemini"),
        ("jammy-night", "gemini"),
        ("jammy night", "gemini"),
        ("jemini", "gemini"),
        ("ante gravity", "antigravity"),
        ("anti gravity", "antigravity"),
        ("anti-gravity ide", "antigravity ide"),
        ("anti-gravity id", "antigravity ide"),
        ("anti-gravity", "antigravity"),
        ("antigravity id", "antigravity ide"),
        ("summarise", "summarize"),
        ("summarising", "summarizing"),
        ("summarised", "summarized"),
        ("chat gee pee tee", "chatgpt"),
        ("chat jee pee tee", "chatgpt"),
        ("charger pretty", "chatgpt"),
        ("chat g. p. t.", "chatgpt"),
        ("chat g.p.t.", "chatgpt"),
        ("chat g.p.t", "chatgpt"),
        ("chat g p t", "chatgpt"),
        ("chat jeep t", "chatgpt"),
        ("chat g pt", "chatgpt"),
        ("chat gp t", "chatgpt"),
        ("chat gpt", "chatgpt"),
        ("chat-gpt", "chatgpt"),
        ("chat jippity", "chatgpt"),
        ("chat jipiti", "chatgpt"),
        ("chat jibity", "chatgpt"),
        ("chat jeebity", "chatgpt"),
        ("chat gipiti", "chatgpt"),
        ("chat chippy", "chatgpt"),
        ("chat zippy", "chatgpt"),
        ("charge a bit", "chatgpt"),
        ("charge a bt", "chatgpt"),
        ("charge bit", "chatgpt"),
        ("charged a bit", "chatgpt"),
        ("chat a bit", "chatgpt"),
        ("charge a p t", "chatgpt"),
        ("charger bt", "chatgpt"),
        ("charger bit", "chatgpt"),
        ("charger b t", "chatgpt"),
        ("charger gpt", "chatgpt"),
        ("charge gpt", "chatgpt"),
        ("chargept", "chatgpt"),
        ("check gpt", "chatgpt"),
        ("chet gpt", "chatgpt"),
        ("chat gbt", "chatgpt"),
        ("chat jpt", "chatgpt"),
        ("chatgtp", "chatgpt"),
        ("chat gptt", "chatgpt"),
        ("chat gpp", "chatgpt"),
        ("chat gdp", "chatgpt"),
        ("chat gtp", "chatgpt"),
        ("chat gp", "chatgpt"),
        ("chad gpt", "chatgpt"),
        ("chad-gpt", "chatgpt"),
        ("chadgpt", "chatgpt"),
    ];

    let mut out = raw.to_string();
    for &(alias, canonical) in REPLACEMENTS {
        out = replace_ascii_phrase_at_boundaries(&out, alias, canonical);
    }
    out
}

fn replace_ascii_phrase_at_boundaries(input: &str, needle: &str, replacement: &str) -> String {
    let lower = input.to_ascii_lowercase();
    if lower.len() != input.len() {
        return input.to_string();
    }
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut pos = 0usize;
    while let Some(rel) = lower[pos..].find(needle) {
        let start = pos + rel;
        let end = start + needle.len();
        let left_ok = start == 0 || !bytes[start - 1].is_ascii_alphanumeric();
        let right_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if left_ok && right_ok {
            out.push_str(&input[pos..start]);
            out.push_str(replacement);
            pos = end;
        } else {
            out.push_str(&input[pos..start + 1]);
            pos = start + 1;
        }
    }
    out.push_str(&input[pos..]);
    out
}

fn trim_trailing_sentence_punct(raw: &str) -> &str {
    raw.trim().trim_end_matches(['.', '!', '?']).trim()
}

fn strip_any_prefix<'a>(text: &'a str, prefixes: &[&str]) -> Option<&'a str> {
    let lower = text.to_ascii_lowercase();
    for p in prefixes {
        if lower.starts_with(p) {
            return Some(&text[p.len()..]);
        }
    }
    None
}

fn strip_trailing_ci<'a>(text: &'a str, suffix: &str) -> Option<&'a str> {
    let lower = text.to_ascii_lowercase();
    if lower.ends_with(suffix) {
        Some(text[..text.len() - suffix.len()].trim_end())
    } else {
        None
    }
}

fn extract_original_suffix(raw: &str, keyword: &str) -> Option<String> {
    let lower = raw.to_ascii_lowercase();
    let idx = lower.find(keyword)?;
    let rest = raw[idx + keyword.len()..]
        .trim()
        .trim_start_matches([',', ':', '-', ';'])
        .trim()
        .trim_end_matches(['.', '!', '?'])
        .trim();
    (!rest.is_empty()).then(|| rest.to_string())
}

fn parse_web_url_candidate(raw: &str) -> Option<String> {
    let trimmed = trim_trailing_sentence_punct(raw)
        .trim_matches(['"', '\''])
        .trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();

    // Preserve explicit dangerous schemes so SafetyPolicy explicitly blocks them.
    if lower.starts_with("javascript:")
        || lower.starts_with("vbscript:")
        || lower.starts_with("file:")
        || lower.starts_with("data:")
        || lower.starts_with("about:")
    {
        return Some(trimmed.to_string());
    }

    if lower.starts_with("http://") || lower.starts_with("https://") {
        if url::Url::parse(trimmed).is_ok() {
            return Some(trimmed.to_string());
        }
        return None;
    }

    let host_port = trimmed.split('/').next().unwrap_or("");
    let host = host_port.split(':').next().unwrap_or("");
    if host.eq_ignore_ascii_case("localhost") {
        let candidate = format!("http://{trimmed}");
        if url::Url::parse(&candidate).is_ok() {
            return Some(candidate);
        }
    }

    if let Some((_, tld)) = host.rsplit_once('.') {
        let is_file_ext = matches!(
            tld.to_ascii_lowercase().as_str(),
            "exe"
                | "bat"
                | "cmd"
                | "ps1"
                | "txt"
                | "md"
                | "rs"
                | "toml"
                | "json"
                | "yaml"
                | "yml"
                | "log"
                | "lnk"
                | "msi"
                | "dll"
        );
        if !is_file_ext
            && tld.len() >= 2
            && tld.chars().all(|c| c.is_ascii_alphabetic())
            && !host.starts_with('.')
            && !host.ends_with('.')
            && host
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
        {
            let candidate = format!("https://{trimmed}");
            if url::Url::parse(&candidate).is_ok() {
                return Some(candidate);
            }
        }
    }
    None
}

fn is_ordinal_browser_result_phrase(norm_tail: &str) -> bool {
    let tail = norm_tail
        .trim()
        .strip_prefix("the ")
        .unwrap_or(norm_tail.trim())
        .trim();
    matches!(
        tail,
        "first result"
            | "1st result"
            | "second result"
            | "2nd result"
            | "third result"
            | "3rd result"
            | "fourth result"
            | "4th result"
            | "fifth result"
            | "5th result"
            | "first link"
            | "1st link"
            | "second link"
            | "2nd link"
            | "third link"
            | "3rd link"
    )
}

fn is_browser_ui_element_phrase(raw: &str) -> bool {
    let lower = raw.trim().to_ascii_lowercase();
    let tail = lower.strip_prefix("the ").unwrap_or(&lower).trim();
    if tail.is_empty()
        || tail.contains(" click")
        || tail.contains(" type ")
        || tail.contains(" press ")
        || tail.contains(" open ")
    {
        return false;
    }
    [
        "search box",
        "search bar",
        "search field",
        "search input",
        "address bar",
        "email field",
        "message field",
        "password field",
        "username field",
        "login field",
        "submit button",
        "continue button",
        "sign in button",
        "search button",
        "input box",
        "text box",
        "text field",
        "prompt box",
        "prompt input",
        "settings panel",
        "panel",
        "textarea",
    ]
    .iter()
    .any(|kw| tail == *kw || tail.ends_with(kw))
        || [
            " box",
            " field",
            " button",
            " input",
            " textarea",
            " checkbox",
            " dropdown",
        ]
        .iter()
        .any(|sfx| tail.ends_with(sfx))
}

fn parse_number_word_or_digit(raw: &str) -> Option<usize> {
    let token = raw.trim().to_ascii_lowercase();
    let idx = match token.as_str() {
        "one" | "first" | "1st" => 1,
        "two" | "second" | "2nd" => 2,
        "three" | "third" | "3rd" => 3,
        "four" | "fourth" | "4th" => 4,
        "five" | "fifth" | "5th" => 5,
        "six" | "sixth" | "6th" => 6,
        "seven" | "seventh" | "7th" => 7,
        "eight" | "eighth" | "8th" => 8,
        "nine" | "ninth" | "9th" => 9,
        digits if !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()) => digits
            .parse::<usize>()
            .ok()
            .filter(|&n| (1..=99).contains(&n))?,
        _ => return None,
    };
    Some(idx)
}

fn parse_dictation_edit_op(norm: &str) -> Option<DictationEditOp> {
    match norm {
        "pause dictation" => Some(DictationEditOp::Pause),
        "resume dictation" => Some(DictationEditOp::Resume),
        "new line" | "next line" => Some(DictationEditOp::NewLine),
        "new paragraph" | "next paragraph" => Some(DictationEditOp::NewParagraph),
        "delete last word" | "remove last word" | "scratch that word" => {
            Some(DictationEditOp::DeleteLastWord)
        }
        "delete last sentence" | "remove last sentence" | "scratch that sentence" => {
            Some(DictationEditOp::DeleteLastSentence)
        }
        _ => None,
    }
}

fn parse_numbered_selection_command(norm: &str, context: &TaskContext) -> Option<Vec<ActionKind>> {
    if matches!(norm, "cancel selection" | "clear selection") {
        return Some(vec![ActionKind::CancelSelection]);
    }
    if matches!(
        norm,
        "show options" | "show options again" | "repeat options" | "what are the options"
    ) {
        return Some(vec![ActionKind::ShowSelectionOptions]);
    }

    // Explicit numbered selection phrases work even before active_selection is inspected.
    if let Some(rest) = strip_any_prefix(norm, &["select ", "choose ", "pick ", "option "]) {
        let candidate = rest
            .strip_prefix("the ")
            .unwrap_or(rest)
            .strip_suffix(" one")
            .unwrap_or(rest.strip_prefix("the ").unwrap_or(rest))
            .trim();
        if let Some(index) = parse_number_word_or_digit(candidate) {
            return Some(vec![ActionKind::SelectNumberedTarget { index }]);
        }
    }
    if let Some(rest) = strip_any_prefix(norm, &["switch to the ", "switch to "]) {
        let candidate = rest.strip_suffix(" one").unwrap_or(rest).trim();
        if let Some(index) = parse_number_word_or_digit(candidate) {
            return Some(vec![ActionKind::SelectNumberedTarget { index }]);
        }
    }
    if let Some(rest) = strip_any_prefix(norm, &["open the ", "open "])
        && let Some(num_part) = rest.strip_suffix(" one")
        && let Some(index) = parse_number_word_or_digit(num_part.trim())
    {
        return Some(vec![ActionKind::SelectNumberedTarget { index }]);
    }

    let has_active_selection = context
        .active_selection
        .as_ref()
        .is_some_and(|s| !s.is_expired());
    if has_active_selection {
        let candidate = norm
            .strip_prefix("the ")
            .unwrap_or(norm)
            .strip_suffix(" one")
            .unwrap_or(norm.strip_prefix("the ").unwrap_or(norm))
            .trim();
        if let Some(index) = parse_number_word_or_digit(candidate) {
            return Some(vec![ActionKind::SelectNumberedTarget { index }]);
        }
    }

    None
}

fn parse_tts_and_style_command(norm: &str) -> Option<Vec<ActionKind>> {
    let op = match norm {
        "say that again"
        | "repeat what you said"
        | "repeat response"
        | "repeat last response"
        | "repeat the response" => Some(TtsControlOp::RepeatLast),
        "speak slower" | "talk slower" | "read slower" | "slower" => Some(TtsControlOp::Slower),
        "speak faster" | "talk faster" | "read faster" | "faster" => Some(TtsControlOp::Faster),
        "increase voice volume"
        | "volume up"
        | "speak louder"
        | "louder"
        | "turn volume up"
        | "raise voice volume" => Some(TtsControlOp::VolumeUp),
        "decrease voice volume"
        | "volume down"
        | "speak quieter"
        | "quieter"
        | "turn volume down"
        | "lower voice volume" => Some(TtsControlOp::VolumeDown),
        "be quiet"
        | "mute voice"
        | "mute responses"
        | "silent mode"
        | "turn voice responses off"
        | "disable voice responses" => Some(TtsControlOp::MuteResponses),
        "turn voice responses on"
        | "unmute voice"
        | "unmute responses"
        | "enable voice responses" => Some(TtsControlOp::UnmuteResponses),
        _ => None,
    };
    if let Some(op) = op {
        return Some(vec![ActionKind::ControlReadAloud { op }]);
    }

    let style = match norm {
        "brief mode" | "response style brief" | "set response style to brief" => {
            Some(ResponseStyle::Brief)
        }
        "conversational mode"
        | "response style conversational"
        | "set response style to conversational" => Some(ResponseStyle::Conversational),
        "detailed mode" | "response style detailed" | "set response style to detailed" => {
            Some(ResponseStyle::Detailed)
        }
        "response style silent" | "set response style to silent" => Some(ResponseStyle::Silent),
        _ => None,
    };
    style.map(|style| vec![ActionKind::SetResponseStyle { style }])
}

fn parse_browser_assistant_command(norm: &str, active_browser: &str) -> Option<Vec<ActionKind>> {
    if matches!(
        norm,
        "next tab"
            | "switch to next tab"
            | "switch to the next tab"
            | "go to next tab"
            | "go to the next tab"
    ) {
        return Some(vec![ActionKind::BrowserCycleTab {
            browser_id: active_browser.to_string(),
            delta: 1,
        }]);
    }
    if matches!(
        norm,
        "previous tab"
            | "prev tab"
            | "switch to previous tab"
            | "switch to the previous tab"
            | "go to previous tab"
            | "go to the previous tab"
    ) {
        return Some(vec![ActionKind::BrowserCycleTab {
            browser_id: active_browser.to_string(),
            delta: -1,
        }]);
    }
    if let Some(rest) = strip_any_prefix(norm, &["switch to tab ", "go to tab ", "tab "])
        && let Some(index) = parse_number_word_or_digit(rest)
    {
        return Some(vec![ActionKind::BrowserSwitchTabIndex {
            browser_id: active_browser.to_string(),
            index,
        }]);
    }
    if let Some(rest) = strip_any_prefix(norm, &["switch to the ", "go to the "])
        && let Some(num_part) = rest.strip_suffix(" tab")
        && let Some(index) = parse_number_word_or_digit(num_part.trim())
    {
        return Some(vec![ActionKind::BrowserSwitchTabIndex {
            browser_id: active_browser.to_string(),
            index,
        }]);
    }
    if matches!(
        norm,
        "show open tabs" | "list tabs" | "list open tabs" | "what tabs are open" | "show tabs"
    ) {
        return Some(vec![ActionKind::BrowserListTabs {
            browser_id: active_browser.to_string(),
        }]);
    }
    if matches!(
        norm,
        "reopen last closed tab"
            | "reopen closed tab"
            | "reopen the last closed tab"
            | "reopen the closed tab"
            | "restore closed tab"
            | "restore last closed tab"
    ) {
        return Some(vec![ActionKind::BrowserReopenClosedTab {
            browser_id: active_browser.to_string(),
        }]);
    }
    if matches!(
        norm,
        "go to the top"
            | "go to top"
            | "scroll to top"
            | "scroll to the top"
            | "top of page"
            | "top of the page"
    ) {
        return Some(vec![ActionKind::BrowserScrollEdge {
            browser_id: active_browser.to_string(),
            to_bottom: false,
        }]);
    }
    if matches!(
        norm,
        "go to the bottom"
            | "go to bottom"
            | "scroll to bottom"
            | "scroll to the bottom"
            | "bottom of page"
            | "bottom of the page"
    ) {
        return Some(vec![ActionKind::BrowserScrollEdge {
            browser_id: active_browser.to_string(),
            to_bottom: true,
        }]);
    }
    if norm == "stop scrolling" {
        return Some(vec![ActionKind::BrowserStopScrolling {
            browser_id: active_browser.to_string(),
        }]);
    }
    if matches!(
        norm,
        "read the next section" | "read next section" | "next section"
    ) {
        return Some(vec![ActionKind::ReadNextSection]);
    }
    None
}

fn parse_desktop_productivity_command(
    norm: &str,
    active_browser: &str,
    registry: &ApplicationRegistry,
) -> Option<Vec<ActionKind>> {
    if matches!(
        norm,
        "previous window" | "switch to previous window" | "switch to the previous window"
    ) {
        return Some(vec![ActionKind::CycleWindow { forward: false }]);
    }
    if matches!(
        norm,
        "next window" | "switch to next window" | "switch to the next window"
    ) {
        return Some(vec![ActionKind::CycleWindow { forward: true }]);
    }
    if matches!(
        norm,
        "restore the previous workspace" | "restore previous workspace" | "restore workspace"
    ) {
        return Some(vec![ActionKind::RestoreWorkspace]);
    }
    if let Some(rest) = strip_any_prefix(norm, &["move "]) {
        for (suffix, direction) in [
            ("to the left monitor", MonitorDirection::Left),
            ("to left monitor", MonitorDirection::Left),
            ("to the right monitor", MonitorDirection::Right),
            ("to right monitor", MonitorDirection::Right),
            ("to another monitor", MonitorDirection::Next),
            ("to the other monitor", MonitorDirection::Next),
            ("to the next monitor", MonitorDirection::Next),
            ("to next monitor", MonitorDirection::Next),
        ] {
            if let Some(subject_raw) = rest.strip_suffix(suffix) {
                let subject = subject_raw.trim();
                let app_id = if subject.is_empty()
                    || matches!(
                        subject,
                        "window"
                            | "the window"
                            | "this window"
                            | "active window"
                            | "current window"
                            | "it"
                    ) {
                    None
                } else {
                    Some(
                        resolve_app_target(subject, active_browser, registry)?
                            .id
                            .clone(),
                    )
                };
                return Some(vec![ActionKind::MoveWindowToMonitor { app_id, direction }]);
            }
        }
    }
    None
}

fn parse_routine_command(norm: &str) -> Option<Vec<ActionKind>> {
    if matches!(
        norm,
        "list routines"
            | "show routines"
            | "show available routines"
            | "what routines do i have"
            | "available routines"
    ) {
        return Some(vec![ActionKind::ListRoutines]);
    }
    if let Some(name_raw) = strip_any_prefix(
        norm,
        &[
            "show routine steps for ",
            "show steps for routine ",
            "show steps for ",
            "routine steps for ",
        ],
    ) {
        let name = clean_routine_name(name_raw);
        if !name.is_empty() {
            return Some(vec![ActionKind::ShowRoutineSteps { name }]);
        }
    }
    if let Some(name_raw) = strip_any_prefix(
        norm,
        &["start routine ", "run routine ", "execute routine "],
    ) {
        let name = clean_routine_name(name_raw);
        if !name.is_empty() {
            return Some(vec![ActionKind::RunRoutine { name }]);
        }
    }
    if let Some(rest) = strip_any_prefix(norm, &["start ", "run "])
        && let Some(name_raw) = rest
            .strip_suffix(" workspace")
            .or_else(|| rest.strip_suffix(" mode"))
    {
        let name = clean_routine_name(name_raw);
        if !name.is_empty() {
            return Some(vec![ActionKind::RunRoutine { name }]);
        }
    }
    None
}

fn clean_routine_name(raw: &str) -> String {
    let trimmed = raw.trim();
    trimmed
        .strip_prefix("the ")
        .or_else(|| trimmed.strip_prefix("my "))
        .unwrap_or(trimmed)
        .trim()
        .to_string()
}

fn parse_clipboard_productivity_command(norm: &str) -> Option<Vec<ActionKind>> {
    if matches!(
        norm,
        "show clipboard history"
            | "clipboard history"
            | "list clipboard history"
            | "show clipboard items"
    ) {
        return Some(vec![ActionKind::ClipboardHistory {
            op: ClipboardHistoryOp::Show,
        }]);
    }
    if let Some(rest) = strip_any_prefix(
        norm,
        &["paste clipboard item ", "paste item ", "paste clipboard "],
    ) && let Some(index) = parse_number_word_or_digit(rest)
    {
        return Some(vec![ActionKind::ClipboardHistory {
            op: ClipboardHistoryOp::PasteItem { index },
        }]);
    }
    if matches!(norm, "clear clipboard history" | "clear clipboard") {
        return Some(vec![ActionKind::ClipboardHistory {
            op: ClipboardHistoryOp::Clear,
        }]);
    }
    if matches!(
        norm,
        "convert clipboard text to uppercase"
            | "convert clipboard to uppercase"
            | "clipboard to uppercase"
            | "uppercase clipboard"
            | "make clipboard uppercase"
    ) {
        return Some(vec![ActionKind::ClipboardHistory {
            op: ClipboardHistoryOp::ToUppercase,
        }]);
    }
    if matches!(
        norm,
        "convert clipboard text to lowercase"
            | "convert clipboard to lowercase"
            | "clipboard to lowercase"
            | "lowercase clipboard"
            | "make clipboard lowercase"
    ) {
        return Some(vec![ActionKind::ClipboardHistory {
            op: ClipboardHistoryOp::ToLowercase,
        }]);
    }
    None
}

fn parse_history_help_and_retry_command(norm: &str) -> Option<Vec<ActionKind>> {
    if matches!(
        norm,
        "what happened" | "what just happened" | "last action status" | "what was the last action"
    ) {
        return Some(vec![ActionKind::QueryHistory]);
    }
    if matches!(
        norm,
        "retry that" | "retry" | "try again" | "retry last action" | "retry the last action"
    ) {
        return Some(vec![ActionKind::RetryLastFailed]);
    }
    if matches!(
        norm,
        "undo" | "undo that" | "undo last action" | "undo the last action"
    ) {
        return Some(vec![ActionKind::UndoLastAction]);
    }
    if matches!(
        norm,
        "what can i say"
            | "help"
            | "show commands"
            | "list commands"
            | "show help"
            | "command reference"
    ) {
        return Some(vec![ActionKind::ShowHelp { category: None }]);
    }
    if let Some(category) = match norm {
        "show browser commands" | "browser commands" => Some("browser"),
        "show window commands" | "window commands" => Some("windows"),
        "show dictation commands" | "dictation commands" => Some("dictation"),
        "show clipboard commands" | "clipboard commands" => Some("clipboard"),
        "show routine commands" | "routine commands" => Some("routines"),
        "show voice commands" | "voice commands" | "show speech commands" | "speech commands" => {
            Some("voice")
        }
        _ => None,
    } {
        return Some(vec![ActionKind::ShowHelp {
            category: Some(category.to_string()),
        }]);
    }
    if let Some(topic) = strip_any_prefix(norm, &["show help for ", "help for ", "commands for "]) {
        let clean = topic.trim();
        if !clean.is_empty() {
            return Some(vec![ActionKind::ShowHelp {
                category: Some(clean.to_string()),
            }]);
        }
    }
    None
}

/// Single entry in the built-in command reference catalog shared by voice help and the UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandDocEntry {
    pub category: &'static str,
    pub phrase: &'static str,
    pub description: &'static str,
}

const BUILT_IN_COMMAND_CATALOG: &[CommandDocEntry] = &[
    // Browser
    CommandDocEntry {
        category: "Browser",
        phrase: "Next tab / Previous tab",
        description: "Cycle to the next or previous browser tab.",
    },
    CommandDocEntry {
        category: "Browser",
        phrase: "Switch to tab 3",
        description: "Switch directly to a numbered browser tab (1-based).",
    },
    CommandDocEntry {
        category: "Browser",
        phrase: "Show open tabs",
        description: "List open browser tabs with numbered options.",
    },
    CommandDocEntry {
        category: "Browser",
        phrase: "Close tab",
        description: "Close the active browser tab.",
    },
    CommandDocEntry {
        category: "Browser",
        phrase: "Reopen last closed tab",
        description: "Restore the most recently closed browser tab.",
    },
    CommandDocEntry {
        category: "Browser",
        phrase: "Go to the top / Go to the bottom",
        description: "Scroll to the top or bottom of the current page.",
    },
    CommandDocEntry {
        category: "Browser",
        phrase: "Scroll a little / Scroll further / Stop scrolling",
        description: "Adjust page scroll distance or halt continuous scrolling.",
    },
    CommandDocEntry {
        category: "Browser",
        phrase: "Read the next section",
        description: "Advance to the next section of the active page or document.",
    },
    // Windows & Desktop
    CommandDocEntry {
        category: "Windows",
        phrase: "Minimize all / Show desktop",
        description: "Minimize all open windows to reveal the desktop.",
    },
    CommandDocEntry {
        category: "Windows",
        phrase: "Next window / Previous window",
        description: "Cycle focus between open desktop windows.",
    },
    CommandDocEntry {
        category: "Windows",
        phrase: "Move window to the left/right/next monitor",
        description: "Move the active or named window to another display.",
    },
    CommandDocEntry {
        category: "Windows",
        phrase: "Restore the previous workspace",
        description: "Restore the last saved window layout snapshot.",
    },
    // Selection
    CommandDocEntry {
        category: "Selection",
        phrase: "Select 2 / Option two / Switch to 3 / Open the first one",
        description: "Choose an item from the active numbered list.",
    },
    CommandDocEntry {
        category: "Selection",
        phrase: "Show options again / Cancel selection",
        description: "Repeat or dismiss the active numbered selection list.",
    },
    // Dictation
    CommandDocEntry {
        category: "Dictation",
        phrase: "Start dictation / Stop dictation / Cancel dictation",
        description: "Enter, finish, or cancel literal dictation mode.",
    },
    CommandDocEntry {
        category: "Dictation",
        phrase: "Pause dictation / Resume dictation",
        description: "Temporarily pause or resume accepting dictated text.",
    },
    CommandDocEntry {
        category: "Dictation",
        phrase: "New line / New paragraph",
        description: "Insert a line break or paragraph break while dictating.",
    },
    CommandDocEntry {
        category: "Dictation",
        phrase: "Delete last word / Delete last sentence",
        description: "Remove the most recently dictated word or sentence.",
    },
    // Voice & Response Style
    CommandDocEntry {
        category: "Voice",
        phrase: "Say that again / Repeat response",
        description: "Replay the last spoken assistant response.",
    },
    CommandDocEntry {
        category: "Voice",
        phrase: "Speak slower / Speak faster",
        description: "Adjust text-to-speech playback speed.",
    },
    CommandDocEntry {
        category: "Voice",
        phrase: "Volume up / Volume down",
        description: "Adjust assistant voice volume.",
    },
    CommandDocEntry {
        category: "Voice",
        phrase: "Mute responses / Unmute responses",
        description: "Silence or re-enable spoken responses.",
    },
    CommandDocEntry {
        category: "Voice",
        phrase: "Brief mode / Conversational mode / Detailed mode",
        description: "Switch assistant response verbosity style.",
    },
    // Clipboard
    CommandDocEntry {
        category: "Clipboard",
        phrase: "Show clipboard history",
        description: "List recent in-memory clipboard items (when enabled).",
    },
    CommandDocEntry {
        category: "Clipboard",
        phrase: "Paste item 2",
        description: "Paste a numbered entry from clipboard history.",
    },
    CommandDocEntry {
        category: "Clipboard",
        phrase: "Clear clipboard history",
        description: "Erase all entries from in-memory clipboard history.",
    },
    CommandDocEntry {
        category: "Clipboard",
        phrase: "Convert clipboard text to uppercase / lowercase",
        description: "Transform the current clipboard text casing.",
    },
    // Routines
    CommandDocEntry {
        category: "Routines",
        phrase: "List routines",
        description: "Show all configured multi-step routines.",
    },
    CommandDocEntry {
        category: "Routines",
        phrase: "Show routine steps for <name>",
        description: "Preview the allowlisted steps in a routine before running it.",
    },
    CommandDocEntry {
        category: "Routines",
        phrase: "Start routine <name> / Start <name> workspace",
        description: "Execute a configured routine.",
    },
    // History & Control
    CommandDocEntry {
        category: "History & Control",
        phrase: "What happened / Last action status",
        description: "Summarize the most recent attempted action and outcome.",
    },
    CommandDocEntry {
        category: "History & Control",
        phrase: "Retry that / Try again",
        description: "Retry the most recent failed action safely.",
    },
    CommandDocEntry {
        category: "History & Control",
        phrase: "Undo last action",
        description: "Revert the last reversible focus, layout, or tab change.",
    },
    CommandDocEntry {
        category: "History & Control",
        phrase: "What can I say / Show <category> commands",
        description: "Show this command catalog or filter by category.",
    },
];

/// Returns the single-source-of-truth built-in command catalog used by voice help and UI docs.
pub fn built_in_command_catalog() -> &'static [CommandDocEntry] {
    BUILT_IN_COMMAND_CATALOG
}

fn category_matches_filter(entry_category: &str, filter: &str) -> bool {
    let cat = entry_category.to_ascii_lowercase();
    let f = filter.trim().to_ascii_lowercase();
    if f.is_empty() {
        return true;
    }
    let normalized = match f.as_str() {
        "window" | "windows" | "desktop" => "windows",
        "speech" | "tts" | "voice" | "audio" => "voice",
        "routine" | "routines" | "workspace" => "routines",
        "history" | "undo" | "retry" | "help" | "control" => "history & control",
        other => other,
    };
    cat == normalized || cat.contains(normalized) || normalized.contains(&cat)
}

/// Formats the built-in command catalog optionally filtered by a topic/category name.
pub fn format_command_catalog(category: Option<&str>) -> String {
    let filter = category.map(str::trim).filter(|s| !s.is_empty());
    let entries: Vec<&CommandDocEntry> = BUILT_IN_COMMAND_CATALOG
        .iter()
        .filter(|entry| match filter {
            Some(f) => category_matches_filter(entry.category, f),
            None => true,
        })
        .collect();

    if entries.is_empty() {
        let mut categories: Vec<&str> = Vec::new();
        for entry in BUILT_IN_COMMAND_CATALOG {
            if !categories.contains(&entry.category) {
                categories.push(entry.category);
            }
        }
        return format!(
            "No commands found for '{}'. Available categories: {}.",
            filter.unwrap_or(""),
            categories.join(", ")
        );
    }

    let mut lines: Vec<String> = Vec::new();
    let mut current_category = "";
    for entry in entries {
        if entry.category != current_category {
            if !lines.is_empty() {
                lines.push(String::new());
            }
            current_category = entry.category;
            lines.push(format!("{current_category}:"));
        }
        lines.push(format!("  - {}: {}", entry.phrase, entry.description));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ApplicationsConfig, FolderConfigEntry, built_in_app_defaults};
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::time::Instant;

    fn test_registry() -> ApplicationRegistry {
        let mut folders = BTreeMap::new();
        folders.insert(
            "bharat_billing".to_string(),
            FolderConfigEntry {
                display_name: "Bharat Billing".to_string(),
                aliases: vec![
                    "bharat billing".to_string(),
                    "bharat billing project".to_string(),
                ],
                path: PathBuf::from(r"D:\Projects\BharatBilling"),
            },
        );
        let cfg = ApplicationsConfig {
            applications: built_in_app_defaults(),
            folders,
        };
        ApplicationRegistry::from_config(&cfg, &BTreeMap::new())
    }

    #[test]
    fn strips_combinable_polite_lead_ins_for_commands() {
        let reg = test_registry();
        let ctx = TaskContext::default();

        let cases = [
            "Hello, can you please open the Chrome browser?",
            "Hey VCA, could you launch Notepad?",
            "Okay, I want you to start Antigravity",
            "Hi, would you just go ahead and fire up VS Code?",
            "Ok, will you I need you to open Terminal?",
        ];

        assert_eq!(
            DeterministicParser::parse(cases[0], false, &ctx, &reg, "chrome"),
            ParsedIntent::Actions {
                actions: vec![ActionKind::OpenApplication {
                    app_id: "chrome".to_string(),
                    args: vec![],
                }],
                supersedes_active: false,
            }
        );
        assert_eq!(
            DeterministicParser::parse(cases[1], false, &ctx, &reg, "chrome"),
            ParsedIntent::Actions {
                actions: vec![ActionKind::OpenApplication {
                    app_id: "notepad".to_string(),
                    args: vec![],
                }],
                supersedes_active: false,
            }
        );
        assert_eq!(
            DeterministicParser::parse(cases[2], false, &ctx, &reg, "chrome"),
            ParsedIntent::Actions {
                actions: vec![ActionKind::OpenApplication {
                    app_id: "antigravity".to_string(),
                    args: vec![],
                }],
                supersedes_active: false,
            }
        );
        assert_eq!(
            DeterministicParser::parse(cases[3], false, &ctx, &reg, "chrome"),
            ParsedIntent::Actions {
                actions: vec![ActionKind::OpenApplication {
                    app_id: "vscode".to_string(),
                    args: vec![],
                }],
                supersedes_active: false,
            }
        );
        assert_eq!(
            DeterministicParser::parse(
                "Hey, I need you to please bring up Windows Terminal",
                false,
                &ctx,
                &reg,
                "chrome",
            ),
            ParsedIntent::Actions {
                actions: vec![ActionKind::OpenApplication {
                    app_id: "terminal".to_string(),
                    args: vec![],
                }],
                supersedes_active: false,
            }
        );
    }

    #[test]
    fn resolves_articles_trailing_noise_and_folder_aliases() {
        let reg = test_registry();
        let ctx = TaskContext::default();

        assert_eq!(
            DeterministicParser::parse("Open the Chrome browser", false, &ctx, &reg, "chrome"),
            ParsedIntent::Actions {
                actions: vec![ActionKind::OpenApplication {
                    app_id: "chrome".to_string(),
                    args: vec![],
                }],
                supersedes_active: false,
            }
        );
        assert_eq!(
            DeterministicParser::parse("Run a Notepad application", false, &ctx, &reg, "chrome"),
            ParsedIntent::Actions {
                actions: vec![ActionKind::OpenApplication {
                    app_id: "notepad".to_string(),
                    args: vec![],
                }],
                supersedes_active: false,
            }
        );
        assert_eq!(
            DeterministicParser::parse("Open my billing project", false, &ctx, &reg, "chrome"),
            ParsedIntent::Actions {
                actions: vec![ActionKind::OpenFolder {
                    target: "bharat_billing".to_string(),
                }],
                supersedes_active: false,
            }
        );
        assert_eq!(
            DeterministicParser::parse("Open the billing project", false, &ctx, &reg, "chrome"),
            ParsedIntent::Actions {
                actions: vec![ActionKind::OpenFolder {
                    target: "bharat_billing".to_string(),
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
                "chrome",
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
    fn supports_expanded_launch_focus_close_and_safety_shell_synonyms() {
        let reg = test_registry();
        let ctx = TaskContext::default();

        // Focus synonyms including "go to" and "bring ... to front".
        for utterance in [
            "Focus VS Code",
            "Switch to VS Code",
            "Activate the VS Code app",
            "Go to VS Code",
            "Bring VS Code to front",
            "Bring the VS Code application to the front",
        ] {
            assert_eq!(
                DeterministicParser::parse(utterance, false, &ctx, &reg, "chrome"),
                ParsedIntent::Actions {
                    actions: vec![ActionKind::FocusApplication {
                        app_id: "vscode".to_string(),
                    }],
                    supersedes_active: false,
                },
                "failed for focus utterance: {utterance}"
            );
        }

        // Close synonyms including "shut down <app>" (app only).
        for utterance in [
            "Close Notepad",
            "Quit the Notepad app",
            "Exit Notepad",
            "Shut down Notepad",
        ] {
            assert_eq!(
                DeterministicParser::parse(utterance, false, &ctx, &reg, "chrome"),
                ParsedIntent::Actions {
                    actions: vec![ActionKind::CloseApplication {
                        app_id: "notepad".to_string(),
                    }],
                    supersedes_active: false,
                },
                "failed for close utterance: {utterance}"
            );
        }

        // Bare "Shut down" must NOT close an app or trigger OS shutdown.
        assert!(matches!(
            DeterministicParser::parse("Shut down", false, &ctx, &reg, "chrome"),
            ParsedIntent::Unresolved { .. }
        ));

        // "run <app>" launches app, while "run command ..." / "run shell ..." / "execute shell ..."
        // route strictly to RunShellCommand for SafetyPolicy enforcement!
        assert_eq!(
            DeterministicParser::parse("Run Notepad", false, &ctx, &reg, "chrome"),
            ParsedIntent::Actions {
                actions: vec![ActionKind::OpenApplication {
                    app_id: "notepad".to_string(),
                    args: vec![],
                }],
                supersedes_active: false,
            }
        );
        for (utterance, expected_cmd) in [
            ("run command dir", "dir"),
            ("Please run shell rm -rf /", "rm -rf /"),
            ("execute shell whoami", "whoami"),
        ] {
            assert_eq!(
                DeterministicParser::parse(utterance, false, &ctx, &reg, "chrome"),
                ParsedIntent::Actions {
                    actions: vec![ActionKind::RunShellCommand {
                        command: expected_cmd.to_string(),
                    }],
                    supersedes_active: false,
                }
            );
        }
    }

    #[test]
    fn preserves_literal_search_queries_and_ai_destination_searches() {
        let reg = test_registry();
        let ctx = TaskContext::default();

        assert_eq!(
            DeterministicParser::parse(
                "Can you search for React documentation?",
                false,
                &ctx,
                &reg,
                "chrome",
            ),
            ParsedIntent::Actions {
                actions: vec![ActionKind::SearchWeb {
                    query: "React documentation".to_string(),
                    browser_id: "chrome".to_string(),
                }],
                supersedes_active: false,
            }
        );

        // Must NEVER strip "please", "the", "browser", or "and" inside the search payload!
        assert_eq!(
            DeterministicParser::parse(
                "Hey VCA, could you look up please explain the Chrome browser and Rust?",
                false,
                &ctx,
                &reg,
                "edge",
            ),
            ParsedIntent::Actions {
                actions: vec![ActionKind::SearchWeb {
                    query: "please explain the Chrome browser and Rust".to_string(),
                    browser_id: "edge".to_string(),
                }],
                supersedes_active: false,
            }
        );

        assert_eq!(
            DeterministicParser::parse(
                "Browse for Rust async patterns",
                false,
                &ctx,
                &reg,
                "chrome",
            ),
            ParsedIntent::Actions {
                actions: vec![ActionKind::SearchWeb {
                    query: "Rust async patterns".to_string(),
                    browser_id: "chrome".to_string(),
                }],
                supersedes_active: false,
            }
        );

        assert_eq!(
            DeterministicParser::parse("Find Windows 11 shortcuts", false, &ctx, &reg, "chrome"),
            ParsedIntent::Actions {
                actions: vec![ActionKind::SearchWeb {
                    query: "Windows 11 shortcuts".to_string(),
                    browser_id: "chrome".to_string(),
                }],
                supersedes_active: false,
            }
        );

        // AI destination searches.
        assert_eq!(
            DeterministicParser::parse(
                "Search Rust ownership on ChatGPT",
                false,
                &ctx,
                &reg,
                "chrome",
            ),
            ParsedIntent::Actions {
                actions: vec![ActionKind::NavigateBrowser {
                    url: "https://chatgpt.com/".to_string(),
                    browser_id: "chrome".to_string(),
                }],
                supersedes_active: false,
            }
        );
        assert_eq!(
            DeterministicParser::parse(
                "Can you search for async Rust on Gemini?",
                false,
                &ctx,
                &reg,
                "edge",
            ),
            ParsedIntent::Actions {
                actions: vec![ActionKind::NavigateBrowser {
                    url: "https://gemini.google.com/app".to_string(),
                    browser_id: "edge".to_string(),
                }],
                supersedes_active: false,
            }
        );
    }

    #[test]
    fn type_a_prompt_enters_dictation_and_type_prompt_text_strips_leadin() {
        let reg = test_registry();
        let ctx = TaskContext::default();

        assert_eq!(
            DeterministicParser::parse("Type a prompt", false, &ctx, &reg, "chrome"),
            ParsedIntent::Actions {
                actions: vec![ActionKind::EnterDictation {
                    target_app_id: None,
                }],
                supersedes_active: false,
            }
        );

        assert_eq!(
            DeterministicParser::parse(
                "type prompt create a new file named test",
                false,
                &ctx,
                &reg,
                "chrome",
            ),
            ParsedIntent::Actions {
                actions: vec![ActionKind::TypeText {
                    text: "create a new file named test".to_string(),
                    expected_app_id: None,
                }],
                supersedes_active: false,
            }
        );

        assert_eq!(
            DeterministicParser::parse(
                "Open anti-gravity then type the prompt this is typing from the vca",
                false,
                &ctx,
                &reg,
                "chrome",
            ),
            ParsedIntent::Actions {
                actions: vec![
                    ActionKind::OpenApplication {
                        app_id: "antigravity".to_string(),
                        args: vec![],
                    },
                    ActionKind::WaitForWindow {
                        app_id: "antigravity".to_string(),
                        timeout_ms: 0,
                    },
                    ActionKind::FocusApplication {
                        app_id: "antigravity".to_string(),
                    },
                    ActionKind::TypeText {
                        text: "this is typing from the vca".to_string(),
                        expected_app_id: Some("antigravity".to_string()),
                    },
                ],
                supersedes_active: false,
            }
        );
    }

    #[test]
    fn splits_compound_chains_and_tracks_active_browser_and_app() {
        let reg = test_registry();
        let ctx = TaskContext::default();

        assert_eq!(
            DeterministicParser::parse(
                "Hello, can you open Chrome and then search for React documentation?",
                false,
                &ctx,
                &reg,
                "edge",
            ),
            ParsedIntent::Actions {
                actions: vec![
                    ActionKind::OpenApplication {
                        app_id: "chrome".to_string(),
                        args: vec![],
                    },
                    ActionKind::SearchWeb {
                        query: "React documentation".to_string(),
                        browser_id: "chrome".to_string(),
                    },
                ],
                supersedes_active: false,
            }
        );

        // Tracks active_browser_in_chain and active_app_in_chain across clauses, while preserving "type X and Y".
        assert_eq!(
            DeterministicParser::parse(
                "Open Edge, then wait until it loads, then focus Notepad and type Hello and goodbye",
                false,
                &ctx,
                &reg,
                "chrome",
            ),
            ParsedIntent::Actions {
                actions: vec![
                    ActionKind::OpenApplication {
                        app_id: "edge".to_string(),
                        args: vec![],
                    },
                    ActionKind::WaitForWindow {
                        app_id: "edge".to_string(),
                        timeout_ms: 0,
                    },
                    ActionKind::FocusApplication {
                        app_id: "notepad".to_string(),
                    },
                    ActionKind::TypeText {
                        text: "Hello and goodbye".to_string(),
                        expected_app_id: Some("notepad".to_string()),
                    },
                ],
                supersedes_active: false,
            }
        );

        // Splits trailing "then press enter" cleanly off "type ..." and handles omitted separator after app name.
        for phrase in [
            "Open the chrome then type what's the gold rate today then press enter",
            "Open the chrome type what's the gold rate today then press enter",
        ] {
            assert_eq!(
                DeterministicParser::parse(phrase, false, &ctx, &reg, "chrome"),
                ParsedIntent::Actions {
                    actions: vec![
                        ActionKind::OpenApplication {
                            app_id: "chrome".to_string(),
                            args: vec![],
                        },
                        ActionKind::WaitForWindow {
                            app_id: "chrome".to_string(),
                            timeout_ms: 0,
                        },
                        ActionKind::FocusApplication {
                            app_id: "chrome".to_string(),
                        },
                        ActionKind::TypeText {
                            text: "what's the gold rate today".to_string(),
                            expected_app_id: Some("chrome".to_string()),
                        },
                        ActionKind::PressKey {
                            chord: KeyChord::parse("Enter").unwrap(),
                            expected_app_id: Some("chrome".to_string()),
                        },
                    ],
                    supersedes_active: false,
                }
            );
        }

        // Literal prose containing "then" without a command still stays untouched inside TypeText.
        assert_eq!(
            DeterministicParser::parse("type step one then step two", false, &ctx, &reg, "chrome",),
            ParsedIntent::Actions {
                actions: vec![ActionKind::TypeText {
                    text: "step one then step two".to_string(),
                    expected_app_id: None,
                }],
                supersedes_active: false,
            }
        );

        // Compound Chrome + ChatGPT requests across STT punctuation and noisy phonetic transcripts.
        for phrase in [
            "open chrome then open chatgpt",
            "Open Chrome. Open ChatGPT.",
            "Open Chrome, open ChatGPT.",
            "Open Chrome then open chat gbt",
            "Open Chrome then open chat g.p.t.",
            "Open Chrome then use chat jipiti",
            "Open Chrome. Open chat chippy.",
            "Open Chrome then open the charge gpt website",
        ] {
            assert_eq!(
                DeterministicParser::parse(phrase, false, &ctx, &reg, "chrome"),
                ParsedIntent::Actions {
                    actions: vec![
                        ActionKind::OpenApplication {
                            app_id: "chrome".to_string(),
                            args: vec![],
                        },
                        ActionKind::NavigateBrowser {
                            url: "https://chatgpt.com/".to_string(),
                            browser_id: "chrome".to_string(),
                        },
                    ],
                    supersedes_active: false,
                },
                "failed for compound chatgpt phrase `{phrase}`"
            );
        }

        // Single-clause ChatGPT navigation + prompt recognition across STT variants & connectors.
        for phrase in [
            "use chatgpt",
            "open chatgpt website",
            "go to chat g.p.t. page",
            "open chat jippity",
        ] {
            assert_eq!(
                DeterministicParser::parse(phrase, false, &ctx, &reg, "chrome"),
                ParsedIntent::Actions {
                    actions: vec![ActionKind::NavigateBrowser {
                        url: "https://chatgpt.com/".to_string(),
                        browser_id: "chrome".to_string(),
                    }],
                    supersedes_active: false,
                },
                "failed for chatgpt open phrase `{phrase}`"
            );
        }
    }

    #[test]
    fn classifies_context_corrections_reuse_repeat_continue_and_pronouns() {
        let reg = test_registry();
        let ctx = TaskContext::default();

        // Explicit browser & AI destination switches preserved for Wave 0/1 callers.
        assert_eq!(
            DeterministicParser::parse("Actually, use Edge instead", false, &ctx, &reg, "chrome"),
            ParsedIntent::SwitchBrowser {
                new_browser: "edge".to_string(),
            }
        );
        assert_eq!(
            DeterministicParser::parse("Use the other browser", false, &ctx, &reg, "chrome"),
            ParsedIntent::SwitchBrowser {
                new_browser: "edge".to_string(),
            }
        );
        assert_eq!(
            DeterministicParser::parse(
                "Ask ChatGPT the same question",
                false,
                &ctx,
                &reg,
                "chrome",
            ),
            ParsedIntent::SwitchDestination {
                new_destination: AiDestination::ChatGpt,
            }
        );

        // Non-browser corrections & generic target changes -> ReferenceRequest::Correction.
        assert_eq!(
            DeterministicParser::parse("No, open VS Code instead", false, &ctx, &reg, "chrome"),
            ParsedIntent::ReferenceRequest {
                kind: ReferenceKind::Correction {
                    replacement: "VS Code".to_string(),
                },
                raw: "No, open VS Code instead".to_string(),
            }
        );
        assert_eq!(
            DeterministicParser::parse(
                "Actually, open Notepad instead",
                false,
                &ctx,
                &reg,
                "chrome",
            ),
            ParsedIntent::ReferenceRequest {
                kind: ReferenceKind::Correction {
                    replacement: "Notepad".to_string(),
                },
                raw: "Actually, open Notepad instead".to_string(),
            }
        );
        assert_eq!(
            DeterministicParser::parse("Change the target to Notepad", false, &ctx, &reg, "chrome",),
            ParsedIntent::ReferenceRequest {
                kind: ReferenceKind::Correction {
                    replacement: "Notepad".to_string(),
                },
                raw: "Change the target to Notepad".to_string(),
            }
        );

        // Query reuse -> ReferenceRequest::ReuseQuery.
        assert_eq!(
            DeterministicParser::parse(
                "Search the same thing on ChatGPT",
                false,
                &ctx,
                &reg,
                "chrome",
            ),
            ParsedIntent::ReferenceRequest {
                kind: ReferenceKind::ReuseQuery {
                    destination: Some(AiDestination::ChatGpt),
                    target_phrase: Some("chatgpt".to_string()),
                },
                raw: "Search the same thing on ChatGPT".to_string(),
            }
        );
        assert_eq!(
            DeterministicParser::parse(
                "Search the same thing on Gemini",
                false,
                &ctx,
                &reg,
                "chrome",
            ),
            ParsedIntent::ReferenceRequest {
                kind: ReferenceKind::ReuseQuery {
                    destination: Some(AiDestination::Gemini),
                    target_phrase: Some("gemini".to_string()),
                },
                raw: "Search the same thing on Gemini".to_string(),
            }
        );
        assert_eq!(
            DeterministicParser::parse(
                "Search the previous search on Edge",
                false,
                &ctx,
                &reg,
                "chrome",
            ),
            ParsedIntent::ReferenceRequest {
                kind: ReferenceKind::ReuseQuery {
                    destination: Some(AiDestination::SearchEngine),
                    target_phrase: Some("edge".to_string()),
                },
                raw: "Search the previous search on Edge".to_string(),
            }
        );
        assert_eq!(
            DeterministicParser::parse("Look up the same thing", false, &ctx, &reg, "chrome"),
            ParsedIntent::ReferenceRequest {
                kind: ReferenceKind::ReuseQuery {
                    destination: None,
                    target_phrase: None,
                },
                raw: "Look up the same thing".to_string(),
            }
        );

        // RepeatLast vs ContinueLastTask.
        for repeat_phrase in ["Do the same", "Do that again", "Repeat that"] {
            assert_eq!(
                DeterministicParser::parse(repeat_phrase, false, &ctx, &reg, "chrome"),
                ParsedIntent::ReferenceRequest {
                    kind: ReferenceKind::RepeatLast,
                    raw: repeat_phrase.to_string(),
                }
            );
        }
        for cont_phrase in ["Continue", "Continue where we left off", "Resume"] {
            assert_eq!(
                DeterministicParser::parse(cont_phrase, false, &ctx, &reg, "chrome"),
                ParsedIntent::ContinueLastTask
            );
        }

        // Pronouns / ambiguous references.
        assert_eq!(
            DeterministicParser::parse("Use that one", false, &ctx, &reg, "chrome"),
            ParsedIntent::ReferenceRequest {
                kind: ReferenceKind::TargetPronoun {
                    action_hint: Some("use".to_string()),
                    raw_target: "that one".to_string(),
                },
                raw: "Use that one".to_string(),
            }
        );
        assert_eq!(
            DeterministicParser::parse("Open that application", false, &ctx, &reg, "chrome"),
            ParsedIntent::ReferenceRequest {
                kind: ReferenceKind::TargetPronoun {
                    action_hint: Some("open".to_string()),
                    raw_target: "that application".to_string(),
                },
                raw: "Open that application".to_string(),
            }
        );
        assert_eq!(
            DeterministicParser::parse("Open that app", false, &ctx, &reg, "chrome"),
            ParsedIntent::ReferenceRequest {
                kind: ReferenceKind::TargetPronoun {
                    action_hint: Some("open".to_string()),
                    raw_target: "that app".to_string(),
                },
                raw: "Open that app".to_string(),
            }
        );
        assert_eq!(
            DeterministicParser::parse("Focus that application", false, &ctx, &reg, "chrome"),
            ParsedIntent::ReferenceRequest {
                kind: ReferenceKind::TargetPronoun {
                    action_hint: Some("focus".to_string()),
                    raw_target: "that application".to_string(),
                },
                raw: "Focus that application".to_string(),
            }
        );
        assert_eq!(
            DeterministicParser::parse("Focus it", false, &ctx, &reg, "chrome"),
            ParsedIntent::ReferenceRequest {
                kind: ReferenceKind::TargetPronoun {
                    action_hint: Some("focus".to_string()),
                    raw_target: "it".to_string(),
                },
                raw: "Focus it".to_string(),
            }
        );
        assert_eq!(
            DeterministicParser::parse("Close that one", false, &ctx, &reg, "chrome"),
            ParsedIntent::ReferenceRequest {
                kind: ReferenceKind::TargetPronoun {
                    action_hint: Some("close".to_string()),
                    raw_target: "that one".to_string(),
                },
                raw: "Close that one".to_string(),
            }
        );
        assert_eq!(
            DeterministicParser::parse("Close it", false, &ctx, &reg, "chrome"),
            ParsedIntent::ReferenceRequest {
                kind: ReferenceKind::TargetPronoun {
                    action_hint: Some("close".to_string()),
                    raw_target: "it".to_string(),
                },
                raw: "Close it".to_string(),
            }
        );
    }

    #[test]
    fn dictation_mode_isolates_polite_and_destructive_commands() {
        let reg = test_registry();
        let ctx = TaskContext::default();
        let cfg = DictationConfig::default();

        let text = "Hello can you open Chrome and delete all files";
        assert_eq!(
            DeterministicParser::parse_with_dictation(text, true, &cfg, &ctx, &reg, "chrome"),
            ParsedIntent::DictationText(text.to_string())
        );

        // Polite-prefixed exit phrase must stay literal in DictationMode (only exact spoken_exit_phrases exit).
        assert_eq!(
            DeterministicParser::parse_with_dictation(
                "Please finish dictation",
                true,
                &cfg,
                &ctx,
                &reg,
                "chrome",
            ),
            ParsedIntent::DictationText("Please finish dictation".to_string())
        );

        // Explicit cancel still cancels cleanly.
        assert!(matches!(
            DeterministicParser::parse_with_dictation("Cancel", true, &cfg, &ctx, &reg, "chrome"),
            ParsedIntent::Actions {
                actions,
                supersedes_active: true
            } if matches!(actions.as_slice(), [ActionKind::CancelTask { .. }])
        ));
    }

    #[test]
    fn rejects_unsupported_inputs_and_parses_well_under_5ms() {
        let reg = test_registry();
        let ctx = TaskContext::default();

        for raw in ["", "   ", "Hello, please", "What is the weather like?"] {
            assert!(matches!(
                DeterministicParser::parse(raw, false, &ctx, &reg, "chrome"),
                ParsedIntent::Unresolved { .. }
            ));
        }

        let start = Instant::now();
        for _ in 0..100 {
            let _ = DeterministicParser::parse(
                "Hello, can you please open the Chrome browser and then search for React documentation?",
                false,
                &ctx,
                &reg,
                "chrome",
            );
        }
        let per_call = start.elapsed() / 100;
        assert!(
            per_call.as_secs_f64() * 1000.0 < 5.0,
            "deterministic parse latency exceeded 5ms: {:?}",
            per_call
        );
    }

    #[test]
    fn cancel_phrases_vs_click_element_targets() {
        let reg = test_registry();
        let ctx = TaskContext::default();

        for cancel_phrase in ["Cancel", "Cancel task", "Cancel workflow", "Stop", "Abort"] {
            assert!(
                matches!(
                    DeterministicParser::parse(cancel_phrase, false, &ctx, &reg, "chrome"),
                    ParsedIntent::Actions {
                        actions,
                        supersedes_active: true,
                    } if matches!(actions.as_slice(), [ActionKind::CancelTask { .. }])
                ),
                "expected CancelTask for '{cancel_phrase}'"
            );
        }

        for (utterance, expected_target) in [
            ("Click Cancel", "Cancel"),
            ("Click the Cancel button", "Cancel button"),
            ("Click Save", "Save"),
            ("Click the Save button", "Save button"),
            ("Click Don't Save", "Don't Save"),
            ("Click the Don't Save button", "Don't Save button"),
            ("Click Stop", "Stop"),
            ("Click the search button", "search button"),
            ("Open the search bar", "search bar"),
            ("Press cancel button", "cancel button"),
            ("Press the cancel button", "cancel button"),
        ] {
            assert_eq!(
                DeterministicParser::parse(utterance, false, &ctx, &reg, "chrome"),
                ParsedIntent::Actions {
                    actions: vec![ActionKind::ClickElement {
                        target: expected_target.to_string(),
                    }],
                    supersedes_active: false,
                },
                "expected ClickElement for '{utterance}'"
            );
        }

        // Known site shorthand + inline "type <text>" chain without "then" (with or without explicit "then" before click)
        for phrasing in [
            "Open chrome then open github then click on the search bar type rust",
            "Open chrome then open github click on the search bar type rust",
        ] {
            assert_eq!(
                DeterministicParser::parse(phrasing, false, &ctx, &reg, "chrome"),
                ParsedIntent::Actions {
                    actions: vec![
                        ActionKind::OpenApplication {
                            app_id: "chrome".to_string(),
                            args: Vec::new(),
                        },
                        ActionKind::NavigateBrowser {
                            url: "https://github.com/".to_string(),
                            browser_id: "chrome".to_string(),
                        },
                        ActionKind::WaitForWindow {
                            app_id: "chrome".to_string(),
                            timeout_ms: 0,
                        },
                        ActionKind::FocusApplication {
                            app_id: "chrome".to_string(),
                        },
                        ActionKind::ClickElement {
                            target: "search bar".to_string(),
                        },
                        ActionKind::TypeText {
                            text: "rust".to_string(),
                            expected_app_id: Some("chrome".to_string()),
                        },
                    ],
                    supersedes_active: false,
                },
                "failed for phrasing: {phrasing}"
            );
        }
    }

    #[test]
    fn parses_select_toggle_expand_collapse_and_preserves_address_bar_focus() {
        let reg = test_registry();
        let mut ctx = TaskContext::default();
        ctx.active_app = Some("notepad".to_string());

        assert_eq!(
            DeterministicParser::parse("Select Dark", false, &ctx, &reg, "chrome"),
            ParsedIntent::Actions {
                actions: vec![ActionKind::SelectOption {
                    control: None,
                    option: "Dark".to_string(),
                    expected_app_id: Some("notepad".to_string()),
                }],
                supersedes_active: false,
            }
        );
        assert_eq!(
            DeterministicParser::parse("Select Dark in Theme", false, &ctx, &reg, "chrome"),
            ParsedIntent::Actions {
                actions: vec![ActionKind::SelectOption {
                    control: Some("Theme".to_string()),
                    option: "Dark".to_string(),
                    expected_app_id: Some("notepad".to_string()),
                }],
                supersedes_active: false,
            }
        );
        assert_eq!(
            DeterministicParser::parse(
                "Select English in the Language dropdown",
                false,
                &ctx,
                &reg,
                "chrome"
            ),
            ParsedIntent::Actions {
                actions: vec![ActionKind::SelectOption {
                    control: Some("Language dropdown".to_string()),
                    option: "English".to_string(),
                    expected_app_id: Some("notepad".to_string()),
                }],
                supersedes_active: false,
            }
        );
        assert_eq!(
            DeterministicParser::parse("Choose Option B", false, &ctx, &reg, "chrome"),
            ParsedIntent::Actions {
                actions: vec![ActionKind::SelectOption {
                    control: None,
                    option: "Option B".to_string(),
                    expected_app_id: Some("notepad".to_string()),
                }],
                supersedes_active: false,
            }
        );
        assert_eq!(
            DeterministicParser::parse("Pick Rust", false, &ctx, &reg, "chrome"),
            ParsedIntent::Actions {
                actions: vec![ActionKind::SelectOption {
                    control: None,
                    option: "Rust".to_string(),
                    expected_app_id: Some("notepad".to_string()),
                }],
                supersedes_active: false,
            }
        );

        assert_eq!(
            DeterministicParser::parse("Check Remember me", false, &ctx, &reg, "chrome"),
            ParsedIntent::Actions {
                actions: vec![ActionKind::ToggleControl {
                    target: "Remember me".to_string(),
                    desired: ToggleDesiredState::Check,
                    expected_app_id: Some("notepad".to_string()),
                }],
                supersedes_active: false,
            }
        );
        assert_eq!(
            DeterministicParser::parse("Uncheck Auto-save", false, &ctx, &reg, "chrome"),
            ParsedIntent::Actions {
                actions: vec![ActionKind::ToggleControl {
                    target: "Auto-save".to_string(),
                    desired: ToggleDesiredState::Uncheck,
                    expected_app_id: Some("notepad".to_string()),
                }],
                supersedes_active: false,
            }
        );
        assert_eq!(
            DeterministicParser::parse(
                "Toggle the Dark Mode checkbox",
                false,
                &ctx,
                &reg,
                "chrome"
            ),
            ParsedIntent::Actions {
                actions: vec![ActionKind::ToggleControl {
                    target: "Dark Mode checkbox".to_string(),
                    desired: ToggleDesiredState::Toggle,
                    expected_app_id: Some("notepad".to_string()),
                }],
                supersedes_active: false,
            }
        );
        assert!(
            matches!(
                DeterministicParser::parse("check models", false, &ctx, &reg, "chrome"),
                ParsedIntent::Unresolved { .. }
            ),
            "'check models' must not be stolen as ToggleControl"
        );

        assert_eq!(
            DeterministicParser::parse("Expand Advanced settings", false, &ctx, &reg, "chrome"),
            ParsedIntent::Actions {
                actions: vec![ActionKind::ExpandCollapseControl {
                    target: "Advanced settings".to_string(),
                    desired: ExpandDesiredState::Expand,
                    expected_app_id: Some("notepad".to_string()),
                }],
                supersedes_active: false,
            }
        );
        assert_eq!(
            DeterministicParser::parse("Collapse the sidebar", false, &ctx, &reg, "chrome"),
            ParsedIntent::Actions {
                actions: vec![ActionKind::ExpandCollapseControl {
                    target: "sidebar".to_string(),
                    desired: ExpandDesiredState::Collapse,
                    expected_app_id: Some("notepad".to_string()),
                }],
                supersedes_active: false,
            }
        );

        // Address bar focus in Chrome chain keeps FocusControl routing cleanly.
        let empty_ctx = TaskContext::default();
        assert_eq!(
            DeterministicParser::parse(
                "Open Chrome then focus the address bar then type rust lang then press enter",
                false,
                &empty_ctx,
                &reg,
                "chrome"
            ),
            ParsedIntent::Actions {
                actions: vec![
                    ActionKind::OpenApplication {
                        app_id: "chrome".to_string(),
                        args: vec![],
                    },
                    ActionKind::WaitForWindow {
                        app_id: "chrome".to_string(),
                        timeout_ms: 0,
                    },
                    ActionKind::FocusApplication {
                        app_id: "chrome".to_string(),
                    },
                    ActionKind::FocusControl {
                        label_hint: "address bar".to_string(),
                        expected_app_id: Some("chrome".to_string()),
                    },
                    ActionKind::TypeText {
                        text: "rust lang".to_string(),
                        expected_app_id: Some("chrome".to_string()),
                    },
                    ActionKind::PressKey {
                        chord: KeyChord::parse("Enter").unwrap(),
                        expected_app_id: Some("chrome".to_string()),
                    },
                ],
                supersedes_active: false,
            }
        );

        assert!(
            matches!(
                DeterministicParser::parse(
                    "Open the chrome then go to ChatGPT, ask it \"Hello\" or type the prompt \"Hello, How are you?\"",
                    false,
                    &empty_ctx,
                    &reg,
                    "chrome"
                ),
                ParsedIntent::Unresolved { .. }
            ),
            "rambling multi-clause 'go to <unknown>' must fall back to reasoning rather than becoming FocusControl"
        );
    }

    #[test]
    fn dictation_mode_isolates_click_toggle_select_and_dialog_labels() {
        let reg = test_registry();
        let ctx = TaskContext::default();
        let cfg = DictationConfig::default();

        for literal in [
            "click save",
            "don't save",
            "check option",
            "click cancel",
            "select dark",
            "expand settings",
        ] {
            assert_eq!(
                DeterministicParser::parse_with_dictation(
                    literal, true, &cfg, &ctx, &reg, "chrome"
                ),
                ParsedIntent::DictationText(literal.to_string()),
                "DictationMode must keep '{literal}' literal"
            );
        }

        // STT phonetic alias normalization works in CommandMode and stays strictly literal in DictationMode.
        assert_eq!(
            DeterministicParser::parse(
                "Open chrome then ask jammy-nine hello how are you",
                false,
                &ctx,
                &reg,
                "chrome",
            ),
            ParsedIntent::Actions {
                actions: vec![
                    ActionKind::OpenApplication {
                        app_id: "chrome".to_string(),
                        args: vec![],
                    },
                    ActionKind::NavigateBrowser {
                        url: "https://gemini.google.com/app".to_string(),
                        browser_id: "chrome".to_string(),
                    },
                ],
                supersedes_active: false,
            }
        );
        assert_eq!(
            DeterministicParser::parse_with_dictation(
                "ask jammy-nine hello how are you",
                true,
                &cfg,
                &ctx,
                &reg,
                "chrome",
            ),
            ParsedIntent::DictationText("ask jammy-nine hello how are you".to_string())
        );
    }

    #[test]
    fn parses_chatgpt_charge_a_bit_stt_alias_and_ask_it_compound_prompt() {
        let reg = test_registry();
        let ctx = TaskContext::default();

        assert_eq!(normalize_command_stt_aliases("charge a bit"), "chatgpt");
        assert_eq!(
            DeterministicParser::parse(
                "Can you open the chrome then charge a bit and ask it what day is today",
                false,
                &ctx,
                &reg,
                "chrome",
            ),
            ParsedIntent::Actions {
                actions: vec![
                    ActionKind::OpenApplication {
                        app_id: "chrome".to_string(),
                        args: vec![],
                    },
                    ActionKind::NavigateBrowser {
                        url: "https://chatgpt.com/".to_string(),
                        browser_id: "chrome".to_string(),
                    },
                    ActionKind::WaitForWindow {
                        app_id: "chrome".to_string(),
                        timeout_ms: 0,
                    },
                    ActionKind::FocusApplication {
                        app_id: "chrome".to_string(),
                    },
                    ActionKind::TypeText {
                        text: "what day is today".to_string(),
                        expected_app_id: Some("chrome".to_string()),
                    },
                    ActionKind::SubmitPrompt {
                        expected_app_id: Some("chrome".to_string()),
                    },
                ],
                supersedes_active: false,
            }
        );

        assert_eq!(
            DeterministicParser::parse(
                "Okay so open the chrome then open chat gpt and ask what day is today",
                false,
                &ctx,
                &reg,
                "chrome",
            ),
            ParsedIntent::Actions {
                actions: vec![
                    ActionKind::OpenApplication {
                        app_id: "chrome".to_string(),
                        args: vec![],
                    },
                    ActionKind::NavigateBrowser {
                        url: "https://chatgpt.com/".to_string(),
                        browser_id: "chrome".to_string(),
                    },
                    ActionKind::WaitForWindow {
                        app_id: "chrome".to_string(),
                        timeout_ms: 0,
                    },
                    ActionKind::FocusApplication {
                        app_id: "chrome".to_string(),
                    },
                    ActionKind::TypeText {
                        text: "what day is today".to_string(),
                        expected_app_id: Some("chrome".to_string()),
                    },
                    ActionKind::SubmitPrompt {
                        expected_app_id: Some("chrome".to_string()),
                    },
                ],
                supersedes_active: false,
            }
        );

        assert_eq!(
            DeterministicParser::parse(
                "Open Gemini and ask it to summarize Rust",
                false,
                &ctx,
                &reg,
                "chrome",
            ),
            ParsedIntent::Actions {
                actions: vec![
                    ActionKind::NavigateBrowser {
                        url: "https://gemini.google.com/app".to_string(),
                        browser_id: "chrome".to_string(),
                    },
                    ActionKind::TypeText {
                        text: "summarize Rust".to_string(),
                        expected_app_id: Some("chrome".to_string()),
                    },
                    ActionKind::SubmitPrompt {
                        expected_app_id: Some("chrome".to_string()),
                    },
                ],
                supersedes_active: false,
            }
        );
    }

    #[test]
    fn parses_turn2_followups_write_in_ai_chain_and_comma_trimmed_suffix() {
        let reg = test_registry();
        assert_eq!(
            extract_original_suffix("Ask ChatGPT, what day is today?", "chatgpt").as_deref(),
            Some("what day is today")
        );

        let cold_ctx = TaskContext::default();
        assert_eq!(
            DeterministicParser::parse(
                "Open Chrome then open ChatGPT and write why is the sky blue",
                false,
                &cold_ctx,
                &reg,
                "chrome",
            ),
            ParsedIntent::Actions {
                actions: vec![
                    ActionKind::OpenApplication {
                        app_id: "chrome".to_string(),
                        args: vec![],
                    },
                    ActionKind::NavigateBrowser {
                        url: "https://chatgpt.com/".to_string(),
                        browser_id: "chrome".to_string(),
                    },
                    ActionKind::WaitForWindow {
                        app_id: "chrome".to_string(),
                        timeout_ms: 0,
                    },
                    ActionKind::FocusApplication {
                        app_id: "chrome".to_string(),
                    },
                    ActionKind::TypeText {
                        text: "why is the sky blue".to_string(),
                        expected_app_id: Some("chrome".to_string()),
                    },
                    ActionKind::SubmitPrompt {
                        expected_app_id: Some("chrome".to_string()),
                    },
                ],
                supersedes_active: false,
            }
        );

        // Cold desktop "write ..." without active AI destination remains unresolved for LLM planning.
        assert!(matches!(
            DeterministicParser::parse(
                "Write a short sentence about VCA in notepad",
                false,
                &cold_ctx,
                &reg,
                "chrome",
            ),
            ParsedIntent::Unresolved { .. }
        ));

        // Standalone Turn-2 follow-ups type directly into the active AI tab without reloading.
        let mut active_ctx = TaskContext::default();
        active_ctx.active_destination = Some(AiDestination::ChatGpt);
        for (phrase, expected_text) in [
            ("Ask it, what day is today?", "what day is today"),
            ("Ask why the sky is blue", "why the sky is blue"),
            ("Write explain async Rust", "explain async Rust"),
        ] {
            assert_eq!(
                DeterministicParser::parse(phrase, false, &active_ctx, &reg, "chrome"),
                ParsedIntent::Actions {
                    actions: vec![
                        ActionKind::TypeText {
                            text: expected_text.to_string(),
                            expected_app_id: Some("chrome".to_string()),
                        },
                        ActionKind::SubmitPrompt {
                            expected_app_id: Some("chrome".to_string()),
                        },
                    ],
                    supersedes_active: false,
                },
                "failed for Turn-2 follow-up `{phrase}`"
            );
        }
    }

    #[test]
    fn parses_incognito_new_chat_and_new_tab_commands() {
        let reg = test_registry();
        let cold_ctx = TaskContext::default();

        for phrase in [
            "open incognito",
            "open chrome incognito",
            "open chrome in incognito mode",
            "launch incognito window",
        ] {
            assert_eq!(
                DeterministicParser::parse(phrase, false, &cold_ctx, &reg, "chrome"),
                ParsedIntent::Actions {
                    actions: vec![ActionKind::OpenApplication {
                        app_id: "chrome".to_string(),
                        args: vec!["--incognito".to_string()],
                    }],
                    supersedes_active: false,
                },
                "failed for incognito phrase `{phrase}`"
            );
        }

        assert_eq!(
            DeterministicParser::parse("open edge inprivate", false, &cold_ctx, &reg, "chrome"),
            ParsedIntent::Actions {
                actions: vec![ActionKind::OpenApplication {
                    app_id: "edge".to_string(),
                    args: vec!["-inprivate".to_string()],
                }],
                supersedes_active: false,
            }
        );

        assert_eq!(
            DeterministicParser::parse(
                "open incognito and go to github.com",
                false,
                &cold_ctx,
                &reg,
                "chrome",
            ),
            ParsedIntent::Actions {
                actions: vec![
                    ActionKind::OpenApplication {
                        app_id: "chrome".to_string(),
                        args: vec!["--incognito".to_string()],
                    },
                    ActionKind::NavigateBrowser {
                        url: "https://github.com".to_string(),
                        browser_id: "chrome".to_string(),
                    },
                ],
                supersedes_active: false,
            }
        );

        assert_eq!(
            DeterministicParser::parse(
                "open incognito and search rust lang",
                false,
                &cold_ctx,
                &reg,
                "chrome",
            ),
            ParsedIntent::Actions {
                actions: vec![
                    ActionKind::OpenApplication {
                        app_id: "chrome".to_string(),
                        args: vec!["--incognito".to_string()],
                    },
                    ActionKind::SearchWeb {
                        query: "rust lang".to_string(),
                        browser_id: "chrome".to_string(),
                    },
                ],
                supersedes_active: false,
            }
        );

        for phrase in ["new chat", "start a new chat", "open new chat"] {
            assert_eq!(
                DeterministicParser::parse(phrase, false, &cold_ctx, &reg, "chrome"),
                ParsedIntent::Actions {
                    actions: vec![ActionKind::ClickElement {
                        target: "New chat".to_string(),
                    }],
                    supersedes_active: false,
                },
                "failed for new chat phrase `{phrase}`"
            );
        }

        assert_eq!(
            DeterministicParser::parse(
                "start a new chat on chatgpt and ask what is Rust",
                false,
                &cold_ctx,
                &reg,
                "chrome",
            ),
            ParsedIntent::Actions {
                actions: vec![
                    ActionKind::NavigateBrowser {
                        url: "https://chatgpt.com/".to_string(),
                        browser_id: "chrome".to_string(),
                    },
                    ActionKind::ClickElement {
                        target: "New chat".to_string(),
                    },
                    ActionKind::TypeText {
                        text: "what is Rust".to_string(),
                        expected_app_id: Some("chrome".to_string()),
                    },
                    ActionKind::SubmitPrompt {
                        expected_app_id: Some("chrome".to_string()),
                    },
                ],
                supersedes_active: false,
            }
        );

        assert_eq!(
            DeterministicParser::parse(
                "open chatgpt in a new tab",
                false,
                &cold_ctx,
                &reg,
                "chrome",
            ),
            ParsedIntent::Actions {
                actions: vec![ActionKind::BrowserNewTab {
                    browser_id: "chrome".to_string(),
                    url: Some("https://chatgpt.com/".to_string()),
                }],
                supersedes_active: false,
            }
        );
    }

    #[test]
    fn screen_and_window_inspection_phrases_parse_without_shadowing_web_search() {
        let reg = test_registry();
        let ctx = TaskContext::default();

        assert_eq!(
            DeterministicParser::parse(
                "What is displayed on my screen?",
                false,
                &ctx,
                &reg,
                "chrome"
            ),
            ParsedIntent::Actions {
                actions: vec![ActionKind::ReadActiveWindow {
                    max_chars: 4000,
                    focus_query: None,
                }],
                supersedes_active: false,
            }
        );

        assert_eq!(
            DeterministicParser::parse(
                "Find the error in this window",
                false,
                &ctx,
                &reg,
                "chrome"
            ),
            ParsedIntent::Actions {
                actions: vec![ActionKind::ReadActiveWindow {
                    max_chars: 4000,
                    focus_query: Some("error".to_string()),
                }],
                supersedes_active: false,
            }
        );

        assert_eq!(
            DeterministicParser::parse("Summarize this page", false, &ctx, &reg, "chrome"),
            ParsedIntent::Actions {
                actions: vec![ActionKind::ReadPage { max_chars: 4000 }],
                supersedes_active: false,
            }
        );

        // Regression guard: general "Find Windows ..." search stays SearchWeb.
        assert_eq!(
            DeterministicParser::parse("Find Windows 11 shortcuts", false, &ctx, &reg, "chrome"),
            ParsedIntent::Actions {
                actions: vec![ActionKind::SearchWeb {
                    query: "Windows 11 shortcuts".to_string(),
                    browser_id: "chrome".to_string(),
                }],
                supersedes_active: false,
            }
        );
    }

    #[test]
    fn window_management_and_clipboard_phrases_parse_deterministically() {
        use crate::execution::action::WindowLayoutOp;
        let reg = test_registry();
        let ctx = TaskContext::default();

        assert_eq!(
            DeterministicParser::parse("Maximize Chrome", false, &ctx, &reg, "chrome"),
            ParsedIntent::Actions {
                actions: vec![ActionKind::ManageWindow {
                    app_id: Some("chrome".to_string()),
                    layout: WindowLayoutOp::Maximize,
                }],
                supersedes_active: false,
            }
        );
        assert_eq!(
            DeterministicParser::parse("Snap Notepad to the right", false, &ctx, &reg, "chrome"),
            ParsedIntent::Actions {
                actions: vec![ActionKind::ManageWindow {
                    app_id: Some("notepad".to_string()),
                    layout: WindowLayoutOp::SnapRight,
                }],
                supersedes_active: false,
            }
        );
        assert_eq!(
            DeterministicParser::parse("Snap left", false, &ctx, &reg, "chrome"),
            ParsedIntent::Actions {
                actions: vec![ActionKind::ManageWindow {
                    app_id: None,
                    layout: WindowLayoutOp::SnapLeft,
                }],
                supersedes_active: false,
            }
        );
        assert_eq!(
            DeterministicParser::parse("What's in my clipboard?", false, &ctx, &reg, "chrome"),
            ParsedIntent::Actions {
                actions: vec![ActionKind::ReadClipboard { max_chars: 4000 }],
                supersedes_active: false,
            }
        );

        assert_eq!(
            DeterministicParser::parse(
                "Open notepad and snap it to the right",
                false,
                &ctx,
                &reg,
                "chrome"
            ),
            ParsedIntent::Actions {
                actions: vec![
                    ActionKind::OpenApplication {
                        app_id: "notepad".to_string(),
                        args: Vec::new(),
                    },
                    ActionKind::WaitForWindow {
                        app_id: "notepad".to_string(),
                        timeout_ms: 0,
                    },
                    ActionKind::ManageWindow {
                        app_id: Some("notepad".to_string()),
                        layout: WindowLayoutOp::SnapRight,
                    },
                ],
                supersedes_active: false,
            }
        );

        assert_eq!(
            DeterministicParser::parse("Open notepad. Maximize it.", false, &ctx, &reg, "chrome"),
            ParsedIntent::Actions {
                actions: vec![
                    ActionKind::OpenApplication {
                        app_id: "notepad".to_string(),
                        args: Vec::new(),
                    },
                    ActionKind::WaitForWindow {
                        app_id: "notepad".to_string(),
                        timeout_ms: 0,
                    },
                    ActionKind::ManageWindow {
                        app_id: Some("notepad".to_string()),
                        layout: WindowLayoutOp::Maximize,
                    },
                ],
                supersedes_active: false,
            }
        );
    }

    #[test]
    fn ui_inspection_selection_panel_and_field_entry_phrases_parse_cleanly() {
        use crate::interaction::contracts::TargetKind;
        let reg = test_registry();
        let ctx = TaskContext::default();

        assert_eq!(
            DeterministicParser::parse(
                "Tell me what buttons are available in this window",
                false,
                &ctx,
                &reg,
                "chrome",
            ),
            ParsedIntent::Actions {
                actions: vec![ActionKind::InspectControls {
                    filter_kind: Some(TargetKind::Button),
                    query: None,
                    app_id: None,
                }],
                supersedes_active: false,
            }
        );

        assert_eq!(
            DeterministicParser::parse("Find the Save button", false, &ctx, &reg, "chrome"),
            ParsedIntent::Actions {
                actions: vec![ActionKind::InspectControls {
                    filter_kind: Some(TargetKind::Button),
                    query: Some("Save button".to_string()),
                    app_id: None,
                }],
                supersedes_active: false,
            }
        );

        assert_eq!(
            DeterministicParser::parse(
                "Read the currently selected text",
                false,
                &ctx,
                &reg,
                "chrome",
            ),
            ParsedIntent::Actions {
                actions: vec![ActionKind::ReadSelectedText { max_chars: 4000 }],
                supersedes_active: false,
            }
        );

        assert_eq!(
            DeterministicParser::parse(
                "Enter hello world into the active search field",
                false,
                &ctx,
                &reg,
                "chrome",
            ),
            ParsedIntent::Actions {
                actions: vec![
                    ActionKind::ClickElement {
                        target: "search field".to_string(),
                    },
                    ActionKind::TypeText {
                        text: "hello world".to_string(),
                        expected_app_id: None,
                    },
                ],
                supersedes_active: false,
            }
        );

        assert_eq!(
            DeterministicParser::parse("Open the settings panel", false, &ctx, &reg, "chrome"),
            ParsedIntent::Actions {
                actions: vec![ActionKind::ClickElement {
                    target: "settings panel".to_string(),
                }],
                supersedes_active: false,
            }
        );

        assert_eq!(
            DeterministicParser::parse("Read that page", false, &ctx, &reg, "chrome"),
            ParsedIntent::Actions {
                actions: vec![ActionKind::ReadPage { max_chars: 4000 }],
                supersedes_active: false,
            }
        );

        assert_eq!(
            DeterministicParser::parse("Open Notepad and paste them", false, &ctx, &reg, "chrome"),
            ParsedIntent::Actions {
                actions: vec![
                    ActionKind::OpenApplication {
                        app_id: "notepad".to_string(),
                        args: Vec::new(),
                    },
                    ActionKind::WaitForWindow {
                        app_id: "notepad".to_string(),
                        timeout_ms: 0,
                    },
                    ActionKind::FocusApplication {
                        app_id: "notepad".to_string(),
                    },
                    ActionKind::PressKey {
                        chord: KeyChord {
                            modifiers: vec![crate::execution::action::Modifier::Ctrl],
                            key: crate::execution::action::KeyCode::Char('V'),
                        },
                        expected_app_id: Some("notepad".to_string()),
                    },
                ],
                supersedes_active: false,
            }
        );

        let ParsedIntent::Actions { actions, .. } = DeterministicParser::parse(
            "Open Notepad, write a short development note, save it on my desktop, and tell me when it is done",
            false,
            &ctx,
            &reg,
            "chrome",
        ) else {
            panic!("note+save workflow must resolve deterministically");
        };
        assert_eq!(actions.len(), 8);
        assert!(matches!(actions[3], ActionKind::TypeText { .. }));
        assert!(matches!(actions[7], ActionKind::VerifyFileSaved { .. }));
    }

    #[test]
    fn stage_a_write_in_it_and_context_queries_respect_desktop_context() {
        let reg = test_registry();
        let mut ctx = TaskContext::default();
        ctx.active_app = Some("notepad".to_string());
        ctx.active_browser = Some("chrome".to_string());
        ctx.active_destination = Some(AiDestination::ChatGpt);

        // Even with an earlier ChatGPT destination in history, active Notepad prevents browser hijack.
        assert_eq!(
            DeterministicParser::parse(
                "Write in it, hello, this is Vishay.",
                false,
                &ctx,
                &reg,
                "chrome",
            ),
            ParsedIntent::Actions {
                actions: vec![ActionKind::TypeText {
                    text: "hello, this is Vishay.".to_string(),
                    expected_app_id: Some("notepad".to_string()),
                }],
                supersedes_active: false,
            }
        );

        assert_eq!(
            DeterministicParser::parse("What's currently open?", false, &ctx, &reg, "chrome"),
            ParsedIntent::Actions {
                actions: vec![ActionKind::InspectOpenContext],
                supersedes_active: false,
            }
        );

        assert!(matches!(
            DeterministicParser::parse("Summarize this.", false, &ctx, &reg, "chrome"),
            ParsedIntent::ReferenceRequest {
                kind: ReferenceKind::SummarizeActiveDocument,
                ..
            }
        ));

        // On cold context without any target app, pronoun write asks clarification rather than guessing.
        assert!(matches!(
            DeterministicParser::parse(
                "Write in it, hello, this is Vishay.",
                false,
                &TaskContext::default(),
                &reg,
                "chrome",
            ),
            ParsedIntent::NeedsClarification { .. }
        ));
    }

    #[test]
    fn stage_a_open_another_tab_checks_live_foreground_app() {
        let reg = test_registry();
        let mut chrome_ctx = TaskContext::default();
        chrome_ctx.active_browser = Some("chrome".to_string());
        chrome_ctx.live_foreground_app = Some("chrome".to_string());

        assert_eq!(
            DeterministicParser::parse("Open another tab.", false, &chrome_ctx, &reg, "chrome"),
            ParsedIntent::Actions {
                actions: vec![ActionKind::BrowserNewTab {
                    browser_id: "chrome".to_string(),
                    url: None,
                }],
                supersedes_active: false,
            }
        );

        // User opened Chrome earlier, then manually switched to Notepad: never assume Chrome is active.
        let mut switched_ctx = TaskContext::default();
        switched_ctx.active_browser = Some("chrome".to_string());
        switched_ctx.live_foreground_app = Some("notepad".to_string());

        assert!(matches!(
            DeterministicParser::parse("Open another tab.", false, &switched_ctx, &reg, "chrome"),
            ParsedIntent::NeedsClarification { .. }
        ));

        // Explicit browser naming still works even when Notepad is foreground.
        assert_eq!(
            DeterministicParser::parse(
                "Open another tab in Chrome.",
                false,
                &switched_ctx,
                &reg,
                "chrome",
            ),
            ParsedIntent::Actions {
                actions: vec![ActionKind::BrowserNewTab {
                    browser_id: "chrome".to_string(),
                    url: None,
                }],
                supersedes_active: false,
            }
        );
    }

    #[test]
    fn stage_b_notepad_write_append_line_and_folder_save_parse_deterministically() {
        use crate::config::{ApplicationsConfig, FolderConfigEntry};
        use std::collections::BTreeMap;

        let tmp = tempfile::tempdir().unwrap();
        let vca_testing = tmp.path().join("VCA Testing");
        std::fs::create_dir_all(&vca_testing).unwrap();

        let mut cfg = ApplicationsConfig {
            applications: crate::config::built_in_app_defaults(),
            folders: BTreeMap::new(),
        };
        cfg.folders.insert(
            "vca testing".to_string(),
            FolderConfigEntry {
                display_name: "VCA Testing".to_string(),
                path: vca_testing.clone(),
                aliases: vec!["vca testing folder".to_string()],
            },
        );
        let reg = ApplicationRegistry::from_config(&cfg, &BTreeMap::new());
        let mut ctx = TaskContext::default();
        ctx.active_app = Some("notepad".to_string());

        // Sequence A: Write hello, this is Vishay.
        assert_eq!(
            DeterministicParser::parse("Write hello, this is Vishay.", false, &ctx, &reg, "chrome"),
            ParsedIntent::Actions {
                actions: vec![ActionKind::TypeText {
                    text: "hello, this is Vishay.".to_string(),
                    expected_app_id: Some("notepad".to_string()),
                }],
                supersedes_active: false,
            }
        );

        // Sequence B: Write a second line saying VCA is my personal desktop assistant.
        let ParsedIntent::Actions { actions, .. } = DeterministicParser::parse(
            "Write a second line saying VCA is my personal desktop assistant.",
            false,
            &ctx,
            &reg,
            "chrome",
        ) else {
            panic!("expected deterministic append-line actions");
        };
        assert_eq!(actions.len(), 4);
        assert!(matches!(actions[0], ActionKind::FocusApplication { .. }));
        assert_eq!(
            actions[1],
            ActionKind::PressKey {
                chord: KeyChord::parse("Ctrl+End").unwrap(),
                expected_app_id: Some("notepad".to_string()),
            }
        );
        assert_eq!(
            actions[2],
            ActionKind::PressKey {
                chord: KeyChord::parse("Enter").unwrap(),
                expected_app_id: Some("notepad".to_string()),
            }
        );
        assert_eq!(
            actions[3],
            ActionKind::TypeText {
                text: "VCA is my personal desktop assistant.".to_string(),
                expected_app_id: Some("notepad".to_string()),
            }
        );

        // Sequence C: Save it as VCA-test.txt in my VCA Testing folder.
        let ParsedIntent::Actions {
            actions: save_actions,
            ..
        } = DeterministicParser::parse(
            "Save it as VCA-test.txt in my VCA Testing folder.",
            false,
            &ctx,
            &reg,
            "chrome",
        )
        else {
            panic!("expected deterministic Save-As actions");
        };
        assert_eq!(
            save_actions.last(),
            Some(&ActionKind::VerifyFileSaved {
                path: vca_testing.join("VCA-test.txt"),
                timeout_ms: 4000,
            })
        );

        // Unknown folder never invents fake directories.
        assert!(matches!(
            DeterministicParser::parse(
                "Save it as VCA-test.txt in my NonExistent FolderXYZ folder.",
                false,
                &ctx,
                &reg,
                "chrome",
            ),
            ParsedIntent::NeedsClarification { .. }
        ));
    }

    #[test]
    fn stage_d_read_aloud_and_tts_controls_parse_deterministically() {
        let reg = ApplicationRegistry::default();
        let mut ctx = TaskContext::default();
        ctx.active_app = Some("notepad".to_string());

        assert_eq!(
            DeterministicParser::parse("Read this aloud.", false, &ctx, &reg, "chrome"),
            ParsedIntent::Actions {
                actions: vec![ActionKind::ReadAloud { max_chars: 2500 }],
                supersedes_active: false,
            }
        );
        assert_eq!(
            DeterministicParser::parse("Stop reading.", false, &ctx, &reg, "chrome"),
            ParsedIntent::Actions {
                actions: vec![ActionKind::ControlReadAloud {
                    op: crate::execution::action::TtsControlOp::Stop,
                }],
                supersedes_active: false,
            }
        );
        assert_eq!(
            DeterministicParser::parse("Pause reading.", false, &ctx, &reg, "chrome"),
            ParsedIntent::Actions {
                actions: vec![ActionKind::ControlReadAloud {
                    op: crate::execution::action::TtsControlOp::Pause,
                }],
                supersedes_active: false,
            }
        );
        assert_eq!(
            DeterministicParser::parse("Continue reading.", false, &ctx, &reg, "chrome"),
            ParsedIntent::Actions {
                actions: vec![ActionKind::ControlReadAloud {
                    op: crate::execution::action::TtsControlOp::Resume,
                }],
                supersedes_active: false,
            }
        );
    }

    #[test]
    fn stage_e_calculator_and_windows_settings_open_and_close_parse_deterministically() {
        let cfg = crate::config::ApplicationsConfig {
            applications: crate::config::built_in_app_defaults(),
            folders: std::collections::BTreeMap::new(),
        };
        let reg = ApplicationRegistry::from_config(&cfg, &std::collections::BTreeMap::new());
        let ctx = TaskContext::default();

        for (phrase, expected) in [
            (
                "Open Calculator.",
                ActionKind::OpenApplication {
                    app_id: "calculator".to_string(),
                    args: Vec::new(),
                },
            ),
            (
                "Close Calculator.",
                ActionKind::CloseApplication {
                    app_id: "calculator".to_string(),
                },
            ),
            (
                "Open Settings.",
                ActionKind::OpenApplication {
                    app_id: "settings".to_string(),
                    args: Vec::new(),
                },
            ),
            (
                "Close Settings.",
                ActionKind::CloseApplication {
                    app_id: "settings".to_string(),
                },
            ),
        ] {
            assert_eq!(
                DeterministicParser::parse(phrase, false, &ctx, &reg, "chrome"),
                ParsedIntent::Actions {
                    actions: vec![expected],
                    supersedes_active: false,
                },
                "failed phrase={phrase}"
            );
        }
    }

    #[test]
    fn dictation_edit_and_lifecycle_commands_preserve_ordinary_text() {
        let reg = test_registry();
        let ctx = TaskContext::default();
        let cfg = DictationConfig::default();

        for (phrase, expected) in [
            (
                "pause dictation",
                ActionKind::DictationEdit {
                    op: DictationEditOp::Pause,
                },
            ),
            (
                "resume dictation",
                ActionKind::DictationEdit {
                    op: DictationEditOp::Resume,
                },
            ),
            (
                "new line",
                ActionKind::DictationEdit {
                    op: DictationEditOp::NewLine,
                },
            ),
            (
                "next line",
                ActionKind::DictationEdit {
                    op: DictationEditOp::NewLine,
                },
            ),
            (
                "new paragraph",
                ActionKind::DictationEdit {
                    op: DictationEditOp::NewParagraph,
                },
            ),
            (
                "next paragraph",
                ActionKind::DictationEdit {
                    op: DictationEditOp::NewParagraph,
                },
            ),
            (
                "delete last word",
                ActionKind::DictationEdit {
                    op: DictationEditOp::DeleteLastWord,
                },
            ),
            (
                "scratch that word",
                ActionKind::DictationEdit {
                    op: DictationEditOp::DeleteLastWord,
                },
            ),
            (
                "delete last sentence",
                ActionKind::DictationEdit {
                    op: DictationEditOp::DeleteLastSentence,
                },
            ),
            (
                "remove last sentence",
                ActionKind::DictationEdit {
                    op: DictationEditOp::DeleteLastSentence,
                },
            ),
            ("stop dictation", ActionKind::ExitDictation),
        ] {
            assert_eq!(
                DeterministicParser::parse_with_dictation(phrase, true, &cfg, &ctx, &reg, "chrome"),
                ParsedIntent::Actions {
                    actions: vec![expected],
                    supersedes_active: false,
                },
                "failed dictation phrase='{phrase}'"
            );
        }

        assert!(matches!(
            DeterministicParser::parse_with_dictation(
                "cancel dictation",
                true,
                &cfg,
                &ctx,
                &reg,
                "chrome",
            ),
            ParsedIntent::Actions {
                actions,
                supersedes_active: true
            } if matches!(actions.as_slice(), [ActionKind::CancelTask { .. }])
        ));

        for literal in ["save", "don't save", "toggle", "press enter"] {
            assert_eq!(
                DeterministicParser::parse_with_dictation(
                    literal, true, &cfg, &ctx, &reg, "chrome"
                ),
                ParsedIntent::DictationText(literal.to_string())
            );
        }
    }

    #[test]
    fn numbered_selection_commands_and_browser_result_isolation() {
        use crate::conversation::NumberedSelectionList;
        use crate::execution::action::SelectionKind;
        use std::time::Duration;

        let reg = test_registry();
        let ctx = TaskContext::default();

        for (phrase, expected) in [
            ("select 2", ActionKind::SelectNumberedTarget { index: 2 }),
            ("select two", ActionKind::SelectNumberedTarget { index: 2 }),
            ("option 2", ActionKind::SelectNumberedTarget { index: 2 }),
            ("choose 1", ActionKind::SelectNumberedTarget { index: 1 }),
            ("pick three", ActionKind::SelectNumberedTarget { index: 3 }),
            ("switch to 3", ActionKind::SelectNumberedTarget { index: 3 }),
            (
                "switch to the third one",
                ActionKind::SelectNumberedTarget { index: 3 },
            ),
            (
                "open the first one",
                ActionKind::SelectNumberedTarget { index: 1 },
            ),
            ("cancel selection", ActionKind::CancelSelection),
            ("clear selection", ActionKind::CancelSelection),
            ("show options", ActionKind::ShowSelectionOptions),
            ("show options again", ActionKind::ShowSelectionOptions),
            ("repeat options", ActionKind::ShowSelectionOptions),
            ("what are the options", ActionKind::ShowSelectionOptions),
        ] {
            assert_eq!(
                DeterministicParser::parse(phrase, false, &ctx, &reg, "chrome"),
                ParsedIntent::Actions {
                    actions: vec![expected],
                    supersedes_active: false,
                },
                "failed selection phrase='{phrase}'"
            );
        }

        // Must NOT hijack browser search result ordinal clicks.
        assert_eq!(
            DeterministicParser::parse("open the second result", false, &ctx, &reg, "chrome"),
            ParsedIntent::Actions {
                actions: vec![ActionKind::ClickElement {
                    target: "second result".to_string(),
                }],
                supersedes_active: false,
            }
        );

        // Bare number only triggers selection when an unexpired active_selection is present.
        assert!(matches!(
            DeterministicParser::parse("two", false, &ctx, &reg, "chrome"),
            ParsedIntent::Unresolved { .. }
        ));
        let mut active_ctx = TaskContext::default();
        active_ctx.active_selection = Some(NumberedSelectionList {
            kind: SelectionKind::Tab,
            items: Vec::new(),
            created_at: Instant::now(),
            ttl: Duration::from_secs(60),
            generation: 1,
        });
        assert_eq!(
            DeterministicParser::parse("two", false, &active_ctx, &reg, "chrome"),
            ParsedIntent::Actions {
                actions: vec![ActionKind::SelectNumberedTarget { index: 2 }],
                supersedes_active: false,
            }
        );
    }

    #[test]
    fn tts_controls_and_response_styles_parse_cleanly() {
        let reg = test_registry();
        let ctx = TaskContext::default();

        for (phrase, expected) in [
            (
                "say that again",
                ActionKind::ControlReadAloud {
                    op: TtsControlOp::RepeatLast,
                },
            ),
            (
                "repeat what you said",
                ActionKind::ControlReadAloud {
                    op: TtsControlOp::RepeatLast,
                },
            ),
            (
                "speak slower",
                ActionKind::ControlReadAloud {
                    op: TtsControlOp::Slower,
                },
            ),
            (
                "faster",
                ActionKind::ControlReadAloud {
                    op: TtsControlOp::Faster,
                },
            ),
            (
                "volume up",
                ActionKind::ControlReadAloud {
                    op: TtsControlOp::VolumeUp,
                },
            ),
            (
                "speak quieter",
                ActionKind::ControlReadAloud {
                    op: TtsControlOp::VolumeDown,
                },
            ),
            (
                "silent mode",
                ActionKind::ControlReadAloud {
                    op: TtsControlOp::MuteResponses,
                },
            ),
            (
                "turn voice responses on",
                ActionKind::ControlReadAloud {
                    op: TtsControlOp::UnmuteResponses,
                },
            ),
            (
                "brief mode",
                ActionKind::SetResponseStyle {
                    style: ResponseStyle::Brief,
                },
            ),
            (
                "conversational mode",
                ActionKind::SetResponseStyle {
                    style: ResponseStyle::Conversational,
                },
            ),
            (
                "detailed mode",
                ActionKind::SetResponseStyle {
                    style: ResponseStyle::Detailed,
                },
            ),
            (
                "response style silent",
                ActionKind::SetResponseStyle {
                    style: ResponseStyle::Silent,
                },
            ),
        ] {
            assert_eq!(
                DeterministicParser::parse(phrase, false, &ctx, &reg, "chrome"),
                ParsedIntent::Actions {
                    actions: vec![expected],
                    supersedes_active: false,
                },
                "failed tts/style phrase='{phrase}'"
            );
        }

        // Preserve existing "repeat that" -> ReferenceKind::RepeatLast contract.
        assert!(matches!(
            DeterministicParser::parse("repeat that", false, &ctx, &reg, "chrome"),
            ParsedIntent::ReferenceRequest {
                kind: ReferenceKind::RepeatLast,
                ..
            }
        ));
    }

    #[test]
    fn browser_desktop_routine_clipboard_and_help_commands_parse() {
        let reg = test_registry();
        let ctx = TaskContext::default();

        for (phrase, expected) in [
            (
                "next tab",
                ActionKind::BrowserCycleTab {
                    browser_id: "chrome".to_string(),
                    delta: 1,
                },
            ),
            (
                "switch to the previous tab",
                ActionKind::BrowserCycleTab {
                    browser_id: "chrome".to_string(),
                    delta: -1,
                },
            ),
            (
                "switch to tab 3",
                ActionKind::BrowserSwitchTabIndex {
                    browser_id: "chrome".to_string(),
                    index: 3,
                },
            ),
            (
                "go to tab three",
                ActionKind::BrowserSwitchTabIndex {
                    browser_id: "chrome".to_string(),
                    index: 3,
                },
            ),
            (
                "show open tabs",
                ActionKind::BrowserListTabs {
                    browser_id: "chrome".to_string(),
                },
            ),
            (
                "reopen last closed tab",
                ActionKind::BrowserReopenClosedTab {
                    browser_id: "chrome".to_string(),
                },
            ),
            (
                "scroll to the top",
                ActionKind::BrowserScrollEdge {
                    browser_id: "chrome".to_string(),
                    to_bottom: false,
                },
            ),
            (
                "go to the bottom",
                ActionKind::BrowserScrollEdge {
                    browser_id: "chrome".to_string(),
                    to_bottom: true,
                },
            ),
            (
                "stop scrolling",
                ActionKind::BrowserStopScrolling {
                    browser_id: "chrome".to_string(),
                },
            ),
            ("read the next section", ActionKind::ReadNextSection),
            (
                "scroll a little",
                ActionKind::Scroll {
                    direction: ScrollDirection::Down,
                    amount: 180,
                },
            ),
            (
                "scroll further",
                ActionKind::Scroll {
                    direction: ScrollDirection::Down,
                    amount: 750,
                },
            ),
            (
                "minimize all windows",
                ActionKind::ManageWindow {
                    app_id: None,
                    layout: WindowLayoutOp::MinimizeAll,
                },
            ),
            (
                "show desktop",
                ActionKind::ManageWindow {
                    app_id: None,
                    layout: WindowLayoutOp::MinimizeAll,
                },
            ),
            (
                "previous window",
                ActionKind::CycleWindow { forward: false },
            ),
            ("next window", ActionKind::CycleWindow { forward: true }),
            (
                "move window to another monitor",
                ActionKind::MoveWindowToMonitor {
                    app_id: None,
                    direction: MonitorDirection::Next,
                },
            ),
            (
                "move Chrome to the right monitor",
                ActionKind::MoveWindowToMonitor {
                    app_id: Some("chrome".to_string()),
                    direction: MonitorDirection::Right,
                },
            ),
            (
                "move window to left monitor",
                ActionKind::MoveWindowToMonitor {
                    app_id: None,
                    direction: MonitorDirection::Left,
                },
            ),
            (
                "restore the previous workspace",
                ActionKind::RestoreWorkspace,
            ),
            ("list routines", ActionKind::ListRoutines),
            (
                "show routine steps for coding",
                ActionKind::ShowRoutineSteps {
                    name: "coding".to_string(),
                },
            ),
            (
                "start coding workspace",
                ActionKind::RunRoutine {
                    name: "coding".to_string(),
                },
            ),
            (
                "run routine morning",
                ActionKind::RunRoutine {
                    name: "morning".to_string(),
                },
            ),
            (
                "show clipboard history",
                ActionKind::ClipboardHistory {
                    op: ClipboardHistoryOp::Show,
                },
            ),
            (
                "paste item two",
                ActionKind::ClipboardHistory {
                    op: ClipboardHistoryOp::PasteItem { index: 2 },
                },
            ),
            (
                "clear clipboard history",
                ActionKind::ClipboardHistory {
                    op: ClipboardHistoryOp::Clear,
                },
            ),
            (
                "convert clipboard text to uppercase",
                ActionKind::ClipboardHistory {
                    op: ClipboardHistoryOp::ToUppercase,
                },
            ),
            (
                "lowercase clipboard",
                ActionKind::ClipboardHistory {
                    op: ClipboardHistoryOp::ToLowercase,
                },
            ),
            ("what happened", ActionKind::QueryHistory),
            ("retry that", ActionKind::RetryLastFailed),
            ("undo last action", ActionKind::UndoLastAction),
            ("what can I say", ActionKind::ShowHelp { category: None }),
            (
                "show browser commands",
                ActionKind::ShowHelp {
                    category: Some("browser".to_string()),
                },
            ),
            (
                "show help for dictation",
                ActionKind::ShowHelp {
                    category: Some("dictation".to_string()),
                },
            ),
        ] {
            assert_eq!(
                DeterministicParser::parse(phrase, false, &ctx, &reg, "chrome"),
                ParsedIntent::Actions {
                    actions: vec![expected],
                    supersedes_active: false,
                },
                "failed command phrase='{phrase}'"
            );
        }

        // Routine phrases must NOT hijack app launches like "start Chrome".
        assert_eq!(
            DeterministicParser::parse("start Chrome", false, &ctx, &reg, "chrome"),
            ParsedIntent::Actions {
                actions: vec![ActionKind::OpenApplication {
                    app_id: "chrome".to_string(),
                    args: Vec::new(),
                }],
                supersedes_active: false,
            }
        );

        assert!(!built_in_command_catalog().is_empty());
        assert!(format_command_catalog(None).contains("Browser:"));
        assert!(format_command_catalog(Some("dictation")).contains("Delete last word"));
        assert!(!format_command_catalog(Some("window")).contains("Browser:"));
        assert!(format_command_catalog(Some("nonexistent")).contains("Available categories:"));
    }

    #[test]
    fn summarize_window_and_screen_phrases_route_to_summarize_active_document_and_helper() {
        let reg = test_registry();
        let ctx = TaskContext::default();

        for phrase in [
            "Summarize this window",
            "Summarize active window",
            "Summarize the active window",
            "Summarize what is on my screen",
            "Summarize what's in this window",
            "Give me a summary of this window",
            "Give me a summary of this document",
        ] {
            assert!(
                matches!(
                    DeterministicParser::parse(phrase, false, &ctx, &reg, "chrome"),
                    ParsedIntent::ReferenceRequest {
                        kind: ReferenceKind::SummarizeActiveDocument,
                        ..
                    }
                ),
                "expected SummarizeActiveDocument for phrase='{phrase}'"
            );
            assert!(
                is_summarize_utterance(phrase),
                "expected is_summarize_utterance=true for phrase='{phrase}'"
            );
        }

        // Fast-path page summarization stays ReadPage while helper flags summarize intent.
        assert_eq!(
            DeterministicParser::parse("Summarize this page", false, &ctx, &reg, "chrome"),
            ParsedIntent::Actions {
                actions: vec![ActionKind::ReadPage { max_chars: 4000 }],
                supersedes_active: false,
            }
        );
        assert!(is_summarize_utterance("Summarize this page"));
        assert!(is_summarize_utterance("Please summarize this window."));
        assert!(is_summarize_utterance(
            "Can you summarise the currently running antigravity.exe?"
        ));
        assert_eq!(
            DeterministicParser::parse(
                "Can you summarise the currently running antigravity.exe?",
                false,
                &ctx,
                &reg,
                "chrome",
            ),
            ParsedIntent::Actions {
                actions: vec![
                    ActionKind::FocusApplication {
                        app_id: "antigravity".to_string(),
                    },
                    ActionKind::ReadActiveWindow {
                        max_chars: 4000,
                        focus_query: None,
                    },
                ],
                supersedes_active: false,
            }
        );

        assert_eq!(
            DeterministicParser::parse(
                "The anti-gravity EXE that is currently open, can you summarise that?",
                false,
                &ctx,
                &reg,
                "chrome",
            ),
            ParsedIntent::Actions {
                actions: vec![
                    ActionKind::FocusApplication {
                        app_id: "antigravity".to_string(),
                    },
                    ActionKind::ReadActiveWindow {
                        max_chars: 4000,
                        focus_query: None,
                    },
                ],
                supersedes_active: false,
            }
        );
        assert_eq!(
            DeterministicParser::parse("Uh open the anti-gravity", false, &ctx, &reg, "chrome"),
            ParsedIntent::Actions {
                actions: vec![ActionKind::OpenApplication {
                    app_id: "antigravity".to_string(),
                    args: vec![],
                }],
                supersedes_active: false,
            }
        );
        assert_eq!(
            DeterministicParser::parse(
                "The can you summarize the currently open notepad?",
                false,
                &ctx,
                &reg,
                "chrome",
            ),
            ParsedIntent::Actions {
                actions: vec![
                    ActionKind::FocusApplication {
                        app_id: "notepad".to_string(),
                    },
                    ActionKind::ReadActiveWindow {
                        max_chars: 4000,
                        focus_query: None,
                    },
                ],
                supersedes_active: false,
            }
        );
        assert!(matches!(
            DeterministicParser::parse(
                "The can you summarize this window?",
                false,
                &ctx,
                &reg,
                "chrome",
            ),
            ParsedIntent::ReferenceRequest {
                kind: ReferenceKind::SummarizeActiveDocument,
                ..
            }
        ));

        // Non-summarize commands and summarize-in-app commands return false.
        assert!(!is_summarize_utterance("Read the active window"));
        assert!(!is_summarize_utterance("Summarize it in Notepad"));
        assert!(!is_summarize_utterance("Summarize this in Notepad"));

        // Mid-sentence polite summarize phrases must NOT be stripped into summarize commands.
        for negated_or_mid in [
            "don't please summarize notepad",
            "write a doc explaining how to please summarize data",
        ] {
            let parsed = DeterministicParser::parse(negated_or_mid, false, &ctx, &reg, "chrome");
            assert!(
                !matches!(
                    parsed,
                    ParsedIntent::ReferenceRequest {
                        kind: ReferenceKind::SummarizeActiveDocument | ReferenceKind::SummarizeLast,
                        ..
                    }
                ),
                "unexpected Summarize reference for '{negated_or_mid}': {parsed:?}"
            );
            if let ParsedIntent::Actions { ref actions, .. } = parsed {
                assert!(
                    !actions.iter().any(|a| matches!(
                        a,
                        ActionKind::ReadActiveWindow { .. } | ActionKind::ReadPage { .. }
                    )),
                    "unexpected summarize read action for '{negated_or_mid}': {parsed:?}"
                );
            }
        }
    }
}
