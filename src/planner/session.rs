use crate::automation::application::ApplicationRegistry;
use crate::automation::platform::PlatformAutomation;
use crate::config::VcaConfig;
use crate::conversation::{
    AiDestination, ConversationState, ConversationStateMachine, InputTargetHint, TaskContext,
    TaskHistoryEntry,
};
use crate::execution::action::{ActionKind, TaskId};
use crate::execution::cancellation::CancellationController;
use crate::execution::engine::ExecutionEngine;
use crate::execution::result::TaskReport;
use crate::intent::{DeterministicParser, ParsedIntent};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// Top-level coordinator binding conversation state, bounded context, cancellation,
/// deterministic command routing, and the native execution engine.
pub struct VcaSession<P: PlatformAutomation> {
    pub config: VcaConfig,
    pub registry: ApplicationRegistry,
    pub state_machine: ConversationStateMachine,
    pub context: TaskContext,
    pub cancellation: CancellationController,
    pub engine: ExecutionEngine<P>,
    next_task_id: AtomicU64,
}

impl<P: PlatformAutomation> VcaSession<P> {
    pub fn new(platform: Arc<P>, config: VcaConfig, registry: ApplicationRegistry) -> Self {
        let engine = ExecutionEngine::new(platform, config.general.clone(), config.safety.clone());
        Self {
            config,
            registry,
            state_machine: ConversationStateMachine::new(),
            context: TaskContext::default(),
            cancellation: CancellationController::new(),
            engine,
            next_task_id: AtomicU64::new(1),
        }
    }

