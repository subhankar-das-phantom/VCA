use crate::automation::platform::AutomationError;
pub use crate::execution::action::{ExpandDesiredState, ToggleDesiredState};
use crate::execution::action::{KeyChord, ScrollDirection, TaskId};
use crate::execution::cancellation::TaskToken;
use crate::execution::workflow::WorkflowId;
use crate::perception::ScreenRect;
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::pin::Pin;
use thiserror::Error;

/// Platform-neutral boxed future alias for async interaction backends.
pub type InteractionFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Concrete automation transport backing an `InteractionBackend`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum BackendKind {
    NativeUia,
    BrowserCdp,
}

/// Platform-neutral semantic UI element classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TargetKind {
    Button,
    Edit,
    Checkbox,
    RadioButton,
    ComboBox,
    ListItem,
    MenuItem,
    Link,
    Tab,
    Group,
    ScrollContainer,
    Dialog,
    Other,
}

/// Abstract interaction capability / pattern exposed by a discovered control.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum InteractionPattern {
    Invoke,
    Value,
    Text,
    SelectionItem,
    Selection,
    Toggle,
    ExpandCollapse,
    Scroll,
    KeyboardFocus,
}

/// Explicit typed interaction operations supported across UIA and CDP backends.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum InteractionOperation {
    Click,
    Focus,
    TypeText {
        text: String,
        allow_password_fields: bool,
    },
    SetValue {
        value: String,
        allow_password_fields: bool,
    },
    Select {
        option: String,
    },
    Toggle {
        desired: ToggleDesiredState,
    },
    ExpandCollapse {
        desired: ExpandDesiredState,
    },
    Scroll {
        direction: ScrollDirection,
        amount: i32,
    },
    PressKey {
        chord: KeyChord,
    },
}

impl InteractionOperation {
    pub fn short_name(&self) -> &'static str {
        match self {
            Self::Click => "click",
            Self::Focus => "focus",
            Self::TypeText { .. } => "type_text",
            Self::SetValue { .. } => "set_value",
            Self::Select { .. } => "select",
            Self::Toggle { .. } => "toggle",
            Self::ExpandCollapse { .. } => "expand_collapse",
            Self::Scroll { .. } => "scroll",
            Self::PressKey { .. } => "press_key",
        }
    }

    pub fn requires_editable_target(&self) -> bool {
        matches!(self, Self::TypeText { .. } | Self::SetValue { .. })
    }
}

/// Stable backend-specific element & enclosing container identity snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct TargetIdentity {
    pub backend: Option<BackendKind>,
    pub app_id: String,
    pub window_hwnd: Option<isize>,
    pub process_id: Option<u32>,
    pub runtime_id: Vec<i32>,
    pub browser_tab_id: Option<String>,
    pub browser_session_id: Option<String>,
    pub browser_origin: Option<String>,
    pub backend_node_id: Option<i64>,
}

/// Platform-neutral discovered target element snapshot used for resolution, revalidation & risk checks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetDescriptor {
    pub identity: TargetIdentity,
    pub kind: TargetKind,
    pub name: String,
    pub automation_id: String,
    pub control_type_label: String,
    pub is_enabled: bool,
    pub is_visible: bool,
    pub is_editable: bool,
    pub is_read_only: bool,
    pub is_password: bool,
    pub has_keyboard_focus: bool,
    pub is_dialog_child: bool,
    pub dialog_title: Option<String>,
    pub window_title: String,
    pub supported_patterns: Vec<InteractionPattern>,
    pub selection_state: Option<bool>,
    pub toggle_state: Option<bool>,
    pub expand_state: Option<bool>,
    #[serde(default)]
    pub bounding_rect: Option<ScreenRect>,
}

impl TargetDescriptor {
    pub fn supports(&self, pat: InteractionPattern) -> bool {
        self.supported_patterns.contains(&pat)
    }

