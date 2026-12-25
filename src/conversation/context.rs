use crate::execution::action::SelectionKind;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::time::{Duration, Instant};

pub const MAX_HISTORY_ENTRIES: usize = 8;
pub const MAX_FIELD_CHARS: usize = 512;
pub const DEFAULT_CONTEXT_TTL_SECS: u64 = 300;
pub const MAX_UNDO_STACK: usize = 8;
pub const MAX_CLIPBOARD_HISTORY: usize = 16;
pub const MAX_CLIPBOARD_ENTRY_CHARS: usize = 8192;

/// Monotonic identifier for a spoken or typed conversation turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TurnId(pub u64);

/// Bounded record of a single conversation turn and its resolved entities.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversationTurn {
    pub id: TurnId,
    pub transcript: String,
    pub task_id: Option<u64>,
    pub resolved_apps: Vec<String>,
    pub resolved_query: Option<String>,
    pub destination: Option<AiDestination>,
    pub was_cancelled: bool,
}

/// Target AI web destination for reused queries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AiDestination {
    SearchEngine,
    Gemini,
    ChatGpt,
}

impl AiDestination {
    pub fn display_name(self) -> &'static str {
        match self {
            Self::SearchEngine => "Web Search",
            Self::Gemini => "Gemini",
            Self::ChatGpt => "ChatGPT",
        }
    }

    pub fn url_for_query(self, query: Option<&str>) -> String {
        match self {
            Self::SearchEngine => match query {
                Some(q) if !q.trim().is_empty() => {
                    format!("https://www.google.com/search?q={}", url_encode(q))
                }
                _ => "https://www.google.com/".to_string(),
            },
            Self::Gemini => "https://gemini.google.com/app".to_string(),
            Self::ChatGpt => "https://chatgpt.com/".to_string(),
        }
    }
}

/// Hints identifying the currently verified desktop/IDE input target for dictation/submission.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputTargetHint {
    pub app_id: String,
    pub window_title_hint: Option<String>,
    pub hwnd_raw: Option<isize>,
}

/// Sanitized snapshot of text recently extracted via `ReadPage`, `ReadActiveWindow`,
/// `ReadSelectedText`, or `ReadClipboard` for immediate contextual follow-ups (`Summarize it`, `Copy important points`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ExtractedContentSnapshot {
    pub source_label: String,
    pub summary: String,
    pub important_points: Vec<String>,
    pub extracted_commands: Vec<String>,
    pub sanitized_body: String,
    pub has_injection_signals: bool,
}

/// Completion status of a recorded task history entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum TaskHistoryStatus {
    #[default]
    Succeeded,
    Failed,
    Cancelled,
}

/// Candidate item inside a temporary numbered selection list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelectionCandidate {
    pub index: usize,
    pub label: String,
    pub hwnd: Option<isize>,
    pub pid: Option<u32>,
    pub app_id: Option<String>,
    pub tab_id: Option<String>,
    pub url: Option<String>,
    pub result_index: Option<usize>,
}

/// Ephemeral numbered selection menu bound to a TTL and workflow generation.
#[derive(Debug, Clone)]
pub struct NumberedSelectionList {
    pub kind: SelectionKind,
    pub items: Vec<SelectionCandidate>,
    pub created_at: Instant,
    pub ttl: Duration,
    pub generation: u64,
}

impl NumberedSelectionList {
    pub fn is_expired(&self) -> bool {
        self.created_at.elapsed() >= self.ttl
    }

    pub fn get(&self, index: usize) -> Option<&SelectionCandidate> {
        if self.is_expired() {
            return None;
        }
        self.items.iter().find(|item| item.index == index)
    }

    pub fn format_numbered(&self) -> String {
        self.items
            .iter()
            .map(|item| format!("{}. {}", item.index, item.label))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// Reversible desktop/browser action captured for `UndoLastAction`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UndoEntry {
    RestoreWindowFocus {
        hwnd: isize,
        app_id: Option<String>,
        title_hint: String,
    },
    RestoreWindowLayout {
        hwnd: isize,
        was_minimized: bool,
        was_maximized: bool,
        rect: Option<(i32, i32, i32, i32)>,
    },
    SwitchBackTab {
        browser_id: String,
        tab_id: String,
        title: String,
    },
}

/// Bounded, opt-in, in-memory-only clipboard history buffer (never persisted or logged).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClipboardHistoryBuffer {
    items: Vec<String>,
}

