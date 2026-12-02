use crate::config::ReasoningConfig;
use crate::execution::cancellation::TaskToken;
use crate::reasoning::context::ReasoningContext;
use crate::reasoning::contracts::{
    ReasoningCandidate, ReasoningError, ReasoningFuture, ReasoningHealth, ReasoningProvider,
    ReasoningRequest, ReasoningResponse, ReasoningTelemetry,
};
use crate::reasoning::schema::action_proposal_schema_value;
use crate::reasoning::validator::validate_proposal_json;
use reqwest::StatusCode;
use reqwest::header::CONTENT_TYPE;
use serde_json::{Value, json};
use std::ffi::OsString;
use std::io::Read;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

const HEALTH_POLL_INTERVAL: Duration = Duration::from_millis(50);
const HEALTH_ATTEMPT_TIMEOUT: Duration = Duration::from_millis(500);
const MAX_STDERR_CAPTURE_BYTES: usize = 4096;
pub(crate) const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
const MAX_ERROR_BODY_BYTES: usize = 4096;

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Process lifecycle state guarded by `LlamaServerManager::process`.
#[derive(Debug, Default)]
struct ProcessState {
    running: Option<RunningServer>,
    last_error: Option<String>,
}

/// Active `llama-server` process (or attached mock server in tests).
#[derive(Debug)]
struct RunningServer {
    endpoint: String,
    child: Option<Child>,
    ready: bool,
    stderr_tail: Option<Arc<std::sync::Mutex<Vec<u8>>>>,
}

/// Raw completion output prior to authoritative `validate_proposal_json` parsing.
#[derive(Debug, Clone, PartialEq)]
struct RawCompletion {
    raw_output: String,
    cold_start_ms: Option<f64>,
    first_token_ms: Option<f64>,
    total_ms: f64,
    prompt_tokens: Option<u32>,
    completion_tokens: Option<u32>,
}

/// Managed local `llama-server` subprocess implementing `ReasoningProvider`.
///
/// Enforces loopback-only binding (`127.0.0.1`), single-instance process locking,
/// lazy startup, bounded SSE streaming with cancellation/timeout, and clean shutdown.
#[derive(Debug)]
pub struct LlamaServerManager {
    config: ReasoningConfig,
    http_client: Result<reqwest::Client, String>,
    process: Mutex<ProcessState>,
    inference_gate: Mutex<()>,
}

impl LlamaServerManager {
    /// Creates a new manager for the supplied `ReasoningConfig` without spawning `llama-server` eagerly.
    pub fn new(config: ReasoningConfig) -> Self {
        let http_client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .user_agent("vca-llama-server-manager/0.1")
            .build()
            .map_err(|err| format!("failed to build loopback HTTP client: {err}"));

        Self {
            config,
            http_client,
            process: Mutex::new(ProcessState::default()),
            inference_gate: Mutex::new(()),
        }
    }

    /// Creates a manager pre-bound to an existing loopback mock port for unit tests.
    #[cfg(test)]
    pub(crate) fn for_mock_port(config: ReasoningConfig, port: u16, ready: bool) -> Self {
        let mut manager = Self::new(config);
        let endpoint = loopback_base_url(port);
        manager.process = Mutex::new(ProcessState {
            running: Some(RunningServer {
                endpoint,
                child: None,
                ready,
                stderr_tail: None,
            }),
            last_error: None,
        });
        manager
    }

    fn client(&self) -> Result<&reqwest::Client, ReasoningError> {
        self.http_client
            .as_ref()
            .map_err(|err| ReasoningError::Transport(err.clone()))
    }

    fn ensure_enabled(&self) -> Result<(), ReasoningError> {
        if !self.config.enabled {
            return Err(ReasoningError::Disabled(
                "reasoning.enabled is false in configuration".to_string(),
            ));
        }
        Ok(())
    }

    /// Lazily starts `llama-server` if needed and polls `/health` until ready.
    pub async fn ensure_started(
        &self,
        token: Option<&TaskToken>,
    ) -> Result<String, ReasoningError> {
        let (endpoint, _) = self.ensure_started_with_timing(token).await?;
        Ok(endpoint)
    }

    async fn ensure_started_with_timing(
        &self,
        token: Option<&TaskToken>,
    ) -> Result<(String, Option<f64>), ReasoningError> {
        self.ensure_enabled()?;
        check_token(token, "ensure_started")?;

        let client = self.client()?.clone();
        let mut guard = self.process.lock().await;

        if let Some(ref mut srv) = guard.running {
            if let Some(ref mut child) = srv.child {
                match child.try_wait() {
                    Ok(None) => {}
                    Ok(Some(status)) => {
                        let detail = format_crash_detail(status, srv.stderr_tail.as_ref());
                        guard.last_error = Some(detail.clone());
                        guard.running = None;
                        return Err(ReasoningError::ProcessCrashed(detail));
                    }
                    Err(err) => {
                        let detail = format!("failed to query llama-server process state: {err}");
                        guard.last_error = Some(detail.clone());
                        guard.running = None;
                        return Err(ReasoningError::ProcessCrashed(detail));
                    }
                }
            }

            if srv.ready {
                return Ok((srv.endpoint.clone(), None));
            }

            // Existing unready process or mock server: poll `/health` until HTTP 200.
            let startup_start = Instant::now();
            let timeout = Duration::from_millis(self.config.startup_timeout_ms.max(1));
            let endpoint = srv.endpoint.clone();
            let poll_res = poll_health_until_ready(
                &client,
                &endpoint,
                timeout,
                token,
                srv.child.as_mut(),
                srv.stderr_tail.as_ref(),
            )
            .await;

            match poll_res {
                Ok(()) => {
                    srv.ready = true;
                    guard.last_error = None;
                    let elapsed_ms = startup_start.elapsed().as_secs_f64() * 1000.0;
                    return Ok((endpoint, Some(elapsed_ms)));
                }
                Err(err) => {
                    terminate_running_server(&mut guard.running);
                    guard.last_error = Some(err.to_string());
                    return Err(err);
                }
            }
        }

        // Fresh cold start: validate model & binary, reserve loopback port, and spawn process.
        let model_path = validate_model_path(&self.config)?;
        let binary_path = resolve_llama_server_binary(&self.config)?;
        let port = reserve_loopback_port(self.config.port)?;
        let endpoint = loopback_base_url(port);
        let args = build_llama_server_args(&model_path, port, &self.config);

        tracing::info!(
            binary = %binary_path.display(),
            model = %model_path.display(),
            endpoint = %endpoint,
            threads = self.config.n_threads.max(1),
            ctx_size = self.config.ctx_size.max(1),
            max_tokens = self.config.max_tokens.max(1),
            non_thinking = self.config.non_thinking_mode,
            "starting local llama-server"
        );

        let startup_start = Instant::now();
        let (mut child, stderr_tail) = spawn_llama_server(&binary_path, &args)?;
        let timeout = Duration::from_millis(self.config.startup_timeout_ms.max(1));

        match poll_health_until_ready(
            &client,
            &endpoint,
            timeout,
            token,
            Some(&mut child),
            stderr_tail.as_ref(),
        )
        .await
        {
            Ok(()) => {
                let pid = child.id();
                guard.last_error = None;
                guard.running = Some(RunningServer {
                    endpoint: endpoint.clone(),
                    child: Some(child),
                    ready: true,
                    stderr_tail,
                });
                let elapsed_ms = startup_start.elapsed().as_secs_f64() * 1000.0;
                tracing::info!(
                    pid,
                    endpoint = %endpoint,
                    cold_start_ms = elapsed_ms,
                    "local llama-server ready"
                );
                Ok((endpoint, Some(elapsed_ms)))
            }
            Err(err) => {
                kill_and_wait_child(child);
                guard.last_error = Some(err.to_string());
                Err(err)
            }
        }
    }