    /// Returns true if this control exposes a safe interaction pattern compatible with `op`.
    pub fn supports_operation(&self, op: &InteractionOperation) -> bool {
        match op {
            InteractionOperation::Click => match self.kind {
                TargetKind::Button | TargetKind::MenuItem | TargetKind::Link => {
                    self.supports(InteractionPattern::Invoke)
                        || self.identity.backend == Some(BackendKind::BrowserCdp)
                }
                TargetKind::Tab | TargetKind::RadioButton | TargetKind::ListItem => {
                    self.supports(InteractionPattern::SelectionItem)
                        || self.supports(InteractionPattern::Invoke)
                        || self.identity.backend == Some(BackendKind::BrowserCdp)
                }
                TargetKind::Checkbox => {
                    self.supports(InteractionPattern::Toggle)
                        || self.supports(InteractionPattern::Invoke)
                        || self.identity.backend == Some(BackendKind::BrowserCdp)
                }
                TargetKind::ComboBox => {
                    self.supports(InteractionPattern::ExpandCollapse)
                        || self.supports(InteractionPattern::Invoke)
                        || self.identity.backend == Some(BackendKind::BrowserCdp)
                }
                TargetKind::Edit
                | TargetKind::Group
                | TargetKind::ScrollContainer
                | TargetKind::Dialog => {
                    self.supports(InteractionPattern::Invoke)
                        || self.supports(InteractionPattern::SelectionItem)
                }
                _ => {
                    self.supports(InteractionPattern::Invoke)
                        || self.supports(InteractionPattern::SelectionItem)
                        || self.identity.backend == Some(BackendKind::BrowserCdp)
                }
            },
            InteractionOperation::Focus => {
                self.supports(InteractionPattern::KeyboardFocus)
                    || self.is_editable
                    || !matches!(self.kind, TargetKind::Group)
            }
            InteractionOperation::TypeText { .. } | InteractionOperation::SetValue { .. } => {
                self.is_editable && !self.is_read_only
            }
            InteractionOperation::Select { .. } => {
                matches!(
                    self.kind,
                    TargetKind::ListItem
                        | TargetKind::RadioButton
                        | TargetKind::Tab
                        | TargetKind::ComboBox
                ) || self.supports(InteractionPattern::SelectionItem)
                    || self.supports(InteractionPattern::Selection)
            }
            InteractionOperation::Toggle { .. } => {
                self.kind == TargetKind::Checkbox || self.supports(InteractionPattern::Toggle)
            }
            InteractionOperation::ExpandCollapse { .. } => {
                self.kind == TargetKind::ComboBox
                    || self.supports(InteractionPattern::ExpandCollapse)
            }
            InteractionOperation::Scroll { .. } => {
                self.kind == TargetKind::ScrollContainer
                    || self.supports(InteractionPattern::Scroll)
                    || self.identity.backend == Some(BackendKind::BrowserCdp)
            }
            InteractionOperation::PressKey { .. } => true,
        }
    }

    pub fn display_label(&self) -> String {
        if !self.name.trim().is_empty() {
            self.name.trim().to_string()
        } else if !self.automation_id.trim().is_empty() {
            self.automation_id.trim().to_string()
        } else {
            self.control_type_label.clone()
        }
    }

    pub fn redacted_label(&self) -> String {
        if self.is_password {
            "[password field]".to_string()
        } else {
            self.display_label()
        }
    }
}

/// Structured user hint used during target resolution.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct TargetHint {
    pub query: String,
    pub preferred_kinds: Vec<TargetKind>,
    pub allow_password_fields: bool,
    pub result_index: Option<usize>,
}

impl TargetHint {
    pub fn for_query(query: impl Into<String>) -> Self {
        Self {
            query: query.into(),
            ..Self::default()
        }
    }

    pub fn with_kinds(mut self, kinds: Vec<TargetKind>) -> Self {
        self.preferred_kinds = kinds;
        self
    }

    pub fn with_result_index(mut self, idx: usize) -> Self {
        self.result_index = Some(idx);
        self
    }
}

/// Contextual risk tier assigned by `SafetyPolicy` using operation + target + window/dialog context.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum InteractionRisk {
    Low,
    ContextDependent,
    HighDestructive,
}

/// Explicit workflow-bound authorization token for risky interactions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum InteractionAuthorization {
    NotRequired,
    PendingUserConfirmation {
        reason: String,
    },
    AuthorizedForWorkflow {
        workflow_id: WorkflowId,
        generation: u64,
        action_signature: String,
    },
}

