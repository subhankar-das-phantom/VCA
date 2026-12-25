use crate::automation::application::ApplicationRegistry;
use crate::conversation::{
    AiDestination, ConversationTurn, TaskContext, TaskHistoryEntry, TaskHistoryStatus,
};
use crate::execution::action::ActionKind;
use crate::intent::{ParsedIntent, ReferenceKind};

/// Result of resolving a contextual reference or correction against `TaskContext`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolutionResult<T> {
    Resolved(T),
    NeedsClarification(String),
    NotFound,
}

/// Structured command plan ready for workflow creation and `SafetyPolicy` validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedCommand {
    pub actions: Vec<ActionKind>,
    pub supersedes_active: bool,
    pub summary: String,
    pub clarified_browser: Option<String>,
    pub clarified_destination: Option<AiDestination>,
}

/// Resolves follow-up corrections, pronouns, and repeated-query references deterministically.
pub struct ReferenceResolver;

impl ReferenceResolver {
    /// Resolves a `ParsedIntent` using bounded `TaskContext` and registered applications/folders.
    pub fn resolve_intent(
        intent: &ParsedIntent,
        context: &TaskContext,
        registry: &ApplicationRegistry,
        default_browser: &str,
    ) -> ResolutionResult<ResolvedCommand> {
        match intent {
            ParsedIntent::Actions {
                actions,
                supersedes_active,
            } => ResolutionResult::Resolved(ResolvedCommand {
                actions: actions.clone(),
                supersedes_active: *supersedes_active,
                summary: format!("{} deterministic action(s)", actions.len()),
                clarified_browser: None,
                clarified_destination: None,
            }),
            ParsedIntent::SwitchBrowser { new_browser } => {
                ResolutionResult::Resolved(build_browser_switch_command(new_browser, context))
            }
            ParsedIntent::SwitchDestination { new_destination } => {
                let browser = context.preferred_browser(default_browser);
                let query = latest_query(context);
                ResolutionResult::Resolved(build_destination_command(
                    *new_destination,
                    browser,
                    query.as_deref(),
                    true,
                    None,
                ))
            }
            ParsedIntent::ReferenceRequest { kind, .. } => {
                resolve_reference(kind, context, registry, default_browser)
            }
            ParsedIntent::NeedsClarification { message } => {
                ResolutionResult::NeedsClarification(message.clone())
            }
            ParsedIntent::DictationText(_)
            | ParsedIntent::ContinueLastTask
            | ParsedIntent::ClearContext { .. }
            | ParsedIntent::Unresolved { .. } => ResolutionResult::NotFound,
        }
    }

    /// Convenience wrapper delegating to [`resolve_reference`].
    pub fn resolve_reference(
        kind: &ReferenceKind,
        context: &TaskContext,
        registry: &ApplicationRegistry,
        default_browser: &str,
    ) -> ResolutionResult<ResolvedCommand> {
        resolve_reference(kind, context, registry, default_browser)
    }
}

/// Resolves a [`ReferenceKind`] variant deterministically against bounded [`TaskContext`].
pub fn resolve_reference(
    kind: &ReferenceKind,
    context: &TaskContext,
    registry: &ApplicationRegistry,
    default_browser: &str,
) -> ResolutionResult<ResolvedCommand> {
    match kind {
        ReferenceKind::Correction { replacement } => {
            resolve_correction(replacement, context, registry, default_browser)
        }
        ReferenceKind::ReuseQuery {
            destination,
            target_phrase,
        } => resolve_reuse_query(
            *destination,
            target_phrase.as_deref(),
            context,
            registry,
            default_browser,
        ),
        ReferenceKind::RepeatLast => resolve_repeat_last(context, default_browser),
        ReferenceKind::TargetPronoun {
            action_hint,
            raw_target,
        } => resolve_target_pronoun(action_hint.as_deref(), raw_target, context, default_browser),
        ReferenceKind::SummarizeLast => resolve_summarize_last(context, default_browser),
        ReferenceKind::SummarizeActiveDocument => {
            resolve_summarize_active_document(context, default_browser)
        }
        ReferenceKind::ShortenSummary => resolve_shorten_summary(context),
        ReferenceKind::ReadLast => resolve_read_last(context, default_browser),
        ReferenceKind::CopyPoints => resolve_copy_points(context),
        ReferenceKind::CopyCommands => resolve_copy_commands(context),
        ReferenceKind::FindInContent { query } => {
            resolve_find_in_content(query, context, default_browser)
        }
        ReferenceKind::PrepareWriteInApp { app_id } => {
            if let Some(ref snap) = context.last_extracted_content
                && !snap.summary.trim().is_empty()
            {
                let text = if !snap.sanitized_body.trim().is_empty() {
                    snap.sanitized_body.trim().to_string()
                } else {
                    snap.summary.trim().to_string()
                };
                return ResolutionResult::Resolved(ResolvedCommand {
                    actions: vec![ActionKind::TypeText {
                        text,
                        expected_app_id: Some(app_id.clone()),
                    }],
                    supersedes_active: false,
                    summary: format!("write extracted text into {app_id}"),
                    clarified_browser: None,
                    clarified_destination: None,
                });
            }
            let display = registry
                .resolve_app(app_id)
                .map(|a| a.display_name.as_str())
                .unwrap_or(app_id);
            ResolutionResult::NeedsClarification(format!(
                "What text would you like me to write in {display}?"
            ))
        }
    }
}

fn resolve_read_last(
    context: &TaskContext,
    default_browser: &str,
) -> ResolutionResult<ResolvedCommand> {
    let last_app = context.last_app().unwrap_or("");
    if context.active_browser.is_some() || is_browser_id(last_app) {
        let browser = context.preferred_browser(default_browser);
        return ResolutionResult::Resolved(ResolvedCommand {
            actions: vec![ActionKind::ReadPage { max_chars: 4000 }],
            supersedes_active: false,
            summary: format!("read active {browser} page"),
            clarified_browser: None,
            clarified_destination: None,
        });
    }
    ResolutionResult::Resolved(ResolvedCommand {
        actions: vec![ActionKind::ReadActiveWindow {
            max_chars: 4000,
            focus_query: None,
        }],
        supersedes_active: false,
        summary: "read active window content".to_string(),
        clarified_browser: None,
        clarified_destination: None,
    })
}

fn resolve_copy_commands(context: &TaskContext) -> ResolutionResult<ResolvedCommand> {
    if let Some(ref snap) = context.last_extracted_content {
        if !snap.extracted_commands.is_empty() {
            return ResolutionResult::Resolved(ResolvedCommand {
                actions: vec![ActionKind::WriteClipboard {
                    text: snap.extracted_commands.join("\r\n"),
                }],
                supersedes_active: false,
                summary: format!(
                    "copy {} command(s) from {}",
                    snap.extracted_commands.len(),
                    snap.source_label
                ),
                clarified_browser: None,
                clarified_destination: None,
            });
        }
        return ResolutionResult::NeedsClarification(format!(
            "No CLI or installation commands were found in {} to copy.",
            snap.source_label
        ));
    }
    if let Ok(ctrl_c) = crate::execution::action::KeyChord::parse("Ctrl+C") {
        return ResolutionResult::Resolved(ResolvedCommand {
            actions: vec![ActionKind::PressKey {
                chord: ctrl_c,
                expected_app_id: context.active_app.clone(),
            }],
            supersedes_active: false,
            summary: "copy active selection".to_string(),
            clarified_browser: None,
            clarified_destination: None,
        });
    }
    ResolutionResult::NotFound
}

