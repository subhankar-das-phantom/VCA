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
use crate::execution::workflow::{WorkflowCoordinator, WorkflowReport, WorkflowStepState};
use crate::intent::{DeterministicParser, ParsedIntent};
use crate::resolver::{ReferenceResolver, ResolutionResult};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Debug, Clone)]
struct PendingTargetClarification {
    expected_app_id: Option<String>,
    remaining_actions: Vec<ActionKind>,
}

/// Top-level coordinator binding conversation state, bounded context, cancellation,
/// deterministic command routing, contextual resolution, and workflow execution.
pub struct VcaSession<P: PlatformAutomation> {
    pub config: VcaConfig,
    pub registry: ApplicationRegistry,
    pub state_machine: ConversationStateMachine,
    pub context: TaskContext,
    pub cancellation: CancellationController,
    pub engine: ExecutionEngine<P>,
    pub workflows: WorkflowCoordinator,
    pending_target_clarification: Option<PendingTargetClarification>,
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
            workflows: WorkflowCoordinator::new(),
            pending_target_clarification: None,
            next_task_id: AtomicU64::new(1),
        }
    }

    /// Processes a resolved text utterance (from Phase 1 CLI/tests or Phase 2 STT).
    pub async fn handle_utterance(&mut self, utterance: &str) -> Result<TaskReport, String> {
        let is_dictating = self.state_machine.is_dictating();
        let pending_clarification = if !is_dictating
            && matches!(
                self.state_machine.state(),
                ConversationState::WaitingForUser
            ) {
            self.pending_target_clarification.take()
        } else {
            if !is_dictating {
                self.pending_target_clarification = None;
            }
            None
        };

        if !is_dictating {
            self.context.expire_if_needed();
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

        if let Some(pending) = pending_clarification {
            if let ParsedIntent::Actions { ref actions, .. } = parsed
                && actions
                    .iter()
                    .any(|a| matches!(a, ActionKind::CancelTask { .. }))
            {
                let new_gen = self
                    .workflows
                    .cancel_active(&self.cancellation, "user cancelled target clarification");
                self.context.clear_active_workflow();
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

            if !is_superseding_command_during_clarification(&parsed, utterance) {
                let hint = clean_target_clarification_hint(utterance);
                if hint.is_empty() {
                    self.pending_target_clarification = Some(pending);
                    self.state_machine
                        .transition(ConversationState::WaitingForUser);
                    return Err(
                        "Please name the target field (for example, 'address bar') or say 'cancel'."
                            .to_string(),
                    );
                }

                let mut resumed_actions = Vec::with_capacity(pending.remaining_actions.len() + 2);
                if let Some(ref app_id) = pending.expected_app_id
                    && self.registry.resolve_app(app_id).is_some()
                {
                    resumed_actions.push(ActionKind::FocusApplication {
                        app_id: app_id.clone(),
                    });
                }
                resumed_actions.push(ActionKind::FocusControl {
                    label_hint: hint,
                    expected_app_id: pending.expected_app_id,
                });
                resumed_actions.extend(pending.remaining_actions);

                return Ok(self
                    .execute_planned_workflow(task_id, utterance, resumed_actions, false)
                    .await);
            }
        }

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

            ParsedIntent::Actions { ref actions, .. }
                if actions
                    .iter()
                    .any(|a| matches!(a, ActionKind::CancelTask { .. })) =>
            {
                let new_gen = self
                    .workflows
                    .cancel_active(&self.cancellation, "user stop/cancel");
                self.context.clear_active_workflow();
                if let Some(prev_id) = self.context.last_task_id {
                    self.context.mark_task_cancelled(prev_id);
                }
                self.state_machine.cancel();
                Ok(TaskReport {
                    task_id,
                    generation: new_gen,
                    outcomes: Vec::new(),
                    cancelled: true,
                    blocked_reason: None,
                    confirmation_prompt: None,
                })
            }

            ParsedIntent::ContinueLastTask => {
                if self.workflows.resumable_plan().is_some() {
                    self.state_machine.transition(ConversationState::Executing);
                    if let Some(wf_report) = self
                        .workflows
                        .continue_resumable(
                            &self.engine,
                            task_id,
                            &self.registry,
                            &self.cancellation,
                        )
                        .await
                    {
                        self.context.clear_active_workflow();
                        return Ok(self.finalize_workflow_report(wf_report, false, false));
                    }
                }
                if let Some(last_utterance) = self.context.interrupted_utterance.take() {
                    Box::pin(self.handle_utterance(&last_utterance)).await
                } else {
                    Err("no interrupted task available to continue".to_string())
                }
            }

            other => {
                match ReferenceResolver::resolve_intent(
                    &other,
                    &self.context,
                    &self.registry,
                    &self.config.general.default_browser,
                ) {
                    ResolutionResult::Resolved(cmd) => {
                        if cmd.supersedes_active
                            && let Some(prev_id) = self.context.last_task_id
                        {
                            self.context.mark_task_cancelled(prev_id);
                        }
                        if let Some(ref browser) = cmd.clarified_browser {
                            self.context.active_browser = Some(browser.clone());
                            self.context.active_app = Some(browser.clone());
                        }
                        if let Some(dest) = cmd.clarified_destination {
                            self.context.active_destination = Some(dest);
                        }

                        Ok(self
                            .execute_planned_workflow(
                                task_id,
                                utterance,
                                cmd.actions,
                                cmd.supersedes_active,
                            )
                            .await)
                    }
                    ResolutionResult::NeedsClarification(msg) => {
                        self.state_machine
                            .transition(ConversationState::WaitingForUser);
                        Err(msg)
                    }
                    ResolutionResult::NotFound => match other {
                        ParsedIntent::Unresolved { raw } => {
                            self.state_machine
                                .fail(format!("unrecognized command: '{raw}'"));
                            Err(format!(
                                "Unresolved command '{raw}'. Deterministic fast-path did not match; Phase 6 optional local reasoning is not enabled yet."
                            ))
                        }
                        _ => {
                            self.state_machine
                                .fail(format!("unresolved reference: '{utterance}'"));
                            Err(format!(
                                "Could not resolve reference in '{utterance}' from context."
                            ))
                        }
                    },
                }
            }
        }
    }

    fn finalize_workflow_report(
        &mut self,
        wf_report: WorkflowReport,
        wants_dictation: bool,
        exits_dictation: bool,
    ) -> TaskReport {
        let report = wf_report.task_report;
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
            if last
                .message
                .contains("multiple plausible editable controls")
            {
                self.capture_pending_target_clarification();
                self.state_machine
                    .transition(ConversationState::WaitingForUser);
            } else {
                self.pending_target_clarification = None;
                self.state_machine.fail(last.message.clone());
            }
        }
        report
    }

    async fn execute_planned_workflow(
        &mut self,
        task_id: TaskId,
        utterance: &str,
        actions: Vec<ActionKind>,
        supersedes_active: bool,
    ) -> TaskReport {
        let (plan, token) = self.workflows.begin_workflow(
            utterance,
            actions.clone(),
            supersedes_active,
            &self.cancellation,
        );
        self.context.set_active_workflow(plan.id.0);
        self.record_context_from_actions(task_id, utterance, &actions);

        let wants_dictation = actions
            .iter()
            .any(|a| matches!(a, ActionKind::EnterDictation { .. }));
        let exits_dictation = actions
            .iter()
            .any(|a| matches!(a, ActionKind::ExitDictation));

        self.state_machine.transition(ConversationState::Executing);
        let wf_report = self
            .workflows
            .execute_plan(
                &self.engine,
                task_id,
                plan,
                &self.registry,
                &self.cancellation,
                &token,
            )
            .await;
        self.context.clear_active_workflow();

        if wf_report.task_report.cancelled {
            self.context.mark_task_cancelled(task_id.0);
        }
        self.finalize_workflow_report(wf_report, wants_dictation, exits_dictation)
    }

    fn capture_pending_target_clarification(&mut self) {
        let Some(failed_plan) = self.workflows.last_failed_plan() else {
            return;
        };
        let Some(failed_idx) = failed_plan
            .steps
            .iter()
            .position(|s| s.state == WorkflowStepState::Failed)
        else {
            return;
        };
        let mut remaining: Vec<ActionKind> = failed_plan.steps[failed_idx..]
            .iter()
            .map(|s| s.action.clone())
            .collect();
        if matches!(remaining.first(), Some(ActionKind::FocusControl { .. })) {
            remaining.remove(0);
        }
        if remaining.is_empty() {
            return;
        }
        let expected_app_id = remaining
            .iter()
            .find_map(|a| match a {
                ActionKind::TypeText {
                    expected_app_id, ..
                }
                | ActionKind::SubmitPrompt { expected_app_id }
                | ActionKind::FocusControl {
                    expected_app_id, ..
                }
                | ActionKind::PressKey {
                    expected_app_id, ..
                } => expected_app_id.clone(),
                ActionKind::EnterDictation { target_app_id } => target_app_id.clone(),
                _ => None,
            })
            .or_else(|| self.context.active_app.clone());

        self.pending_target_clarification = Some(PendingTargetClarification {
            expected_app_id,
            remaining_actions: remaining,
        });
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

        let mut resolved_apps = Vec::new();
        if let Some(ref app) = entry.app_id {
            resolved_apps.push(app.clone());
        }
        if let Some(ref browser) = entry.browser_id
            && !resolved_apps.contains(browser)
        {
            resolved_apps.push(browser.clone());
        }
        let resolved_query = entry.query.clone();
        let destination = entry.destination;

        self.context.push_history(entry);
        self.context.record_turn(
            utterance,
            Some(task_id.0),
            resolved_apps,
            resolved_query,
            destination,
            false,
        );
    }
}

