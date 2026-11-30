use crate::config::ReasoningConfig;
use crate::execution::cancellation::TaskToken;
use crate::reasoning::contracts::{
    ReasoningError, ReasoningFuture, ReasoningHealth, ReasoningProvider, ReasoningRequest,
    ReasoningResponse,
};

/// Managed local `llama-server` subprocess implementing `ReasoningProvider`.
#[derive(Debug)]
pub struct LlamaServerManager {
    config: ReasoningConfig,
}

impl LlamaServerManager {
    pub fn new(config: ReasoningConfig) -> Self {
        Self { config }
    }
}

impl ReasoningProvider for LlamaServerManager {
    fn config(&self) -> &ReasoningConfig {
        &self.config
    }

    fn health(&self) -> ReasoningFuture<'_, ReasoningHealth> {
        Box::pin(async move {
            ReasoningHealth {
                available: false,
                ready: false,
                endpoint: None,
                model_path: Some(self.config.model_path.clone()),
                pid: None,
                last_error: Some("LlamaServerManager Wave 0 stub".to_string()),
            }
        })
    }

    fn warm_up<'a>(&'a self, _token: &'a TaskToken) -> ReasoningFuture<'a, Result<(), ReasoningError>> {
        Box::pin(async move {
            Err(ReasoningError::Disabled(
                "LlamaServerManager Wave 0 stub".to_string(),
            ))
        })
    }

    fn propose_actions(
        &self,
        _request: ReasoningRequest,
    ) -> ReasoningFuture<'_, Result<ReasoningResponse, ReasoningError>> {
        Box::pin(async move {
            Err(ReasoningError::Disabled(
                "LlamaServerManager Wave 0 stub".to_string(),
            ))
        })
    }

    fn shutdown(&self) -> ReasoningFuture<'_, Result<(), ReasoningError>> {
        Box::pin(async move { Ok(()) })
    }
}