fn resolve_find_in_content(
    query: &str,
    context: &TaskContext,
    default_browser: &str,
) -> ResolutionResult<ResolvedCommand> {
    if let Some(ref snap) = context.last_extracted_content {
        let matched = extract_matching_content_lines(snap, query);
        if !matched.is_empty() {
            return ResolutionResult::Resolved(ResolvedCommand {
                actions: vec![ActionKind::ReportContextSummary {
                    source_label: format!("{} [{}]", snap.source_label, query),
                    summary: matched,
                }],
                supersedes_active: false,
                summary: format!("find '{}' in {}", query, snap.source_label),
                clarified_browser: None,
                clarified_destination: None,
            });
        }
    }

    let last_app = context.last_app().unwrap_or("");
    if context.active_browser.is_some() || is_browser_id(last_app) {
        let browser = context.preferred_browser(default_browser);
        return ResolutionResult::Resolved(ResolvedCommand {
            actions: vec![ActionKind::ReadPage { max_chars: 6000 }],
            supersedes_active: false,
            summary: format!("inspect active {browser} page for '{query}'"),
            clarified_browser: None,
            clarified_destination: None,
        });
    }
    ResolutionResult::Resolved(ResolvedCommand {
        actions: vec![ActionKind::ReadActiveWindow {
            max_chars: 4000,
            focus_query: Some(query.to_string()),
        }],
        supersedes_active: false,
        summary: format!("search active window for '{query}'"),
        clarified_browser: None,
        clarified_destination: None,
    })
}

fn extract_matching_content_lines(
    snap: &crate::conversation::ExtractedContentSnapshot,
    query: &str,
) -> String {
    let stopwords = [
        "the",
        "a",
        "an",
        "for",
        "of",
        "on",
        "in",
        "to",
        "instructions",
        "steps",
        "section",
    ];
    let mut terms: Vec<String> = query
        .to_ascii_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty() && !stopwords.contains(t))
        .map(|t| {
            if t == "installation" {
                "install".to_string()
            } else {
                t.to_string()
            }
        })
        .collect();
    if terms.is_empty() {
        terms.push(query.trim().to_ascii_lowercase());
    }
    let wants_commands = query.to_ascii_lowercase().contains("install")
        || query.to_ascii_lowercase().contains("command");

    let mut matched = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for line in snap.sanitized_body.lines() {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        let low = t.to_ascii_lowercase();
        if terms.iter().any(|term| low.contains(term.as_str())) && seen.insert(low) {
            matched.push(t.to_string());
        }
    }
    if wants_commands {
        for cmd in &snap.extracted_commands {
            let low = cmd.to_ascii_lowercase();
            if seen.insert(low) {
                matched.push(cmd.clone());
            }
        }
    }
    matched.into_iter().take(6).collect::<Vec<_>>().join(" | ")
}

fn resolve_summarize_active_document(
    context: &TaskContext,
    default_browser: &str,
) -> ResolutionResult<ResolvedCommand> {
    if let Some(live_app) = context.effective_live_app() {
        if !is_browser_id(live_app) {
            return ResolutionResult::Resolved(ResolvedCommand {
                actions: vec![ActionKind::ReadActiveWindow {
                    max_chars: 4000,
                    focus_query: None,
                }],
                supersedes_active: false,
                summary: format!("read and summarize active {live_app} window"),
                clarified_browser: None,
                clarified_destination: None,
            });
        }
        return ResolutionResult::Resolved(ResolvedCommand {
            actions: vec![ActionKind::ReadPage { max_chars: 4000 }],
            supersedes_active: false,
            summary: format!("read and summarize active {live_app} page"),
            clarified_browser: None,
            clarified_destination: None,
        });
    }
    resolve_summarize_last(context, default_browser)
}

fn resolve_summarize_last(
    context: &TaskContext,
    default_browser: &str,
) -> ResolutionResult<ResolvedCommand> {
    if let Some(ref snap) = context.last_extracted_content {
        return ResolutionResult::Resolved(ResolvedCommand {
            actions: vec![ActionKind::ReportContextSummary {
                source_label: snap.source_label.clone(),
                summary: snap.summary.clone(),
            }],
            supersedes_active: false,
            summary: format!("summarize last extracted content ({})", snap.source_label),
            clarified_browser: None,
            clarified_destination: None,
        });
    }
    if context
        .effective_live_app()
        .is_some_and(|id| !is_browser_id(id))
        || context
            .active_app
            .as_deref()
            .is_some_and(|id| !is_browser_id(id))
    {
        return ResolutionResult::Resolved(ResolvedCommand {
            actions: vec![ActionKind::ReadActiveWindow {
                max_chars: 4000,
                focus_query: None,
            }],
            supersedes_active: false,
            summary: "inspect and summarize active window".to_string(),
            clarified_browser: None,
            clarified_destination: None,
        });
    }
    let last_app = context.last_app().unwrap_or("");
    if context.active_browser.is_some() || is_browser_id(last_app) {
        let browser = context.preferred_browser(default_browser);
        return ResolutionResult::Resolved(ResolvedCommand {
            actions: vec![ActionKind::ReadPage { max_chars: 4000 }],
            supersedes_active: false,
            summary: format!("read and summarize active {browser} page"),
            clarified_browser: None,
            clarified_destination: None,
        });
    }
    ResolutionResult::Resolved(ResolvedCommand {
        actions: vec![ActionKind::ReadActiveWindow {
            max_chars: 4000,
            focus_query: None,
        }],
        supersedes_active: false,
        summary: "inspect and summarize active window".to_string(),
        clarified_browser: None,
        clarified_destination: None,
    })
}

fn resolve_shorten_summary(context: &TaskContext) -> ResolutionResult<ResolvedCommand> {
    let Some(ref snap) = context.last_extracted_content else {
        return ResolutionResult::NeedsClarification(
            "No active summary or extracted content yet. Read a page or window first, then ask to make it shorter.".to_string(),
        );
    };
    let short = shorten_summary_text(&snap.summary, &snap.important_points);
    if short.is_empty() {
        return ResolutionResult::NeedsClarification(
            "The active extracted content does not have enough summary text to shorten further."
                .to_string(),
        );
    }
    ResolutionResult::Resolved(ResolvedCommand {
        actions: vec![ActionKind::ReportContextSummary {
            source_label: format!("concise {}", snap.source_label),
            summary: short,
        }],
        supersedes_active: false,
        summary: format!("condense summary ({})", snap.source_label),
        clarified_browser: None,
        clarified_destination: None,
    })
}

fn shorten_summary_text(summary: &str, points: &[String]) -> String {
    let base = summary.trim();
    if base.is_empty() {
        return points
            .first()
            .map(|p| p.trim().to_string())
            .unwrap_or_default();
    }
    let first_sentence = base
        .split_terminator(['.', '!', '?', ';', '|'])
        .map(str::trim)
        .find(|s| !s.is_empty())
        .unwrap_or(base);
    let candidate = if first_sentence.len() + 20 < base.len() {
        first_sentence.to_string()
    } else if let Some(first_pt) = points.first().map(|p| p.trim()).filter(|p| !p.is_empty()) {
        first_pt.to_string()
    } else {
        base.to_string()
    };
    let chars: Vec<char> = candidate.chars().collect();
    if chars.len() > 140 {
        let truncated: String = chars.into_iter().take(137).collect();
        format!("{}...", truncated.trim_end())
    } else {
        candidate
    }
}

