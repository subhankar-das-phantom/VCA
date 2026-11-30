use crate::automation::application::ApplicationRegistry;
use crate::reasoning::action_proposal::{ActionProposal, ValidatedProposal};
use crate::reasoning::contracts::ReasoningError;

pub fn validate_proposal_json(raw: &str) -> Result<ActionProposal, ReasoningError> {
    let _ = raw;
    Err(ReasoningError::InvalidJson(
        "validator not initialized".to_string(),
    ))
}

pub fn validate_proposal_with_registry(
    proposal: &ActionProposal,
    registry: &ApplicationRegistry,
    default_browser: &str,
) -> Result<ValidatedProposal, ReasoningError> {
    let _ = (proposal, registry, default_browser);
    Err(ReasoningError::UnsupportedAction(
        "validator not initialized".to_string(),
    ))
}
