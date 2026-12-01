pub mod action_proposal;
pub mod context;
pub mod contracts;
pub mod eval;
pub mod llama_server;
pub mod ollama;
pub mod schema;
pub mod validator;

pub use crate::config::{ReasoningBackend, ReasoningConfig};
pub use action_proposal::{
    ActionProposal, ProposalStatus, ProposedAction, ProposedActionKind, ProposedArguments,
    ValidatedProposal,
};
pub use context::{MAX_SYSTEM_PROMPT_TOKENS_ESTIMATE, ReasoningContext};
pub use contracts::{
    ReasoningCandidate, ReasoningContextSummary, ReasoningError, ReasoningFuture, ReasoningHealth,
    ReasoningProvider, ReasoningRequest, ReasoningResponse, ReasoningTelemetry,
};
pub use llama_server::LlamaServerManager;
pub use ollama::{OllamaManager, OllamaModelInfo, inspect_ollama_inventory, unload_ollama_model};
pub use schema::{ACTION_PROPOSAL_JSON_SCHEMA, action_proposal_schema_value};
pub use validator::{validate_proposal_json, validate_proposal_with_registry};

/// Builds the configured `ReasoningProvider` (`OllamaManager` or `LlamaServerManager`).
pub fn build_reasoning_provider(config: ReasoningConfig) -> std::sync::Arc<dyn ReasoningProvider> {
    match config.backend {
        ReasoningBackend::Ollama => std::sync::Arc::new(OllamaManager::new(config)),
        ReasoningBackend::LlamaServer => std::sync::Arc::new(LlamaServerManager::new(config)),
    }
}

#[cfg(test)]
mod parity_tests {
    use super::*;
    use crate::automation::application::{ApplicationRegistry, RegisteredApp};
    use crate::config::SafetyConfig;
    use crate::execution::action::ActionKind;
    use crate::execution::cancellation::CancellationController;
    use crate::safety::policy::SafetyPolicy;
    use crate::safety::risk::SafetyVerdict;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn test_registry() -> ApplicationRegistry {
        let mut reg = ApplicationRegistry::default();
        reg.register_app(
            "chrome",
            RegisteredApp {
                id: "chrome".to_string(),
                display_name: "Google Chrome".to_string(),
                aliases: vec!["chrome".to_string()],
                executable: None,
                discovery_source: None,
                process_names: vec!["chrome.exe".to_string()],
                window_title_contains: vec!["Chrome".to_string()],
                default_args: vec![],
            },
        );
        reg
    }

    #[tokio::test]
    async fn ollama_and_llama_server_share_identical_validation_and_safety_pipeline() {
        let proposal_json = r#"{"status":"resolved","actions":[{"kind":"open_application","target":"chrome","arguments":{}},{"kind":"search_web","target":null,"arguments":{"query":"rust async"}}],"clarification":null}"#;

        let llama_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let llama_port = llama_listener.local_addr().unwrap().port();
        let pj1 = proposal_json.to_string();
        let llama_srv = tokio::spawn(async move {
            let (mut sock, _) = llama_listener.accept().await.unwrap();
            let mut buf = [0u8; 8192];
            let n = sock.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]);
            assert!(req.contains("\"max_tokens\":256"));
            let body = serde_json::json!({
                "choices": [{ "message": { "content": pj1 } }],
                "usage": { "prompt_tokens": 500, "completion_tokens": 30 }
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });

        let ollama_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ollama_port = ollama_listener.local_addr().unwrap().port();
        let pj2 = proposal_json.to_string();
        let ollama_srv = tokio::spawn(async move {
            let (mut sock, _) = ollama_listener.accept().await.unwrap();
            let mut buf = [0u8; 8192];
            let n = sock.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]);
            assert!(req.contains("\"num_predict\":256"));
            assert!(req.contains("\"num_ctx\":2048"));
            let line = serde_json::json!({
                "message": { "role": "assistant", "content": pj2 },
                "done": true,
                "prompt_eval_count": 500,
                "eval_count": 30
            })
            .to_string()
                + "\n";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                line.len(),
                line
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });

        let llama_cfg = ReasoningConfig {
            enabled: true,
            backend: ReasoningBackend::LlamaServer,
            max_tokens: 256,
            ctx_size: 2048,
            request_timeout_ms: 3000,
            ..ReasoningConfig::default()
        };
        let ollama_cfg = ReasoningConfig {
            enabled: true,
            backend: ReasoningBackend::Ollama,
            ollama_endpoint: format!("http://127.0.0.1:{ollama_port}"),
            ollama_model: "q35-2b-igpu:latest".to_string(),
            max_tokens: 256,
            ctx_size: 2048,
            request_timeout_ms: 3000,
            ..ReasoningConfig::default()
        };

        let llama: std::sync::Arc<dyn ReasoningProvider> = std::sync::Arc::new(
            LlamaServerManager::for_mock_port(llama_cfg, llama_port, true),
        );
        let ollama = build_reasoning_provider(ollama_cfg);

        let cancel = CancellationController::new();
        let r1 = llama
            .propose_actions(ReasoningRequest {
                utterance: "open chrome and search rust async".to_string(),
                context: ReasoningContextSummary::default(),
                token: cancel.begin_task(None),
                timeout: Duration::from_secs(3),
            })
            .await
            .unwrap();
        let r2 = ollama
            .propose_actions(ReasoningRequest {
                utterance: "open chrome and search rust async".to_string(),
                context: ReasoningContextSummary::default(),
                token: cancel.begin_task(None),
                timeout: Duration::from_secs(3),
            })
            .await
            .unwrap();

        assert_eq!(r1.candidate.proposal, r2.candidate.proposal);

        let reg = test_registry();
        let v1 = validate_proposal_with_registry(&r1.candidate.proposal, &reg, "chrome").unwrap();
        let v2 = validate_proposal_with_registry(&r2.candidate.proposal, &reg, "chrome").unwrap();
        assert_eq!(v1, v2);

        if let ValidatedProposal::Resolved { actions, .. } = v1 {
            assert_eq!(
                actions,
                vec![
                    ActionKind::OpenApplication {
                        app_id: "chrome".to_string(),
                        args: vec![],
                    },
                    ActionKind::SearchWeb {
                        query: "rust async".to_string(),
                        browser_id: "chrome".to_string(),
                    },
                ]
            );
            let safety = SafetyPolicy::evaluate_plan(&actions, &SafetyConfig::default(), &reg);
            assert_eq!(safety.blocked_count, 0);
            assert!(matches!(safety.verdicts[0], SafetyVerdict::Allowed));
        } else {
            panic!("expected Resolved");
        }

        llama_srv.await.unwrap();
        ollama_srv.await.unwrap();
    }
}
