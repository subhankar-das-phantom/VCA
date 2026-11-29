use serde::{Deserialize, Serialize};
use std::fmt;

/// Explicit conversation state machine states.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConversationState {
    Idle,
    Listening,
    ProcessingSpeech,
    CommandMode,
    DictationMode,
    Planning,
    Executing,
    WaitingForApplication,
    Verifying,
    WaitingForUser,
    Cancelled,
    Error,
}

impl fmt::Display for ConversationState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

/// High-level interaction mode distinguishing command routing from literal dictation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConversationMode {
    Command,
    Dictation,
}

/// Manages explicit, testable state transitions and mode isolation.
#[derive(Debug, Clone)]
pub struct ConversationStateMachine {
    state: ConversationState,
    mode: ConversationMode,
    last_error: Option<String>,
}

impl Default for ConversationStateMachine {
    fn default() -> Self {
        Self::new()
    }
}

impl ConversationStateMachine {
    pub fn new() -> Self {
        Self {
            state: ConversationState::Idle,
            mode: ConversationMode::Command,
            last_error: None,
        }
    }

    pub fn state(&self) -> ConversationState {
        self.state
    }

    pub fn mode(&self) -> ConversationMode {
        self.mode
    }

    pub fn is_dictating(&self) -> bool {
        self.mode == ConversationMode::Dictation || self.state == ConversationState::DictationMode
    }

    pub fn is_waiting_for_user(&self) -> bool {
        self.state == ConversationState::WaitingForUser
    }

    pub fn is_idle(&self) -> bool {
        self.state == ConversationState::Idle && self.mode == ConversationMode::Command
    }

    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    /// Validates whether transitioning to `next` obeys mode-isolation and lifecycle rules.
    ///
    /// `DictationMode` (and `ConversationMode::Dictation`) stays strictly isolated from command
    /// planning/execution/waiting states and direct `Idle` bypasses; callers must exit via
    /// `exit_dictation()`, `reset_to_idle()`, `cancel()`, `fail()`, or `CommandMode`.
    /// Voice capture (`Listening`, `ProcessingSpeech`) remains permitted while dictating so
    /// push-to-talk audio still routes to literal dictation without leaving dictation mode.
    pub fn can_transition(&self, next: ConversationState) -> bool {
        if self.is_dictating() {
            return matches!(
                next,
                ConversationState::DictationMode
                    | ConversationState::Listening
                    | ConversationState::ProcessingSpeech
                    | ConversationState::CommandMode
                    | ConversationState::Cancelled
                    | ConversationState::Error
            );
        }

        if next == self.state
            || matches!(
                next,
                ConversationState::Idle
                    | ConversationState::CommandMode
                    | ConversationState::Cancelled
                    | ConversationState::Error
            )
        {
            return true;
        }

        match self.state {
            ConversationState::Idle => matches!(
                next,
                ConversationState::Listening
                    | ConversationState::ProcessingSpeech
                    | ConversationState::DictationMode
                    | ConversationState::Planning
                    | ConversationState::Executing
                    | ConversationState::WaitingForUser
            ),
            ConversationState::Listening => matches!(next, ConversationState::ProcessingSpeech),
            ConversationState::ProcessingSpeech => matches!(
                next,
                ConversationState::Planning
                    | ConversationState::Executing
                    | ConversationState::DictationMode
                    | ConversationState::WaitingForUser
            ),
            ConversationState::CommandMode => matches!(
                next,
                ConversationState::Listening
                    | ConversationState::Planning
                    | ConversationState::Executing
                    | ConversationState::WaitingForUser
                    | ConversationState::DictationMode
            ),
            ConversationState::Planning => matches!(
                next,
                ConversationState::Executing | ConversationState::WaitingForUser
            ),
            ConversationState::Executing => matches!(
                next,
                ConversationState::WaitingForApplication
                    | ConversationState::Verifying
                    | ConversationState::WaitingForUser
                    | ConversationState::DictationMode
            ),
            ConversationState::WaitingForApplication => matches!(
                next,
                ConversationState::Verifying
                    | ConversationState::Executing
                    | ConversationState::WaitingForUser
            ),
            ConversationState::Verifying => matches!(
                next,
                ConversationState::Executing | ConversationState::WaitingForUser
            ),
            ConversationState::WaitingForUser => matches!(
                next,
                ConversationState::Listening
                    | ConversationState::ProcessingSpeech
                    | ConversationState::Planning
                    | ConversationState::Executing
                    | ConversationState::DictationMode
            ),
            ConversationState::Cancelled | ConversationState::Error => matches!(
                next,
                ConversationState::Listening | ConversationState::DictationMode
            ),
            ConversationState::DictationMode => false,
        }
    }

    /// Transitions to `next` only if `can_transition(next)` returns `true`.
    pub fn try_transition(&mut self, next: ConversationState) -> Result<(), String> {
        if self.can_transition(next) {
            self.transition(next);
            Ok(())
        } else {
            Err(format!(
                "invalid conversation state transition from {} ({:?}) to {}",
                self.state, self.mode, next
            ))
        }
    }

    pub fn transition(&mut self, next: ConversationState) {
        self.state = next;
        match next {
            ConversationState::DictationMode => self.mode = ConversationMode::Dictation,
            ConversationState::CommandMode | ConversationState::Idle => {
                self.mode = ConversationMode::Command;
                if next == ConversationState::Idle {
                    self.last_error = None;
                }
            }
            ConversationState::Cancelled => {
                self.mode = ConversationMode::Command;
            }
            _ => {}
        }
    }