    async fn check_process_crash_if_exited(&self) -> Option<ReasoningError> {
        let mut guard = self.process.lock().await;
        let exited_detail = {
            let srv = guard.running.as_mut()?;
            let child = srv.child.as_mut()?;
            match child.try_wait() {
                Ok(None) => return None,
                Ok(Some(status)) => format_crash_detail(status, srv.stderr_tail.as_ref()),
                Err(err) => format!("failed to inspect llama-server status: {err}"),
            }
        };
        guard.last_error = Some(exited_detail.clone());
        guard.running = None;
        Some(ReasoningError::ProcessCrashed(exited_detail))
    }

    async fn propose_actions_raw(
        &self,
        request: &ReasoningRequest,
    ) -> Result<RawCompletion, ReasoningError> {
        self.ensure_enabled()?;
        check_token(Some(&request.token), "propose_actions")?;

        let total_start = Instant::now();
        let config_timeout = Duration::from_millis(self.config.request_timeout_ms.max(1));
        let effective_timeout = if request.timeout.is_zero() {
            config_timeout
        } else {
            request.timeout.min(config_timeout)
        };
        let gate_timeout = Duration::from_millis(
            self.config
                .startup_timeout_ms
                .max(self.config.request_timeout_ms)
                .max(1),
        );
        let gate_deadline = if request.timeout.is_zero() {
            tokio::time::Instant::now() + gate_timeout
        } else {
            tokio::time::Instant::now() + request.timeout.min(gate_timeout)
        };

        // Serialize inference requests because llama-server runs with `--parallel 1`,
        // while keeping `process` unlocked so `health()` and `shutdown()` stay responsive.
        let _gate = tokio::select! {
            _ = request.token.cancelled() => {
                return Err(ReasoningError::Cancelled(
                    "cancelled while waiting for inference slot".to_string(),
                ));
            }
            _ = tokio::time::sleep_until(gate_deadline) => {
                return Err(ReasoningError::Timeout {
                    timeout_ms: duration_to_u64_ms(gate_deadline.saturating_duration_since(tokio::time::Instant::now()).max(effective_timeout)),
                });
            }
            guard = self.inference_gate.lock() => guard,
        };

        check_token(Some(&request.token), "propose_actions")?;

        let (endpoint, cold_start_ms) = self
            .ensure_started_with_timing(Some(&request.token))
            .await?;
        let client = self.client()?.clone();

        // Give the full request_timeout_ms budget to the actual inference step after
        // any cold spawn/model load completes so first requests don't time out after spawning.
        let deadline = tokio::time::Instant::now() + effective_timeout;

        let system_prompt =
            ReasoningContext::build_system_prompt(&request.context, self.config.non_thinking_mode);
        let user_message =
            ReasoningContext::build_user_message(&request.utterance, &request.context);
        let schema_value = action_proposal_schema_value();

        let mut payload = json!({
            "messages": [
                { "role": "system", "content": system_prompt },
                { "role": "user", "content": user_message }
            ],
            "temperature": 0.0,
            "max_tokens": self.config.max_tokens.max(1),
            "cache_prompt": true,
            "stream": true,
            "stream_options": { "include_usage": true },
            "response_format": {
                "type": "json_schema",
                "json_schema": {
                    "name": "action_proposal",
                    "strict": true,
                    "schema": schema_value
                }
            }
        });
        if self.config.non_thinking_mode {
            payload["chat_template_kwargs"] = json!({ "enable_thinking": false });
        }

        let body_bytes = serde_json::to_vec(&payload).map_err(|err| {
            ReasoningError::InvalidJson(format!("failed to serialize chat completion body: {err}"))
        })?;
        let url = format!("{endpoint}/v1/chat/completions");

        let infer_start = Instant::now();
        let send_fut = client
            .post(&url)
            .header(CONTENT_TYPE, "application/json")
            .body(body_bytes)
            .send();

        let response = tokio::select! {
            _ = request.token.cancelled() => {
                return Err(ReasoningError::Cancelled(
                    "cancelled during chat completion request".to_string(),
                ));
            }
            _ = tokio::time::sleep_until(deadline) => {
                return Err(ReasoningError::Timeout {
                    timeout_ms: duration_to_u64_ms(effective_timeout),
                });
            }
            res = send_fut => match res {
                Ok(resp) => resp,
                Err(err) => {
                    if let Some(crash) = self.check_process_crash_if_exited().await {
                        return Err(crash);
                    }
                    return Err(ReasoningError::Transport(format!(
                        "chat completion request to '{url}' failed: {err}"
                    )));
                }
            }
        };

        let status = response.status();
        if !status.is_success() {
            let err_body = read_bounded_error_body(response, deadline, &request.token).await;
            if let Some(crash) = self.check_process_crash_if_exited().await {
                return Err(crash);
            }
            return Err(ReasoningError::Transport(format!(
                "llama-server returned HTTP {status}{err_body}"
            )));
        }

        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_ascii_lowercase());

        let parsed = match read_completion_response(
            response,
            content_type.as_deref(),
            infer_start,
            deadline,
            effective_timeout,
            &request.token,
        )
        .await
        {
            Ok(res) => res,
            Err(err @ ReasoningError::Transport(_)) => {
                if let Some(crash) = self.check_process_crash_if_exited().await {
                    return Err(crash);
                }
                return Err(err);
            }
            Err(err) => return Err(err),
        };

        check_token(Some(&request.token), "propose_actions_complete")?;

        Ok(RawCompletion {
            raw_output: parsed.raw_output,
            cold_start_ms,
            first_token_ms: parsed.first_token_ms,
            total_ms: total_start.elapsed().as_secs_f64() * 1000.0,
            prompt_tokens: parsed.prompt_tokens,
            completion_tokens: parsed.completion_tokens,
        })
    }
}

impl Drop for LlamaServerManager {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.process.try_lock() {
            terminate_running_server(&mut guard.running);
        }
    }
}

impl ReasoningProvider for LlamaServerManager {
    fn config(&self) -> &ReasoningConfig {
        &self.config
    }

