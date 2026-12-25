pub mod context;
pub mod dictation;
pub mod state;

pub use context::{
    AiDestination, ClipboardHistoryBuffer, ConversationTurn, DEFAULT_CONTEXT_TTL_SECS,
    ExtractedContentSnapshot, InputTargetHint, MAX_FIELD_CHARS, MAX_HISTORY_ENTRIES,
    NumberedSelectionList, SelectionCandidate, TaskContext, TaskHistoryEntry, TaskHistoryStatus,
    TurnId, UndoEntry,
};
pub use dictation::{DictationSessionManager, DictationSessionState, DictationTarget};
pub use state::{ConversationMode, ConversationState, ConversationStateMachine};
