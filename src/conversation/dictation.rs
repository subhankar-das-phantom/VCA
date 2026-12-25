use crate::config::DictationConfig;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Maximum number of recent literal segments retained in memory for diagnostics/audit.
pub const MAX_DICTATION_SEGMENTS: usize = 16;

/// Maximum character length stored per buffered segment entry.
pub const MAX_DICTATION_SEGMENT_CHARS: usize = 512;

/// Default window for suppressing duplicate final transcripts during dictation.
pub const DEFAULT_DICTATION_DEDUP_WINDOW: Duration = Duration::from_millis(1500);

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
    Paused,
    ReadyForExplicitSubmit,
}

/// Tracks literal dictation state, locked target identity, bounded segment history,
/// timestamps, and explicit exit/submit guards.
#[derive(Debug, Clone, Default)]
pub struct DictationSessionManager {
    state: DictationSessionState,
    target: Option<DictationTarget>,
    segments_count: usize,
    total_chars: usize,
    recent_segments: VecDeque<String>,
    entered_at: Option<Instant>,
    last_activity_at: Option<Instant>,
    auto_submit_blocked_count: u64,
    last_dedup_text: Option<String>,
    last_dedup_at: Option<Instant>,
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

    pub fn recent_segments(&self) -> &VecDeque<String> {
        &self.recent_segments
    }

    pub fn entered_at(&self) -> Option<Instant> {
        self.entered_at
    }

    pub fn last_activity_at(&self) -> Option<Instant> {
        self.last_activity_at
    }

    pub fn auto_submit_blocked_count(&self) -> u64 {
        self.auto_submit_blocked_count
    }

    pub fn is_active(&self) -> bool {
        self.state == DictationSessionState::Active
    }

    pub fn is_paused(&self) -> bool {
        self.state == DictationSessionState::Paused
    }

    pub fn pause(&mut self) {
        if self.state == DictationSessionState::Active {
            self.state = DictationSessionState::Paused;
            self.last_activity_at = Some(Instant::now());
        }
    }

    pub fn resume(&mut self) {
        if self.state == DictationSessionState::Paused {
            self.state = DictationSessionState::Active;
            self.last_activity_at = Some(Instant::now());
        }
    }

    /// Returns `true` if `normalized` duplicates the previous final transcript within `window`.
    pub fn should_suppress_duplicate(&mut self, normalized: &str, window: Duration) -> bool {
        let key = normalized.trim();
        if key.is_empty() {
            return false;
        }
        let now = Instant::now();
        if let (Some(prev_text), Some(prev_at)) = (&self.last_dedup_text, self.last_dedup_at)
            && prev_text == key
            && now.duration_since(prev_at) <= window
        {
            return true;
        }
        self.last_dedup_text = Some(key.to_string());
        self.last_dedup_at = Some(now);
        false
    }

    /// Clears duplicate transcript suppression state.
    pub fn reset_dedup(&mut self) {
        self.last_dedup_text = None;
        self.last_dedup_at = None;
    }

    pub fn can_submit_explicitly(&self) -> bool {
        self.state == DictationSessionState::ReadyForExplicitSubmit && self.segments_count > 0
    }

    /// Starts a new isolated dictation session locked to `target`.
    pub fn begin(&mut self, target: Option<DictationTarget>) {
        let now = Instant::now();
        self.state = DictationSessionState::Active;
        self.target = target;
        self.segments_count = 0;
        self.total_chars = 0;
        self.recent_segments.clear();
        self.entered_at = Some(now);
        self.last_activity_at = Some(now);
        self.auto_submit_blocked_count = 0;
        self.reset_dedup();
    }

    /// Records a literal dictated segment, stripping CR/LF characters so dictation never auto-submits.
    pub fn record_literal_segment(&mut self, text: &str) {
        if self.state != DictationSessionState::Active {
            return;
        }

        if text.chars().any(|c| c == '\r' || c == '\n') {
            self.auto_submit_blocked_count += 1;
        }

        let sanitized = sanitize_literal_segment(text);
        if sanitized.is_empty() {
            return;
        }

        self.segments_count += 1;
        self.total_chars += sanitized.chars().count();
        self.last_activity_at = Some(Instant::now());

        if self.recent_segments.len() >= MAX_DICTATION_SEGMENTS {
            self.recent_segments.pop_front();
        }
        self.recent_segments
            .push_back(truncate_segment(&sanitized, MAX_DICTATION_SEGMENT_CHARS));
    }