fn resolve_copy_points(context: &TaskContext) -> ResolutionResult<ResolvedCommand> {
    if let Some(ref snap) = context.last_extracted_content {
        if !snap.important_points.is_empty() {
            return ResolutionResult::Resolved(ResolvedCommand {
                actions: vec![ActionKind::WriteClipboard {
                    text: snap.important_points.join("\r\n"),
                }],
                supersedes_active: false,
                summary: format!(
                    "copy {} key point(s) from {}",
                    snap.important_points.len(),
                    snap.source_label
                ),
                clarified_browser: None,
                clarified_destination: None,
            });
        }
        if !snap.summary.trim().is_empty() {
            return ResolutionResult::Resolved(ResolvedCommand {
                actions: vec![ActionKind::WriteClipboard {
                    text: snap.summary.clone(),
                }],
                supersedes_active: false,
                summary: format!("copy summary from {}", snap.source_label),
                clarified_browser: None,
                clarified_destination: None,
            });
        }
    }
    if let Ok(ctrl_c) = crate::execution::action::KeyChord::parse("Ctrl+C") {
        return ResolutionResult::Resolved(ResolvedCommand {
            actions: vec![ActionKind::PressKey {
                chord: ctrl_c,
                expected_app_id: context.active_app.clone(),
            }],
            supersedes_active: false,
            summary: "copy active selection".to_string(),
            clarified_browser: None,
            clarified_destination: None,
        });
    }
    ResolutionResult::NotFound
}

fn resolve_correction(
    replacement: &str,
    context: &TaskContext,
    registry: &ApplicationRegistry,
    default_browser: &str,
) -> ResolutionResult<ResolvedCommand> {
    let norm = normalize_phrase(replacement);
    if norm.is_empty() {
        return ResolutionResult::NotFound;
    }

    let stripped_lead = strip_leading_markers(&norm);
    let stripped_all = stripped_lead
        .strip_suffix(" instead")
        .unwrap_or(stripped_lead)
        .trim();

    if is_other_browser_phrase(stripped_all) {
        let next_browser = context.alternative_browser(default_browser);
        return ResolutionResult::Resolved(build_browser_switch_command(next_browser, context));
    }

    let candidate = extract_correction_candidate(stripped_all);
    if candidate.is_empty() {
        return ResolutionResult::NotFound;
    }

    if let Some(dest) = parse_ai_destination(&candidate) {
        let browser = context.preferred_browser(default_browser);
        let query = latest_query(context);
        return ResolutionResult::Resolved(build_destination_command(
            dest,
            browser,
            query.as_deref(),
            true,
            None,
        ));
    }

    if let Some(app) = resolve_app_exact(registry, &candidate) {
        return ResolutionResult::Resolved(build_app_correction_command(&app.id, context));
    }

    if let Some(folder) = registry.resolve_folder(&candidate) {
        return ResolutionResult::Resolved(ResolvedCommand {
            actions: vec![ActionKind::OpenFolder {
                target: folder.id.clone(),
            }],
            supersedes_active: true,
            summary: format!("switch folder target to {}", folder.id),
            clarified_browser: None,
            clarified_destination: None,
        });
    }

    if let Some(app) = registry.resolve_app(&candidate) {
        return ResolutionResult::Resolved(build_app_correction_command(&app.id, context));
    }

    ResolutionResult::NotFound
}

fn resolve_reuse_query(
    destination: Option<AiDestination>,
    target_phrase: Option<&str>,
    context: &TaskContext,
    registry: &ApplicationRegistry,
    default_browser: &str,
) -> ResolutionResult<ResolvedCommand> {
    let Some(query) = latest_query(context) else {
        return ResolutionResult::NotFound;
    };

    let cleaned_phrase = target_phrase
        .map(normalize_phrase)
        .map(|p| strip_target_prepositions(&p).to_string())
        .filter(|p| !p.is_empty());

    let inferred_dest = cleaned_phrase
        .as_deref()
        .and_then(parse_ai_destination_or_search);
    let effective_dest = destination.or(inferred_dest);

    let mut browser_id = context.preferred_browser(default_browser).to_string();
    if let Some(ref phrase) = cleaned_phrase
        && let Some(app) = registry.resolve_app(phrase)
    {
        if !is_browser_id(&app.id) {
            return ResolutionResult::NotFound;
        }
        browser_id = app.id.clone();
    } else if effective_dest.is_none()
        && let Some(ref phrase) = cleaned_phrase
        && !is_generic_query_phrase(phrase)
    {
        return ResolutionResult::NotFound;
    }

    match effective_dest {
        Some(dest @ (AiDestination::Gemini | AiDestination::ChatGpt)) => {
            ResolutionResult::Resolved(build_destination_command(
                dest,
                &browser_id,
                Some(&query),
                true,
                Some(dest),
            ))
        }
        Some(AiDestination::SearchEngine) => ResolutionResult::Resolved(ResolvedCommand {
            actions: vec![ActionKind::SearchWeb {
                query: query.clone(),
                browser_id: browser_id.clone(),
            }],
            supersedes_active: true,
            summary: format!("reuse query '{query}' via SearchEngine on {browser_id}"),
            clarified_browser: Some(browser_id),
            clarified_destination: Some(AiDestination::SearchEngine),
        }),
        None => ResolutionResult::Resolved(ResolvedCommand {
            actions: vec![ActionKind::SearchWeb {
                query: query.clone(),
                browser_id: browser_id.clone(),
            }],
            supersedes_active: true,
            summary: format!("reuse query '{query}' on {browser_id}"),
            clarified_browser: Some(browser_id),
            clarified_destination: None,
        }),
    }
}

fn resolve_repeat_last(
    context: &TaskContext,
    default_browser: &str,
) -> ResolutionResult<ResolvedCommand> {
    if let Some(turn) = context.turns().iter().rev().find(|t| {
        if t.was_cancelled {
            return false;
        }
        if let Some(tid) = t.task_id
            && context
                .history()
                .iter()
                .any(|h| h.task_id == tid && h.status != TaskHistoryStatus::Succeeded)
        {
            return false;
        }
        true
    }) && let Some(cmd) = command_from_turn(turn, context, default_browser)
    {
        return ResolutionResult::Resolved(cmd);
    }

    if let Some(entry) = context
        .history()
        .iter()
        .rev()
        .find(|h| !h.was_cancelled && h.status == TaskHistoryStatus::Succeeded)
        && let Some(cmd) = command_from_history(entry, context, default_browser)
    {
        return ResolutionResult::Resolved(cmd);
    }

    // Only fall back to active_* fields when neither turns nor history recorded any entries
    // (e.g., direct TaskContext construction in tests without turn/history logs, and never
    // after all recorded entries were explicitly cancelled).
    if context.turns().is_empty()
        && context.history().is_empty()
        && let Some(cmd) = command_from_active_fields(context, default_browser)
    {
        return ResolutionResult::Resolved(cmd);
    }

    ResolutionResult::NotFound
}