impl ClipboardHistoryBuffer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, text: String, enabled: bool) {
        if !enabled || text.trim().is_empty() {
            return;
        }
        let bounded = clamp_text_to(&text, MAX_CLIPBOARD_ENTRY_CHARS);
        if self.items.first().is_some_and(|head| head == &bounded) {
            return;
        }
        self.items.insert(0, bounded);
        if self.items.len() > MAX_CLIPBOARD_HISTORY {
            self.items.truncate(MAX_CLIPBOARD_HISTORY);
        }
    }

    pub fn list(&self) -> &[String] {
        &self.items
    }

    pub fn get(&self, index_1based: usize) -> Option<&str> {
        if index_1based == 0 {
            return None;
        }
        self.items.get(index_1based - 1).map(String::as_str)
    }

    pub fn clear(&mut self) {
        self.items.clear();
    }
}

/// Bounded record of a recently planned or executed task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskHistoryEntry {
    pub task_id: u64,
    pub utterance: String,
    pub app_id: Option<String>,
    pub browser_id: Option<String>,
    pub query: Option<String>,
    pub destination: Option<AiDestination>,
    pub was_cancelled: bool,
    #[serde(default)]
    pub status: TaskHistoryStatus,
}

/// Bounded structured conversation context (never retains an unlimited raw transcript).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TaskContext {
    pub active_app: Option<String>,
    pub active_browser: Option<String>,
    pub active_folder: Option<String>,
    pub active_query: Option<String>,
    pub active_destination: Option<AiDestination>,
    pub active_input_target: Option<InputTargetHint>,
    pub active_workflow_id: Option<u64>,
    pub last_task_id: Option<u64>,
    pub interrupted_utterance: Option<String>,
    #[serde(skip)]
    pub last_extracted_content: Option<ExtractedContentSnapshot>,
    #[serde(skip)]
    pub live_foreground_app: Option<String>,
    #[serde(skip)]
    pub live_foreground_window: Option<InputTargetHint>,
    #[serde(skip)]
    pub live_fallback_window: Option<InputTargetHint>,
    #[serde(skip)]
    pub live_foreground_is_vca: bool,
    #[serde(skip)]
    pub live_browser_connected: Option<String>,
    #[serde(skip)]
    pub last_successful_action: Option<String>,
    #[serde(skip)]
    pub last_attempted_action: Option<String>,
    #[serde(skip)]
    pub last_failed_action: Option<String>,
    #[serde(skip)]
    pub last_action_result: Option<String>,
    #[serde(skip)]
    pub last_target_verification_failed: bool,
    #[serde(skip)]
    pub active_selection: Option<NumberedSelectionList>,
    #[serde(skip)]
    pub cached_search_results: Vec<SelectionCandidate>,
    #[serde(skip)]
    pub cached_search_url: Option<String>,
    #[serde(skip)]
    pub reading_section_offset: usize,
    #[serde(skip)]
    pub undo_stack: Vec<UndoEntry>,
    #[serde(skip)]
    pub clipboard_history: ClipboardHistoryBuffer,
    history: VecDeque<TaskHistoryEntry>,
    turns: VecDeque<ConversationTurn>,
    recent_apps: VecDeque<String>,
    next_turn_id: u64,
    #[serde(skip)]
    updated_at: Option<Instant>,
    #[serde(skip)]
    ttl: Option<Duration>,
}

impl TaskContext {
    pub fn history(&self) -> &VecDeque<TaskHistoryEntry> {
        &self.history
    }

    pub fn turns(&self) -> &VecDeque<ConversationTurn> {
        &self.turns
    }

    pub fn recent_apps(&self) -> &VecDeque<String> {
        &self.recent_apps
    }