impl InteractionAuthorization {
    pub fn matches_workflow(
        &self,
        workflow_id: WorkflowId,
        generation: u64,
        signature: &str,
    ) -> bool {
        matches!(
            self,
            Self::AuthorizedForWorkflow {
                workflow_id: wid,
                generation: g,
                action_signature,
            } if *wid == workflow_id && *g == generation && action_signature == signature
        )
    }
}

/// Full execution, target-identity, timeout, and cancellation context for an interaction request.
#[derive(Debug, Clone)]
pub struct InteractionContext {
    pub expected_app_id: Option<String>,
    pub expected_window_hwnd: Option<isize>,
    pub expected_pid: Option<u32>,
    pub expected_tab_id: Option<String>,
    pub task_id: TaskId,
    pub workflow_id: WorkflowId,
    pub generation: u64,
    pub authorization: InteractionAuthorization,
    pub timeout_ms: u64,
    pub token: TaskToken,
}

/// Unified typed interaction request routed through `SafetyPolicy` and resolved onto a backend.
#[derive(Debug, Clone)]
pub struct InteractionRequest {
    pub operation: InteractionOperation,
    pub target_hint: TargetHint,
    pub context: InteractionContext,
}

/// Outcome returned after executing an interaction against a revalidated target.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InteractionResult {
    pub operation_label: String,
    pub target: Option<TargetDescriptor>,
    pub detail: String,
    pub verified: bool,
    pub elapsed_ms: f64,
}

/// Deterministic output of shared target resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::large_enum_variant)]
pub enum TargetResolution {
    Selected(TargetDescriptor),
    Ambiguous {
        prompt: String,
        candidates: Vec<TargetDescriptor>,
    },
    NotFound {
        reason: String,
    },
}

/// Typed interaction errors preserving stale-target, foreground-switch, cancellation, and policy boundaries.
#[derive(Debug, Error)]
pub enum InteractionError {
    #[error("no matching control found: {0}")]
    NotFound(String),

    #[error("multiple plausible controls match '{query}': {detail}")]
    AmbiguousTarget { query: String, detail: String },

    #[error("target '{target}' became stale or invalid: {reason}")]
    StaleTarget { target: String, reason: String },

    #[error("foreground or target window changed: expected '{expected}', found '{actual}'")]
    WindowChanged { expected: String, actual: String },

    #[error("target window or browser tab closed: {0}")]
    TargetClosed(String),

    #[error("target '{target}' is disabled, hidden, read-only, or blocked: {reason}")]
    DisabledOrHidden { target: String, reason: String },

    #[error("target '{target}' does not support requested interaction pattern: {reason}")]
    UnsupportedPattern { target: String, reason: String },

    #[error("interaction cancelled: {0}")]
    Cancelled(String),

    #[error("interaction timed out after {timeout_ms} ms: {op}")]
    Timeout { op: String, timeout_ms: u64 },

    #[error("interaction blocked or requires confirmation: {0}")]
    UnsafeOrUnauthorized(String),

    #[error("browser interaction failure: {0}")]
    Browser(String),

    #[error(transparent)]
    Automation(#[from] AutomationError),

    #[error("backend interaction error: {0}")]
    Backend(String),
}

/// Shared trait implemented independently by Windows UIA (`NativeUiaBackend`) and Chrome CDP (`BrowserCdpBackend`).
pub trait InteractionBackend: Send + Sync {
    fn backend_kind(&self) -> BackendKind;

    fn discover_targets<'a>(
        &'a self,
        ctx: &'a InteractionContext,
    ) -> InteractionFuture<'a, Result<Vec<TargetDescriptor>, InteractionError>>;

    fn revalidate_target<'a>(
        &'a self,
        descriptor: &'a TargetDescriptor,
        ctx: &'a InteractionContext,
    ) -> InteractionFuture<'a, Result<TargetDescriptor, InteractionError>>;

    fn execute<'a>(
        &'a self,
        descriptor: &'a TargetDescriptor,
        op: &'a InteractionOperation,
        ctx: &'a InteractionContext,
    ) -> InteractionFuture<'a, Result<InteractionResult, InteractionError>>;
}