fn extract_ai_query_if_present(utterance: &str) -> Option<String> {
    let trimmed = utterance.trim();
    let lower = trimmed.to_ascii_lowercase();
    for prefix in ["ask gemini ", "ask chatgpt ", "ask chat gpt "] {
        if let Some(idx) = lower.find(prefix) {
            let rest = trimmed[idx + prefix.len()..]
                .trim()
                .trim_end_matches(['.', '!', '?'])
                .trim();
            if !rest.is_empty()
                && !matches!(
                    rest.to_ascii_lowercase().as_str(),
                    "the same thing"
                        | "same thing"
                        | "the same question"
                        | "same question"
                        | "that"
                        | "it"
                )
            {
                return Some(rest.to_string());
            }
        }
    }
    None
}

fn is_superseding_command_during_clarification(parsed: &ParsedIntent, utterance: &str) -> bool {
    if matches!(parsed, ParsedIntent::ContinueLastTask) {
        return true;
    }
    let lower = utterance.trim().to_ascii_lowercase();
    let command_prefixes = [
        "open ",
        "launch ",
        "start ",
        "close ",
        "quit ",
        "exit ",
        "shut down ",
        "switch to ",
        "navigate ",
        "go to ",
        "type ",
        "insert ",
        "press ",
        "hit ",
        "search for ",
        "google ",
        "delete ",
        "enter dictation",
        "start dictation",
        "dictate",
    ];
    command_prefixes.iter().any(|p| lower.starts_with(p))
}

fn clean_target_clarification_hint(utterance: &str) -> String {
    let trimmed = utterance
        .trim()
        .trim_end_matches(['.', '!', '?', ',', ';'])
        .trim();
    let mut words: Vec<&str> = trimmed.split_whitespace().collect();
    while let Some(first) = words.first() {
        let lower = first.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "please"
                | "use"
                | "target"
                | "select"
                | "pick"
                | "choose"
                | "focus"
                | "on"
                | "in"
                | "into"
                | "at"
                | "to"
                | "the"
                | "a"
                | "an"
        ) {
            words.remove(0);
        } else {
            break;
        }
    }
    while let Some(last) = words.last() {
        if matches!(last.to_ascii_lowercase().as_str(), "please" | "field") && words.len() > 1 {
            words.pop();
        } else {
            break;
        }
    }
    words.join(" ")
}