    /// Records an explicit block of an accidental or premature auto-submit attempt.
    pub fn record_auto_submit_blocked(&mut self) {
        self.auto_submit_blocked_count += 1;
    }

    /// Verifies that the current foreground app/window still matches the locked dictation target.
    pub fn matches_target(&self, app_id: Option<&str>, hwnd: Option<isize>) -> bool {
        let Some(ref locked) = self.target else {
            return true;
        };

        if let Some(expected_hwnd) = locked.hwnd
            && hwnd != Some(expected_hwnd)
        {
            return false;
        }

        if let Some(ref expected_app) = locked.app_id {
            match app_id {
                Some(actual_app) if expected_app.eq_ignore_ascii_case(actual_app) => {}
                _ => return false,
            }
        }

        true
    }

    /// Cleanly exits active dictation without auto-submitting.
    /// Transitions to `ReadyForExplicitSubmit` if non-empty segments were recorded, else `Inactive`.
    pub fn finish(&mut self) {
        if !matches!(
            self.state,
            DictationSessionState::Active | DictationSessionState::Paused
        ) {
            return;
        }

        self.last_activity_at = Some(Instant::now());
        if self.segments_count > 0 {
            self.state = DictationSessionState::ReadyForExplicitSubmit;
        } else {
            self.state = DictationSessionState::Inactive;
            self.target = None;
            self.entered_at = None;
        }
    }

    /// Deterministic Escape/shortcut exit from dictation (never auto-submits).
    pub fn exit_via_hotkey(&mut self) -> DictationSessionState {
        self.finish();
        self.state
    }

    /// Exits dictation using the default spoken exit phrases (never auto-submits).
    /// Returns `true` if `phrase` matched a spoken exit phrase while active.
    pub fn exit_via_spoken_phrase(&mut self, phrase: &str) -> bool {
        self.exit_via_spoken_phrase_with_config(phrase, &DictationConfig::default())
    }

    /// Exits dictation if `config.allow_spoken_exit` is enabled and `phrase` matches a configured
    /// spoken exit phrase (never auto-submits).
    pub fn exit_via_spoken_phrase_with_config(
        &mut self,
        phrase: &str,
        config: &DictationConfig,
    ) -> bool {
        if self.state != DictationSessionState::Active || !config.allow_spoken_exit {
            return false;
        }

        let norm = normalize_exit_phrase(phrase);
        if norm.is_empty() {
            return false;
        }

        let matches_phrase = config
            .spoken_exit_phrases
            .iter()
            .any(|candidate| normalize_exit_phrase(candidate) == norm);
        if matches_phrase {
            self.finish();
            true
        } else {
            false
        }
    }

    /// Transitions `ReadyForExplicitSubmit -> Inactive` ONLY after explicit user submit authorization.
    /// Refuses premature submission while still `Active`.
    pub fn mark_submitted(&mut self) -> bool {
        match self.state {
            DictationSessionState::ReadyForExplicitSubmit => {
                self.state = DictationSessionState::Inactive;
                self.target = None;
                self.segments_count = 0;
                self.total_chars = 0;
                self.recent_segments.clear();
                self.entered_at = None;
                self.last_activity_at = Some(Instant::now());
                self.reset_dedup();
                true
            }
            DictationSessionState::Active | DictationSessionState::Paused => {
                self.auto_submit_blocked_count += 1;
                false
            }
            DictationSessionState::Inactive => false,
        }
    }

    /// Cancels the dictation session and discards buffered target/segment state.
    pub fn cancel(&mut self) {
        self.state = DictationSessionState::Inactive;
        self.target = None;
        self.segments_count = 0;
        self.total_chars = 0;
        self.recent_segments.clear();
        self.entered_at = None;
        self.last_activity_at = Some(Instant::now());
        self.reset_dedup();
    }
}

