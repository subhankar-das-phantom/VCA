use serde::{Deserialize, Serialize};

/// Locked desktop/control target during an active dictation session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DictationTarget {
    pub app_id: Option<String>,
    pub hwnd: Option<isize>,
    pub control_name: Option<String>,
}

/// Lifecycle state of a dictation session (isolated from command routing and auto-submission).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum DictationSessionState {
    #[default]
    Inactive,
    Active,
    ReadyForExplicitSubmit,
}

/// Tracks literal dictation state, target identity, buffered segments, and explicit exit/submit guards.
/// Expanded by Phase 4 Agent D.
#[derive(Debug, Clone, Default)]
pub struct DictationSessionManager {
    state: DictationSessionState,
    target: Option<DictationTarget>,
    segments_count: usize,
    total_chars: usize,
}

impl DictationSessionManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn state(&self) -> DictationSessionState {
        self.state
    }

    pub fn target(&self) -> Option<&DictationTarget> {
        self.target.as_ref()
    }

    pub fn segments_count(&self) -> usize {
        self.segments_count
    }

    pub fn total_chars(&self) -> usize {
        self.total_chars
    }

    pub fn begin(&mut self, target: Option<DictationTarget>) {
        self.state = DictationSessionState::Active;
        self.target = target;
        self.segments_count = 0;
        self.total_chars = 0;
    }

    pub fn record_literal_segment(&mut self, text: &str) {
        if self.state == DictationSessionState::Active && !text.is_empty() {
            self.segments_count += 1;
            self.total_chars += text.chars().count();
        }
    }

    pub fn finish(&mut self) {
        self.state = if self.segments_count > 0 {
            DictationSessionState::ReadyForExplicitSubmit
        } else {
            DictationSessionState::Inactive
        };
    }

    pub fn cancel(&mut self) {
        self.state = DictationSessionState::Inactive;
        self.target = None;
        self.segments_count = 0;
        self.total_chars = 0;
    }
}
