use crate::automation::application::ApplicationRegistry;
use crate::automation::controls::EditableControlValidator;
use crate::automation::platform::PlatformAutomation;
use crate::browser::BrowserController;
use crate::config::VcaConfig;
use crate::conversation::{
    AiDestination, ConversationState, ConversationStateMachine, InputTargetHint, TaskContext,
    TaskHistoryEntry,
};
use crate::execution::action::{ActionKind, TaskId};
use crate::execution::cancellation::{CancellationController, TaskToken};
use crate::execution::engine::{ExecutionEngine, PinnedWindowTarget};
use crate::execution::result::TaskReport;
use crate::execution::workflow::{
    WorkflowCoordinator, WorkflowDispatchEnv, WorkflowId, WorkflowReport, WorkflowStepState,
};
use crate::intent::{DeterministicParser, ParsedIntent};
use crate::resolver::{ReferenceResolver, ResolutionResult};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Debug, Clone)]
struct PendingTargetClarification {
    origin_workflow_id: WorkflowId,
    origin_token: TaskToken,
    expected_app_id: Option<String>,
    pinned_target: Option<PinnedWindowTarget>,
    remaining_actions: Vec<ActionKind>,
    is_browser_clarification: bool,
}

enum ClarificationWindowStatus {
    Ready,
    Closed(String),
    ForegroundSwitched(String),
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