    pub fn with_ttl(mut self, ttl: Duration) -> Self {
        self.ttl = Some(ttl);
        self
    }

    pub fn ttl(&self) -> Option<Duration> {
        self.ttl
    }

    pub fn set_ttl(&mut self, ttl: Option<Duration>) {
        self.ttl = ttl;
    }

    pub fn is_expired(&self) -> bool {
        match (self.ttl, self.updated_at) {
            (Some(ttl), Some(ts)) => ts.elapsed() >= ttl,
            _ => false,
        }
    }

    pub fn expire_if_needed(&mut self) -> bool {
        if self.is_expired() {
            self.reset();
            true
        } else {
            false
        }
    }

    pub fn reset(&mut self) {
        self.active_app = None;
        self.active_browser = None;
        self.active_folder = None;
        self.active_query = None;
        self.active_destination = None;
        self.active_input_target = None;
        self.active_workflow_id = None;
        self.last_task_id = None;
        self.interrupted_utterance = None;
        self.last_extracted_content = None;
        self.live_foreground_app = None;
        self.live_foreground_window = None;
        self.live_fallback_window = None;
        self.live_foreground_is_vca = false;
        self.live_browser_connected = None;
        self.last_successful_action = None;
        self.last_attempted_action = None;
        self.last_failed_action = None;
        self.last_action_result = None;
        self.last_target_verification_failed = false;
        self.active_selection = None;
        self.cached_search_results.clear();
        self.cached_search_url = None;
        self.reading_section_offset = 0;
        self.undo_stack.clear();
        self.clipboard_history.clear();
        self.history.clear();
        self.turns.clear();
        self.recent_apps.clear();
        self.updated_at = None;
    }

    /// Clears transient active-task and extracted-content state while preserving
    /// conversation history, recent app context, clipboard history, and separate persistent user preferences.
    pub fn clear_task_and_extracted_context(&mut self) {
        self.active_workflow_id = None;
        self.active_query = None;
        self.active_destination = None;
        self.active_input_target = None;
        self.interrupted_utterance = None;
        self.last_extracted_content = None;
        self.live_foreground_app = None;
        self.live_foreground_window = None;
        self.live_fallback_window = None;
        self.live_foreground_is_vca = false;
        self.live_browser_connected = None;
        self.last_successful_action = None;
        self.last_attempted_action = None;
        self.last_failed_action = None;
        self.last_action_result = None;
        self.last_target_verification_failed = false;
        self.active_selection = None;
        self.cached_search_results.clear();
        self.cached_search_url = None;
        self.reading_section_offset = 0;
        self.undo_stack.clear();
        self.touch();
    }

    /// Records the latest attempted action summary and updates last-successful/last-failed fields.
    pub fn record_action_outcome(&mut self, summary: impl Into<String>, status: TaskHistoryStatus) {
        let bounded = clamp_text(&summary.into());
        self.last_attempted_action = Some(bounded.clone());
        self.last_action_result = Some(bounded.clone());
        match status {
            TaskHistoryStatus::Succeeded => {
                self.last_successful_action = Some(bounded);
                self.last_target_verification_failed = false;
            }
            TaskHistoryStatus::Failed => {
                self.last_failed_action = Some(bounded);
            }
            TaskHistoryStatus::Cancelled => {}
        }
        self.touch();
    }

    /// Pushes a reversible action onto the bounded undo stack (max `MAX_UNDO_STACK`).
    pub fn push_undo(&mut self, entry: UndoEntry) {
        if self.undo_stack.len() >= MAX_UNDO_STACK {
            self.undo_stack.remove(0);
        }
        self.undo_stack.push(entry);
        self.touch();
    }

    pub fn touch(&mut self) {
        self.updated_at = Some(Instant::now());
    }

    pub fn set_active_workflow(&mut self, workflow_id: u64) {
        self.active_workflow_id = Some(workflow_id);
        self.touch();
    }

    pub fn clear_active_workflow(&mut self) {
        self.active_workflow_id = None;
    }