    pub fn reset_to_idle(&mut self) {
        self.state = ConversationState::Idle;
        self.mode = ConversationMode::Command;
        self.last_error = None;
    }

    pub fn enter_dictation(&mut self) {
        self.mode = ConversationMode::Dictation;
        self.state = ConversationState::DictationMode;
    }

    pub fn exit_dictation(&mut self) {
        self.mode = ConversationMode::Command;
        self.state = ConversationState::Idle;
    }

    pub fn fail(&mut self, message: impl Into<String>) {
        self.last_error = Some(message.into());
        self.state = ConversationState::Error;
        self.mode = ConversationMode::Command;
    }

    pub fn cancel(&mut self) {
        self.mode = ConversationMode::Command;
        self.state = ConversationState::Cancelled;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initial_state_is_idle_command_mode() {
        let sm = ConversationStateMachine::new();
        assert_eq!(sm.state(), ConversationState::Idle);
        assert_eq!(sm.mode(), ConversationMode::Command);
        assert!(!sm.is_dictating());
        assert!(sm.is_idle());
        assert!(!sm.is_waiting_for_user());
        assert_eq!(sm.last_error(), None);
    }

    #[test]
    fn dictation_mode_stays_isolated_until_explicit_exit() {
        let mut sm = ConversationStateMachine::new();
        sm.enter_dictation();
        assert!(sm.is_dictating());
        assert_eq!(sm.state(), ConversationState::DictationMode);
        assert_eq!(sm.mode(), ConversationMode::Dictation);

        // Command-execution states and direct Idle bypass are blocked by can_transition/try_transition.
        for disallowed in [
            ConversationState::Idle,
            ConversationState::Planning,
            ConversationState::Executing,
            ConversationState::WaitingForApplication,
            ConversationState::Verifying,
            ConversationState::WaitingForUser,
        ] {
            assert!(
                !sm.can_transition(disallowed),
                "DictationMode should not allow transition to {disallowed}"
            );
            assert!(sm.try_transition(disallowed).is_err());
            assert!(sm.is_dictating());
            assert_eq!(sm.state(), ConversationState::DictationMode);
        }

        // Voice capture and STT states remain allowed while preserving Dictation mode.
        assert!(sm.try_transition(ConversationState::Listening).is_ok());
        assert!(sm.is_dictating());
        assert_eq!(sm.mode(), ConversationMode::Dictation);
        assert!(
            sm.try_transition(ConversationState::ProcessingSpeech)
                .is_ok()
        );
        assert!(sm.is_dictating());
        assert_eq!(sm.mode(), ConversationMode::Dictation);
        assert!(sm.try_transition(ConversationState::DictationMode).is_ok());
        assert!(sm.is_dictating());

        // Explicit exit via exit_dictation returns to Idle + Command.
        sm.exit_dictation();
        assert!(!sm.is_dictating());
        assert!(sm.is_idle());
        assert_eq!(sm.mode(), ConversationMode::Command);

        // Explicit exit via cancel, fail, and CommandMode also exit DictationMode.
        sm.enter_dictation();
        sm.cancel();
        assert!(!sm.is_dictating());
        assert_eq!(sm.state(), ConversationState::Cancelled);
        assert_eq!(sm.mode(), ConversationMode::Command);

        sm.enter_dictation();
        sm.fail("mic failure");
        assert!(!sm.is_dictating());
        assert_eq!(sm.state(), ConversationState::Error);
        assert_eq!(sm.mode(), ConversationMode::Command);
        assert_eq!(sm.last_error(), Some("mic failure"));

        sm.reset_to_idle();
        assert!(sm.is_idle());
        assert_eq!(sm.last_error(), None);

        sm.enter_dictation();
        assert!(sm.try_transition(ConversationState::CommandMode).is_ok());
        assert!(!sm.is_dictating());
        assert_eq!(sm.state(), ConversationState::CommandMode);
        assert_eq!(sm.mode(), ConversationMode::Command);
    }

    #[test]
    fn command_lifecycle_and_waiting_for_user_transitions() {
        let mut sm = ConversationStateMachine::new();
        assert!(!sm.can_transition(ConversationState::Verifying));
        assert!(!sm.can_transition(ConversationState::WaitingForApplication));

        assert!(sm.try_transition(ConversationState::Listening).is_ok());
        assert!(
            sm.try_transition(ConversationState::ProcessingSpeech)
                .is_ok()
        );
        assert!(sm.try_transition(ConversationState::CommandMode).is_ok());
        assert!(sm.try_transition(ConversationState::Planning).is_ok());
        assert!(sm.try_transition(ConversationState::Executing).is_ok());
        assert!(
            sm.try_transition(ConversationState::WaitingForApplication)
                .is_ok()
        );
        assert!(sm.try_transition(ConversationState::Verifying).is_ok());
        assert!(sm.try_transition(ConversationState::WaitingForUser).is_ok());
        assert!(sm.is_waiting_for_user());

        assert!(sm.try_transition(ConversationState::Executing).is_ok());
        assert!(!sm.is_waiting_for_user());
        assert!(sm.try_transition(ConversationState::Idle).is_ok());
        assert!(sm.is_idle());
    }
}
