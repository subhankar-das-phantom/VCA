use crate::automation::application::ApplicationRegistry;
use crate::conversation::{AiDestination, TaskContext};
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
                let mut actions = Vec::new();
                match (context.active_destination, context.active_query.clone()) {
                    (Some(AiDestination::SearchEngine) | None, Some(query)) => {
                        actions.push(ActionKind::SearchWeb {
                            query,
                            browser_id: new_browser.clone(),
                        });
                    }
                    (Some(dest), _) => {
                        actions.push(ActionKind::NavigateBrowser {
                            url: dest.url_for_query(context.active_query.as_deref()),
                            browser_id: new_browser.clone(),
                        });
                    }
                    (None, None) => {
                        actions.push(ActionKind::OpenApplication {
                            app_id: new_browser.clone(),
                            args: Vec::new(),
                        });
                    }
                }
                ResolutionResult::Resolved(ResolvedCommand {
                    actions,
                    supersedes_active: true,
                    summary: format!("switch browser to {new_browser}"),
                    clarified_browser: Some(new_browser.clone()),
                    clarified_destination: None,
                })
            }
            ParsedIntent::SwitchDestination { new_destination } => {
                let browser = context.preferred_browser(default_browser).to_string();
                let actions = vec![ActionKind::NavigateBrowser {
                    url: new_destination.url_for_query(context.active_query.as_deref()),
                    browser_id: browser.clone(),
                }];
                ResolutionResult::Resolved(ResolvedCommand {
                    actions,
                    supersedes_active: true,
                    summary: format!("switch destination to {}", new_destination.display_name()),
                    clarified_browser: Some(browser),
                    clarified_destination: Some(*new_destination),
                })
            }
            ParsedIntent::ReferenceRequest { kind, .. } => {
                resolve_reference_stub(kind, context, registry, default_browser)
            }
            ParsedIntent::NeedsClarification { message } => {
                ResolutionResult::NeedsClarification(message.clone())
            }
            ParsedIntent::DictationText(_)
            | ParsedIntent::ContinueLastTask
            | ParsedIntent::Unresolved { .. } => ResolutionResult::NotFound,
        }
    }
}

fn resolve_reference_stub(
    kind: &ReferenceKind,
    _context: &TaskContext,
    _registry: &ApplicationRegistry,
    _default_browser: &str,
) -> ResolutionResult<ResolvedCommand> {
    let _ = kind;
    ResolutionResult::NotFound
}
