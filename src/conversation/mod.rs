pub mod context;
pub mod dictation;
pub mod state;

pub use context::{
    AiDestination, ConversationTurn, ExtractedContentSnapshot, InputTargetHint, MAX_FIELD_CHARS,
    MAX_HISTORY_ENTRIES, TaskContext, TaskHistoryEntry, TurnId,
};
pub use dictation::{DictationSessionManager, DictationSessionState, DictationTarget};
pub use state::{ConversationMode, ConversationState, ConversationStateMachine};