    fn health(&self) -> ReasoningFuture<'_, ReasoningHealth> {
        Box::pin(async move {
            let configured_model = non_empty_path(&self.config.model_path);
            if !self.config.enabled {
                return ReasoningHealth {
                    available: false,
                    ready: false,
                    endpoint: None,
                    model_path: configured_model,
                    pid: None,
                    last_error: Some("local reasoning is disabled".to_string()),
                };
            }

            let client = match self.client() {
                Ok(c) => c.clone(),
                Err(err) => {
                    return ReasoningHealth {
                        available: false,
                        ready: false,
                        endpoint: None,
                        model_path: configured_model,
                        pid: None,
                        last_error: Some(err.to_string()),
                    };
                }
            };

            let mut guard = self.process.lock().await;
            if let Some(ref mut srv) = guard.running {
                if let Some(ref mut child) = srv.child {
                    match child.try_wait() {
                        Ok(None) => {}
                        Ok(Some(status)) => {
                            let detail = format_crash_detail(status, srv.stderr_tail.as_ref());
                            guard.last_error = Some(detail.clone());
                            guard.running = None;
                            return ReasoningHealth {
                                available: false,
                                ready: false,
                                endpoint: None,
                                model_path: configured_model,
                                pid: None,
                                last_error: Some(detail),
                            };
                        }
                        Err(err) => {
                            let detail = format!("failed to inspect llama-server status: {err}");
                            guard.last_error = Some(detail.clone());
                            guard.running = None;
                            return ReasoningHealth {
                                available: false,
                                ready: false,
                                endpoint: None,
                                model_path: configured_model,
                                pid: None,
                                last_error: Some(detail),
                            };
                        }
                    }
                }

                let endpoint = srv.endpoint.clone();
                let pid = srv.child.as_ref().map(Child::id);
                let has_child = srv.child.is_some();

                match probe_health(&client, &endpoint, HEALTH_ATTEMPT_TIMEOUT).await {
                    HealthProbe::Ready => {
                        srv.ready = true;
                        guard.last_error = None;
                        return ReasoningHealth {
                            available: true,
                            ready: true,
                            endpoint: Some(endpoint),
                            model_path: configured_model,
                            pid,
                            last_error: None,
                        };
                    }
                    HealthProbe::Loading(status) => {
                        srv.ready = false;
                        return ReasoningHealth {
                            available: true,
                            ready: false,
                            endpoint: Some(endpoint),
                            model_path: configured_model,
                            pid,
                            last_error: Some(format!("health endpoint returned HTTP {status}")),
                        };
                    }
                    HealthProbe::Unreachable(err) => {
                        srv.ready = false;
                        return ReasoningHealth {
                            available: has_child,
                            ready: false,
                            endpoint: Some(endpoint),
                            model_path: configured_model,
                            pid,
                            last_error: Some(err),
                        };
                    }
                }
            }

            // Not started yet (lazy startup): check binary and model availability.
            let model_ok = validate_model_path(&self.config);
            let binary_ok = resolve_llama_server_binary(&self.config);
            let available = model_ok.is_ok() && binary_ok.is_ok();
            let last_error = guard
                .last_error
                .clone()
                .or_else(|| model_ok.err().map(|e| e.to_string()))
                .or_else(|| binary_ok.err().map(|e| e.to_string()));

            ReasoningHealth {
                available,
                ready: false,
                endpoint: None,
                model_path: configured_model,
                pid: None,
                last_error,
            }
        })
    }

    fn warm_up<'a>(
        &'a self,
        token: &'a TaskToken,
    ) -> ReasoningFuture<'a, Result<(), ReasoningError>> {
        Box::pin(async move {
            self.ensure_enabled()?;
            check_token(Some(token), "warm_up")?;

            let endpoint = self.ensure_started(Some(token)).await?;
            if !self.config.warm_up {
                return Ok(());
            }

            let client = self.client()?.clone();
            let timeout = Duration::from_millis(
                self.config
                    .startup_timeout_ms
                    .max(self.config.request_timeout_ms)
                    .max(1),
            );
            let deadline = tokio::time::Instant::now() + timeout;

            let _gate = tokio::select! {
                _ = token.cancelled() => {
                    return Err(ReasoningError::Cancelled(
                        "cancelled while waiting for warm_up slot".to_string(),
                    ));
                }
                _ = tokio::time::sleep_until(deadline) => {
                    return Err(ReasoningError::Timeout {
                        timeout_ms: duration_to_u64_ms(timeout),
                    });
                }
                guard = self.inference_gate.lock() => guard,
            };

            check_token(Some(token), "warm_up")?;

            let warm_sys = ReasoningContext::build_system_prompt(
                &crate::reasoning::contracts::ReasoningContextSummary::default(),
                self.config.non_thinking_mode,
            );
            let mut payload = json!({
                "messages": [
                    { "role": "system", "content": warm_sys },
                    { "role": "user", "content": "Context: {}\nUser utterance: ping" }
                ],
                "max_tokens": 1,
                "temperature": 0.0,
                "cache_prompt": true,
                "stream": false,
                "response_format": {
                    "type": "json_schema",
                    "json_schema": {
                        "name": "action_proposal",
                        "strict": true,
                        "schema": action_proposal_schema_value()
                    }
                }
            });
            if self.config.non_thinking_mode {
                payload["chat_template_kwargs"] = json!({ "enable_thinking": false });
            }

            let body_bytes = serde_json::to_vec(&payload).map_err(|err| {
                ReasoningError::InvalidJson(format!("failed to serialize warm_up body: {err}"))
            })?;
            let url = format!("{endpoint}/v1/chat/completions");

            let send_fut = client
                .post(&url)
                .header(CONTENT_TYPE, "application/json")
                .body(body_bytes)
                .send();

            let resp = tokio::select! {
                _ = token.cancelled() => {
                    return Err(ReasoningError::Cancelled(
                        "cancelled during warm_up request".to_string(),
                    ));
                }
                _ = tokio::time::sleep_until(deadline) => {
                    return Err(ReasoningError::Timeout {
                        timeout_ms: duration_to_u64_ms(timeout),
                    });
                }
                res = send_fut => match res {
                    Ok(resp) => resp,
                    Err(err) => {
                        if let Some(crash) = self.check_process_crash_if_exited().await {
                            return Err(crash);
                        }
                        return Err(ReasoningError::Transport(format!(
                            "warm_up request to '{url}' failed: {err}"
                        )));
                    }
                }
            };

            let status = resp.status();
            if !status.is_success() {
                let err_body = read_bounded_error_body(resp, deadline, token).await;
                if let Some(crash) = self.check_process_crash_if_exited().await {
                    return Err(crash);
                }
                return Err(ReasoningError::Transport(format!(
                    "warm_up returned HTTP {status}{err_body}"
                )));
            }

            // Drain warm-up body boundedly so keep-alive connection stays clean.
            let _ = read_bounded_error_body(resp, deadline, token).await;
            Ok(())
        })
    }

    fn propose_actions(
        &self,
        request: ReasoningRequest,
    ) -> ReasoningFuture<'_, Result<ReasoningResponse, ReasoningError>> {
        Box::pin(async move {
            let raw = self.propose_actions_raw(&request).await?;
            let proposal = validate_proposal_json(&raw.raw_output)?;

            Ok(ReasoningResponse {
                candidate: ReasoningCandidate {
                    proposal,
                    raw_output: raw.raw_output,
                    prompt_tokens: raw.prompt_tokens,
                    completion_tokens: raw.completion_tokens,
                },
                telemetry: ReasoningTelemetry {
                    cold_start_ms: raw.cold_start_ms,
                    first_token_ms: raw.first_token_ms,
                    total_ms: raw.total_ms,
                    prompt_tokens: raw.prompt_tokens,
                    completion_tokens: raw.completion_tokens,
                },
            })
        })
    }

    fn shutdown(&self) -> ReasoningFuture<'_, Result<(), ReasoningError>> {
        Box::pin(async move {
            let child_opt = {
                let mut guard = self.process.lock().await;
                guard.running.take().and_then(|mut srv| srv.child.take())
            };

            if let Some(child) = child_opt {
                let pid = child.id();
                tracing::info!(pid, "shutting down managed llama-server");
                let _ = tokio::task::spawn_blocking(move || kill_and_wait_child(child)).await;
            }
            Ok(())
        })
    }
}

fn non_empty_path(path: &Path) -> Option<PathBuf> {
    if path.as_os_str().is_empty() {
        None
    } else {
        Some(path.to_path_buf())
    }
}

fn loopback_base_url(port: u16) -> String {
    format!("http://127.0.0.1:{port}")
}