    /// Processes a resolved text utterance (from Phase 1 CLI/tests or Phase 2 STT).
    pub async fn handle_utterance(&mut self, utterance: &str) -> Result<TaskReport, String> {
        let is_dictating = self.state_machine.is_dictating();
        if !is_dictating {
            self.state_machine
                .transition(ConversationState::CommandMode);
        }

        let parsed = DeterministicParser::parse_with_dictation(
            utterance,
            is_dictating,
            &self.config.dictation,
            &self.context,
            &self.registry,
            &self.config.general.default_browser,
        );

        let task_id = TaskId(self.next_task_id.fetch_add(1, Ordering::Relaxed));

        match parsed {
            ParsedIntent::DictationText(text) => {
                let target_app = self
                    .context
                    .active_input_target
                    .as_ref()
                    .map(|t| t.app_id.clone())
                    .or_else(|| self.context.active_app.clone());
                let token = self.cancellation.begin_task(None);
                let actions = vec![ActionKind::TypeText {
                    text,
                    expected_app_id: target_app,
                }];
                let report = self
                    .engine
                    .execute_plan(task_id, actions, &self.registry, &self.cancellation, &token)
                    .await;
                // Stay in DictationMode after inserting text; never auto-submit!
                self.state_machine.enter_dictation();
                Ok(report)
            }

            ParsedIntent::Actions {
                actions,
                supersedes_active,
            } => {
                if actions
                    .iter()
                    .any(|a| matches!(a, ActionKind::CancelTask { .. }))
                {
                    let new_gen = self.cancellation.cancel_active("user stop/cancel");
                    if let Some(prev_id) = self.context.last_task_id {
                        self.context.mark_task_cancelled(prev_id);
                    }
                    self.state_machine.cancel();
                    return Ok(TaskReport {
                        task_id,
                        generation: new_gen,
                        outcomes: Vec::new(),
                        cancelled: true,
                        blocked_reason: None,
                        confirmation_prompt: None,
                    });
                }

                let token = self
                    .cancellation
                    .begin_task(supersedes_active.then_some("superseded by new command"));
                self.record_context_from_actions(task_id, utterance, &actions);
                self.execute_and_update_state(task_id, actions, &token)
                    .await
            }

            ParsedIntent::SwitchBrowser { new_browser } => {
                let token = self
                    .cancellation
                    .begin_task(Some("switched browser via correction"));
                if let Some(prev_id) = self.context.last_task_id {
                    self.context.mark_task_cancelled(prev_id);
                }

                self.context.active_browser = Some(new_browser.clone());
                self.context.active_app = Some(new_browser.clone());

                let mut actions = Vec::new();
                match (
                    self.context.active_destination,
                    self.context.active_query.clone(),
                ) {
                    (Some(AiDestination::SearchEngine) | None, Some(query)) => {
                        actions.push(ActionKind::SearchWeb {
                            query,
                            browser_id: new_browser,
                        });
                    }
                    (Some(dest), _) => {
                        actions.push(ActionKind::NavigateBrowser {
                            url: dest.url_for_query(self.context.active_query.as_deref()),
                            browser_id: new_browser,
                        });
                    }
                    (None, None) => {
                        actions.push(ActionKind::OpenApplication {
                            app_id: new_browser,
                            args: Vec::new(),
                        });
                    }
                }

                self.record_context_from_actions(task_id, utterance, &actions);
                self.execute_and_update_state(task_id, actions, &token)
                    .await
            }

            ParsedIntent::SwitchDestination { new_destination } => {
                let token = self
                    .cancellation
                    .begin_task(Some("switched AI destination via correction"));
                let browser = self
                    .context
                    .preferred_browser(&self.config.general.default_browser)
                    .to_string();
                self.context.active_destination = Some(new_destination);
                self.context.active_browser = Some(browser.clone());

                let actions = vec![ActionKind::NavigateBrowser {
                    url: new_destination.url_for_query(self.context.active_query.as_deref()),
                    browser_id: browser,
                }];
                self.record_context_from_actions(task_id, utterance, &actions);
                self.execute_and_update_state(task_id, actions, &token)
                    .await
            }

            ParsedIntent::ReferenceRequest { kind, raw } => {
                match crate::resolver::ReferenceResolver::resolve_intent(
                    &ParsedIntent::ReferenceRequest {
                        kind,
                        raw: raw.clone(),
                    },
                    &self.context,
                    &self.registry,
                    &self.config.general.default_browser,
                ) {
                    crate::resolver::ResolutionResult::Resolved(cmd) => {
                        let token = self.cancellation.begin_task(
                            cmd.supersedes_active
                                .then_some("resolved follow-up command"),
                        );
                        self.record_context_from_actions(task_id, utterance, &cmd.actions);
                        self.execute_and_update_state(task_id, cmd.actions, &token)
                            .await
                    }
                    crate::resolver::ResolutionResult::NeedsClarification(msg) => {
                        self.state_machine
                            .transition(ConversationState::WaitingForUser);
                        Err(msg)
                    }
                    crate::resolver::ResolutionResult::NotFound => {
                        self.state_machine
                            .fail(format!("unresolved reference: '{raw}'"));
                        Err(format!(
                            "Could not resolve reference in '{raw}' from context."
                        ))
                    }
                }
            }

            ParsedIntent::NeedsClarification { message } => {
                self.state_machine
                    .transition(ConversationState::WaitingForUser);
                Err(message)
            }

            ParsedIntent::ContinueLastTask => {
                if let Some(last_utterance) = self.context.interrupted_utterance.take() {
                    Box::pin(self.handle_utterance(&last_utterance)).await
                } else {
                    Err("no interrupted task available to continue".to_string())
                }
            }

            ParsedIntent::Unresolved { raw } => {
                self.state_machine
                    .fail(format!("unrecognized command: '{raw}'"));
                Err(format!(
                    "Unresolved command '{raw}'. Deterministic fast-path did not match; Phase 6 optional local reasoning is not enabled yet."
                ))
            }
        }
    }

