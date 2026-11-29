use crate::automation::application::ApplicationRegistry;
use crate::config::DictationConfig;
use crate::conversation::{AiDestination, TaskContext};
use crate::execution::action::{ActionKind, KeyChord};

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
        // All other text is strictly literal and NEVER interpreted as commands or submitted!
        if is_dictating {
            if dictation_cfg.allow_spoken_exit
                && is_configured_finish_phrase(&norm, &dictation_cfg.spoken_exit_phrases)
            {
                return ParsedIntent::Actions {
                    actions: vec![ActionKind::ExitDictation],
                    supersedes_active: false,
                };
            }
            if is_cancel_phrase(&norm) {
                return ParsedIntent::Actions {
                    actions: vec![ActionKind::CancelTask {
                        reason: "user cancelled dictation".to_string(),
                    }],
                    supersedes_active: true,
                };
            }
            return ParsedIntent::DictationText(trimmed.to_string());
        }

        // Fast global stop / cancel check.
        if is_cancel_phrase(&norm) {
            return ParsedIntent::Actions {
                actions: vec![ActionKind::CancelTask {
                    reason: format!("user requested '{trimmed}'"),
                }],
                supersedes_active: true,
            };
        }

        if matches!(
            norm.as_str(),
            "continue" | "continue where we left off" | "resume" | "do that again"
        ) {
            return ParsedIntent::ContinueLastTask;
        }

        // Context correction checks ("No, use Edge instead", "Open Edge instead", "Use the other browser").
        if let Some(intent) = try_parse_correction(&norm, context, registry, default_browser) {
            return intent;
        }

        // Compound clauses split cleanly on " and then " / " and " / " then ".
        let clauses = split_compound_clauses(trimmed);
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
                            _ => {}
                        }
                    }
                    combined.append(&mut sub_actions);
                } else {
                    return ParsedIntent::Unresolved {
                        raw: trimmed.to_string(),
                    };
                }
            }
            if !combined.is_empty() {
                return ParsedIntent::Actions {
                    actions: combined,
                    supersedes_active: false,
                };
            }
        }

        // Single-clause deterministic fast path.
        let browser = context.preferred_browser(default_browser);
        if let Some(actions) = parse_single_clause(
            trimmed,
            browser,
            context.active_app.as_deref(),
            context,
            registry,
        ) {
            return ParsedIntent::Actions {
                actions,
                supersedes_active: false,
            };
        }

        ParsedIntent::Unresolved {
            raw: trimmed.to_string(),
        }
    }
}