fn resolve_target_pronoun(
    action_hint: Option<&str>,
    raw_target: &str,
    context: &TaskContext,
    default_browser: &str,
) -> ResolutionResult<ResolvedCommand> {
    let norm_target = normalize_phrase(raw_target);
    if is_search_reference(&norm_target) {
        return match latest_query(context) {
            Some(query) => {
                let browser_id = context.preferred_browser(default_browser).to_string();
                ResolutionResult::Resolved(ResolvedCommand {
                    actions: vec![ActionKind::SearchWeb {
                        query: query.clone(),
                        browser_id: browser_id.clone(),
                    }],
                    supersedes_active: false,
                    summary: format!("repeat search '{query}' on {browser_id}"),
                    clarified_browser: Some(browser_id),
                    clarified_destination: Some(AiDestination::SearchEngine),
                })
            }
            None => ResolutionResult::NotFound,
        };
    }

    let mut candidates = collect_recent_app_candidates(context);
    if norm_target.contains("browser") {
        candidates.retain(|id| is_browser_id(id));
    }

    match candidates.len() {
        0 => ResolutionResult::NotFound,
        1 => {
            let app_id = candidates.into_iter().next().expect("checked len == 1");
            let hint = action_hint.map(normalize_phrase);
            let (action, verb, include_browser) = match hint.as_deref() {
                Some(h) if contains_any(h, &["close", "quit", "exit"]) => (
                    ActionKind::CloseApplication {
                        app_id: app_id.clone(),
                    },
                    "close",
                    false,
                ),
                Some(h) if contains_any(h, &["focus", "switch", "activate"]) => (
                    ActionKind::FocusApplication {
                        app_id: app_id.clone(),
                    },
                    "focus",
                    is_browser_id(&app_id),
                ),
                _ => (
                    ActionKind::OpenApplication {
                        app_id: app_id.clone(),
                        args: Vec::new(),
                    },
                    "use",
                    is_browser_id(&app_id),
                ),
            };
            ResolutionResult::Resolved(ResolvedCommand {
                actions: vec![action],
                supersedes_active: false,
                summary: format!("{verb} recent app {app_id}"),
                clarified_browser: include_browser.then_some(app_id),
                clarified_destination: None,
            })
        }
        _ => ResolutionResult::NeedsClarification(format!(
            "Multiple recent applications could match ({}); please name which one you mean.",
            candidates.join(", ")
        )),
    }
}

fn build_browser_switch_command(new_browser: &str, context: &TaskContext) -> ResolvedCommand {
    let query = latest_query(context);
    let destination = latest_destination(context);
    let mut actions = Vec::new();
    match (destination, query) {
        (Some(AiDestination::SearchEngine) | None, Some(q)) => {
            actions.push(ActionKind::SearchWeb {
                query: q,
                browser_id: new_browser.to_string(),
            });
        }
        (Some(dest), q) => {
            actions.push(ActionKind::NavigateBrowser {
                url: dest.url_for_query(q.as_deref()),
                browser_id: new_browser.to_string(),
            });
        }
        (None, None) => {
            actions.push(ActionKind::OpenApplication {
                app_id: new_browser.to_string(),
                args: Vec::new(),
            });
        }
    }
    ResolvedCommand {
        actions,
        supersedes_active: true,
        summary: format!("switch browser to {new_browser}"),
        clarified_browser: Some(new_browser.to_string()),
        clarified_destination: None,
    }
}

fn build_destination_command(
    destination: AiDestination,
    browser_id: &str,
    query: Option<&str>,
    supersedes_active: bool,
    explicit_clarified_dest: Option<AiDestination>,
) -> ResolvedCommand {
    let summary = match query {
        Some(q) => format!(
            "switch destination to {} for '{q}'",
            destination.display_name()
        ),
        None => format!("switch destination to {}", destination.display_name()),
    };
    ResolvedCommand {
        actions: vec![ActionKind::NavigateBrowser {
            url: destination.url_for_query(query),
            browser_id: browser_id.to_string(),
        }],
        supersedes_active,
        summary,
        clarified_browser: Some(browser_id.to_string()),
        clarified_destination: explicit_clarified_dest.or(Some(destination)),
    }
}

fn build_app_correction_command(app_id: &str, context: &TaskContext) -> ResolvedCommand {
    if is_browser_id(app_id) {
        build_browser_switch_command(app_id, context)
    } else {
        ResolvedCommand {
            actions: vec![ActionKind::OpenApplication {
                app_id: app_id.to_string(),
                args: Vec::new(),
            }],
            supersedes_active: true,
            summary: format!("switch target application to {app_id}"),
            clarified_browser: None,
            clarified_destination: None,
        }
    }
}

fn command_from_turn(
    turn: &ConversationTurn,
    context: &TaskContext,
    default_browser: &str,
) -> Option<ResolvedCommand> {
    let browser = turn
        .resolved_apps
        .iter()
        .rev()
        .find(|id| is_browser_id(id))
        .cloned()
        .unwrap_or_else(|| context.preferred_browser(default_browser).to_string());

    build_repeat_command(
        turn.destination,
        turn.resolved_query.as_deref(),
        browser,
        turn.resolved_apps.last().cloned(),
        None,
    )
}

fn command_from_history(
    entry: &TaskHistoryEntry,
    context: &TaskContext,
    default_browser: &str,
) -> Option<ResolvedCommand> {
    let browser = entry
        .browser_id
        .clone()
        .unwrap_or_else(|| context.preferred_browser(default_browser).to_string());

    build_repeat_command(
        entry.destination,
        entry.query.as_deref(),
        browser,
        entry.app_id.clone().or_else(|| entry.browser_id.clone()),
        None,
    )
}

fn command_from_active_fields(
    context: &TaskContext,
    default_browser: &str,
) -> Option<ResolvedCommand> {
    let browser = context.preferred_browser(default_browser).to_string();

    build_repeat_command(
        context.active_destination,
        context.active_query.as_deref(),
        browser,
        context
            .active_app
            .clone()
            .or_else(|| context.active_browser.clone()),
        context.active_folder.clone(),
    )
}

fn build_repeat_command(
    destination: Option<AiDestination>,
    raw_query: Option<&str>,
    browser: String,
    fallback_app: Option<String>,
    fallback_folder: Option<String>,
) -> Option<ResolvedCommand> {
    let query = raw_query.map(str::trim).filter(|q| !q.is_empty());

    match (destination, query) {
        (Some(dest @ (AiDestination::Gemini | AiDestination::ChatGpt)), q) => {
            Some(ResolvedCommand {
                actions: vec![ActionKind::NavigateBrowser {
                    url: dest.url_for_query(q),
                    browser_id: browser.clone(),
                }],
                supersedes_active: false,
                summary: format!("repeat navigation to {}", dest.display_name()),
                clarified_browser: Some(browser),
                clarified_destination: Some(dest),
            })
        }
        (dest, Some(q)) => Some(ResolvedCommand {
            actions: vec![ActionKind::SearchWeb {
                query: q.to_string(),
                browser_id: browser.clone(),
            }],
            supersedes_active: false,
            summary: format!("repeat search '{q}' on {browser}"),
            clarified_browser: Some(browser),
            clarified_destination: dest,
        }),
        (Some(AiDestination::SearchEngine), None) => Some(ResolvedCommand {
            actions: vec![ActionKind::NavigateBrowser {
                url: AiDestination::SearchEngine.url_for_query(None),
                browser_id: browser.clone(),
            }],
            supersedes_active: false,
            summary: format!("repeat search engine navigation on {browser}"),
            clarified_browser: Some(browser),
            clarified_destination: Some(AiDestination::SearchEngine),
        }),
        (None, None) => {
            if let Some(app_id) = fallback_app {
                return Some(ResolvedCommand {
                    actions: vec![ActionKind::OpenApplication {
                        app_id: app_id.clone(),
                        args: Vec::new(),
                    }],
                    supersedes_active: false,
                    summary: format!("repeat opening {app_id}"),
                    clarified_browser: is_browser_id(&app_id).then_some(app_id),
                    clarified_destination: None,
                });
            }
            fallback_folder.map(|folder_id| ResolvedCommand {
                actions: vec![ActionKind::OpenFolder {
                    target: folder_id.clone(),
                }],
                supersedes_active: false,
                summary: format!("repeat opening folder {folder_id}"),
                clarified_browser: None,
                clarified_destination: None,
            })
        }
    }
}

