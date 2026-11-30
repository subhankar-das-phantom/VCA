use crate::automation::application::ApplicationRegistry;
use crate::conversation::TaskContext;
use crate::execution::workflow::WorkflowCoordinator;
use crate::reasoning::contracts::ReasoningContextSummary;

pub const MAX_SYSTEM_PROMPT_TOKENS_ESTIMATE: usize = 1024;

pub struct ReasoningContext;

impl ReasoningContext {
    pub fn from_session_context(
        context: &TaskContext,
        registry: &ApplicationRegistry,
        workflows: &WorkflowCoordinator,
        pending_clarification: Option<&str>,
        recent_user_command: Option<&str>,
        reference_info: Option<&str>,
    ) -> ReasoningContextSummary {
        let _ = (
            context,
            registry,
            workflows,
            pending_clarification,
            recent_user_command,
            reference_info,
        );
        ReasoningContextSummary::default()
    }

    pub fn build_system_prompt(summary: &ReasoningContextSummary, non_thinking: bool) -> String {
        let _ = (summary, non_thinking);
        String::new()
    }

    pub fn build_user_message(utterance: &str, summary: &ReasoningContextSummary) -> String {
        let _ = (utterance, summary);
        String::new()
    }
}