fn sanitize_literal_segment(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_was_cr = false;

    for ch in raw.chars() {
        match ch {
            '\r' => {
                out.push(' ');
                prev_was_cr = true;
            }
            '\n' => {
                if !prev_was_cr {
                    out.push(' ');
                }
                prev_was_cr = false;
            }
            other => {
                out.push(other);
                prev_was_cr = false;
            }
        }
    }

    out.trim().to_string()
}

fn truncate_segment(text: &str, max_chars: usize) -> String {
    let char_count = text.chars().count();
    if char_count <= max_chars {
        return text.to_string();
    }
    let keep = max_chars.saturating_sub(3);
    let mut truncated: String = text.chars().take(keep).collect();
    truncated.push_str("...");
    truncated
}

fn normalize_exit_phrase(raw: &str) -> String {
    raw.trim()
        .to_ascii_lowercase()
        .replace(',', " ")
        .trim_end_matches(['.', '!', '?'])
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literal_segments_preserve_commands_and_never_auto_submit() {
        let mut mgr = DictationSessionManager::new();
        assert!(!mgr.is_active());
        assert!(!mgr.can_submit_explicitly());

        mgr.begin(Some(DictationTarget {
            app_id: Some("notepad".to_string()),
            hwnd: Some(101),
            control_name: Some("RichEdit".to_string()),
        }));
        assert!(mgr.is_active());
        assert!(mgr.entered_at().is_some());
        assert!(mgr.last_activity_at().is_some());

        for cmd in ["Open Chrome", "Run command calc", "Submit the prompt"] {
            mgr.record_literal_segment(cmd);
        }

        assert_eq!(mgr.state(), DictationSessionState::Active);
        assert_eq!(mgr.segments_count(), 3);
        assert_eq!(
            mgr.recent_segments().iter().cloned().collect::<Vec<_>>(),
            vec![
                "Open Chrome".to_string(),
                "Run command calc".to_string(),
                "Submit the prompt".to_string(),
            ]
        );
        assert!(!mgr.can_submit_explicitly());
        // Attempting mark_submitted while Active must be blocked and leave session Active.
        assert!(!mgr.mark_submitted());
        assert_eq!(mgr.state(), DictationSessionState::Active);
        assert_eq!(mgr.auto_submit_blocked_count(), 1);
    }

    #[test]
    fn record_literal_segment_sanitizes_newlines_ignores_empty_and_bounds_log() {
        let mut mgr = DictationSessionManager::new();
        mgr.begin(None);

        mgr.record_literal_segment("");
        mgr.record_literal_segment("   \t  ");
        mgr.record_literal_segment("\r\n");
        mgr.record_literal_segment("\n  \r");
        assert_eq!(mgr.segments_count(), 0);
        assert_eq!(mgr.total_chars(), 0);
        assert_eq!(mgr.auto_submit_blocked_count(), 2);

        mgr.record_literal_segment("First line\r\nSecond line\nThird line\r");
        assert_eq!(mgr.segments_count(), 1);
        assert_eq!(
            mgr.recent_segments().back().map(String::as_str),
            Some("First line Second line Third line")
        );
        assert!(!mgr.recent_segments().back().unwrap().contains(['\r', '\n']));
        assert_eq!(mgr.auto_submit_blocked_count(), 3);

        // Verify bounded history retains only the last MAX_DICTATION_SEGMENTS and caps chars.
        let long_text = "x".repeat(MAX_DICTATION_SEGMENT_CHARS + 50);
        mgr.record_literal_segment(&long_text);
        assert_eq!(
            mgr.recent_segments().back().unwrap().chars().count(),
            MAX_DICTATION_SEGMENT_CHARS
        );

        for i in 0..20 {
            mgr.record_literal_segment(&format!("seg-{i}"));
        }
        assert_eq!(mgr.segments_count(), 22);
        assert_eq!(mgr.recent_segments().len(), MAX_DICTATION_SEGMENTS);
        assert_eq!(
            mgr.recent_segments().front().map(String::as_str),
            Some("seg-4")
        );
        assert_eq!(
            mgr.recent_segments().back().map(String::as_str),
            Some("seg-19")
        );
    }

    #[test]
    fn explicit_finish_and_mark_submitted_vs_cancel_lifecycle() {
        let mut mgr = DictationSessionManager::new();

        // Empty session finishing transitions straight to Inactive (nothing to submit).
        mgr.begin(Some(DictationTarget {
            app_id: Some("antigravity".to_string()),
            hwnd: Some(500),
            control_name: None,
        }));
        assert_eq!(mgr.exit_via_hotkey(), DictationSessionState::Inactive);
        assert!(!mgr.can_submit_explicitly());
        assert!(mgr.target().is_none());

        // Non-empty session exiting via hotkey moves to ReadyForExplicitSubmit, then mark_submitted -> Inactive.
        mgr.begin(Some(DictationTarget {
            app_id: Some("antigravity".to_string()),
            hwnd: Some(500),
            control_name: None,
        }));
        mgr.record_literal_segment("Draft a release note");
        assert_eq!(
            mgr.exit_via_hotkey(),
            DictationSessionState::ReadyForExplicitSubmit
        );
        assert!(mgr.can_submit_explicitly());
        assert!(!mgr.is_active());
        assert!(mgr.mark_submitted());
        assert_eq!(mgr.state(), DictationSessionState::Inactive);
        assert!(!mgr.can_submit_explicitly());
        assert!(!mgr.mark_submitted());

        // Spoken exit phrase check: non-exit phrase stays Active, valid exit phrase moves to ReadyForExplicitSubmit.
        mgr.begin(None);
        mgr.record_literal_segment("Build the widget");
        assert!(!mgr.exit_via_spoken_phrase("Open Chrome"));
        assert_eq!(mgr.state(), DictationSessionState::Active);

        let disabled_cfg = DictationConfig {
            allow_spoken_exit: false,
            ..DictationConfig::default()
        };
        assert!(!mgr.exit_via_spoken_phrase_with_config("Finish dictation.", &disabled_cfg));
        assert_eq!(mgr.state(), DictationSessionState::Active);

        assert!(mgr.exit_via_spoken_phrase("Finish dictation."));
        assert_eq!(mgr.state(), DictationSessionState::ReadyForExplicitSubmit);

        // Cancel discards buffered state and transitions to Inactive.
        mgr.begin(Some(DictationTarget {
            app_id: Some("notepad".to_string()),
            hwnd: Some(777),
            control_name: None,
        }));
        mgr.record_literal_segment("Unsaved text");
        mgr.cancel();
        assert_eq!(mgr.state(), DictationSessionState::Inactive);
        assert!(!mgr.can_submit_explicitly());
        assert!(mgr.target().is_none());
        assert_eq!(mgr.segments_count(), 0);
        assert_eq!(mgr.total_chars(), 0);
        assert!(mgr.recent_segments().is_empty());
        assert!(mgr.entered_at().is_none());
    }

    #[test]
    fn target_lock_and_mismatch_detection_catch_foreground_drift() {
        let mut mgr = DictationSessionManager::new();
        assert!(mgr.matches_target(Some("chrome"), Some(999)));

        mgr.begin(Some(DictationTarget {
            app_id: Some("notepad".to_string()),
            hwnd: Some(1000),
            control_name: Some("Edit".to_string()),
        }));
        assert!(mgr.matches_target(Some("notepad"), Some(1000)));
        assert!(mgr.matches_target(Some("Notepad"), Some(1000)));
        assert!(!mgr.matches_target(Some("chrome"), Some(1000)));
        assert!(!mgr.matches_target(Some("notepad"), Some(2000)));
        assert!(!mgr.matches_target(Some("notepad"), None));
        assert!(!mgr.matches_target(None, None));

        mgr.begin(Some(DictationTarget {
            app_id: Some("notepad".to_string()),
            hwnd: None,
            control_name: None,
        }));
        assert!(mgr.matches_target(Some("notepad"), Some(1000)));
        assert!(mgr.matches_target(Some("notepad"), None));
        assert!(!mgr.matches_target(Some("chrome"), Some(1000)));
        assert!(!mgr.matches_target(None, None));
    }
}