    pub fn record_turn(
        &mut self,
        transcript: impl Into<String>,
        task_id: Option<u64>,
        resolved_apps: Vec<String>,
        resolved_query: Option<String>,
        destination: Option<AiDestination>,
        was_cancelled: bool,
    ) -> TurnId {
        self.next_turn_id = self.next_turn_id.saturating_add(1).max(1);
        let id = TurnId(self.next_turn_id);
        let bounded_apps: Vec<String> = resolved_apps
            .into_iter()
            .filter_map(|app| {
                let trimmed = app.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    Some(clamp_text(trimmed))
                }
            })
            .take(MAX_HISTORY_ENTRIES)
            .collect();

        if !was_cancelled {
            for app in &bounded_apps {
                self.push_recent_app(app);
            }
            if let Some(tid) = task_id {
                self.last_task_id = Some(tid);
            }
        }
        if self.turns.len() >= MAX_HISTORY_ENTRIES {
            self.turns.pop_front();
        }
        self.turns.push_back(ConversationTurn {
            id,
            transcript: clamp_text(&transcript.into()),
            task_id,
            resolved_apps: bounded_apps,
            resolved_query: resolved_query.map(|q| clamp_text(&q)),
            destination,
            was_cancelled,
        });
        self.touch();
        id
    }

    pub fn push_recent_app(&mut self, app_id: &str) {
        let trimmed = app_id.trim();
        if trimmed.is_empty() {
            return;
        }
        let bounded = clamp_text(trimmed);
        if let Some(pos) = self.recent_apps.iter().position(|a| a == &bounded) {
            self.recent_apps.remove(pos);
        }
        if self.recent_apps.len() >= MAX_HISTORY_ENTRIES {
            self.recent_apps.pop_front();
        }
        self.recent_apps.push_back(bounded);
    }

    pub fn record_app_focus(&mut self, app_id: &str) {
        let trimmed = app_id.trim();
        if trimmed.is_empty() {
            return;
        }
        let bounded = clamp_text(trimmed);
        self.active_app = Some(bounded.clone());
        self.push_recent_app(&bounded);
        self.touch();
    }

    pub fn last_non_cancelled_turn(&self) -> Option<&ConversationTurn> {
        self.turns.iter().rev().find(|t| !t.was_cancelled)
    }

    pub fn last_non_cancelled_history(&self) -> Option<&TaskHistoryEntry> {
        self.history.iter().rev().find(|e| !e.was_cancelled)
    }

    /// Returns the active query or the most recent non-cancelled turn/history query.
    pub fn last_query(&self) -> Option<&str> {
        if let Some(ref q) = self.active_query
            && !q.trim().is_empty()
        {
            return Some(q.as_str());
        }
        if let Some(q) = self.turns.iter().rev().find_map(|turn| {
            (!turn.was_cancelled)
                .then_some(turn.resolved_query.as_deref())
                .flatten()
                .filter(|q| !q.trim().is_empty())
        }) {
            return Some(q);
        }
        self.history.iter().rev().find_map(|entry| {
            (!entry.was_cancelled)
                .then_some(entry.query.as_deref())
                .flatten()
                .filter(|q| !q.trim().is_empty())
        })
    }

    /// Returns the most recent non-cancelled application ID, falling back to `active_app`.
    pub fn last_app(&self) -> Option<&str> {
        if let Some(ref app) = self.active_app
            && !app.trim().is_empty()
        {
            return Some(app.as_str());
        }
        if let Some(app) = self.recent_apps.back().filter(|a| !a.trim().is_empty()) {
            return Some(app.as_str());
        }
        if let Some(app) = self.turns.iter().rev().find_map(|turn| {
            (!turn.was_cancelled)
                .then(|| turn.resolved_apps.last().map(String::as_str))
                .flatten()
        }) {
            return Some(app);
        }
        self.history.iter().rev().find_map(|entry| {
            (!entry.was_cancelled)
                .then_some(entry.app_id.as_deref())
                .flatten()
        })
    }

    /// Returns up to `limit` distinct non-cancelled recent apps in most-recent-first order.
    pub fn ambiguous_recent_apps(&self, limit: usize) -> Vec<&str> {
        if limit == 0 {
            return Vec::new();
        }
        let mut out: Vec<&str> = Vec::with_capacity(limit.min(MAX_HISTORY_ENTRIES));
        for app in self.recent_apps.iter().rev() {
            let s = app.as_str();
            if !s.trim().is_empty() && !out.contains(&s) {
                out.push(s);
                if out.len() >= limit {
                    break;
                }
            }
        }
        out
    }

    pub fn push_history(&mut self, mut entry: TaskHistoryEntry) {
        entry.utterance = clamp_text(&entry.utterance);
        entry.app_id = entry.app_id.map(|a| clamp_text(&a));
        entry.browser_id = entry.browser_id.map(|b| clamp_text(&b));
        entry.query = entry.query.map(|q| clamp_text(&q));

        if self.history.len() >= MAX_HISTORY_ENTRIES {
            self.history.pop_front();
        }
        self.last_task_id = Some(entry.task_id);
        if !entry.was_cancelled
            && let Some(ref app) = entry.app_id
        {
            self.push_recent_app(app);
        }
        self.history.push_back(entry);
        self.touch();
    }

    pub fn mark_task_status(&mut self, task_id: u64, status: TaskHistoryStatus) {
        for item in self.history.iter_mut().rev() {
            if item.task_id == task_id {
                item.status = status;
                if status == TaskHistoryStatus::Cancelled {
                    item.was_cancelled = true;
                }
            }
        }
        self.touch();
    }

    pub fn mark_task_cancelled(&mut self, task_id: u64) {
        let mut cancelled_apps = Vec::new();
        for item in self.history.iter_mut().rev() {
            if item.task_id == task_id {
                item.was_cancelled = true;
                item.status = TaskHistoryStatus::Cancelled;
                self.interrupted_utterance = Some(clamp_text(&item.utterance));
                if let Some(ref app) = item.app_id {
                    cancelled_apps.push(app.clone());
                }
            }
        }
        for turn in self.turns.iter_mut().rev() {
            if turn.task_id == Some(task_id) {
                turn.was_cancelled = true;
                if self.interrupted_utterance.is_none() {
                    self.interrupted_utterance = Some(clamp_text(&turn.transcript));
                }
                cancelled_apps.extend(turn.resolved_apps.iter().cloned());
            }
        }
        self.prune_cancelled_apps(&cancelled_apps);
    }

    pub fn mark_turn_cancelled(&mut self, turn_id: TurnId) -> bool {
        let mut matched_task_id = None;
        let mut cancelled_apps = Vec::new();
        let mut found = false;
        if let Some(turn) = self.turns.iter_mut().find(|t| t.id == turn_id) {
            turn.was_cancelled = true;
            found = true;
            matched_task_id = turn.task_id;
            self.interrupted_utterance = Some(clamp_text(&turn.transcript));
            cancelled_apps.extend(turn.resolved_apps.iter().cloned());
        }
        if let Some(task_id) = matched_task_id {
            for item in self.history.iter_mut().rev() {
                if item.task_id == task_id {
                    item.was_cancelled = true;
                    item.status = TaskHistoryStatus::Cancelled;
                    if let Some(ref app) = item.app_id {
                        cancelled_apps.push(app.clone());
                    }
                }
            }
        }
        if found {
            self.prune_cancelled_apps(&cancelled_apps);
        }
        found
    }

    /// Returns the most recent non-cancelled browser or default fallback.
    pub fn preferred_browser<'a>(&'a self, default_browser: &'a str) -> &'a str {
        self.active_browser.as_deref().unwrap_or(default_browser)
    }

    /// Returns another known browser if the user says "use the other browser".
    pub fn alternative_browser(&self, default_browser: &str) -> &'static str {
        match self.preferred_browser(default_browser) {
            "chrome" => "edge",
            "edge" => "chrome",
            _ => "edge",
        }
    }

    /// Returns the live OS non-VCA foreground application id when observed, falling back to
    /// the top non-VCA window behind VCA only if VCA's own UI currently holds focus.
    pub fn effective_live_app(&self) -> Option<&str> {
        self.live_foreground_app.as_deref().or_else(|| {
            if self.live_foreground_is_vca {
                self.live_fallback_window
                    .as_ref()
                    .map(|w| w.app_id.as_str())
            } else {
                None
            }
        })
    }

    /// Returns the live OS non-VCA foreground window hint when observed, or top non-VCA
    /// window behind VCA when VCA itself currently owns OS focus.
    pub fn effective_live_window(&self) -> Option<&InputTargetHint> {
        let fallback = if self.live_foreground_is_vca {
            self.live_fallback_window.as_ref()
        } else {
            None
        };
        self.live_foreground_window.as_ref().or(fallback)
    }

    /// Returns `true` when an actual non-VCA desktop window (not VCA itself) is currently in
    /// the OS foreground and does not match `expected_app_id`.
    pub fn is_unrelated_non_vca_foreground(&self, expected_app_id: &str) -> bool {
        self.live_foreground_app
            .as_deref()
            .is_some_and(|fg| !fg.eq_ignore_ascii_case(expected_app_id))
    }

    #[cfg(test)]
    pub fn force_stale_for_test(&mut self, age: Duration) {
        self.updated_at = Some(Instant::now().checked_sub(age).unwrap_or_else(Instant::now));
    }

    fn has_non_cancelled_app(&self, app_id: &str) -> bool {
        self.turns
            .iter()
            .any(|t| !t.was_cancelled && t.resolved_apps.iter().any(|a| a == app_id))
            || self
                .history
                .iter()
                .any(|h| !h.was_cancelled && h.app_id.as_deref() == Some(app_id))
    }

    fn prune_cancelled_apps(&mut self, cancelled_apps: &[String]) {
        if cancelled_apps.is_empty() {
            return;
        }
        let still_active: Vec<String> = cancelled_apps
            .iter()
            .filter(|app| self.has_non_cancelled_app(app))
            .cloned()
            .collect();
        self.recent_apps.retain(|app| {
            !cancelled_apps.iter().any(|c| c == app) || still_active.iter().any(|s| s == app)
        });
        if let Some(ref current) = self.active_app
            && cancelled_apps.iter().any(|c| c == current)
            && !still_active.iter().any(|s| s == current)
        {
            self.active_app = self.recent_apps.back().cloned();
        }
    }
}

