use crate::execution::action::ActionKind;
use serde::{Deserialize, Serialize};

/// Explicit status returned by the local reasoning model inside a strict JSON proposal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProposalStatus {
    Resolved,
    NeedsClarification,
    Unsupported,
    Invalid,
    Failed,
}

/// Explicit finite list of action kinds that the reasoning model may propose.
/// Excludes arbitrary shell execution, arbitrary file paths, deletions, overwrites,
/// security modifications, purchases, and arbitrary JavaScript.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProposedActionKind {
    OpenApplication,
    CloseApplication,
    FocusApplication,
    FocusControl,
    OpenFolder,
    TypeText,
    SearchWeb,
    NavigateBrowser,
    ClickElement,
    PressKey,
    Scroll,
    WaitForWindow,
    WaitForElement,
    #[serde(alias = "select_control")]
    SelectOption,
    ExpandCollapseControl,
    ToggleControl,
    BrowserNewTab,
    BrowserSwitchTab,
    BrowserCloseTab,
    BrowserNavigateBack,
    BrowserNavigateForward,
    BrowserReload,
    BrowserFocusElement,
    ReadPage,
    ReadActiveWindow,
    InspectControls,
    ReadSelectedText,
    ManageWindow,
    PrepareSummaryInApp,
    SubmitPrompt,
    CancelTask,
    ContinueWorkflow,
    EnterDictation,
    ExitDictation,
}

/// Strongly typed, strict-schema argument bag for `ProposedAction`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProposedArguments {
    #[serde(default)]
    pub query: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub key: Option<String>,
    #[serde(default)]
    pub direction: Option<String>,
    #[serde(default)]
    pub amount: Option<i32>,
    #[serde(default)]
    pub browser_id: Option<String>,
    #[serde(default)]
    pub expected_app_id: Option<String>,
    #[serde(default)]
    pub control: Option<String>,
    #[serde(default)]
    pub option: Option<String>,
    #[serde(default)]
    pub desired: Option<String>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    #[serde(default)]
    pub max_chars: Option<usize>,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub selector: Option<String>,
    #[serde(default)]
    pub target_app_id: Option<String>,
    #[serde(default)]
    pub layout: Option<String>,
    #[serde(default)]
    pub max_points: Option<usize>,
}

/// Single structured action proposal emitted by the local model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProposedAction {
    pub kind: ProposedActionKind,
    #[serde(default)]
    pub target: Option<String>,
    #[serde(default)]
    pub arguments: ProposedArguments,
}

/// Top-level JSON response object emitted by the local reasoning model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActionProposal {
    pub status: ProposalStatus,
    #[serde(default)]
    pub actions: Vec<ProposedAction>,
    #[serde(default)]
    pub clarification: Option<String>,
}

/// Authoritative Rust-validated outcome converted from an untrusted `ActionProposal`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ValidatedProposal {
    Resolved {
        actions: Vec<ActionKind>,
        continue_workflow: bool,
    },
    NeedsClarification(String),
    Unsupported(String),
    Failed(String),
}