pub(crate) fn check_token(token: Option<&TaskToken>, op: &str) -> Result<(), ReasoningError> {
    if token.is_some_and(TaskToken::is_stale) {
        return Err(ReasoningError::Cancelled(format!(
            "stale task token before {op}"
        )));
    }
    Ok(())
}

pub(crate) fn duration_to_u64_ms(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

fn is_valid_non_empty_gguf(path: &Path) -> bool {
    let has_gguf_ext = path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("gguf"));
    if !has_gguf_ext {
        return false;
    }
    std::fs::metadata(path)
        .map(|meta| meta.is_file() && meta.len() > 0)
        .unwrap_or(false)
}

/// Validates that `config.model_path` exists and is a non-empty `.gguf` file.
pub(crate) fn validate_model_path(config: &ReasoningConfig) -> Result<PathBuf, ReasoningError> {
    if config.model_path.as_os_str().is_empty() {
        return Err(ReasoningError::ModelNotFound(config.model_path.clone()));
    }
    if is_valid_non_empty_gguf(&config.model_path) {
        return Ok(config.model_path.clone());
    }
    if config.model_path.is_relative()
        && let Ok(exe) = std::env::current_exe()
        && let Some(exe_dir) = exe.parent()
    {
        let fallback = exe_dir.join(&config.model_path);
        if is_valid_non_empty_gguf(&fallback) {
            return Ok(fallback);
        }
    }
    Err(ReasoningError::ModelNotFound(config.model_path.clone()))
}

fn llama_server_binary_name() -> &'static str {
    if cfg!(target_os = "windows") {
        "llama-server.exe"
    } else {
        "llama-server"
    }
}

fn find_on_path(binary_name: &Path) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(binary_name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Resolves the `llama-server` executable from config, `models/llama/`, `current_exe()`, or `PATH`.
pub(crate) fn resolve_llama_server_binary(
    config: &ReasoningConfig,
) -> Result<PathBuf, ReasoningError> {
    if let Some(configured) = &config.llama_server_path {
        if configured.as_os_str().is_empty() {
            return Err(ReasoningError::BinaryNotFound(
                "configured llama_server_path is empty".to_string(),
            ));
        }
        if configured.is_file() {
            return Ok(configured.clone());
        }
        if configured.components().count() == 1
            && let Some(found) = find_on_path(configured)
        {
            return Ok(found);
        }
        return Err(ReasoningError::BinaryNotFound(format!(
            "configured llama_server_path '{}' does not exist",
            configured.display()
        )));
    }

    let bin_name = llama_server_binary_name();

    let local_models_bin = PathBuf::from("models").join("llama").join(bin_name);
    if local_models_bin.is_file() {
        return Ok(local_models_bin);
    }

    if let Ok(exe) = std::env::current_exe()
        && let Some(exe_dir) = exe.parent()
    {
        let beside_exe = exe_dir.join(bin_name);
        if beside_exe.is_file() {
            return Ok(beside_exe);
        }
        let exe_models_bin = exe_dir.join("models").join("llama").join(bin_name);
        if exe_models_bin.is_file() {
            return Ok(exe_models_bin);
        }
    }

    if let Some(on_path) = find_on_path(Path::new(bin_name)) {
        return Ok(on_path);
    }

    Err(ReasoningError::BinaryNotFound(format!(
        "could not locate '{bin_name}' in models/llama, alongside executable, or on PATH"
    )))
}

/// Reserves a loopback-only TCP port (`127.0.0.1:<configured>` if free, otherwise `127.0.0.1:0`).
pub(crate) fn reserve_loopback_port(configured_port: u16) -> Result<u16, ReasoningError> {
    if configured_port > 0
        && let Ok(listener) = TcpListener::bind(("127.0.0.1", configured_port))
    {
        let port = listener
            .local_addr()
            .map(|addr| addr.port())
            .unwrap_or(configured_port);
        drop(listener);
        return Ok(port);
    }

    let listener = TcpListener::bind(("127.0.0.1", 0)).map_err(|err| {
        ReasoningError::StartupFailed(format!("failed to reserve loopback port: {err}"))
    })?;
    let port = listener
        .local_addr()
        .map_err(|err| {
            ReasoningError::StartupFailed(format!(
                "failed to inspect reserved loopback port: {err}"
            ))
        })?
        .port();
    drop(listener);
    Ok(port)
}

/// Builds conservative CPU-only loopback arguments for `llama-server`.
pub(crate) fn build_llama_server_args(
    model_path: &Path,
    port: u16,
    config: &ReasoningConfig,
) -> Vec<OsString> {
    let threads = config.n_threads.max(1).to_string();
    let ctx_size = config.ctx_size.max(1).to_string();
    let max_tokens = config.max_tokens.max(1).to_string();
    let parallel = config.parallel_requests.clamp(1, 4).to_string();
    let port_str = port.to_string();

    let mut args = vec![
        OsString::from("-m"),
        model_path.as_os_str().to_os_string(),
        OsString::from("--host"),
        OsString::from("127.0.0.1"),
        OsString::from("--port"),
        OsString::from(port_str),
        OsString::from("-t"),
        OsString::from(&threads),
        OsString::from("-tb"),
        OsString::from(threads),
        OsString::from("-c"),
        OsString::from(ctx_size),
        OsString::from("-n"),
        OsString::from(max_tokens),
        OsString::from("--parallel"),
        OsString::from(parallel),
        OsString::from("--no-webui"),
    ];

    if config.non_thinking_mode {
        args.push(OsString::from("--reasoning"));
        args.push(OsString::from("off"));
        args.push(OsString::from("--reasoning-budget"));
        args.push(OsString::from("0"));
    }

    args
}

#[allow(clippy::type_complexity)]
fn spawn_llama_server(
    binary_path: &Path,
    args: &[OsString],
) -> Result<(Child, Option<Arc<std::sync::Mutex<Vec<u8>>>>), ReasoningError> {
    let mut cmd = Command::new(binary_path);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = cmd.spawn().map_err(|err| {
        ReasoningError::StartupFailed(format!(
            "failed to spawn llama-server '{}': {err}",
            binary_path.display()
        ))
    })?;

    let stderr_tail = child.stderr.take().map(|mut stderr| {
        let buf = Arc::new(std::sync::Mutex::new(Vec::new()));
        let buf_clone = Arc::clone(&buf);
        let _ = std::thread::Builder::new()
            .name("vca-llama-stderr".to_string())
            .spawn(move || {
                let mut chunk = [0u8; 512];
                loop {
                    match stderr.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if let Ok(mut guard) = buf_clone.lock() {
                                let remaining =
                                    MAX_STDERR_CAPTURE_BYTES.saturating_sub(guard.len());
                                if remaining > 0 {
                                    let take = n.min(remaining);
                                    guard.extend_from_slice(&chunk[..take]);
                                }
                            }
                        }
                    }
                }
            });
        buf
    });

    Ok((child, stderr_tail))
}

fn format_crash_detail(
    status: std::process::ExitStatus,
    stderr_tail: Option<&Arc<std::sync::Mutex<Vec<u8>>>>,
) -> String {
    let stderr_note = stderr_tail
        .and_then(|buf| buf.lock().ok())
        .map(|bytes| String::from_utf8_lossy(&bytes).trim().to_string())
        .filter(|s| !s.is_empty())
        .map(|s| format!(": {s}"))
        .unwrap_or_default();
    format!("llama-server exited with status {status}{stderr_note}")
}