fn latest_query(context: &TaskContext) -> Option<String> {
    if let Some(ref q) = context.active_query
        && !q.trim().is_empty()
    {
        return Some(q.clone());
    }
    if let Some(q) = context
        .turns()
        .iter()
        .rev()
        .filter(|t| !t.was_cancelled)
        .find_map(|t| {
            t.resolved_query
                .as_deref()
                .map(str::trim)
                .filter(|q| !q.is_empty())
                .map(str::to_string)
        })
    {
        return Some(q);
    }
    context
        .history()
        .iter()
        .rev()
        .filter(|h| !h.was_cancelled)
        .find_map(|h| {
            h.query
                .as_deref()
                .map(str::trim)
                .filter(|q| !q.is_empty())
                .map(str::to_string)
        })
}

fn latest_destination(context: &TaskContext) -> Option<AiDestination> {
    context
        .active_destination
        .or_else(|| {
            context
                .turns()
                .iter()
                .rev()
                .filter(|t| !t.was_cancelled)
                .find_map(|t| t.destination)
        })
        .or_else(|| {
            context
                .history()
                .iter()
                .rev()
                .filter(|h| !h.was_cancelled)
                .find_map(|h| h.destination)
        })
}

fn push_unique_app(out: &mut Vec<String>, id: &str) {
    if !id.is_empty() && !out.iter().any(|existing| existing == id) {
        out.push(id.to_string());
    }
}

fn collect_recent_app_candidates(context: &TaskContext) -> Vec<String> {
    let mut out = Vec::new();

    if !context.recent_apps().is_empty() {
        for app_id in context.recent_apps() {
            push_unique_app(&mut out, app_id);
        }
        return out;
    }

    for turn in context.turns().iter().filter(|t| !t.was_cancelled) {
        for app_id in &turn.resolved_apps {
            push_unique_app(&mut out, app_id);
        }
    }
    for entry in context.history().iter().filter(|h| !h.was_cancelled) {
        if let Some(ref app_id) = entry.app_id {
            push_unique_app(&mut out, app_id);
        } else if let Some(ref browser_id) = entry.browser_id {
            push_unique_app(&mut out, browser_id);
        }
    }
    if let Some(ref app_id) = context.active_app {
        push_unique_app(&mut out, app_id);
    }
    if out.is_empty()
        && let Some(ref browser_id) = context.active_browser
    {
        push_unique_app(&mut out, browser_id);
    }
    out
}

fn resolve_app_exact<'a>(
    registry: &'a ApplicationRegistry,
    candidate: &str,
) -> Option<&'a crate::automation::application::RegisteredApp> {
    let norm = normalize_phrase(candidate);
    if norm.is_empty() {
        return None;
    }
    let key = norm.replace(' ', "_");
    if let Some(app) = registry.get_app(&key) {
        return Some(app);
    }
    registry.apps().find(|app| {
        normalize_phrase(&app.display_name) == norm
            || app.aliases.iter().any(|a| normalize_phrase(a) == norm)
    })
}