fn parse_single_clause(
    raw_clause: &str,
    active_browser: &str,
    active_app: Option<&str>,
    context: &TaskContext,
    registry: &ApplicationRegistry,
) -> Option<Vec<ActionKind>> {
    let norm = normalize_command(raw_clause);
    if norm.is_empty() {
        return None;
    }

    if is_finish_dictation_phrase(&norm) {
        return Some(vec![ActionKind::ExitDictation]);
    }

    if matches!(
        norm.as_str(),
        "type the prompt" | "type this prompt" | "start dictation" | "begin dictation" | "dictate"
    ) {
        return Some(vec![ActionKind::EnterDictation {
            target_app_id: active_app.map(str::to_string),
        }]);
    }

    if matches!(
        norm.as_str(),
        "submit" | "submit the prompt" | "submit prompt" | "send the prompt"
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
            .trim();
        let resolved_app = if matches!(target_raw, "it" | "that") {
            active_app.map(str::to_string)
        } else {
            registry.resolve_app(target_raw).map(|a| a.id.clone())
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

    if let Some(cmd) = strip_any_prefix(&norm, &["run command ", "execute shell ", "run shell "]) {
        return Some(vec![ActionKind::RunShellCommand {
            command: cmd.trim().to_string(),
        }]);
    }

    // AI destination prompts ("Ask Gemini <query>", "Ask ChatGPT the same question").
    if let Some(rest) = strip_any_prefix(&norm, &["ask gemini ", "ask chatgpt "]) {
        let dest = if norm.starts_with("ask gemini") {
            AiDestination::Gemini
        } else {
            AiDestination::ChatGpt
        };
        let query = if matches!(
            rest.trim(),
            "the same question" | "same question" | "that" | "it"
        ) {
            context.active_query.clone().unwrap_or_default()
        } else {
            extract_original_suffix(
                raw_clause,
                if dest == AiDestination::Gemini {
                    "gemini"
                } else {
                    "chatgpt"
                },
            )
            .unwrap_or_else(|| rest.trim().to_string())
        };
        let mut actions = vec![ActionKind::NavigateBrowser {
            url: dest.url_for_query(None),
            browser_id: active_browser.to_string(),
        }];
        if !query.is_empty() {
            actions.push(ActionKind::SearchWeb {
                query,
                browser_id: active_browser.to_string(),
            });
            // Keep NavigateBrowser as the primary AI destination URL for Phase 1 while storing query in context.
            actions.pop();
        }
        return Some(actions);
    }

    // Web search ("search for today's gold rate", "search gold prices", "google ...").
    if let Some(query_part) = strip_any_prefix(
        raw_clause.trim(),
        &["search for ", "search ", "google ", "look up "],
    ) {
        let query = query_part.trim().trim_end_matches('.').trim().to_string();
        if !query.is_empty() {
            return Some(vec![ActionKind::SearchWeb {
                query,
                browser_id: active_browser.to_string(),
            }]);
        }
    }

    // Direct literal type command ("type hello world").
    if let Some(literal) = strip_any_prefix(raw_clause.trim(), &["type ", "insert "]) {
        let text = literal.trim().to_string();
        if !text.is_empty() {
            return Some(vec![ActionKind::TypeText {
                text,
                expected_app_id: active_app.map(str::to_string),
            }]);
        }
    }

    // Explicit keyboard shortcuts ("press ctrl+l", "press enter").
    if let Some(key_spec) = strip_any_prefix(&norm, &["press ", "hit "])
        && let Ok(chord) = KeyChord::parse(key_spec)
    {
        return Some(vec![ActionKind::PressKey {
            chord,
            expected_app_id: active_app.map(str::to_string),
        }]);
    }

    // Focus application ("focus vs code", "switch to edge").
    if let Some(target) = strip_any_prefix(&norm, &["focus ", "switch to ", "activate "])
        && let Some(app) = registry.resolve_app(target)
    {
        return Some(vec![ActionKind::FocusApplication {
            app_id: app.id.clone(),
        }]);
    }

    // Close application ("close chrome").
    if let Some(target) = strip_any_prefix(&norm, &["close ", "quit ", "exit "])
        && let Some(app) = registry.resolve_app(target)
    {
        return Some(vec![ActionKind::CloseApplication {
            app_id: app.id.clone(),
        }]);
    }

    // Open application OR registered project folder ("open chrome", "open my Bharat Billing project").
    if let Some(target) = strip_any_prefix(&norm, &["open ", "launch ", "start "]) {
        if let Some(folder) = registry.resolve_folder(target) {
            return Some(vec![ActionKind::OpenFolder {
                target: folder.id.clone(),
            }]);
        }
        if let Some(app) = registry.resolve_app(target) {
            return Some(vec![ActionKind::OpenApplication {
                app_id: app.id.clone(),
                args: Vec::new(),
            }]);
        }
        // Raw folder path fallback (e.g. "open folder D:\Projects\Demo")
        if let Some(raw_folder) =
            strip_any_prefix(raw_clause.trim(), &["open folder ", "open directory "])
        {
            return Some(vec![ActionKind::OpenFolder {
                target: raw_folder.trim().to_string(),
            }]);
        }
    }

    None
}

fn try_parse_correction(
    norm: &str,
    context: &TaskContext,
    registry: &ApplicationRegistry,
    default_browser: &str,
) -> Option<ParsedIntent> {
    let stripped = norm
        .trim_start_matches("no ")
        .trim_start_matches("actually ")
        .trim_start_matches("wait ")
        .trim();

    if matches!(
        stripped,
        "use the other browser" | "switch browser" | "other browser"
    ) {
        let next_browser = context.alternative_browser(default_browser).to_string();
        return Some(ParsedIntent::SwitchBrowser {
            new_browser: next_browser,
        });
    }

    let is_replacement =
        norm.starts_with("no ") || norm.starts_with("actually ") || norm.ends_with(" instead");

    if is_replacement {
        let candidate = stripped
            .trim_end_matches(" instead")
            .trim_start_matches("use ")
            .trim_start_matches("open ")
            .trim_start_matches("switch to ")
            .trim_start_matches("ask ")
            .trim();

        if matches!(candidate, "gemini") {
            return Some(ParsedIntent::SwitchDestination {
                new_destination: AiDestination::Gemini,
            });
        }
        if matches!(candidate, "chatgpt" | "chat gpt") {
            return Some(ParsedIntent::SwitchDestination {
                new_destination: AiDestination::ChatGpt,
            });
        }
        if let Some(app) = registry.resolve_app(candidate)
            && is_browser_id(&app.id)
        {
            return Some(ParsedIntent::SwitchBrowser {
                new_browser: app.id.clone(),
            });
        }
    }

    None
}

fn split_compound_clauses(input: &str) -> Vec<&str> {
    // Split sequentially on " and then ", ", then ", " then ", " and " (case-insensitive)
    // while keeping "search for X and Y" together if "search" appears before "and".
    let lower = input.to_ascii_lowercase();
    if lower.starts_with("search ") || lower.starts_with("google ") || lower.starts_with("type ") {
        return vec![input];
    }

    for delim in [", and then ", " and then ", ", then ", " then ", " and "] {
        if let Some(idx) = lower.find(delim) {
            let left = input[..idx].trim();
            let right = input[idx + delim.len()..].trim();
            if !left.is_empty() && !right.is_empty() {
                let mut out = vec![left];
                out.extend(split_compound_clauses(right));
                return out;
            }
        }
    }
    vec![input]
}

fn is_browser_id(id: &str) -> bool {
    matches!(id, "chrome" | "edge" | "firefox")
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
        "stop" | "cancel" | "cancel that" | "abort" | "stop execution" | "nevermind" | "never mind"
    )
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

fn strip_any_prefix<'a>(text: &'a str, prefixes: &[&str]) -> Option<&'a str> {
    let lower = text.to_ascii_lowercase();
    for p in prefixes {
        if lower.starts_with(p) {
            return Some(&text[p.len()..]);
        }
    }
    None
}

fn extract_original_suffix(raw: &str, keyword: &str) -> Option<String> {
    let lower = raw.to_ascii_lowercase();
    let idx = lower.find(keyword)?;
    let rest = raw[idx + keyword.len()..]
        .trim()
        .trim_end_matches(['.', '!', '?'])
        .trim();
    (!rest.is_empty()).then(|| rest.to_string())
}