    pub fn new_with_browser(
        platform: Arc<P>,
        config: VcaConfig,
        registry: ApplicationRegistry,
        browser: Arc<BrowserController>,
    ) -> Self {
        let engine = ExecutionEngine::with_browser_controller(
            platform,
            config.general.clone(),
            config.safety.clone(),
            browser,
        );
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

    /// Returns true if a control-target clarification is currently pending user input.
    pub fn has_pending_clarification(&self) -> bool {
        self.pending_target_clarification.is_some()
    }

    /// Returns the original `TaskToken` bound to the active pending clarification, if any.
    pub fn pending_clarification_token(&self) -> Option<TaskToken> {
        self.pending_target_clarification
            .as_ref()
            .map(|p| p.origin_token.clone())
    }

    /// Attempts to resume a pending target clarification explicitly bound to `caller_token`.
    /// Rejects stale/cancelled tokens immediately without dispatching any OS/UIA actions.
    pub async fn resume_clarification_with_token(
        &mut self,
        clarification_utterance: &str,
        caller_token: &TaskToken,
    ) -> Result<TaskReport, String> {
        if caller_token.is_stale() {
            if let Some(pending) = self.pending_target_clarification.take() {
                self.workflows.mark_superseded(pending.origin_workflow_id);
            }
            self.state_machine.cancel();
            return Err(
                "cannot resume clarification with a stale or cancelled task token".to_string(),
            );
        }

        let Some(pending) = self.pending_target_clarification.take() else {
            return Err("no pending target clarification available to resume".to_string());
        };
        let task_id = TaskId(self.next_task_id.fetch_add(1, Ordering::Relaxed));
        self.resume_clarification_internal(
            task_id,
            clarification_utterance,
            pending,
            Some(caller_token),
        )
        .await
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
                self.workflows.mark_superseded(pending.origin_workflow_id);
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
                return self
                    .resume_clarification_internal(task_id, utterance, pending, None)
                    .await;
            }

            // A new command replaces the waiting clarification workflow and invalidates its token.
            self.workflows.mark_superseded(pending.origin_workflow_id);
            let _ = self
                .cancellation
                .begin_task(Some("superseded pending target clarification"));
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
                        return Ok(self.finalize_workflow_report(wf_report, false, false, None));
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
                            .execute_planned_workflow_with_pinned(
                                task_id,
                                utterance,
                                cmd.actions,
                                cmd.supersedes_active,
                                None,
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
        token: Option<TaskToken>,
    ) -> TaskReport {
        let report = wf_report.task_report;
        if report.cancelled {
            self.pending_target_clarification = None;
            self.state_machine.cancel();
        } else if let Some(ref prompt) = report.confirmation_prompt {
            self.pending_target_clarification = None;
            self.state_machine
                .transition(ConversationState::WaitingForUser);
            let _ = prompt;
        } else if let Some(ref blocked) = report.blocked_reason {
            self.pending_target_clarification = None;
            self.state_machine.fail(blocked.clone());
        } else if exits_dictation && report.outcomes.iter().all(|o| o.is_completed()) {
            self.pending_target_clarification = None;
            self.state_machine.exit_dictation();
        } else if wants_dictation && report.outcomes.iter().all(|o| o.is_completed()) {
            self.pending_target_clarification = None;
            self.state_machine.enter_dictation();
        } else if report.outcomes.iter().all(|o| o.is_completed()) {
            self.pending_target_clarification = None;
            self.state_machine.transition(ConversationState::Idle);
        } else if let Some(last) = report.outcomes.last() {
            let is_uia_ambiguity = last
                .message
                .contains("multiple plausible editable controls");
            let is_browser_ambiguity = last.message.contains("multiple plausible browser controls");
            if is_uia_ambiguity || is_browser_ambiguity {
                if let Some(tok) = token {
                    self.capture_pending_target_clarification(tok, is_browser_ambiguity);
                }
                self.state_machine
                    .transition(ConversationState::WaitingForUser);
            } else {
                self.pending_target_clarification = None;
                self.state_machine.fail(last.message.clone());
            }
        }
        report
    }

    async fn execute_planned_workflow_with_pinned(
        &mut self,
        task_id: TaskId,
        utterance: &str,
        actions: Vec<ActionKind>,
        supersedes_active: bool,
        initial_pinned: Option<PinnedWindowTarget>,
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
        let options = self.workflows.execution_options();
        let wf_report = self
            .workflows
            .execute_plan_with_pinned_options(
                WorkflowDispatchEnv::new(&self.engine, &self.registry, &self.cancellation),
                task_id,
                plan,
                &token,
                options,
                initial_pinned,
            )
            .await;
        self.context.clear_active_workflow();

        if wf_report.task_report.cancelled {
            self.context.mark_task_cancelled(task_id.0);
        }
        self.finalize_workflow_report(wf_report, wants_dictation, exits_dictation, Some(token))
    }

    async fn resume_clarification_internal(
        &mut self,
        task_id: TaskId,
        utterance: &str,
        pending: PendingTargetClarification,
        caller_token: Option<&TaskToken>,
    ) -> Result<TaskReport, String> {
        if pending.origin_token.is_stale()
            || caller_token.is_some_and(TaskToken::is_stale)
            || self
                .workflows
                .is_superseded(pending.origin_workflow_id, pending.origin_token.generation)
        {
            self.state_machine.cancel();
            return Err("pending target clarification workflow is stale or cancelled".to_string());
        }

        match self.validate_clarification_window(&pending).await {
            ClarificationWindowStatus::Ready => {}
            ClarificationWindowStatus::Closed(reason) => {
                self.state_machine.fail(reason.clone());
                return Err(reason);
            }
            ClarificationWindowStatus::ForegroundSwitched(reason) => {
                self.pending_target_clarification = Some(pending);
                self.state_machine
                    .transition(ConversationState::WaitingForUser);
                return Err(reason);
            }
        }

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

        let mut resumed_actions = Vec::with_capacity(pending.remaining_actions.len() + 1);
        if pending.is_browser_clarification {
            let mut rem = pending.remaining_actions;
            if let Some(ActionKind::ClickElement { target }) = rem.first_mut() {
                *target = hint;
                resumed_actions.extend(rem);
            } else {
                resumed_actions.push(ActionKind::BrowserFocusElement {
                    hint,
                    browser_id: pending.expected_app_id,
                });
                resumed_actions.extend(rem);
            }
        } else {
            resumed_actions.push(ActionKind::FocusControl {
                label_hint: hint,
                expected_app_id: pending.expected_app_id,
            });
            resumed_actions.extend(pending.remaining_actions);
        }

        Ok(self
            .execute_planned_workflow_with_pinned(
                task_id,
                utterance,
                resumed_actions,
                false,
                pending.pinned_target,
            )
            .await)
    }

    async fn validate_clarification_window(
        &self,
        pending: &PendingTargetClarification,
    ) -> ClarificationWindowStatus {
        let platform = self.engine.platform();
        if let Some(ref pinned) = pending.pinned_target {
            if let Some(ref app_id) = pending.expected_app_id
                && let Some(app) = self.registry.resolve_app(app_id)
                && !app
                    .to_window_query(Some(pinned.window.pid))
                    .matches(&pinned.window)
            {
                return ClarificationWindowStatus::Closed(format!(
                    "original window '{}' no longer matches intended application '{app_id}'",
                    pinned.window.title
                ));
            }

            let windows = match platform.enumerate_windows() {
                Ok(w) => w,
                Err(e) => {
                    return ClarificationWindowStatus::Closed(format!(
                        "failed to verify target window existence: {e}"
                    ));
                }
            };
            let still_open = windows.iter().any(|w| {
                w.is_visible
                    && !w.is_minimized
                    && w.hwnd == pinned.window.hwnd
                    && w.pid == pinned.window.pid
                    && w.process_name
                        .eq_ignore_ascii_case(&pinned.window.process_name)
            });
            if !still_open {
                return ClarificationWindowStatus::Closed(format!(
                    "target window '{}' (hwnd {}, pid {}) was closed before clarification",
                    pinned.window.title, pinned.window.hwnd, pinned.window.pid
                ));
            }

            match platform.foreground_window() {
                Ok(Some(fg))
                    if fg.hwnd == pinned.window.hwnd
                        && fg.pid == pinned.window.pid
                        && fg
                            .process_name
                            .eq_ignore_ascii_case(&pinned.window.process_name) =>
                {
                    ClarificationWindowStatus::Ready
                }
                Ok(Some(fg)) => ClarificationWindowStatus::ForegroundSwitched(format!(
                    "foreground switched away from '{}' (pid {}) to '{}' ({}, pid {}); switch back to resume or say 'cancel'",
                    pinned.window.title, pinned.window.pid, fg.title, fg.process_name, fg.pid
                )),
                Ok(None) => ClarificationWindowStatus::ForegroundSwitched(format!(
                    "no active foreground window; focus '{}' (pid {}) to resume or say 'cancel'",
                    pinned.window.title, pinned.window.pid
                )),
                Err(e) => ClarificationWindowStatus::Closed(format!(
                    "failed to inspect foreground window before clarification: {e}"
                )),
            }
        } else if pending.is_browser_clarification {
            let Some(bc) = self.engine.browser() else {
                return ClarificationWindowStatus::Closed(
                    "browser CDP controller is not configured".to_string(),
                );
            };
            if !bc
                .is_active_session_for(pending.expected_app_id.as_deref())
                .await
            {
                return ClarificationWindowStatus::Closed(
                    "browser CDP session closed before clarification".to_string(),
                );
            }
            if let Ok(Some(fg)) = platform.foreground_window()
                && let Some(ref app_id) = pending.expected_app_id
                && let Some(query) = self
                    .registry
                    .resolve_app(app_id)
                    .map(|app| app.to_window_query(None))
                && !query.matches(&fg)
            {
                return ClarificationWindowStatus::ForegroundSwitched(format!(
                    "foreground switched away from '{}' to '{}' ({}, pid {}); switch back to resume or say 'cancel'",
                    query.app_id, fg.title, fg.process_name, fg.pid
                ));
            }
            ClarificationWindowStatus::Ready
        } else if let Some(ref app_id) = pending.expected_app_id {
            let expected = self
                .registry
                .resolve_app(app_id)
                .map(|app| app.to_window_query(None));
            match EditableControlValidator::verify_foreground_window(platform, expected.as_ref()) {
                Ok(_) => ClarificationWindowStatus::Ready,
                Err(e) => ClarificationWindowStatus::ForegroundSwitched(e.to_string()),
            }
        } else {
            ClarificationWindowStatus::ForegroundSwitched(
                "missing verified target window identity for clarification".to_string(),
            )
        }
    }

    fn capture_pending_target_clarification(
        &mut self,
        origin_token: TaskToken,
        is_browser_clarification: bool,
    ) {
        let Some(failed_plan) = self.workflows.last_failed_plan().cloned() else {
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
        if matches!(
            remaining.first(),
            Some(ActionKind::FocusControl { .. } | ActionKind::BrowserFocusElement { .. })
        ) {
            remaining.remove(0);
        }
        if remaining.is_empty() && !is_browser_clarification {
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
                ActionKind::BrowserFocusElement { browser_id, .. } => browser_id.clone(),
                ActionKind::NavigateBrowser { browser_id, .. }
                | ActionKind::SearchWeb { browser_id, .. }
                | ActionKind::BrowserNewTab { browser_id, .. }
                | ActionKind::BrowserSwitchTab { browser_id, .. } => Some(browser_id.clone()),
                ActionKind::EnterDictation { target_app_id } => target_app_id.clone(),
                _ => None,
            })
            .or_else(|| {
                if is_browser_clarification {
                    self.context.active_browser.clone()
                } else {
                    None
                }
            })
            .or_else(|| self.context.active_app.clone());

        let pinned_target = self
            .workflows
            .last_failed_pinned_target()
            .cloned()
            .filter(|pin| pin.matches_expected_app(expected_app_id.as_deref()))
            .map(|pin| pin.with_strict_hwnd(true))
            .or_else(|| {
                let fg = self.engine.platform().foreground_window().ok().flatten()?;
                if let Some(ref app_id) = expected_app_id {
                    let query = self.registry.resolve_app(app_id)?.to_window_query(None);
                    if !query.matches(&fg) {
                        return None;
                    }
                }
                Some(PinnedWindowTarget::new(expected_app_id.clone(), fg).with_strict_hwnd(true))
            });

        self.pending_target_clarification = Some(PendingTargetClarification {
            origin_workflow_id: failed_plan.id,
            origin_token,
            expected_app_id,
            pinned_target,
            remaining_actions: remaining,
            is_browser_clarification,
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
                    self.context.active_app = Some(browser_id.clone());
                    entry.browser_id = Some(browser_id.clone());
                }
                ActionKind::BrowserNewTab { browser_id, .. }
                | ActionKind::BrowserSwitchTab { browser_id, .. }
                | ActionKind::BrowserNavigateBack { browser_id }
                | ActionKind::BrowserNavigateForward { browser_id }
                | ActionKind::BrowserReload { browser_id } => {
                    self.context.active_browser = Some(browser_id.clone());
                    self.context.active_app = Some(browser_id.clone());
                    self.context.active_input_target = Some(InputTargetHint {
                        app_id: browser_id.clone(),
                        window_title_hint: None,
                        hwnd_raw: None,
                    });
                    entry.browser_id = Some(browser_id.clone());
                }
                ActionKind::BrowserFocusElement {
                    browser_id: Some(browser_id),
                    ..
                } => {
                    self.context.active_browser = Some(browser_id.clone());
                    self.context.active_app = Some(browser_id.clone());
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
