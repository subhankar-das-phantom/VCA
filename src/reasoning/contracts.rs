use crate::config::ReasoningConfig;
use crate::execution::cancellation::TaskToken;
use crate::reasoning::action_proposal::ActionProposal;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::time::Duration;
use thiserror::Error;

/// Boxed `Send` future alias used across the `ReasoningProvider` trait boundary.
pub type ReasoningFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Typed error hierarchy for optional Phase 6 local reasoning.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum ReasoningError {
    #[error("local reasoning is disabled: {0}")]
    Disabled(String),

    #[error("reasoning model file not found at '{0}'")]
    ModelNotFound(PathBuf),

    #[error("llama-server binary not found: {0}")]
    BinaryNotFound(String),

    #[error("llama-server startup failed: {0}")]
    StartupFailed(String),

    #[error("llama-server process crashed or exited unexpectedly: {0}")]
    ProcessCrashed(String),

    #[error("reasoning request timed out after {timeout_ms} ms")]
    Timeout { timeout_ms: u64 },

    #[error("reasoning request cancelled: {0}")]
    Cancelled(String),

    #[error("reasoning transport error: {0}")]
    Transport(String),

    #[error("model returned invalid JSON: {0}")]
    InvalidJson(String),

    #[error("model proposal violated strict schema: {0}")]
    SchemaViolation(String),

    #[error("model proposed unsupported action: {0}")]
    UnsupportedAction(String),

    #[error("model proposed unknown or invalid entity: {0}")]
    InvalidEntity(String),

    #[error("model proposal blocked by security policy: {0}")]
    SecurityViolation(String),

    #[error("reasoning is strictly forbidden during dictation mode")]
    DictationModeBlocked,
}

/// Runtime health snapshot for the local reasoning provider.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ReasoningHealth {
    pub available: bool,
    pub ready: bool,
    pub endpoint: Option<String>,
    pub model_path: Option<PathBuf>,
    pub pid: Option<u32>,
    pub last_error: Option<String>,
}

/// Bounded context snapshot extracted from `TaskContext`, `ApplicationRegistry`,
/// and `WorkflowCoordinator` for semantic interpretation.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ReasoningContextSummary {
    pub active_app: Option<String>,
    pub active_browser: Option<String>,
    pub active_destination: Option<String>,
    pub active_query: Option<String>,
    pub recent_apps: Vec<String>,
    pub current_workflow: Option<String>,
    pub pending_clarification: Option<String>,
    pub recent_user_command: Option<String>,
    pub reference_info: Option<String>,
    pub known_apps: Vec<String>,
    pub known_folders: Vec<String>,
}

/// Bounded input passed to a `ReasoningProvider`.
#[derive(Debug, Clone)]
pub struct ReasoningRequest {
    pub utterance: String,
    pub context: ReasoningContextSummary,
    pub token: TaskToken,
    pub timeout: Duration,
}

/// Structured proposal candidate returned by a reasoning model before authoritative validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReasoningCandidate {
    pub proposal: ActionProposal,
    pub raw_output: String,
    pub prompt_tokens: Option<u32>,
    pub completion_tokens: Option<u32>,
}

/// Latency and token telemetry for one reasoning invocation.
#[derive(Debug, Clone, PartialEq)]
pub struct ReasoningTelemetry {
    pub cold_start_ms: Option<f64>,
    pub first_token_ms: Option<f64>,
    pub total_ms: f64,
    pub prompt_tokens: Option<u32>,
    pub completion_tokens: Option<u32>,
}

/// Response returned by `ReasoningProvider::propose_actions`.
#[derive(Debug, Clone)]
pub struct ReasoningResponse {
    pub candidate: ReasoningCandidate,
    pub telemetry: ReasoningTelemetry,
}

/// Trait implemented by optional local reasoning backends (e.g. `LlamaServerManager` or test mocks).
pub trait ReasoningProvider: Send + Sync {
    fn config(&self) -> &ReasoningConfig;

    fn is_enabled(&self) -> bool {
        self.config().enabled
    }

    fn health(&self) -> ReasoningFuture<'_, ReasoningHealth>;

    fn warm_up<'a>(
        &'a self,
        token: &'a TaskToken,
    ) -> ReasoningFuture<'a, Result<(), ReasoningError>>;

    /// Optional context-aware warm-up pre-warming the real system prompt (including `known_apps` and
    /// `known_folders`) so the first real utterance hits cached KV prefill.
    fn warm_up_with_summary<'a>(
        &'a self,
        _summary: &'a ReasoningContextSummary,
        token: &'a TaskToken,
    ) -> ReasoningFuture<'a, Result<(), ReasoningError>> {
        self.warm_up(token)
    }

    fn propose_actions(
        &self,
        request: ReasoningRequest,
    ) -> ReasoningFuture<'_, Result<ReasoningResponse, ReasoningError>>;

    /// Generates a concise plain-text local summary of already-sanitized, untrusted passive text.
    /// Never executes actions or returns tool proposals. Defaults to `Disabled` for providers/mocks
    /// that only implement action planning.
    fn summarize_text<'a>(
        &'a self,
        _source_label: &'a str,
        _sanitized_text: &'a str,
        _concise: bool,
        _token: &'a TaskToken,
        _timeout: Duration,
    ) -> ReasoningFuture<'a, Result<String, ReasoningError>> {
        Box::pin(async {
            Err(ReasoningError::Disabled(
                "local summarization is not implemented by this reasoning provider".to_string(),
            ))
        })
    }

    fn shutdown(&self) -> ReasoningFuture<'_, Result<(), ReasoningError>>;
}
