use crate::diagnostics::StageTimestamps;
use crate::interaction::contracts::TargetKind;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::PathBuf;

/// Monotonic identifier for a single atomic action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ActionId(pub u64);

/// Monotonic identifier for a planned multi-step or single-step task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TaskId(pub u64);

/// Explicit action lifecycle states required by the execution engine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExecutionLifecycle {
    Created,
    Planned,
    Validated,
    Dispatched,
    Executing,
    Verifying,
    Completed,
    Cancelled { reason: String },
    Failed { error: String },
}

/// Post-execution verification state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum VerificationStatus {
    Pending,
    Verified { detail: String },
    DispatchedOnly { detail: String },
    Skipped { reason: String },
    Failed { reason: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ScrollDirection {
    Up,
    Down,
    Left,
    Right,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ToggleDesiredState {
    Toggle,
    Check,
    Uncheck,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ExpandDesiredState {
    Expand,
    Collapse,
    Toggle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum WindowLayoutOp {
    Maximize,
    Minimize,
    Restore,
    SnapLeft,
    SnapRight,
    MinimizeAll,
}

impl WindowLayoutOp {
    pub fn verb_past_tense(self) -> &'static str {
        match self {
            Self::Maximize => "Maximized",
            Self::Minimize => "Minimized",
            Self::Restore => "Restored",
            Self::SnapLeft => "Snapped left",
            Self::SnapRight => "Snapped right",
            Self::MinimizeAll => "Minimized all windows",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MonitorDirection {
    Next,
    Left,
    Right,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ClipboardHistoryOp {
    Show,
    PasteItem { index: usize },
    Clear,
    ToUppercase,
    ToLowercase,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DictationEditOp {
    Pause,
    Resume,
    NewLine,
    NewParagraph,
    DeleteLastWord,
    DeleteLastSentence,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SelectionKind {
    Window,
    Tab,
    SearchResult,
    UiElement,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Modifier {
    Ctrl,
    Alt,
    Shift,
    Win,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum KeyCode {
    Char(char),
    Enter,
    Escape,
    Tab,
    Space,
    Backspace,
    Delete,
    Home,
    End,
    PageUp,
    PageDown,
    Up,
    Down,
    Left,
    Right,
    F(u8),
}

/// Normalized keyboard shortcut representation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyChord {
    pub modifiers: Vec<Modifier>,
    pub key: KeyCode,
}

impl KeyChord {
    /// Parses human-readable shortcut strings such as `"Ctrl+L"`, `"Ctrl+Shift+V"`, or `"Enter"`.
    pub fn parse(spec: &str) -> Result<Self, String> {
        let mut modifiers = Vec::new();
        let mut key: Option<KeyCode> = None;

        for raw_part in spec.split('+').map(str::trim).filter(|s| !s.is_empty()) {
            let lower = raw_part.to_ascii_lowercase();
            match lower.as_str() {
                "ctrl" | "control" => modifiers.push(Modifier::Ctrl),
                "alt" | "menu" => modifiers.push(Modifier::Alt),
                "shift" => modifiers.push(Modifier::Shift),
                "win" | "super" | "meta" => modifiers.push(Modifier::Win),
                _ => {
                    if key.is_some() {
                        return Err(format!("multiple primary keys in chord '{spec}'"));
                    }
                    key = Some(parse_key_code(&lower)?);
                }
            }
        }

        let key = key.ok_or_else(|| format!("missing primary key in chord '{spec}'"))?;
        Ok(Self { modifiers, key })
    }
}

impl fmt::Display for KeyChord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for m in &self.modifiers {
            write!(f, "{m:?}+")?;
        }
        write!(f, "{:?}", self.key)
    }
}

fn parse_key_code(lower: &str) -> Result<KeyCode, String> {
    let code = match lower {
        "enter" | "return" => KeyCode::Enter,
        "esc" | "escape" => KeyCode::Escape,
        "tab" => KeyCode::Tab,
        "space" | "spacebar" => KeyCode::Space,
        "backspace" | "bs" => KeyCode::Backspace,
        "del" | "delete" => KeyCode::Delete,
        "home" => KeyCode::Home,
        "end" => KeyCode::End,
        "pageup" | "pgup" => KeyCode::PageUp,
        "pagedown" | "pgdn" => KeyCode::PageDown,
        "up" => KeyCode::Up,
        "down" => KeyCode::Down,
        "left" => KeyCode::Left,
        "right" => KeyCode::Right,
        s if s.starts_with('f') && s.len() <= 3 => {
            let num: u8 = s[1..]
                .parse()
                .map_err(|_| format!("invalid function key '{lower}'"))?;
            if (1..=24).contains(&num) {
                KeyCode::F(num)
            } else {
                return Err(format!("function key out of range: '{lower}'"));
            }
        }
        s if s.chars().count() == 1 => {
            let ch = s.chars().next().expect("checked len == 1");
            KeyCode::Char(ch.to_ascii_uppercase())
        }
        _ => return Err(format!("unsupported key code '{lower}'")),
    };
    Ok(code)
}

/// Typed, strongly validated action primitives handled by the execution engine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ActionKind {
    OpenApplication {
        app_id: String,
        args: Vec<String>,
    },
    CloseApplication {
        app_id: String,
    },
    FocusApplication {
        app_id: String,
    },
    FocusControl {
        label_hint: String,
        expected_app_id: Option<String>,
    },
    OpenFolder {
        target: String,
    },
    OpenFile {
        path: PathBuf,
    },
    SearchWeb {
        query: String,
        browser_id: String,
    },
    NavigateBrowser {
        url: String,
        browser_id: String,
    },
    BrowserNewTab {
        browser_id: String,
        url: Option<String>,
    },
    BrowserSwitchTab {
        browser_id: String,
        query: String,
    },
    BrowserSwitchOtherTab {
        browser_id: String,
    },
    BrowserCloseTab {
        browser_id: String,
        target: Option<String>,
    },
    BrowserNavigateBack {
        browser_id: String,
    },
    BrowserNavigateForward {
        browser_id: String,
    },
    BrowserReload {
        browser_id: String,
    },
    BrowserFocusElement {
        hint: String,
        browser_id: Option<String>,
    },
    ClickElement {
        target: String,
    },
    ToggleControl {
        target: String,
        desired: ToggleDesiredState,
        expected_app_id: Option<String>,
    },
    SelectOption {
        control: Option<String>,
        option: String,
        expected_app_id: Option<String>,
    },
    ExpandCollapseControl {
        target: String,
        desired: ExpandDesiredState,
        expected_app_id: Option<String>,
    },
    TypeText {
        text: String,
        expected_app_id: Option<String>,
    },
    PressKey {
        chord: KeyChord,
        expected_app_id: Option<String>,
    },
    Scroll {
        direction: ScrollDirection,
        amount: i32,
    },
    WaitForWindow {
        app_id: String,
        timeout_ms: u64,
    },
    WaitForElement {
        selector: String,
        timeout_ms: u64,
    },
    ReadPage {
        max_chars: usize,
    },
    ReadActiveWindow {
        max_chars: usize,
        focus_query: Option<String>,
    },
    ReadAloud {
        max_chars: usize,
    },
    ControlReadAloud {
        op: TtsControlOp,
    },
    InspectOpenContext,
    ManageWindow {
        app_id: Option<String>,
        layout: WindowLayoutOp,
    },
    ReadClipboard {
        max_chars: usize,
    },
    WriteClipboard {
        text: String,
    },
    ReportContextSummary {
        source_label: String,
        summary: String,
    },
    VerifyFileSaved {
        path: PathBuf,
        timeout_ms: u64,
    },
    PrepareSummaryInApp {
        target_app_id: String,
        max_points: usize,
    },
    ReadSelectedText {
        max_chars: usize,
    },
    InspectControls {
        filter_kind: Option<TargetKind>,
        query: Option<String>,
        app_id: Option<String>,
    },
    SubmitPrompt {
        expected_app_id: Option<String>,
    },
    EnterDictation {
        target_app_id: Option<String>,
    },
    ExitDictation,
    CancelTask {
        reason: String,
    },
    SelectNumberedTarget {
        index: usize,
    },
    CancelSelection,
    ShowSelectionOptions,
    BrowserCycleTab {
        browser_id: String,
        delta: i8,
    },
    BrowserSwitchTabIndex {
        browser_id: String,
        index: usize,
    },
    BrowserListTabs {
        browser_id: String,
    },
    BrowserReopenClosedTab {
        browser_id: String,
    },
    BrowserScrollEdge {
        browser_id: String,
        to_bottom: bool,
    },
    BrowserStopScrolling {
        browser_id: String,
    },
    ReadNextSection,
    CycleWindow {
        forward: bool,
    },
    MoveWindowToMonitor {
        app_id: Option<String>,
        direction: MonitorDirection,
    },
    RestoreWorkspace,
    ClipboardHistory {
        op: ClipboardHistoryOp,
    },
    DictationEdit {
        op: DictationEditOp,
    },
    QueryHistory,
    RetryLastFailed,
    UndoLastAction,
    ShowHelp {
        category: Option<String>,
    },
    ListRoutines,
    ShowRoutineSteps {
        name: String,
    },
    RunRoutine {
        name: String,
    },
    SetResponseStyle {
        style: crate::config::ResponseStyle,
    },
    // Guarded high-risk primitives so parser + SafetyPolicy can detect and block/confirm cleanly:
    DeletePath {
        target: String,
    },
    OverwriteFile {
        path: PathBuf,
    },
    RunShellCommand {
        command: String,
    },
    ModifySecuritySetting {
        setting: String,
    },
    ExternalPurchaseOrSend {
        description: String,
    },
}

impl ActionKind {
    /// Returns `true` when executing this action in a browser flow needs live CDP
    /// DOM/page/tab automation rather than simple app focus or OS URL open.
    pub fn requires_browser_cdp(&self) -> bool {
        matches!(
            self,
            ActionKind::BrowserNewTab { url: None, .. }
                | ActionKind::BrowserSwitchTab { .. }
                | ActionKind::BrowserSwitchOtherTab { .. }
                | ActionKind::BrowserCloseTab { .. }
                | ActionKind::BrowserNavigateBack { .. }
                | ActionKind::BrowserNavigateForward { .. }
                | ActionKind::BrowserReload { .. }
                | ActionKind::BrowserFocusElement { .. }
                | ActionKind::ClickElement { .. }
                | ActionKind::ToggleControl { .. }
                | ActionKind::SelectOption { .. }
                | ActionKind::ExpandCollapseControl { .. }
                | ActionKind::TypeText { .. }
                | ActionKind::PressKey { .. }
                | ActionKind::Scroll { .. }
                | ActionKind::WaitForElement { .. }
                | ActionKind::ReadPage { .. }
                | ActionKind::SubmitPrompt { .. }
                | ActionKind::BrowserCycleTab { .. }
                | ActionKind::BrowserSwitchTabIndex { .. }
                | ActionKind::BrowserListTabs { .. }
                | ActionKind::BrowserReopenClosedTab { .. }
                | ActionKind::BrowserScrollEdge { .. }
                | ActionKind::BrowserStopScrolling { .. }
        )
    }

    /// Returns `true` when any action in the workflow will need live CDP automation.
    pub fn plan_requires_browser_cdp<'a>(
        actions: impl IntoIterator<Item = &'a ActionKind>,
    ) -> bool {
        actions.into_iter().any(ActionKind::requires_browser_cdp)
    }

    /// Classifies side-effect reversibility so retries and workflow recovery never
    /// silently duplicate already-committed external or mutating operations.
    pub fn side_effect_class(&self) -> ActionSideEffectClass {
        match self {
            ActionKind::WaitForWindow { .. }
            | ActionKind::WaitForElement { .. }
            | ActionKind::ReadPage { .. }
            | ActionKind::ReadActiveWindow { .. }
            | ActionKind::ReadAloud { .. }
            | ActionKind::ControlReadAloud { .. }
            | ActionKind::InspectOpenContext
            | ActionKind::ReadClipboard { .. }
            | ActionKind::ReadSelectedText { .. }
            | ActionKind::InspectControls { .. }
            | ActionKind::VerifyFileSaved { .. }
            | ActionKind::ReportContextSummary { .. }
            | ActionKind::CancelTask { .. }
            | ActionKind::CancelSelection
            | ActionKind::ShowSelectionOptions
            | ActionKind::BrowserListTabs { .. }
            | ActionKind::ReadNextSection
            | ActionKind::ClipboardHistory {
                op: ClipboardHistoryOp::Show,
            }
            | ActionKind::QueryHistory
            | ActionKind::ShowHelp { .. }
            | ActionKind::ListRoutines
            | ActionKind::ShowRoutineSteps { .. } => ActionSideEffectClass::ReadOnlyIdempotent,

            ActionKind::FocusApplication { .. }
            | ActionKind::FocusControl { .. }
            | ActionKind::BrowserFocusElement { .. } => {
                ActionSideEffectClass::UIReadinessIdempotent
            }

            ActionKind::BrowserNewTab { .. }
            | ActionKind::BrowserSwitchTab { .. }
            | ActionKind::BrowserSwitchOtherTab { .. }
            | ActionKind::BrowserCloseTab { .. }
            | ActionKind::BrowserNavigateBack { .. }
            | ActionKind::BrowserNavigateForward { .. }
            | ActionKind::BrowserReload { .. }
            | ActionKind::BrowserCycleTab { .. }
            | ActionKind::BrowserSwitchTabIndex { .. }
            | ActionKind::BrowserReopenClosedTab { .. }
            | ActionKind::BrowserScrollEdge { .. }
            | ActionKind::BrowserStopScrolling { .. }
            | ActionKind::NavigateBrowser { .. }
            | ActionKind::SearchWeb { .. }
            | ActionKind::Scroll { .. }
            | ActionKind::ManageWindow { .. }
            | ActionKind::CycleWindow { .. }
            | ActionKind::MoveWindowToMonitor { .. }
            | ActionKind::RestoreWorkspace
            | ActionKind::SelectNumberedTarget { .. }
            | ActionKind::WriteClipboard { .. }
            | ActionKind::ClipboardHistory {
                op:
                    ClipboardHistoryOp::PasteItem { .. }
                    | ClipboardHistoryOp::Clear
                    | ClipboardHistoryOp::ToUppercase
                    | ClipboardHistoryOp::ToLowercase,
            }
            | ActionKind::DictationEdit { .. }
            | ActionKind::SetResponseStyle { .. }
            | ActionKind::ToggleControl { .. }
            | ActionKind::SelectOption { .. }
            | ActionKind::ExpandCollapseControl { .. }
            | ActionKind::TypeText { .. }
            | ActionKind::PrepareSummaryInApp { .. }
            | ActionKind::EnterDictation { .. }
            | ActionKind::ExitDictation => ActionSideEffectClass::MutatingReversible,

            ActionKind::OpenApplication { .. }
            | ActionKind::CloseApplication { .. }
            | ActionKind::OpenFolder { .. }
            | ActionKind::OpenFile { .. }
            | ActionKind::ClickElement { .. }
            | ActionKind::PressKey { .. }
            | ActionKind::SubmitPrompt { .. }
            | ActionKind::RetryLastFailed
            | ActionKind::UndoLastAction
            | ActionKind::RunRoutine { .. }
            | ActionKind::DeletePath { .. }
            | ActionKind::OverwriteFile { .. }
            | ActionKind::RunShellCommand { .. }
            | ActionKind::ModifySecuritySetting { .. }
            | ActionKind::ExternalPurchaseOrSend { .. } => {
                ActionSideEffectClass::ExternalOrIrreversible
            }
        }
    }

    /// Returns true only for read-only or UI-focus readiness actions safe to retry automatically.
    pub fn is_idempotent_for_retry(&self) -> bool {
        matches!(
            self.side_effect_class(),
            ActionSideEffectClass::ReadOnlyIdempotent
                | ActionSideEffectClass::UIReadinessIdempotent
        )
    }

    /// Returns true if repeating this action after an uncertain or completed dispatch
    /// could duplicate user-visible mutations or external side effects.
    pub fn may_duplicate_side_effect_on_retry(&self) -> bool {
        !self.is_idempotent_for_retry()
    }
}

/// Side-effect classification for automatic retry and workflow-recovery idempotency guards.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ActionSideEffectClass {
    /// Inspects state or polls disk/UI without altering external state.
    ReadOnlyIdempotent,
    /// Focuses or locates controls idempotently before acting.
    UIReadinessIdempotent,
    /// Mutates active UI, clipboard, or browser tabs (skip re-run if already committed).
    MutatingReversible,
    /// Launches/closes apps, presses keys, clicks buttons, submits prompts, or touches persistent state.
    ExternalOrIrreversible,
}

/// High-level structured outcome category for a single workflow step or action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ActionOutcomeClass {
    Completed,
    Failed,
    Blocked,
    TimedOut,
    Cancelled,
    Skipped,
    ConfirmationRequired,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TtsControlOp {
    Stop,
    Pause,
    Resume,
    RepeatLast,
    Slower,
    Faster,
    VolumeUp,
    VolumeDown,
    MuteResponses,
    UnmuteResponses,
}

/// Full execution record for one action, including lifecycle trace and latency timings.
#[derive(Debug, Clone)]
pub struct ActionRecord {
    pub id: ActionId,
    pub task_id: TaskId,
    pub generation: u64,
    pub kind: ActionKind,
    pub lifecycle: ExecutionLifecycle,
    pub lifecycle_history: Vec<ExecutionLifecycle>,
    pub timestamps: StageTimestamps,
    pub verification: VerificationStatus,
}

impl ActionRecord {
    pub fn new(id: ActionId, task_id: TaskId, generation: u64, kind: ActionKind) -> Self {
        Self {
            id,
            task_id,
            generation,
            kind,
            lifecycle: ExecutionLifecycle::Created,
            lifecycle_history: vec![ExecutionLifecycle::Created],
            timestamps: StageTimestamps::at_intent_resolved(),
            verification: VerificationStatus::Pending,
        }
    }

    pub fn transition(&mut self, next: ExecutionLifecycle) {
        self.lifecycle = next.clone();
        self.lifecycle_history.push(next);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_requires_browser_cdp_skips_plain_open_navigate_and_search() {
        let plain_open = vec![ActionKind::OpenApplication {
            app_id: "chrome".to_string(),
            args: Vec::new(),
        }];
        assert!(!ActionKind::plan_requires_browser_cdp(&plain_open));

        let open_and_nav = vec![
            ActionKind::OpenApplication {
                app_id: "chrome".to_string(),
                args: Vec::new(),
            },
            ActionKind::FocusApplication {
                app_id: "chrome".to_string(),
            },
            ActionKind::NavigateBrowser {
                url: "https://github.com/".to_string(),
                browser_id: "chrome".to_string(),
            },
        ];
        assert!(!ActionKind::plan_requires_browser_cdp(&open_and_nav));

        let search_only = vec![ActionKind::SearchWeb {
            query: "rust".to_string(),
            browser_id: "chrome".to_string(),
        }];
        assert!(!ActionKind::plan_requires_browser_cdp(&search_only));

        let new_tab_with_url = vec![ActionKind::BrowserNewTab {
            browser_id: "chrome".to_string(),
            url: Some("https://github.com/".to_string()),
        }];
        assert!(!ActionKind::plan_requires_browser_cdp(&new_tab_with_url));
    }

    #[test]
    fn plan_requires_browser_cdp_detects_dom_and_tab_actions() {
        let chained = vec![
            ActionKind::OpenApplication {
                app_id: "chrome".to_string(),
                args: Vec::new(),
            },
            ActionKind::NavigateBrowser {
                url: "https://github.com/".to_string(),
                browser_id: "chrome".to_string(),
            },
            ActionKind::ClickElement {
                target: "search bar".to_string(),
            },
            ActionKind::TypeText {
                text: "rust".to_string(),
                expected_app_id: Some("chrome".to_string()),
            },
        ];
        assert!(ActionKind::plan_requires_browser_cdp(&chained));

        assert!(ActionKind::ReadPage { max_chars: 1000 }.requires_browser_cdp());
        assert!(
            ActionKind::BrowserNewTab {
                browser_id: "chrome".to_string(),
                url: None,
            }
            .requires_browser_cdp()
        );
    }
}