    async fn execute_and_update_state(
        &mut self,
        task_id: TaskId,
        actions: Vec<ActionKind>,
        token: &crate::execution::cancellation::TaskToken,
    ) -> Result<TaskReport, String> {
        let wants_dictation = actions
            .iter()
            .any(|a| matches!(a, ActionKind::EnterDictation { .. }));
        let exits_dictation = actions
            .iter()
            .any(|a| matches!(a, ActionKind::ExitDictation));

        self.state_machine.transition(ConversationState::Executing);
        let report = self
            .engine
            .execute_plan(task_id, actions, &self.registry, &self.cancellation, token)
            .await;

        if report.cancelled {
            self.state_machine.cancel();
        } else if let Some(ref prompt) = report.confirmation_prompt {
            self.state_machine
                .transition(ConversationState::WaitingForUser);
            let _ = prompt;
        } else if let Some(ref blocked) = report.blocked_reason {
            self.state_machine.fail(blocked.clone());
        } else if exits_dictation {
            self.state_machine.exit_dictation();
        } else if wants_dictation {
            self.state_machine.enter_dictation();
        } else if report.outcomes.iter().all(|o| o.is_completed()) {
            self.state_machine.transition(ConversationState::Idle);
        } else if let Some(last) = report.outcomes.last() {
            self.state_machine.fail(last.message.clone());
        }

        Ok(report)
    }

    fn record_context_from_actions(
        &mut self,
        task_id: TaskId,
        utterance: &str,
        actions: &[ActionKind],
    ) {
        let mut entry = TaskHistoryEntry {
            task_id: task_id.0,
            utterance: utterance.to_string(),
            app_id: None,
            browser_id: None,
            query: None,
            destination: None,
            was_cancelled: false,
        };

        for act in actions {
            match act {
                ActionKind::OpenApplication { app_id, .. }
                | ActionKind::FocusApplication { app_id } => {
                    self.context.active_app = Some(app_id.clone());
                    self.context.active_input_target = Some(InputTargetHint {
                        app_id: app_id.clone(),
                        window_title_hint: None,
                        hwnd_raw: None,
                    });
                    entry.app_id = Some(app_id.clone());
                    if matches!(app_id.as_str(), "chrome" | "edge" | "firefox") {
                        self.context.active_browser = Some(app_id.clone());
                        entry.browser_id = Some(app_id.clone());
                    }
                }
                ActionKind::OpenFolder { target } => {
                    self.context.active_folder = Some(target.clone());
                }
                ActionKind::SearchWeb { query, browser_id } => {
                    self.context.active_query = Some(query.clone());
                    self.context.active_browser = Some(browser_id.clone());
                    self.context.active_destination = Some(AiDestination::SearchEngine);
                    entry.query = Some(query.clone());
                    entry.browser_id = Some(browser_id.clone());
                    entry.destination = Some(AiDestination::SearchEngine);
                }
                ActionKind::NavigateBrowser { url, browser_id } => {
                    let dest = if url.contains("gemini.google.com") {
                        Some(AiDestination::Gemini)
                    } else if url.contains("chatgpt.com") {
                        Some(AiDestination::ChatGpt)
                    } else {
                        None
                    };
                    if let Some(d) = dest {
                        self.context.active_destination = Some(d);
                        entry.destination = Some(d);
                    }
                    self.context.active_browser = Some(browser_id.clone());
                    entry.browser_id = Some(browser_id.clone());
                }
                _ => {}
            }
        }

        // Preserve any "Ask Gemini <query>" query extracted into context even when Navigator handles URL.
        if let Some(q) = extract_ai_query_if_present(utterance) {
            self.context.active_query = Some(q.clone());
            entry.query = Some(q);
        }

        self.context.push_history(entry);
    }
}

fn extract_ai_query_if_present(utterance: &str) -> Option<String> {
    let lower = utterance.trim().to_ascii_lowercase();
    for prefix in ["ask gemini ", "ask chatgpt "] {
        if lower.starts_with(prefix) {
            let rest = utterance.trim()[prefix.len()..]
                .trim()
                .trim_end_matches(['.', '!', '?'])
                .trim();
            if !rest.is_empty()
                && !matches!(
                    rest.to_ascii_lowercase().as_str(),
                    "the same question" | "same question" | "that" | "it"
                )
            {
                return Some(rest.to_string());
            }
        }
    }
    None
}