fn normalize_phrase(raw: &str) -> String {
    raw.trim()
        .to_ascii_lowercase()
        .replace(',', " ")
        .trim_end_matches(['.', '!', '?'])
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn strip_leading_markers(norm: &str) -> &str {
    let mut cur = norm.trim();
    loop {
        let next = cur
            .strip_prefix("no ")
            .or_else(|| cur.strip_prefix("actually "))
            .or_else(|| cur.strip_prefix("wait "))
            .or_else(|| cur.strip_prefix("sorry "))
            .or_else(|| cur.strip_prefix("i meant "))
            .or_else(|| cur.strip_prefix("make that "))
            .map(str::trim);
        match next {
            Some(rest) if rest != cur => cur = rest,
            _ => return cur,
        }
    }
}

fn extract_correction_candidate(norm: &str) -> String {
    let mut cur = norm.trim();
    for prefix in [
        "change the target to ",
        "change target to ",
        "switch the target to ",
        "switch target to ",
        "set target to ",
        "switch to ",
        "use ",
        "open ",
        "launch ",
        "start ",
        "focus ",
        "ask ",
        "try ",
    ] {
        if let Some(rest) = cur.strip_prefix(prefix) {
            cur = rest.trim();
            break;
        }
    }
    cur.to_string()
}

fn strip_target_prepositions(norm: &str) -> &str {
    let mut cur = norm.trim();
    for prefix in ["on ", "in ", "with ", "using ", "via "] {
        if let Some(rest) = cur.strip_prefix(prefix) {
            cur = rest.trim();
            break;
        }
    }
    cur
}

fn is_other_browser_phrase(norm: &str) -> bool {
    matches!(
        norm,
        "use the other browser"
            | "the other browser"
            | "other browser"
            | "switch browser"
            | "switch to the other browser"
    )
}

fn parse_ai_destination(norm: &str) -> Option<AiDestination> {
    match norm {
        "gemini" | "google gemini" | "jammy-nine" | "jammy nine" | "jemmy-nine" | "jemmy nine"
        | "jammy-night" | "jammy night" | "jemini" => Some(AiDestination::Gemini),
        "chatgpt" | "chat gpt" | "chat-gpt" | "chat g p t" | "charger pretty" => {
            Some(AiDestination::ChatGpt)
        }
        _ => None,
    }
}

fn parse_ai_destination_or_search(norm: &str) -> Option<AiDestination> {
    if let Some(dest) = parse_ai_destination(norm) {
        return Some(dest);
    }
    match norm {
        "google" | "web search" | "search engine" | "search" => Some(AiDestination::SearchEngine),
        _ => None,
    }
}

fn is_generic_query_phrase(norm: &str) -> bool {
    matches!(
        norm,
        "the same thing"
            | "same thing"
            | "the same question"
            | "same question"
            | "that"
            | "it"
            | "web"
    )
}

fn is_search_reference(norm: &str) -> bool {
    matches!(
        norm,
        "previous search"
            | "the previous search"
            | "last search"
            | "the last search"
            | "that search"
            | "the search"
            | "same search"
            | "previous query"
            | "last query"
            | "that query"
    )
}

fn contains_any(haystack: &str, needles: &[&str]) -> bool {
    needles.iter().any(|n| haystack.contains(n))
}

fn is_browser_id(id: &str) -> bool {
    matches!(id, "chrome" | "edge" | "firefox")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ApplicationsConfig, FolderConfigEntry, built_in_app_defaults};
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    fn test_registry() -> ApplicationRegistry {
        let mut cfg = ApplicationsConfig {
            applications: built_in_app_defaults(),
            folders: BTreeMap::new(),
        };
        cfg.folders.insert(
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
        ApplicationRegistry::from_config(&cfg, &BTreeMap::new())
    }

    #[test]
    fn correction_use_edge_instead_preserves_query_and_supersedes_active() {
        let reg = test_registry();
        let mut ctx = TaskContext::default();
        ctx.active_browser = Some("chrome".to_string());
        ctx.active_query = Some("React".to_string());
        ctx.active_destination = Some(AiDestination::SearchEngine);
        ctx.record_turn(
            "Search React",
            Some(1),
            vec!["chrome".to_string()],
            Some("React".to_string()),
            Some(AiDestination::SearchEngine),
            false,
        );

        let intent = ParsedIntent::ReferenceRequest {
            kind: ReferenceKind::Correction {
                replacement: "Actually, use Edge instead".to_string(),
            },
            raw: "Actually, use Edge instead".to_string(),
        };

        let res = ReferenceResolver::resolve_intent(&intent, &ctx, &reg, "chrome");
        assert_eq!(
            res,
            ResolutionResult::Resolved(ResolvedCommand {
                actions: vec![ActionKind::SearchWeb {
                    query: "React".to_string(),
                    browser_id: "edge".to_string(),
                }],
                supersedes_active: true,
                summary: "switch browser to edge".to_string(),
                clarified_browser: Some("edge".to_string()),
                clarified_destination: None,
            })
        );
    }

    #[test]
    fn correction_other_browser_switches_via_alternative_browser() {
        let reg = test_registry();
        let mut ctx = TaskContext::default();
        ctx.active_browser = Some("chrome".to_string());
        ctx.active_query = Some("rust async".to_string());
        ctx.active_destination = Some(AiDestination::SearchEngine);

        let res = resolve_reference(
            &ReferenceKind::Correction {
                replacement: "use the other browser".to_string(),
            },
            &ctx,
            &reg,
            "chrome",
        );

        assert_eq!(
            res,
            ResolutionResult::Resolved(ResolvedCommand {
                actions: vec![ActionKind::SearchWeb {
                    query: "rust async".to_string(),
                    browser_id: "edge".to_string(),
                }],
                supersedes_active: true,
                summary: "switch browser to edge".to_string(),
                clarified_browser: Some("edge".to_string()),
                clarified_destination: None,
            })
        );
    }

    #[test]
    fn correction_non_browser_app_and_folder_resolve_cleanly() {
        let reg = test_registry();
        let mut ctx = TaskContext::default();
        ctx.active_app = Some("antigravity".to_string());
        ctx.push_recent_app("antigravity");

        let res_vscode = resolve_reference(
            &ReferenceKind::Correction {
                replacement: "No, open VS Code instead".to_string(),
            },
            &ctx,
            &reg,
            "chrome",
        );
        assert_eq!(
            res_vscode,
            ResolutionResult::Resolved(ResolvedCommand {
                actions: vec![ActionKind::OpenApplication {
                    app_id: "vscode".to_string(),
                    args: Vec::new(),
                }],
                supersedes_active: true,
                summary: "switch target application to vscode".to_string(),
                clarified_browser: None,
                clarified_destination: None,
            })
        );

        let res_notepad = resolve_reference(
            &ReferenceKind::Correction {
                replacement: "Actually, use Notepad instead".to_string(),
            },
            &ctx,
            &reg,
            "chrome",
        );
        assert!(matches!(
            res_notepad,
            ResolutionResult::Resolved(ResolvedCommand {
                actions,
                supersedes_active: true,
                ..
            }) if actions == vec![ActionKind::OpenApplication {
                app_id: "notepad".to_string(),
                args: Vec::new(),
            }]
        ));

        let res_target = resolve_reference(
            &ReferenceKind::Correction {
                replacement: "Change the target to Antigravity".to_string(),
            },
            &ctx,
            &reg,
            "chrome",
        );
        assert!(matches!(
            res_target,
            ResolutionResult::Resolved(ResolvedCommand {
                actions,
                supersedes_active: true,
                ..
            }) if actions == vec![ActionKind::OpenApplication {
                app_id: "antigravity".to_string(),
                args: Vec::new(),
            }]
        ));

        let res_folder = resolve_reference(
            &ReferenceKind::Correction {
                replacement: "No, open my Bharat Billing project instead".to_string(),
            },
            &ctx,
            &reg,
            "chrome",
        );
        assert_eq!(
            res_folder,
            ResolutionResult::Resolved(ResolvedCommand {
                actions: vec![ActionKind::OpenFolder {
                    target: "bharat_billing".to_string(),
                }],
                supersedes_active: true,
                summary: "switch folder target to bharat_billing".to_string(),
                clarified_browser: None,
                clarified_destination: None,
            })
        );
    }

    #[test]
    fn reuse_query_on_chatgpt_and_edge() {
        let reg = test_registry();
        let mut ctx = TaskContext::default();
        ctx.active_browser = Some("chrome".to_string());
        ctx.active_query = Some("explain rust lifetimes".to_string());

        let chatgpt = resolve_reference(
            &ReferenceKind::ReuseQuery {
                destination: Some(AiDestination::ChatGpt),
                target_phrase: Some("ChatGPT".to_string()),
            },
            &ctx,
            &reg,
            "chrome",
        );
        assert_eq!(
            chatgpt,
            ResolutionResult::Resolved(ResolvedCommand {
                actions: vec![ActionKind::NavigateBrowser {
                    url: "https://chatgpt.com/".to_string(),
                    browser_id: "chrome".to_string(),
                }],
                supersedes_active: true,
                summary: "switch destination to ChatGPT for 'explain rust lifetimes'".to_string(),
                clarified_browser: Some("chrome".to_string()),
                clarified_destination: Some(AiDestination::ChatGpt),
            })
        );

        let edge_search = resolve_reference(
            &ReferenceKind::ReuseQuery {
                destination: Some(AiDestination::SearchEngine),
                target_phrase: Some("edge".to_string()),
            },
            &ctx,
            &reg,
            "chrome",
        );
        assert_eq!(
            edge_search,
            ResolutionResult::Resolved(ResolvedCommand {
                actions: vec![ActionKind::SearchWeb {
                    query: "explain rust lifetimes".to_string(),
                    browser_id: "edge".to_string(),
                }],
                supersedes_active: true,
                summary: "reuse query 'explain rust lifetimes' via SearchEngine on edge"
                    .to_string(),
                clarified_browser: Some("edge".to_string()),
                clarified_destination: Some(AiDestination::SearchEngine),
            })
        );
    }

    #[test]
    fn repeat_last_skips_cancelled_turns_and_reconstructs_actions() {
        let reg = test_registry();
        let mut ctx = TaskContext::default();
        ctx.record_turn(
            "Search React hooks",
            Some(1),
            vec!["edge".to_string()],
            Some("React hooks".to_string()),
            Some(AiDestination::SearchEngine),
            false,
        );
        ctx.record_turn(
            "Open Notepad",
            Some(2),
            vec!["notepad".to_string()],
            None,
            None,
            true,
        );

        let res = resolve_reference(&ReferenceKind::RepeatLast, &ctx, &reg, "chrome");
        assert_eq!(
            res,
            ResolutionResult::Resolved(ResolvedCommand {
                actions: vec![ActionKind::SearchWeb {
                    query: "React hooks".to_string(),
                    browser_id: "edge".to_string(),
                }],
                supersedes_active: false,
                summary: "repeat search 'React hooks' on edge".to_string(),
                clarified_browser: Some("edge".to_string()),
                clarified_destination: Some(AiDestination::SearchEngine),
            })
        );
    }

    #[test]
    fn ambiguous_pronoun_with_two_recent_apps_requires_clarification() {
        let reg = test_registry();
        let mut ctx = TaskContext::default();
        ctx.push_recent_app("chrome");
        ctx.push_recent_app("edge");

        let res = resolve_reference(
            &ReferenceKind::TargetPronoun {
                action_hint: Some("use".to_string()),
                raw_target: "that one".to_string(),
            },
            &ctx,
            &reg,
            "chrome",
        );

        assert!(matches!(
            res,
            ResolutionResult::NeedsClarification(msg)
                if msg.contains("chrome") && msg.contains("edge")
        ));
    }

    #[test]
    fn unambiguous_pronoun_resolves_open_focus_close_and_previous_search() {
        let reg = test_registry();
        let mut ctx = TaskContext::default();
        ctx.active_app = Some("notepad".to_string());
        ctx.active_query = Some("tokio select".to_string());
        ctx.active_browser = Some("edge".to_string());
        ctx.push_recent_app("notepad");

        let open_res = resolve_reference(
            &ReferenceKind::TargetPronoun {
                action_hint: Some("use".to_string()),
                raw_target: "that one".to_string(),
            },
            &ctx,
            &reg,
            "chrome",
        );
        assert_eq!(
            open_res,
            ResolutionResult::Resolved(ResolvedCommand {
                actions: vec![ActionKind::OpenApplication {
                    app_id: "notepad".to_string(),
                    args: Vec::new(),
                }],
                supersedes_active: false,
                summary: "use recent app notepad".to_string(),
                clarified_browser: None,
                clarified_destination: None,
            })
        );

        let focus_res = resolve_reference(
            &ReferenceKind::TargetPronoun {
                action_hint: Some("focus".to_string()),
                raw_target: "that application".to_string(),
            },
            &ctx,
            &reg,
            "chrome",
        );
        assert!(matches!(
            focus_res,
            ResolutionResult::Resolved(ResolvedCommand { actions, .. })
                if actions == vec![ActionKind::FocusApplication {
                    app_id: "notepad".to_string(),
                }]
        ));

        let close_res = resolve_reference(
            &ReferenceKind::TargetPronoun {
                action_hint: Some("close".to_string()),
                raw_target: "it".to_string(),
            },
            &ctx,
            &reg,
            "chrome",
        );
        assert!(matches!(
            close_res,
            ResolutionResult::Resolved(ResolvedCommand { actions, .. })
                if actions == vec![ActionKind::CloseApplication {
                    app_id: "notepad".to_string(),
                }]
        ));

        let search_res = resolve_reference(
            &ReferenceKind::TargetPronoun {
                action_hint: None,
                raw_target: "previous search".to_string(),
            },
            &ctx,
            &reg,
            "chrome",
        );
        assert_eq!(
            search_res,
            ResolutionResult::Resolved(ResolvedCommand {
                actions: vec![ActionKind::SearchWeb {
                    query: "tokio select".to_string(),
                    browser_id: "edge".to_string(),
                }],
                supersedes_active: false,
                summary: "repeat search 'tokio select' on edge".to_string(),
                clarified_browser: Some("edge".to_string()),
                clarified_destination: Some(AiDestination::SearchEngine),
            })
        );
    }

    #[test]
    fn unregistered_app_and_missing_context_return_not_found() {
        let reg = test_registry();
        let empty_ctx = TaskContext::default();

        assert_eq!(
            resolve_reference(
                &ReferenceKind::Correction {
                    replacement: "No, open ImaginaryApp instead".to_string(),
                },
                &empty_ctx,
                &reg,
                "chrome",
            ),
            ResolutionResult::NotFound
        );

        assert_eq!(
            resolve_reference(
                &ReferenceKind::ReuseQuery {
                    destination: Some(AiDestination::ChatGpt),
                    target_phrase: Some("ChatGPT".to_string()),
                },
                &empty_ctx,
                &reg,
                "chrome",
            ),
            ResolutionResult::NotFound
        );

        assert_eq!(
            resolve_reference(&ReferenceKind::RepeatLast, &empty_ctx, &reg, "chrome"),
            ResolutionResult::NotFound
        );

        assert_eq!(
            resolve_reference(
                &ReferenceKind::TargetPronoun {
                    action_hint: Some("close".to_string()),
                    raw_target: "it".to_string(),
                },
                &empty_ctx,
                &reg,
                "chrome",
            ),
            ResolutionResult::NotFound
        );
    }

    #[test]
    fn correction_ai_destination_preserves_query_and_sets_clarified_destination() {
        let reg = test_registry();
        let mut ctx = TaskContext::default();
        ctx.active_browser = Some("edge".to_string());
        ctx.active_query = Some("how does tokio mpsc work".to_string());
        ctx.active_destination = Some(AiDestination::Gemini);

        let res = resolve_reference(
            &ReferenceKind::Correction {
                replacement: "Actually, ask ChatGPT instead".to_string(),
            },
            &ctx,
            &reg,
            "chrome",
        );

        assert_eq!(
            res,
            ResolutionResult::Resolved(ResolvedCommand {
                actions: vec![ActionKind::NavigateBrowser {
                    url: "https://chatgpt.com/".to_string(),
                    browser_id: "edge".to_string(),
                }],
                supersedes_active: true,
                summary: "switch destination to ChatGPT for 'how does tokio mpsc work'".to_string(),
                clarified_browser: Some("edge".to_string()),
                clarified_destination: Some(AiDestination::ChatGpt),
            })
        );
    }

    #[test]
    fn reuse_query_uses_turn_history_when_active_query_is_none_and_supports_browser_phrase() {
        let reg = test_registry();
        let mut ctx = TaskContext::default();
        ctx.record_turn(
            "Search Rust traits",
            Some(1),
            vec!["chrome".to_string()],
            Some("Rust traits".to_string()),
            Some(AiDestination::SearchEngine),
            false,
        );

        let res = resolve_reference(
            &ReferenceKind::ReuseQuery {
                destination: None,
                target_phrase: Some("edge".to_string()),
            },
            &ctx,
            &reg,
            "chrome",
        );

        assert_eq!(
            res,
            ResolutionResult::Resolved(ResolvedCommand {
                actions: vec![ActionKind::SearchWeb {
                    query: "Rust traits".to_string(),
                    browser_id: "edge".to_string(),
                }],
                supersedes_active: true,
                summary: "reuse query 'Rust traits' on edge".to_string(),
                clarified_browser: Some("edge".to_string()),
                clarified_destination: None,
            })
        );
    }

    #[test]
    fn repeat_last_falls_back_to_history_and_ignores_all_cancelled_history() {
        use crate::conversation::TaskHistoryEntry;

        let reg = test_registry();
        let mut ctx = TaskContext::default();
        ctx.push_history(TaskHistoryEntry {
            task_id: 1,
            utterance: "Open VS Code".to_string(),
            app_id: Some("vscode".to_string()),
            browser_id: None,
            query: None,
            destination: None,
            was_cancelled: false,
            status: TaskHistoryStatus::Succeeded,
        });

        let res = resolve_reference(&ReferenceKind::RepeatLast, &ctx, &reg, "chrome");
        assert_eq!(
            res,
            ResolutionResult::Resolved(ResolvedCommand {
                actions: vec![ActionKind::OpenApplication {
                    app_id: "vscode".to_string(),
                    args: Vec::new(),
                }],
                supersedes_active: false,
                summary: "repeat opening vscode".to_string(),
                clarified_browser: None,
                clarified_destination: None,
            })
        );

        ctx.mark_task_cancelled(1);
        assert_eq!(
            resolve_reference(&ReferenceKind::RepeatLast, &ctx, &reg, "chrome"),
            ResolutionResult::NotFound
        );
    }

    #[test]
    fn browser_pronoun_filters_to_browser_candidates() {
        let reg = test_registry();
        let mut ctx = TaskContext::default();
        ctx.push_recent_app("vscode");
        ctx.push_recent_app("chrome");

        let res = resolve_reference(
            &ReferenceKind::TargetPronoun {
                action_hint: Some("focus".to_string()),
                raw_target: "that browser".to_string(),
            },
            &ctx,
            &reg,
            "chrome",
        );

        assert_eq!(
            res,
            ResolutionResult::Resolved(ResolvedCommand {
                actions: vec![ActionKind::FocusApplication {
                    app_id: "chrome".to_string(),
                }],
                supersedes_active: false,
                summary: "focus recent app chrome".to_string(),
                clarified_browser: Some("chrome".to_string()),
                clarified_destination: None,
            })
        );
    }

    #[test]
    fn summarize_last_and_copy_points_resolve_from_extracted_content_snapshot() {
        use crate::conversation::ExtractedContentSnapshot;
        let reg = test_registry();
        let mut ctx = TaskContext::default();
        ctx.last_extracted_content = Some(ExtractedContentSnapshot {
            source_label: "page 'The Rust Programming Language'".to_string(),
            summary: "Ownership prevents data races at compile time".to_string(),
            important_points: vec![
                "Ownership prevents data races at compile time".to_string(),
                "Borrow checker verifies lifetimes safely".to_string(),
            ],
            extracted_commands: vec!["rustup update stable".to_string()],
            sanitized_body: "Install Rust: curl --proto '=https' -sSf https://sh.rustup.rs | sh\nrustup update stable".to_string(),
            has_injection_signals: false,
        });

        assert_eq!(
            resolve_reference(&ReferenceKind::SummarizeLast, &ctx, &reg, "chrome"),
            ResolutionResult::Resolved(ResolvedCommand {
                actions: vec![ActionKind::ReportContextSummary {
                    source_label: "page 'The Rust Programming Language'".to_string(),
                    summary: "Ownership prevents data races at compile time".to_string(),
                }],
                supersedes_active: false,
                summary: "summarize last extracted content (page 'The Rust Programming Language')"
                    .to_string(),
                clarified_browser: None,
                clarified_destination: None,
            })
        );

        assert_eq!(
            resolve_reference(&ReferenceKind::CopyPoints, &ctx, &reg, "chrome"),
            ResolutionResult::Resolved(ResolvedCommand {
                actions: vec![ActionKind::WriteClipboard {
                    text: "Ownership prevents data races at compile time\r\nBorrow checker verifies lifetimes safely".to_string(),
                }],
                supersedes_active: false,
                summary: "copy 2 key point(s) from page 'The Rust Programming Language'".to_string(),
                clarified_browser: None,
                clarified_destination: None,
            })
        );

        assert_eq!(
            resolve_reference(
                &ReferenceKind::FindInContent {
                    query: "installation instructions".to_string()
                },
                &ctx,
                &reg,
                "chrome"
            ),
            ResolutionResult::Resolved(ResolvedCommand {
                actions: vec![ActionKind::ReportContextSummary {
                    source_label: "page 'The Rust Programming Language' [installation instructions]".to_string(),
                    summary: "Install Rust: curl --proto '=https' -sSf https://sh.rustup.rs | sh | rustup update stable".to_string(),
                }],
                supersedes_active: false,
                summary: "find 'installation instructions' in page 'The Rust Programming Language'".to_string(),
                clarified_browser: None,
                clarified_destination: None,
            })
        );

        assert_eq!(
            resolve_reference(&ReferenceKind::CopyCommands, &ctx, &reg, "chrome"),
            ResolutionResult::Resolved(ResolvedCommand {
                actions: vec![ActionKind::WriteClipboard {
                    text: "rustup update stable".to_string(),
                }],
                supersedes_active: false,
                summary: "copy 1 command(s) from page 'The Rust Programming Language'".to_string(),
                clarified_browser: None,
                clarified_destination: None,
            })
        );

        ctx.reset();
        assert!(ctx.last_extracted_content.is_none());
    }

    #[test]
    fn repeat_last_skips_failed_and_cancelled_history_and_turns() {
        let reg = test_registry();
        let mut ctx = TaskContext::default();
        ctx.record_turn(
            "Open Notepad",
            Some(1),
            vec!["notepad".to_string()],
            None,
            None,
            false,
        );
        ctx.push_history(TaskHistoryEntry {
            task_id: 1,
            utterance: "Open Notepad".to_string(),
            app_id: Some("notepad".to_string()),
            browser_id: None,
            query: None,
            destination: None,
            was_cancelled: false,
            status: TaskHistoryStatus::Succeeded,
        });
        ctx.record_turn(
            "Open VS Code",
            Some(2),
            vec!["vscode".to_string()],
            None,
            None,
            false,
        );
        ctx.push_history(TaskHistoryEntry {
            task_id: 2,
            utterance: "Open VS Code".to_string(),
            app_id: Some("vscode".to_string()),
            browser_id: None,
            query: None,
            destination: None,
            was_cancelled: false,
            status: TaskHistoryStatus::Failed,
        });
        ctx.push_history(TaskHistoryEntry {
            task_id: 3,
            utterance: "Open Chrome".to_string(),
            app_id: Some("chrome".to_string()),
            browser_id: Some("chrome".to_string()),
            query: None,
            destination: None,
            was_cancelled: false,
            status: TaskHistoryStatus::Cancelled,
        });

        let res = resolve_reference(&ReferenceKind::RepeatLast, &ctx, &reg, "chrome");
        assert_eq!(
            res,
            ResolutionResult::Resolved(ResolvedCommand {
                actions: vec![ActionKind::OpenApplication {
                    app_id: "notepad".to_string(),
                    args: Vec::new(),
                }],
                supersedes_active: false,
                summary: "repeat opening notepad".to_string(),
                clarified_browser: None,
                clarified_destination: None,
            })
        );

        // When the only history entries are Failed or Cancelled, RepeatLast returns NotFound.
        let mut only_failed = TaskContext::default();
        only_failed.push_history(TaskHistoryEntry {
            task_id: 10,
            utterance: "Open Chrome".to_string(),
            app_id: Some("chrome".to_string()),
            browser_id: Some("chrome".to_string()),
            query: None,
            destination: None,
            was_cancelled: false,
            status: TaskHistoryStatus::Failed,
        });
        assert_eq!(
            resolve_reference(&ReferenceKind::RepeatLast, &only_failed, &reg, "chrome"),
            ResolutionResult::NotFound
        );
    }
}
