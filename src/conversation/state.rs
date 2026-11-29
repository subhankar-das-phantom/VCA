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

    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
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