fn kill_and_wait_child(mut child: Child) {
    if matches!(child.try_wait(), Ok(None)) {
        let _ = child.kill();
        let _ = child.wait();
    }
}

fn terminate_running_server(running: &mut Option<RunningServer>) {
    if let Some(mut srv) = running.take()
        && let Some(child) = srv.child.take()
    {
        kill_and_wait_child(child);
    }
}

enum HealthProbe {
    Ready,
    Loading(StatusCode),
    Unreachable(String),
}

async fn probe_health(
    client: &reqwest::Client,
    endpoint: &str,
    attempt_timeout: Duration,
) -> HealthProbe {
    let url = format!("{endpoint}/health");
    match client.get(&url).timeout(attempt_timeout).send().await {
        Ok(resp) => {
            let status = resp.status();
            let _ = tokio::time::timeout(attempt_timeout, resp.bytes()).await;
            if status == StatusCode::OK {
                HealthProbe::Ready
            } else {
                HealthProbe::Loading(status)
            }
        }
        Err(err) => HealthProbe::Unreachable(err.to_string()),
    }
}

async fn poll_health_until_ready(
    client: &reqwest::Client,
    endpoint: &str,
    timeout: Duration,
    token: Option<&TaskToken>,
    mut child: Option<&mut Child>,
    stderr_tail: Option<&Arc<std::sync::Mutex<Vec<u8>>>>,
) -> Result<(), ReasoningError> {
    let deadline = tokio::time::Instant::now() + timeout;

    loop {
        check_token(token, "poll_health")?;

        if let Some(child_proc) = child.as_deref_mut() {
            match child_proc.try_wait() {
                Ok(None) => {}
                Ok(Some(status)) => {
                    return Err(ReasoningError::ProcessCrashed(format_crash_detail(
                        status,
                        stderr_tail,
                    )));
                }
                Err(err) => {
                    return Err(ReasoningError::ProcessCrashed(format!(
                        "failed to query llama-server process state: {err}"
                    )));
                }
            }
        }

        let now = tokio::time::Instant::now();
        if now >= deadline {
            return Err(ReasoningError::StartupFailed(format!(
                "timed out after {} ms waiting for '{endpoint}/health'",
                duration_to_u64_ms(timeout)
            )));
        }

        let remaining = deadline.saturating_duration_since(now);
        let attempt_timeout = remaining.min(HEALTH_ATTEMPT_TIMEOUT);

        let probe = match token {
            Some(tok) => {
                tokio::select! {
                    _ = tok.cancelled() => {
                        return Err(ReasoningError::Cancelled(
                            "cancelled while polling llama-server /health".to_string(),
                        ));
                    }
                    res = probe_health(client, endpoint, attempt_timeout) => res,
                }
            }
            None => probe_health(client, endpoint, attempt_timeout).await,
        };

        match probe {
            HealthProbe::Ready => return Ok(()),
            HealthProbe::Loading(status) => {
                tracing::debug!(endpoint, %status, "llama-server still loading");
            }
            HealthProbe::Unreachable(err) => {
                tracing::debug!(endpoint, error = %err, "llama-server /health not reachable yet");
            }
        }

        if let Some(child_proc) = child.as_deref_mut()
            && let Ok(Some(status)) = child_proc.try_wait()
        {
            return Err(ReasoningError::ProcessCrashed(format_crash_detail(
                status,
                stderr_tail,
            )));
        }

        let sleep_dur = deadline
            .saturating_duration_since(tokio::time::Instant::now())
            .min(HEALTH_POLL_INTERVAL);
        if sleep_dur.is_zero() {
            continue;
        }

        match token {
            Some(tok) => {
                tokio::select! {
                    _ = tok.cancelled() => {
                        return Err(ReasoningError::Cancelled(
                            "cancelled while waiting between /health polls".to_string(),
                        ));
                    }
                    _ = tokio::time::sleep(sleep_dur) => {}
                }
            }
            None => tokio::time::sleep(sleep_dur).await,
        }
    }
}

pub(crate) async fn read_bounded_error_body(
    mut response: reqwest::Response,
    deadline: tokio::time::Instant,
    token: &TaskToken,
) -> String {
    let mut buf = Vec::new();
    loop {
        if buf.len() >= MAX_ERROR_BODY_BYTES {
            break;
        }
        let chunk = tokio::select! {
            _ = token.cancelled() => break,
            _ = tokio::time::sleep_until(deadline) => break,
            res = response.chunk() => match res {
                Ok(Some(bytes)) => bytes,
                Ok(None) | Err(_) => break,
            },
        };
        let remaining = MAX_ERROR_BODY_BYTES.saturating_sub(buf.len());
        let take = chunk.len().min(remaining);
        buf.extend_from_slice(&chunk[..take]);
    }
    let text = String::from_utf8_lossy(&buf).trim().to_string();
    if text.is_empty() {
        String::new()
    } else {
        format!(": {text}")
    }
}