fn clamp_text(input: &str) -> String {
    clamp_text_to(input, MAX_FIELD_CHARS)
}

fn clamp_text_to(input: &str, max_chars: usize) -> String {
    if input.len() <= max_chars {
        return input.to_string();
    }
    match input.char_indices().nth(max_chars) {
        Some((byte_idx, _)) => input[..byte_idx].to_string(),
        None => input.to_string(),
    }
}

fn url_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len() * 2);
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            b' ' => out.push('+'),
            other => {
                out.push('%');
                out.push(hex_nibble(other >> 4));
                out.push(hex_nibble(other & 0x0F));
            }
        }
    }
    out
}

fn hex_nibble(n: u8) -> char {
    match n {
        0..=9 => (b'0' + n) as char,
        10..=15 => (b'A' + (n - 10)) as char,
        _ => '0',
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_window_eviction_and_field_truncation() {
        let mut ctx = TaskContext::default();
        let long_transcript = "a".repeat(MAX_FIELD_CHARS + 120);
        let long_utf8_query = "₹".repeat(MAX_FIELD_CHARS + 25);

        for i in 1..=12u64 {
            let app = format!("app_{i}");
            ctx.record_turn(
                long_transcript.clone(),
                Some(i),
                vec![app.clone()],
                Some(long_utf8_query.clone()),
                Some(AiDestination::SearchEngine),
                false,
            );
            ctx.push_history(TaskHistoryEntry {
                task_id: i,
                utterance: long_transcript.clone(),
                app_id: Some(app),
                browser_id: None,
                query: Some(long_utf8_query.clone()),
                destination: Some(AiDestination::SearchEngine),
                was_cancelled: false,
                status: TaskHistoryStatus::Succeeded,
            });
        }

        assert_eq!(ctx.turns().len(), MAX_HISTORY_ENTRIES);
        assert_eq!(ctx.history().len(), MAX_HISTORY_ENTRIES);
        assert_eq!(ctx.recent_apps().len(), MAX_HISTORY_ENTRIES);

        let first_turn = ctx.turns().front().unwrap();
        assert_eq!(first_turn.task_id, Some(5));
        assert_eq!(first_turn.transcript.chars().count(), MAX_FIELD_CHARS);
        assert_eq!(
            first_turn.resolved_query.as_ref().unwrap().chars().count(),
            MAX_FIELD_CHARS
        );

        let first_hist = ctx.history().front().unwrap();
        assert_eq!(first_hist.task_id, 5);
        assert_eq!(first_hist.utterance.chars().count(), MAX_FIELD_CHARS);
        assert_eq!(
            first_hist.query.as_ref().unwrap().chars().count(),
            MAX_FIELD_CHARS
        );
    }

    #[test]
    fn turn_id_monotonicity_and_mark_task_cancelled_synchronizes_turns_and_history() {
        let mut ctx = TaskContext::default();
        let t1 = ctx.record_turn(
            "Open Chrome",
            Some(10),
            vec!["chrome".to_string()],
            None,
            None,
            false,
        );
        ctx.push_history(TaskHistoryEntry {
            task_id: 10,
            utterance: "Open Chrome".to_string(),
            app_id: Some("chrome".to_string()),
            browser_id: Some("chrome".to_string()),
            query: None,
            destination: None,
            was_cancelled: false,
            status: TaskHistoryStatus::Succeeded,
        });

        let t2 = ctx.record_turn(
            "Open Edge",
            Some(11),
            vec!["edge".to_string()],
            None,
            None,
            false,
        );
        ctx.push_history(TaskHistoryEntry {
            task_id: 11,
            utterance: "Open Edge".to_string(),
            app_id: Some("edge".to_string()),
            browser_id: Some("edge".to_string()),
            query: None,
            destination: None,
            was_cancelled: false,
            status: TaskHistoryStatus::Succeeded,
        });
        ctx.active_app = Some("edge".to_string());

        assert!(t1.0 < t2.0);
        assert_eq!(ctx.ambiguous_recent_apps(8), vec!["edge", "chrome"]);

        ctx.mark_task_cancelled(11);
        assert!(ctx.history().back().unwrap().was_cancelled);
        assert!(ctx.turns().back().unwrap().was_cancelled);
        assert_eq!(ctx.interrupted_utterance.as_deref(), Some("Open Edge"));
        assert_eq!(ctx.last_non_cancelled_turn().unwrap().id, t1);
        assert_eq!(ctx.last_non_cancelled_history().unwrap().task_id, 10);
        assert_eq!(ctx.ambiguous_recent_apps(8), vec!["chrome"]);
        assert_eq!(ctx.last_app(), Some("chrome"));

        // Cancelling by TurnId also synchronizes the matching history entry.
        assert!(ctx.mark_turn_cancelled(t1));
        assert!(ctx.turns().front().unwrap().was_cancelled);
        assert!(ctx.history().front().unwrap().was_cancelled);
        assert!(ctx.ambiguous_recent_apps(8).is_empty());
        assert!(!ctx.mark_turn_cancelled(TurnId(999)));

        // TurnId remains monotonic across reset().
        ctx.reset();
        let t3 = ctx.record_turn("Open Notepad", Some(12), vec![], None, None, false);
        assert!(t3.0 > t2.0);
    }

    #[test]
    fn active_query_and_ai_destination_retained_for_reuse_scenarios() {
        let mut ctx = TaskContext {
            active_query: Some("gold rate today".to_string()),
            active_destination: Some(AiDestination::SearchEngine),
            active_browser: Some("chrome".to_string()),
            ..Default::default()
        };

        assert_eq!(ctx.last_query(), Some("gold rate today"));
        assert_eq!(ctx.active_destination, Some(AiDestination::SearchEngine));
        assert_eq!(ctx.preferred_browser("edge"), "chrome");
        assert_eq!(ctx.alternative_browser("edge"), "edge");

        // Switching to ChatGPT retains the query in context.
        ctx.active_destination = Some(AiDestination::ChatGpt);
        assert_eq!(ctx.last_query(), Some("gold rate today"));
        assert_eq!(
            ctx.active_destination
                .unwrap()
                .url_for_query(ctx.last_query()),
            "https://chatgpt.com/"
        );

        // Falls back to most recent non-cancelled turn/history query when active_query is cleared.
        ctx.active_query = None;
        ctx.record_turn(
            "Ask Gemini silver price",
            Some(1),
            vec!["chrome".to_string()],
            Some("silver price".to_string()),
            Some(AiDestination::Gemini),
            false,
        );
        ctx.record_turn(
            "Cancelled query",
            Some(2),
            vec![],
            Some("secret ignored".to_string()),
            None,
            true,
        );
        assert_eq!(ctx.last_query(), Some("silver price"));
    }

    #[test]
    fn ambiguous_multi_app_history_vs_unambiguous_single_app() {
        let mut single = TaskContext::default();
        single.record_app_focus("notepad");
        assert_eq!(single.last_app(), Some("notepad"));
        assert_eq!(single.ambiguous_recent_apps(5), vec!["notepad"]);

        let mut multi = TaskContext::default();
        multi.record_app_focus("chrome");
        multi.record_app_focus("edge");
        assert_eq!(multi.last_app(), Some("edge"));
        assert_eq!(multi.ambiguous_recent_apps(8), vec!["edge", "chrome"]);
        assert_eq!(multi.ambiguous_recent_apps(1), vec!["edge"]);
        assert!(multi.ambiguous_recent_apps(0).is_empty());

        // Re-focusing an earlier app moves it to most recent without duplicating.
        multi.record_app_focus("chrome");
        assert_eq!(multi.last_app(), Some("chrome"));
        assert_eq!(multi.ambiguous_recent_apps(8), vec!["chrome", "edge"]);
    }

    #[test]
    fn workflow_tracking_ttl_expiration_and_full_reset() {
        let mut ctx = TaskContext::default().with_ttl(Duration::ZERO);
        ctx.set_active_workflow(42);
        ctx.record_app_focus("vscode");
        ctx.active_query = Some("rust async".to_string());
        ctx.active_destination = Some(AiDestination::Gemini);
        ctx.active_folder = Some("projects".to_string());
        ctx.active_browser = Some("edge".to_string());
        assert_eq!(ctx.active_workflow_id, Some(42));
        assert_eq!(ctx.ttl(), Some(Duration::ZERO));

        // Duration::ZERO expires immediately once touched.
        assert!(ctx.is_expired());
        assert!(ctx.expire_if_needed());
        assert_eq!(ctx.active_workflow_id, None);
        assert_eq!(ctx.active_app, None);
        assert_eq!(ctx.active_browser, None);
        assert_eq!(ctx.active_folder, None);
        assert_eq!(ctx.active_query, None);
        assert_eq!(ctx.active_destination, None);
        assert!(ctx.recent_apps().is_empty());
        assert!(!ctx.is_expired());

        // Non-zero TTL does not expire while fresh, expires when forced stale.
        ctx.set_ttl(Some(Duration::from_secs(60)));
        ctx.set_active_workflow(99);
        ctx.record_app_focus("chrome");
        assert!(!ctx.is_expired());
        assert!(!ctx.expire_if_needed());

        ctx.force_stale_for_test(Duration::from_secs(120));
        assert!(ctx.is_expired());
        assert!(ctx.expire_if_needed());
        assert_eq!(ctx.active_workflow_id, None);

        // clear_active_workflow only clears workflow id.
        ctx.set_active_workflow(7);
        ctx.record_app_focus("edge");
        ctx.clear_active_workflow();
        assert_eq!(ctx.active_workflow_id, None);
        assert_eq!(ctx.last_app(), Some("edge"));
    }
}
