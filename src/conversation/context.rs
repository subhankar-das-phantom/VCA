use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

const MAX_HISTORY_ENTRIES: usize = 8;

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
    pub last_task_id: Option<u64>,
    pub interrupted_utterance: Option<String>,
    history: VecDeque<TaskHistoryEntry>,
}

impl TaskContext {
    pub fn history(&self) -> &VecDeque<TaskHistoryEntry> {
        &self.history
    }

    pub fn push_history(&mut self, entry: TaskHistoryEntry) {
        if self.history.len() >= MAX_HISTORY_ENTRIES {
            self.history.pop_front();
        }
        self.last_task_id = Some(entry.task_id);
        self.history.push_back(entry);
    }

    pub fn mark_task_cancelled(&mut self, task_id: u64) {
        if let Some(item) = self.history.iter_mut().rev().find(|e| e.task_id == task_id) {
            item.was_cancelled = true;
            self.interrupted_utterance = Some(item.utterance.clone());
        }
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
