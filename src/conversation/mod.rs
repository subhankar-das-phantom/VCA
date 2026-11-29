pub mod context;
pub mod state;

pub use context::{
    AiDestination, ConversationTurn, InputTargetHint, MAX_FIELD_CHARS, MAX_HISTORY_ENTRIES,
    TaskContext, TaskHistoryEntry, TurnId,
};
pub use state::{ConversationMode, ConversationState, ConversationStateMachine};