#[derive(Debug)]
struct ParsedStreamResult {
    raw_output: String,
    first_token_ms: Option<f64>,
    prompt_tokens: Option<u32>,
    completion_tokens: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResponseMode {
    Undetermined,
    Sse,
    Json,
}

async fn read_completion_response(
    mut response: reqwest::Response,
    content_type: Option<&str>,
    infer_start: Instant,
    deadline: tokio::time::Instant,
    effective_timeout: Duration,
    token: &TaskToken,
) -> Result<ParsedStreamResult, ReasoningError> {
    let mut mode = match content_type {
        Some(ct) if ct.contains("text/event-stream") => ResponseMode::Sse,
        Some(ct) if ct.contains("application/json") => ResponseMode::Json,
        _ => ResponseMode::Undetermined,
    };

    let mut buffer = Vec::new();
    let mut raw_output = String::new();
    let mut first_token_ms: Option<f64> = None;
    let mut prompt_tokens: Option<u32> = None;
    let mut completion_tokens: Option<u32> = None;
    let mut sse_done = false;
    let mut total_received: usize = 0;

    while !sse_done {
        let next_chunk = tokio::select! {
            _ = token.cancelled() => {
                return Err(ReasoningError::Cancelled(
                    "cancelled while streaming chat completion".to_string(),
                ));
            }
            _ = tokio::time::sleep_until(deadline) => {
                return Err(ReasoningError::Timeout {
                    timeout_ms: duration_to_u64_ms(effective_timeout),
                });
            }
            res = response.chunk() => {
                res.map_err(|err| ReasoningError::Transport(format!("stream read error: {err}")))?
            }
        };

        let Some(chunk) = next_chunk else {
            break;
        };
        if chunk.is_empty() {
            continue;
        }

        total_received = total_received.saturating_add(chunk.len());
        if total_received > MAX_RESPONSE_BYTES {
            return Err(ReasoningError::Transport(format!(
                "response exceeded bounded limit of {MAX_RESPONSE_BYTES} bytes"
            )));
        }

        buffer.extend_from_slice(&chunk);

        if mode == ResponseMode::Undetermined
            && let Some(first_non_ws) = buffer.iter().copied().find(|b| !b.is_ascii_whitespace())
        {
            mode = if first_non_ws == b'{' {
                ResponseMode::Json
            } else {
                ResponseMode::Sse
            };
        }

        if mode == ResponseMode::Sse {
            sse_done = drain_sse_lines(
                &mut buffer,
                false,
                infer_start,
                &mut raw_output,
                &mut first_token_ms,
                &mut prompt_tokens,
                &mut completion_tokens,
            )?;
        }
    }

    if mode == ResponseMode::Undetermined {
        mode = if buffer
            .iter()
            .copied()
            .find(|b| !b.is_ascii_whitespace())
            .is_some_and(|b| b == b'{')
        {
            ResponseMode::Json
        } else {
            ResponseMode::Sse
        };
    }

    match mode {
        ResponseMode::Json => {
            let body = std::str::from_utf8(&buffer).map_err(|err| {
                ReasoningError::InvalidJson(format!("non-UTF-8 JSON response body: {err}"))
            })?;
            parse_non_stream_json_response(body)
        }
        ResponseMode::Sse => {
            if !sse_done && !buffer.is_empty() {
                let _ = drain_sse_lines(
                    &mut buffer,
                    true,
                    infer_start,
                    &mut raw_output,
                    &mut first_token_ms,
                    &mut prompt_tokens,
                    &mut completion_tokens,
                )?;
            }
            Ok(ParsedStreamResult {
                raw_output,
                first_token_ms,
                prompt_tokens,
                completion_tokens,
            })
        }
        ResponseMode::Undetermined => unreachable!("undetermined mode resolved above"),
    }
}

fn drain_sse_lines(
    buffer: &mut Vec<u8>,
    flush_final: bool,
    infer_start: Instant,
    raw_output: &mut String,
    first_token_ms: &mut Option<f64>,
    prompt_tokens: &mut Option<u32>,
    completion_tokens: &mut Option<u32>,
) -> Result<bool, ReasoningError> {
    let mut consumed = 0usize;
    let mut done = false;

    while let Some(rel_pos) = buffer[consumed..].iter().position(|&b| b == b'\n') {
        let line_end = consumed + rel_pos;
        let line_bytes = &buffer[consumed..line_end];
        consumed = line_end + 1;

        let line = std::str::from_utf8(line_bytes)
            .map_err(|err| ReasoningError::InvalidJson(format!("non-UTF-8 SSE line: {err}")))?
            .trim_end_matches('\r');

        if process_sse_line(
            line,
            infer_start,
            raw_output,
            first_token_ms,
            prompt_tokens,
            completion_tokens,
        )? {
            done = true;
            break;
        }
    }

    if consumed > 0 {
        buffer.drain(..consumed);
    }

    if !done && flush_final && !buffer.is_empty() {
        let line = std::str::from_utf8(buffer)
            .map_err(|err| ReasoningError::InvalidJson(format!("non-UTF-8 trailing SSE: {err}")))?
            .trim_end_matches('\r');
        done = process_sse_line(
            line,
            infer_start,
            raw_output,
            first_token_ms,
            prompt_tokens,
            completion_tokens,
        )?;
        buffer.clear();
    }

    Ok(done)
}

fn process_sse_line(
    line: &str,
    infer_start: Instant,
    raw_output: &mut String,
    first_token_ms: &mut Option<f64>,
    prompt_tokens: &mut Option<u32>,
    completion_tokens: &mut Option<u32>,
) -> Result<bool, ReasoningError> {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with(':') {
        return Ok(false);
    }
    let Some(data) = trimmed.strip_prefix("data:") else {
        return Ok(false);
    };
    let payload = data.trim();
    if payload.is_empty() {
        return Ok(false);
    }
    if payload == "[DONE]" {
        return Ok(true);
    }

    let value: Value = serde_json::from_str(payload)
        .map_err(|err| ReasoningError::InvalidJson(format!("invalid SSE JSON chunk: {err}")))?;

    if let Some(err_obj) = value.get("error") {
        return Err(ReasoningError::Transport(format!(
            "llama-server SSE error: {err_obj}"
        )));
    }

    if let Some(delta_text) = extract_choice_text(&value)
        && !delta_text.is_empty()
    {
        if first_token_ms.is_none() {
            *first_token_ms = Some(infer_start.elapsed().as_secs_f64() * 1000.0);
        }
        raw_output.push_str(delta_text);
    }

    extract_usage_counts(&value, prompt_tokens, completion_tokens);
    Ok(false)
}

fn parse_non_stream_json_response(body: &str) -> Result<ParsedStreamResult, ReasoningError> {
    let value: Value = serde_json::from_str(body)
        .map_err(|err| ReasoningError::InvalidJson(format!("invalid completion JSON: {err}")))?;

    if let Some(err_obj) = value.get("error") {
        return Err(ReasoningError::Transport(format!(
            "llama-server returned error: {err_obj}"
        )));
    }

    let raw_output = extract_choice_text(&value)
        .ok_or_else(|| {
            ReasoningError::InvalidJson(
                "completion JSON missing choices[0].message.content".to_string(),
            )
        })?
        .to_string();

    let mut prompt_tokens = None;
    let mut completion_tokens = None;
    extract_usage_counts(&value, &mut prompt_tokens, &mut completion_tokens);

    Ok(ParsedStreamResult {
        raw_output,
        first_token_ms: None,
        prompt_tokens,
        completion_tokens,
    })
}

fn extract_choice_text(value: &Value) -> Option<&str> {
    let choice = value.get("choices")?.get(0)?;
    choice
        .get("delta")
        .and_then(|d| d.get("content"))
        .and_then(Value::as_str)
        .or_else(|| {
            choice
                .get("message")
                .and_then(|m| m.get("content"))
                .and_then(Value::as_str)
        })
        .or_else(|| choice.get("text").and_then(Value::as_str))
}

fn extract_usage_counts(
    value: &Value,
    prompt_tokens: &mut Option<u32>,
    completion_tokens: &mut Option<u32>,
) {
    if let Some(usage) = value.get("usage") {
        if let Some(pt) = usage.get("prompt_tokens").and_then(Value::as_u64) {
            *prompt_tokens = u32::try_from(pt).ok();
        }
        if let Some(ct) = usage.get("completion_tokens").and_then(Value::as_u64) {
            *completion_tokens = u32::try_from(ct).ok();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::cancellation::CancellationController;
    use crate::reasoning::contracts::ReasoningContextSummary;
    use std::io::Write;
    use tempfile::TempDir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn test_config(model_path: PathBuf) -> ReasoningConfig {
        ReasoningConfig {
            enabled: true,
            model_path,
            llama_server_path: None,
            n_threads: 4,
            ctx_size: 2048,
            max_tokens: 256,
            request_timeout_ms: 2000,
            startup_timeout_ms: 2000,
            port: 0,
            warm_up: true,
            non_thinking_mode: true,
            ..ReasoningConfig::default()
        }
    }

    fn test_request(token: TaskToken, timeout: Duration) -> ReasoningRequest {
        ReasoningRequest {
            utterance: "open chrome".to_string(),
            context: ReasoningContextSummary::default(),
            token,
            timeout,
        }
    }

    async fn read_http_request(socket: &mut tokio::net::TcpStream) -> String {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 1024];
        let mut expected_total: Option<usize> = None;

        loop {
            let n = match socket.read(&mut tmp).await {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            buf.extend_from_slice(&tmp[..n]);
            if expected_total.is_none()
                && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
            {
                let headers_end = pos + 4;
                let headers = String::from_utf8_lossy(&buf[..headers_end]);
                let content_len = headers
                    .lines()
                    .find_map(|line| {
                        let lower = line.to_ascii_lowercase();
                        lower
                            .strip_prefix("content-length:")
                            .and_then(|v| v.trim().parse::<usize>().ok())
                    })
                    .unwrap_or(0);
                expected_total = Some(headers_end + content_len);
            }
            if let Some(total) = expected_total
                && buf.len() >= total
            {
                break;
            }
        }
        String::from_utf8_lossy(&buf).to_string()
    }

    #[tokio::test]
    async fn disabled_config_returns_disabled_error() {
        let cfg = ReasoningConfig {
            enabled: false,
            ..ReasoningConfig::default()
        };
        let manager = LlamaServerManager::new(cfg);
        let cancel = CancellationController::new();
        let token = cancel.begin_task(None);

        assert!(matches!(
            manager.ensure_started(Some(&token)).await,
            Err(ReasoningError::Disabled(_))
        ));
        assert!(matches!(
            manager.warm_up(&token).await,
            Err(ReasoningError::Disabled(_))
        ));
        assert!(matches!(
            manager
                .propose_actions(test_request(token, Duration::from_secs(1)))
                .await,
            Err(ReasoningError::Disabled(_))
        ));
        let health = manager.health().await;
        assert!(!health.available);
        assert!(!health.ready);
    }

    #[test]
    fn validates_missing_empty_and_non_gguf_model_paths() {
        let dir = TempDir::new().unwrap();

        // Missing file
        let missing_cfg = test_config(dir.path().join("missing.gguf"));
        assert!(matches!(
            validate_model_path(&missing_cfg),
            Err(ReasoningError::ModelNotFound(_))
        ));

        // Empty .gguf file
        let empty_gguf = dir.path().join("empty.gguf");
        std::fs::File::create(&empty_gguf).unwrap();
        assert!(matches!(
            validate_model_path(&test_config(empty_gguf)),
            Err(ReasoningError::ModelNotFound(_))
        ));

        // Wrong extension
        let wrong_ext = dir.path().join("model.bin");
        std::fs::write(&wrong_ext, b"weights").unwrap();
        assert!(matches!(
            validate_model_path(&test_config(wrong_ext)),
            Err(ReasoningError::ModelNotFound(_))
        ));

        // Valid non-empty .gguf file
        let valid_gguf = dir.path().join("qwen.gguf");
        std::fs::write(&valid_gguf, b"GGUF_MOCK").unwrap();
        assert_eq!(
            validate_model_path(&test_config(valid_gguf.clone())).unwrap(),
            valid_gguf
        );
    }

    #[test]
    fn resolves_configured_binary_or_returns_binary_not_found() {
        let dir = TempDir::new().unwrap();
        let fake_bin = dir.path().join(llama_server_binary_name());
        std::fs::write(&fake_bin, b"binary").unwrap();

        let mut cfg = test_config(dir.path().join("qwen.gguf"));
        cfg.llama_server_path = Some(fake_bin.clone());
        assert_eq!(resolve_llama_server_binary(&cfg).unwrap(), fake_bin);

        cfg.llama_server_path = Some(dir.path().join("does-not-exist-llama-server"));
        assert!(matches!(
            resolve_llama_server_binary(&cfg),
            Err(ReasoningError::BinaryNotFound(_))
        ));
    }

    #[test]
    fn reserves_loopback_port_and_builds_conservative_args() {
        let ephemeral = reserve_loopback_port(0).unwrap();
        assert!(ephemeral > 0);

        // If configured port is occupied on loopback, reserve_loopback_port falls back to ephemeral.
        if let Ok(listener) = std::net::TcpListener::bind(("127.0.0.1", 0)) {
            let busy_port = listener.local_addr().unwrap().port();
            let fallback = reserve_loopback_port(busy_port).unwrap();
            assert_ne!(fallback, busy_port);
        }

        let cfg = test_config(PathBuf::from("models/qwen.gguf"));
        let args: Vec<String> = build_llama_server_args(&cfg.model_path, 18081, &cfg)
            .into_iter()
            .map(|s| s.to_string_lossy().into_owned())
            .collect();

        assert!(args.windows(2).any(|w| w == ["--host", "127.0.0.1"]));
        assert!(args.windows(2).any(|w| w == ["--port", "18081"]));
        assert!(args.windows(2).any(|w| w == ["-t", "4"]));
        assert!(args.windows(2).any(|w| w == ["-tb", "4"]));
        assert!(args.windows(2).any(|w| w == ["-c", "2048"]));
        assert!(args.windows(2).any(|w| w == ["-n", "256"]));
        assert!(args.windows(2).any(|w| w == ["--parallel", "1"]));
        assert!(args.iter().any(|a| a == "--no-webui"));
        assert!(args.windows(2).any(|w| w == ["--reasoning", "off"]));
        assert!(args.windows(2).any(|w| w == ["--reasoning-budget", "0"]));
    }

    #[tokio::test]
    async fn health_poll_handles_loading_then_ready_and_warmup() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let server_task = tokio::spawn(async move {
            // 1st /health -> 503 loading
            {
                let (mut s1, _) = listener.accept().await.unwrap();
                let req1 = read_http_request(&mut s1).await;
                assert!(req1.starts_with("GET /health "));
                s1.write_all(
                    b"HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\nContent-Length: 7\r\n\r\nloading",
                )
                .await
                .unwrap();
            }

            // 2nd /health -> 200 ok
            {
                let (mut s2, _) = listener.accept().await.unwrap();
                let req2 = read_http_request(&mut s2).await;
                assert!(req2.starts_with("GET /health "));
                s2.write_all(
                    b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 2\r\n\r\nok",
                )
                .await
                .unwrap();
            }

            // 3rd request: warm_up POST /v1/chat/completions with max_tokens=1
            {
                let (mut s3, _) = listener.accept().await.unwrap();
                let req3 = read_http_request(&mut s3).await;
                assert!(req3.starts_with("POST /v1/chat/completions "));
                assert!(req3.contains("\"max_tokens\":1"));
                assert!(req3.contains("\"enable_thinking\":false"));
                let body = r#"{"choices":[{"message":{"content":"ok"}}]}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                );
                s3.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let cfg = test_config(PathBuf::from("mock.gguf"));
        let manager = LlamaServerManager::for_mock_port(cfg, port, false);
        let cancel = CancellationController::new();
        let token = cancel.begin_task(None);

        manager.warm_up(&token).await.unwrap();
        server_task.await.unwrap();
    }

    async fn write_http_chunk(s: &mut tokio::net::TcpStream, data: &[u8]) {
        let header = format!("{:x}\r\n", data.len());
        s.write_all(header.as_bytes()).await.unwrap();
        s.write_all(data).await.unwrap();
        s.write_all(b"\r\n").await.unwrap();
    }

    #[tokio::test]
    async fn sse_streaming_measures_first_token_ms_and_propagates_validator_error() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let server_task = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let req = read_http_request(&mut socket).await;
                assert!(req.starts_with("POST /v1/chat/completions "));
                assert!(req.contains("\"stream\":true"));
                assert!(req.contains("\"json_schema\""));
                assert!(req.contains("\"enable_thinking\":false"));

                socket
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n",
                    )
                    .await
                    .unwrap();

                tokio::time::sleep(Duration::from_millis(20)).await;
                // Split one SSE JSON chunk across two writes to verify line buffering.
                write_http_chunk(
                    &mut socket,
                    b"data: {\"choices\":[{\"delta\":{\"content\":\"{\\\"status\\\":\"}}]}\n",
                )
                .await;
                write_http_chunk(&mut socket, b"data: {\"choices\":[{\"delta\":").await;
                write_http_chunk(
                    &mut socket,
                    b"{\"content\":\"\\\"resolved\\\"}\"}}],\"usage\":{\"prompt_tokens\":42,\"completion_tokens\":9}}\n\n",
                )
                .await;
                write_http_chunk(&mut socket, b"data: [DONE]\n\n").await;
                socket.write_all(b"0\r\n\r\n").await.unwrap();
            }
        });

        let cfg = test_config(PathBuf::from("mock.gguf"));
        let manager = LlamaServerManager::for_mock_port(cfg, port, true);
        let cancel = CancellationController::new();
        let token = cancel.begin_task(None);

        // 1. Verify raw SSE accumulation, first_token_ms, and usage extraction.
        let raw = manager
            .propose_actions_raw(&test_request(token.clone(), Duration::from_secs(2)))
            .await
            .unwrap();
        assert_eq!(raw.raw_output, r#"{"status":"resolved"}"#);
        assert!(raw.first_token_ms.is_some_and(|ms| ms >= 10.0));
        assert_eq!(raw.prompt_tokens, Some(42));
        assert_eq!(raw.completion_tokens, Some(9));

        // 2. Verify propose_actions routes raw_output through real validate_proposal_json
        // (empty actions for status=resolved violates schema invariant).
        let err = manager
            .propose_actions(test_request(token, Duration::from_secs(2)))
            .await
            .unwrap_err();
        assert!(matches!(err, ReasoningError::SchemaViolation(_)));

        server_task.await.unwrap();
    }

    #[tokio::test]
    async fn non_stream_json_fallback_parses_content_and_usage() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let server_task = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut socket).await;
            let body = r#"{"choices":[{"message":{"content":"{\"status\":\"unsupported\"}"}}],"usage":{"prompt_tokens":15,"completion_tokens":5}}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            );
            socket.write_all(resp.as_bytes()).await.unwrap();
        });

        let cfg = test_config(PathBuf::from("mock.gguf"));
        let manager = LlamaServerManager::for_mock_port(cfg, port, true);
        let cancel = CancellationController::new();
        let token = cancel.begin_task(None);

        let raw = manager
            .propose_actions_raw(&test_request(token, Duration::from_secs(2)))
            .await
            .unwrap();
        assert_eq!(raw.raw_output, r#"{"status":"unsupported"}"#);
        assert_eq!(raw.first_token_ms, None);
        assert_eq!(raw.prompt_tokens, Some(15));
        assert_eq!(raw.completion_tokens, Some(5));

        server_task.await.unwrap();
    }

    #[tokio::test]
    async fn request_timeout_aborts_slow_stream() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let server_task = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut socket).await;
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n")
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_secs(2)).await;
        });

        let mut cfg = test_config(PathBuf::from("mock.gguf"));
        cfg.request_timeout_ms = 120;
        let manager = LlamaServerManager::for_mock_port(cfg, port, true);
        let cancel = CancellationController::new();
        let token = cancel.begin_task(None);

        let err = manager
            .propose_actions(test_request(token, Duration::from_secs(5)))
            .await
            .unwrap_err();
        assert!(matches!(err, ReasoningError::Timeout { timeout_ms: 120 }));

        server_task.abort();
    }

    #[tokio::test]
    async fn mid_stream_task_token_cancellation_aborts_immediately() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let server_task = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut socket).await;
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n")
                .await
                .unwrap();
            let _ = socket
                .write_all(b"data: {\"choices\":[{\"delta\":{\"content\":\"{\"}}]}\n\n")
                .await;
            tokio::time::sleep(Duration::from_secs(5)).await;
        });

        let mut cfg = test_config(PathBuf::from("mock.gguf"));
        cfg.request_timeout_ms = 5000;
        let manager = LlamaServerManager::for_mock_port(cfg, port, true);
        let cancel = CancellationController::new();
        let token = cancel.begin_task(None);

        let cancel_clone = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(60)).await;
            cancel_clone.cancel_active("user pressed stop");
        });

        let started = Instant::now();
        let err = manager
            .propose_actions(test_request(token, Duration::from_secs(5)))
            .await
            .unwrap_err();
        assert!(matches!(err, ReasoningError::Cancelled(_)));
        assert!(started.elapsed() < Duration::from_secs(1));

        server_task.abort();
    }

    #[tokio::test]
    async fn detects_early_process_crash_and_reports_unhealthy() {
        let dir = TempDir::new().unwrap();
        let model = dir.path().join("mock.gguf");
        std::fs::write(&model, b"GGUF_MOCK").unwrap();

        #[cfg(target_os = "windows")]
        let script = {
            let p = dir.path().join("crash.cmd");
            let mut f = std::fs::File::create(&p).unwrap();
            writeln!(f, "@echo off").unwrap();
            writeln!(f, "echo simulated llama-server crash 1>&2").unwrap();
            writeln!(f, "exit /b 42").unwrap();
            p
        };

        #[cfg(not(target_os = "windows"))]
        let script = {
            use std::os::unix::fs::PermissionsExt;
            let p = dir.path().join("crash.sh");
            std::fs::write(
                &p,
                "#!/bin/sh\necho 'simulated llama-server crash' >&2\nexit 42\n",
            )
            .unwrap();
            let mut perms = std::fs::metadata(&p).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&p, perms).unwrap();
            p
        };

        let mut cfg = test_config(model);
        cfg.llama_server_path = Some(script);
        cfg.startup_timeout_ms = 2000;

        let manager = LlamaServerManager::new(cfg);
        let cancel = CancellationController::new();
        let token = cancel.begin_task(None);

        let err = manager.ensure_started(Some(&token)).await.unwrap_err();
        match err {
            ReasoningError::ProcessCrashed(msg) => {
                assert!(msg.contains("exited with status"));
            }
            other => panic!("expected ProcessCrashed, got {other:?}"),
        }

        let health = manager.health().await;
        assert!(!health.ready);
        assert_eq!(health.pid, None);
        assert!(health.last_error.is_some());
    }

    fn spawn_dummy_sleep_child() -> Child {
        let mut cmd = if cfg!(target_os = "windows") {
            let mut c = Command::new("cmd.exe");
            c.args(["/C", "ping -n 30 127.0.0.1 >nul"]);
            c
        } else {
            let mut c = Command::new("sleep");
            c.arg("30");
            c
        };
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        cmd.spawn().unwrap()
    }

    #[tokio::test]
    async fn graceful_shutdown_kills_child_process() {
        let child = spawn_dummy_sleep_child();
        let port = reserve_loopback_port(0).unwrap();
        let cfg = test_config(PathBuf::from("mock.gguf"));
        let manager = LlamaServerManager::new(cfg);
        {
            let mut guard = manager.process.lock().await;
            guard.running = Some(RunningServer {
                endpoint: loopback_base_url(port),
                child: Some(child),
                ready: true,
                stderr_tail: None,
            });
        }

        let health_before = manager.health().await;
        assert!(health_before.pid.is_some());

        manager.shutdown().await.unwrap();

        let guard = manager.process.lock().await;
        assert!(guard.running.is_none());
    }

    #[tokio::test]
    async fn drop_kills_child_process() {
        let child = spawn_dummy_sleep_child();
        let pid = child.id();
        let port = reserve_loopback_port(0).unwrap();
        let manager = LlamaServerManager::new(test_config(PathBuf::from("mock.gguf")));
        {
            let mut guard = manager.process.lock().await;
            guard.running = Some(RunningServer {
                endpoint: loopback_base_url(port),
                child: Some(child),
                ready: true,
                stderr_tail: None,
            });
        }
        assert!(pid > 0);
        drop(manager);
    }
}
