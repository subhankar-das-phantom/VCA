use crate::execution::cancellation::TaskToken;
use crate::native_messaging::protocol::{
    MAX_NM_CHROME_RESPONSE_BYTES, MAX_NM_MESSAGE_BYTES, NM_PROTOCOL_VERSION, NmCommand, NmError,
    NmErrorCode, NmRequest, NmResponse, VCA_EXTENSION_ID, VCA_NATIVE_HOST_NAME,
    is_blocked_cdp_method, redact_nm_summary, validate_extension_origin,
};
use futures_util::stream::{FuturesUnordered, StreamExt};
use serde::{Serialize, de::DeserializeOwned};
use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{Mutex as AsyncMutex, oneshot, watch};
use tracing::{debug, info, warn};

/// Default local Windows Named Pipe endpoint bridging `vca` and `vca nm-host`.
pub const DEFAULT_PIPE_NAME: &str = r"\\.\pipe\vca-chrome-bridge";

/// HKCU registry subkey under which Chrome discovers the VCA Native Messaging host manifest.
pub const CHROME_NATIVE_MESSAGING_HOST_SUBKEY: &str =
    r"SOFTWARE\Google\Chrome\NativeMessagingHosts\com.vca.bridge";

/// Maximum allowed length for a Native Messaging request identifier.
pub const MAX_REQUEST_ID_LEN: usize = 128;

/// Maximum number of concurrent inflight Native Messaging requests tracked by the host.
pub const MAX_INFLIGHT_REQUESTS: usize = 64;

/// Reads a single 4-byte little-endian length-prefixed Native Messaging frame bounded by `max_bytes`.
pub async fn read_native_message_with_limit<R: AsyncRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> Result<Option<Vec<u8>>, String> {
    let mut len_buf = [0u8; 4];
    let mut read = 0usize;
    while read < 4 {
        let n = reader
            .read(&mut len_buf[read..])
            .await
            .map_err(|e| format!("failed to read native message length header: {e}"))?;
        if n == 0 {
            if read == 0 {
                return Ok(None);
            }
            return Err(format!(
                "unexpected EOF while reading native message length header ({read}/4 bytes)"
            ));
        }
        read += n;
    }

    let len = u32::from_le_bytes(len_buf) as usize;
    if len == 0 {
        return Err("native message length must not be zero".to_string());
    }
    if len > max_bytes {
        return Err(format!(
            "native message length {len} exceeds maximum {max_bytes} bytes"
        ));
    }

    let mut payload = vec![0u8; len];
    reader
        .read_exact(&mut payload)
        .await
        .map_err(|e| format!("failed to read native message payload ({len} bytes): {e}"))?;
    Ok(Some(payload))
}

/// Reads a single 4-byte little-endian length-prefixed Native Messaging frame.
///
/// Returns `Ok(None)` cleanly on EOF before the first header byte. Rejects truncated
/// headers, zero-length payloads, and payloads exceeding `MAX_NM_MESSAGE_BYTES` (1 MiB).
pub async fn read_native_message<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<Option<Vec<u8>>, String> {
    read_native_message_with_limit(reader, MAX_NM_MESSAGE_BYTES).await
}

/// Writes a single 4-byte little-endian length-prefixed Native Messaging frame bounded by `max_bytes` and flushes.
pub async fn write_native_message_with_limit<W: AsyncWrite + Unpin>(
    writer: &mut W,
    payload: &[u8],
    max_bytes: usize,
) -> Result<(), String> {
    if payload.len() > max_bytes {
        return Err(format!(
            "native message payload length {} exceeds maximum {max_bytes} bytes",
            payload.len()
        ));
    }
    let len_u32 = u32::try_from(payload.len())
        .map_err(|_| "native message payload length overflows u32".to_string())?;
    let header = len_u32.to_le_bytes();
    writer
        .write_all(&header)
        .await
        .map_err(|e| format!("failed to write native message length header: {e}"))?;
    if !payload.is_empty() {
        writer
            .write_all(payload)
            .await
            .map_err(|e| format!("failed to write native message payload: {e}"))?;
    }
    writer
        .flush()
        .await
        .map_err(|e| format!("failed to flush native message writer: {e}"))?;
    Ok(())
}

/// Writes a single 4-byte little-endian length-prefixed Native Messaging frame and flushes.
///
/// Rejects payloads exceeding `MAX_NM_MESSAGE_BYTES` (1 MiB).
pub async fn write_native_message<W: AsyncWrite + Unpin>(
    writer: &mut W,
    payload: &[u8],
) -> Result<(), String> {
    write_native_message_with_limit(writer, payload, MAX_NM_MESSAGE_BYTES).await
}

async fn write_json_message<W: AsyncWrite + Unpin, T: Serialize>(
    writer: &mut W,
    value: &T,
) -> Result<(), String> {
    write_json_message_with_limit(writer, value, MAX_NM_MESSAGE_BYTES).await
}

async fn write_json_message_with_limit<W: AsyncWrite + Unpin, T: Serialize>(
    writer: &mut W,
    value: &T,
    max_bytes: usize,
) -> Result<(), String> {
    let bytes = serde_json::to_vec(value)
        .map_err(|e| format!("failed to serialize native message JSON: {e}"))?;
    write_native_message_with_limit(writer, &bytes, max_bytes).await
}

async fn read_json_message_with_limit<R: AsyncRead + Unpin, T: DeserializeOwned>(
    reader: &mut R,
    max_bytes: usize,
) -> Result<Option<T>, String> {
    let Some(bytes) = read_native_message_with_limit(reader, max_bytes).await? else {
        return Ok(None);
    };
    let parsed = serde_json::from_slice(&bytes)
        .map_err(|e| format!("failed to parse native message JSON: {e}"))?;
    Ok(Some(parsed))
}

#[cfg(test)]
async fn read_json_message<R: AsyncRead + Unpin, T: DeserializeOwned>(
    reader: &mut R,
) -> Result<Option<T>, String> {
    read_json_message_with_limit(reader, MAX_NM_MESSAGE_BYTES).await
}

/// Validates that an extension ID is a strict 32-character lowercase Chrome ID (`a..=p`)
/// and never contains wildcards.
fn validate_extension_id(extension_id: &str) -> Result<&str, String> {
    let trimmed = extension_id.trim();
    if trimmed.contains('*') {
        return Err("wildcard extension IDs are strictly forbidden".to_string());
    }
    if trimmed.len() != 32 || !trimmed.bytes().all(|b| matches!(b, b'a'..=b'p')) {
        return Err(format!(
            "invalid Chrome extension ID '{trimmed}'; expected 32 lowercase characters in 'a'..='p'"
        ));
    }
    Ok(trimmed)
}

fn error_response(
    id: impl Into<String>,
    code: NmErrorCode,
    message: impl Into<String>,
) -> NmResponse {
    NmResponse {
        version: NM_PROTOCOL_VERSION,
        id: id.into(),
        ok: false,
        result: None,
        error: Some(NmError {
            code,
            message: message.into(),
        }),
    }
}

fn extract_raw_request_id(bytes: &[u8]) -> String {
    serde_json::from_slice::<serde_json::Value>(bytes)
        .ok()
        .and_then(|v| v.get("id").and_then(|id| id.as_str()).map(str::to_string))
        .filter(|id| !id.trim().is_empty() && id.len() <= MAX_REQUEST_ID_LEN)
        .unwrap_or_default()
}

/// Chrome Native Messaging host bridging Chrome stdio (`stdin`/`stdout`) and the local
/// Windows Named Pipe server used by `NativeMessagingBridgeClient`.
#[derive(Debug, Clone)]
pub struct NativeMessagingHost {
    pipe_name: String,
    expected_extension_id: String,
}

impl Default for NativeMessagingHost {
    fn default() -> Self {
        Self {
            pipe_name: DEFAULT_PIPE_NAME.to_string(),
            expected_extension_id: VCA_EXTENSION_ID.to_string(),
        }
    }
}

impl NativeMessagingHost {
    /// Creates a host configured for `pipe_name` and `expected_extension_id` (validated
    /// as a strict 32-char `a..=p` Chrome extension ID without wildcards).
    pub fn new(
        pipe_name: impl Into<String>,
        expected_extension_id: impl Into<String>,
    ) -> Result<Self, String> {
        let pipe_name = pipe_name.into();
        if pipe_name.trim().is_empty() {
            return Err("native messaging pipe name must not be empty".to_string());
        }
        let ext_id = expected_extension_id.into();
        let validated_id = validate_extension_id(&ext_id)?.to_string();
        Ok(Self {
            pipe_name,
            expected_extension_id: validated_id,
        })
    }

    pub fn pipe_name(&self) -> &str {
        &self.pipe_name
    }

    pub fn expected_extension_id(&self) -> &str {
        &self.expected_extension_id
    }

    /// Validates Chrome's CLI origin argument (`chrome-extension://<id>/`) from `args`
    /// (ignoring `--parent-window` flags and optional `nm-host` subcommand token).
    ///
    /// Strictly rejects wildcards (`*`), mismatched extension IDs, multiple conflicting
    /// origins, or missing origin arguments.
    pub fn validate_origin_args<I>(&self, args: I) -> Result<String, String>
    where
        I: IntoIterator,
        I::Item: AsRef<str>,
    {
        validate_extension_id(&self.expected_extension_id)?;
        let mut found_origin: Option<String> = None;

        for item in args {
            let arg = item.as_ref().trim();
            if arg.contains('*') {
                return Err("wildcard origins are strictly forbidden".to_string());
            }
            if arg.to_ascii_lowercase().starts_with("chrome-extension://") {
                validate_extension_origin(arg, &self.expected_extension_id)?;
                if found_origin.is_some() {
                    return Err(
                        "multiple chrome-extension:// origin arguments provided".to_string()
                    );
                }
                found_origin = Some(arg.to_string());
            }
        }

        found_origin.ok_or_else(|| {
            "missing chrome-extension://<id>/ origin argument from Chrome".to_string()
        })
    }

    /// Bridges generic Chrome stdio streams (`chrome_in`/`chrome_out`) and a generic
    /// pipe client stream (`pipe_in`/`pipe_out`) until either side reaches EOF cleanly.
    pub async fn run_bridge_loop<CR, CW, PR, PW>(
        &self,
        chrome_in: CR,
        chrome_out: CW,
        pipe_in: PR,
        pipe_out: PW,
    ) -> Result<(), String>
    where
        CR: AsyncRead + Unpin + Send,
        CW: AsyncWrite + Unpin + Send + 'static,
        PR: AsyncRead + Unpin + Send,
        PW: AsyncWrite + Unpin + Send,
    {
        let (engine, shutdown_rx) = BridgeEngine::new(chrome_out);
        let reader_fut = run_chrome_reader(chrome_in, Arc::clone(&engine), shutdown_rx.clone());
        let pipe_fut = handle_pipe_stream(pipe_in, pipe_out, Arc::clone(&engine), shutdown_rx);

        tokio::pin!(reader_fut);
        tokio::pin!(pipe_fut);

        tokio::select! {
            pipe_res = &mut pipe_fut => {
                engine.trigger_shutdown("pipe stream closed");
                pipe_res
            }
            reader_res = &mut reader_fut => {
                // Ensure the pipe handler drains any ExtensionDisconnected responses.
                let _ = pipe_fut.await;
                reader_res
            }
        }
    }

    /// Runs the production Native Messaging host over process `stdin`/`stdout` and a
    /// local-only Windows Named Pipe server (`DEFAULT_PIPE_NAME` or configured `pipe_name`).
    pub async fn run_stdio(&self) -> Result<(), String> {
        #[cfg(windows)]
        {
            self.run_windows_pipe_bridge(tokio::io::stdin(), tokio::io::stdout())
                .await
        }
        #[cfg(not(windows))]
        {
            Err("Windows Named Pipe Native Messaging host requires Windows".to_string())
        }
    }

    #[cfg(windows)]
    async fn run_windows_pipe_bridge<CR, CW>(
        &self,
        chrome_in: CR,
        chrome_out: CW,
    ) -> Result<(), String>
    where
        CR: AsyncRead + Unpin + Send,
        CW: AsyncWrite + Unpin + Send + 'static,
    {
        use tokio::net::windows::named_pipe::{PipeMode, ServerOptions};

        let (engine, mut shutdown_rx) = BridgeEngine::new(chrome_out);
        let reader_fut = run_chrome_reader(chrome_in, Arc::clone(&engine), shutdown_rx.clone());

        let mut current_server = ServerOptions::new()
            .first_pipe_instance(true)
            .reject_remote_clients(true)
            .pipe_mode(PipeMode::Byte)
            .create(&self.pipe_name)
            .map_err(|e| {
                format!(
                    "failed to create Native Messaging named pipe '{}': {e}",
                    self.pipe_name
                )
            })?;

        info!(pipe = %self.pipe_name, "Native Messaging pipe server listening");

        let mut client_tasks = tokio::task::JoinSet::new();
        let accept_loop = async {
            loop {
                tokio::select! {
                    biased;
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    conn_res = current_server.connect() => {
                        match conn_res {
                            Ok(()) => {
                                // Pre-create the next pipe instance immediately so sequential
                                // clients do not observe ERROR_FILE_NOT_FOUND between requests.
                                let next_server = match ServerOptions::new()
                                    .reject_remote_clients(true)
                                    .pipe_mode(PipeMode::Byte)
                                    .create(&self.pipe_name)
                                {
                                    Ok(s) => s,
                                    Err(e) => {
                                        warn!(error = %e, "failed to create next named pipe instance");
                                        engine.trigger_shutdown("pipe server creation failed");
                                        break;
                                    }
                                };
                                let connected = std::mem::replace(&mut current_server, next_server);
                                let (pipe_in, pipe_out) = tokio::io::split(connected);
                                let eng = Arc::clone(&engine);
                                let s_rx = shutdown_rx.clone();
                                client_tasks.spawn(async move {
                                    if let Err(err) = handle_pipe_stream(pipe_in, pipe_out, eng, s_rx).await {
                                        debug!(error = %err, "native messaging pipe client ended with error");
                                    }
                                });
                            }
                            Err(e) => {
                                warn!(error = %e, "named pipe connect() failed");
                                break;
                            }
                        }
                    }
                }
            }
            while client_tasks.join_next().await.is_some() {}
        };

        let (reader_res, ()) = tokio::join!(reader_fut, accept_loop);
        reader_res
    }
}

struct BridgeEngine<CW> {
    chrome_out: AsyncMutex<CW>,
    inflight: Mutex<HashMap<String, oneshot::Sender<NmResponse>>>,
    shutdown_tx: watch::Sender<bool>,
}

impl<CW: AsyncWrite + Unpin + Send> BridgeEngine<CW> {
    fn new(chrome_out: CW) -> (Arc<Self>, watch::Receiver<bool>) {
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let engine = Arc::new(Self {
            chrome_out: AsyncMutex::new(chrome_out),
            inflight: Mutex::new(HashMap::new()),
            shutdown_tx,
        });
        (engine, shutdown_rx)
    }

    fn trigger_shutdown(&self, reason: &str) {
        let _ = self.shutdown_tx.send(true);
        let drained: Vec<(String, oneshot::Sender<NmResponse>)> = {
            let mut guard = self
                .inflight
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.drain().collect()
        };
        for (id, tx) in drained {
            let _ = tx.send(error_response(
                id,
                NmErrorCode::ExtensionDisconnected,
                reason.to_string(),
            ));
        }
    }

    fn insert_inflight(
        &self,
        id: String,
        tx: oneshot::Sender<NmResponse>,
    ) -> Result<(), (NmErrorCode, String)> {
        let mut guard = self
            .inflight
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.len() >= MAX_INFLIGHT_REQUESTS {
            return Err((
                NmErrorCode::BridgeUnavailable,
                format!("inflight request limit ({MAX_INFLIGHT_REQUESTS}) exceeded"),
            ));
        }
        if guard.contains_key(&id) {
            return Err((
                NmErrorCode::InvalidProtocol,
                format!("duplicate inflight request id '{id}'"),
            ));
        }
        guard.insert(id, tx);
        Ok(())
    }

    fn remove_inflight(&self, id: &str) -> Option<oneshot::Sender<NmResponse>> {
        let mut guard = self
            .inflight
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.remove(id)
    }

    async fn send_to_chrome(&self, req: &NmRequest) -> Result<(), String> {
        let bytes = serde_json::to_vec(req)
            .map_err(|e| format!("failed to serialize NmRequest JSON: {e}"))?;
        let mut out = self.chrome_out.lock().await;
        write_native_message(&mut *out, &bytes).await
    }

    fn handle_chrome_bytes(&self, bytes: &[u8]) {
        let resp: NmResponse = match serde_json::from_slice(bytes) {
            Ok(parsed) => parsed,
            Err(err) => {
                warn!(error = %err, "ignoring malformed NmResponse JSON from Chrome");
                return;
            }
        };

        let Some(tx) = self.remove_inflight(&resp.id) else {
            debug!(id = %resp.id, "ignoring NmResponse for unknown or completed request");
            return;
        };

        if resp.version != NM_PROTOCOL_VERSION {
            let _ = tx.send(error_response(
                resp.id,
                NmErrorCode::InvalidProtocol,
                format!(
                    "unsupported response protocol version {}; expected {}",
                    resp.version, NM_PROTOCOL_VERSION
                ),
            ));
            return;
        }

        debug!(
            id = %resp.id,
            ok = resp.ok,
            error_code = ?resp.error.as_ref().map(|e| e.code),
            "received native messaging response"
        );
        let _ = tx.send(resp);
    }

    async fn dispatch_request(&self, req: NmRequest) -> NmResponse {
        if req.id.len() > MAX_REQUEST_ID_LEN {
            return error_response(
                "",
                NmErrorCode::InvalidProtocol,
                format!(
                    "request id length {} exceeds maximum {MAX_REQUEST_ID_LEN}",
                    req.id.len()
                ),
            );
        }

        if let Err(err) = req.validate() {
            let code = match &req.command {
                NmCommand::SendCdpCommand { method, .. } if is_blocked_cdp_method(method) => {
                    NmErrorCode::ArbitraryJsBlocked
                }
                _ => NmErrorCode::InvalidProtocol,
            };
            return error_response(req.id, code, err);
        }

        debug!(summary = %redact_nm_summary(&req), "dispatching native messaging request");

        if let NmCommand::CancelRequest { target_request_id } = &req.command {
            if target_request_id.trim().is_empty() || target_request_id.len() > MAX_REQUEST_ID_LEN {
                return error_response(
                    req.id,
                    NmErrorCode::InvalidProtocol,
                    "invalid target_request_id for cancel_request",
                );
            }
            let cancelled = if let Some(target_tx) = self.remove_inflight(target_request_id) {
                let _ = target_tx.send(error_response(
                    target_request_id.clone(),
                    NmErrorCode::Cancelled,
                    format!("request '{target_request_id}' cancelled"),
                ));
                true
            } else {
                false
            };

            if let Err(err) = self.send_to_chrome(&req).await {
                self.trigger_shutdown("Chrome stdout write failed");
                return error_response(req.id, NmErrorCode::ExtensionDisconnected, err);
            }
            return NmResponse {
                version: NM_PROTOCOL_VERSION,
                id: req.id,
                ok: true,
                result: Some(serde_json::json!({ "cancelled": cancelled })),
                error: None,
            };
        }

        let (tx, rx) = oneshot::channel();
        if let Err((code, msg)) = self.insert_inflight(req.id.clone(), tx) {
            return error_response(req.id, code, msg);
        }

        if let Err(err) = self.send_to_chrome(&req).await {
            self.remove_inflight(&req.id);
            self.trigger_shutdown("Chrome stdout write failed");
            return error_response(req.id, NmErrorCode::ExtensionDisconnected, err);
        }

        let timeout = Duration::from_millis(req.timeout_ms);
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(resp)) => resp,
            Ok(Err(_)) => error_response(
                req.id,
                NmErrorCode::ExtensionDisconnected,
                "Chrome extension disconnected before responding",
            ),
            Err(_) => {
                self.remove_inflight(&req.id);
                let msg = format!(
                    "native messaging request '{}' timed out after {}ms",
                    req.id, req.timeout_ms
                );
                error_response(req.id, NmErrorCode::Timeout, msg)
            }
        }
    }
}

async fn run_chrome_reader<CR, CW>(
    mut chrome_in: CR,
    engine: Arc<BridgeEngine<CW>>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> Result<(), String>
where
    CR: AsyncRead + Unpin + Send,
    CW: AsyncWrite + Unpin + Send,
{
    loop {
        tokio::select! {
            biased;
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
            }
            frame = read_native_message_with_limit(&mut chrome_in, MAX_NM_CHROME_RESPONSE_BYTES) => {
                match frame {
                    Ok(None) => {
                        info!("Chrome native messaging stdin reached EOF; shutting down");
                        break;
                    }
                    Ok(Some(bytes)) => {
                        engine.handle_chrome_bytes(&bytes);
                    }
                    Err(err) => {
                        warn!(error = %err, "Chrome native messaging stdin read failed");
                        engine.trigger_shutdown("Chrome stdin read error");
                        return Err(err);
                    }
                }
            }
        }
    }

    engine.trigger_shutdown("Chrome extension disconnected (stdin EOF)");
    Ok(())
}

type PendingResponseFut<'a> = Pin<Box<dyn Future<Output = NmResponse> + Send + 'a>>;

async fn handle_pipe_stream<PR, PW, CW>(
    mut pipe_in: PR,
    mut pipe_out: PW,
    engine: Arc<BridgeEngine<CW>>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> Result<(), String>
where
    PR: AsyncRead + Unpin + Send,
    PW: AsyncWrite + Unpin + Send,
    CW: AsyncWrite + Unpin + Send,
{
    let mut pending: FuturesUnordered<PendingResponseFut<'_>> = FuturesUnordered::new();
    let mut pipe_eof = false;
    let mut shutting_down = *shutdown_rx.borrow();

    loop {
        if (pipe_eof || shutting_down) && pending.is_empty() {
            break;
        }

        tokio::select! {
            biased;
            Some(resp) = pending.next(), if !pending.is_empty() => {
                write_json_message_with_limit(&mut pipe_out, &resp, MAX_NM_CHROME_RESPONSE_BYTES).await?;
            }
            changed = shutdown_rx.changed(), if !shutting_down => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    shutting_down = true;
                }
            }
            frame = read_native_message(&mut pipe_in), if !pipe_eof && !shutting_down && pending.len() < MAX_INFLIGHT_REQUESTS => {
                match frame {
                    Ok(None) => {
                        pipe_eof = true;
                    }
                    Ok(Some(bytes)) => {
                        match serde_json::from_slice::<NmRequest>(&bytes) {
                            Ok(req) => {
                                let eng = Arc::clone(&engine);
                                pending.push(Box::pin(async move {
                                    eng.dispatch_request(req).await
                                }));
                            }
                            Err(err) => {
                                let raw_id = extract_raw_request_id(&bytes);
                                let resp = error_response(
                                    raw_id,
                                    NmErrorCode::InvalidProtocol,
                                    format!("invalid NmRequest JSON: {err}"),
                                );
                                write_json_message(&mut pipe_out, &resp).await?;
                            }
                        }
                    }
                    Err(err) => {
                        return Err(err);
                    }
                }
            }
        }
    }

    Ok(())
}

/// Client used by VCA browser transport to send typed requests to `vca nm-host` over
/// the local Windows Named Pipe.
#[derive(Debug, Clone)]
pub struct NativeMessagingBridgeClient {
    pipe_name: String,
}

impl NativeMessagingBridgeClient {
    pub fn new(pipe_name: impl Into<String>) -> Self {
        Self {
            pipe_name: pipe_name.into(),
        }
    }

    pub fn default_pipe() -> Self {
        Self::new(DEFAULT_PIPE_NAME)
    }

    pub fn pipe_name(&self) -> &str {
        &self.pipe_name
    }

    /// Sends a validated `NmRequest` over the local Named Pipe and awaits the matching
    /// `NmResponse` within `timeout`, aborting promptly if `token` becomes stale/cancelled.
    pub async fn send_request(
        &self,
        request: NmRequest,
        token: Option<&TaskToken>,
        timeout: Duration,
    ) -> Result<NmResponse, String> {
        if request.id.len() > MAX_REQUEST_ID_LEN {
            return Err(format!(
                "InvalidProtocol: request id length {} exceeds maximum {MAX_REQUEST_ID_LEN}",
                request.id.len()
            ));
        }
        request.validate()?;
        if timeout.is_zero() {
            return Err("native messaging request timeout must be greater than zero".to_string());
        }
        if token.is_some_and(TaskToken::is_stale) {
            return Err("Cancelled: task token is stale or cancelled".to_string());
        }

        let deadline = tokio::time::Instant::now() + timeout;

        #[cfg(windows)]
        {
            let mut client = self.connect_with_cancel(token, deadline).await?;
            if token.is_some_and(TaskToken::is_stale) {
                return Err("Cancelled: task token is stale or cancelled".to_string());
            }

            run_with_deadline_and_cancel(
                deadline,
                token,
                "writing request to native messaging pipe",
                write_json_message(&mut client, &request),
            )
            .await?;

            if token.is_some_and(TaskToken::is_stale) {
                return Err("Cancelled: task token is stale or cancelled".to_string());
            }

            let resp_opt: Option<NmResponse> = run_with_deadline_and_cancel(
                deadline,
                token,
                "awaiting response from native messaging pipe",
                read_json_message_with_limit(&mut client, MAX_NM_CHROME_RESPONSE_BYTES),
            )
            .await?;

            let resp = resp_opt.ok_or_else(|| {
                "ExtensionDisconnected: native messaging pipe closed before response was received"
                    .to_string()
            })?;

            if resp.version != NM_PROTOCOL_VERSION {
                return Err(format!(
                    "InvalidProtocol: response protocol version {} != expected {}",
                    resp.version, NM_PROTOCOL_VERSION
                ));
            }
            if resp.id != request.id {
                return Err(format!(
                    "ProtocolError: response id '{}' did not match request id '{}'",
                    resp.id, request.id
                ));
            }
            Ok(resp)
        }

        #[cfg(not(windows))]
        {
            let _ = deadline;
            Err("BridgeUnavailable: Windows Named Pipes are only supported on Windows".to_string())
        }
    }

    #[cfg(windows)]
    async fn connect_with_cancel(
        &self,
        token: Option<&TaskToken>,
        deadline: tokio::time::Instant,
    ) -> Result<tokio::net::windows::named_pipe::NamedPipeClient, String> {
        use std::io::ErrorKind;
        use tokio::net::windows::named_pipe::ClientOptions;

        const ERROR_PIPE_BUSY: i32 = 231;

        loop {
            if token.is_some_and(TaskToken::is_stale) {
                return Err("Cancelled: task token is stale or cancelled".to_string());
            }

            match ClientOptions::new().open(&self.pipe_name) {
                Ok(client) => return Ok(client),
                Err(err) if err.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                    if tokio::time::Instant::now() >= deadline {
                        return Err(format!(
                            "BridgeUnavailable: timed out waiting for busy native messaging pipe '{}'",
                            self.pipe_name
                        ));
                    }
                    run_with_deadline_and_cancel(
                        deadline,
                        token,
                        "waiting for busy native messaging pipe",
                        async {
                            tokio::time::sleep(Duration::from_millis(10)).await;
                            Ok(())
                        },
                    )
                    .await?;
                }
                Err(err) if err.kind() == ErrorKind::NotFound => {
                    return Err(format!(
                        "BridgeUnavailable: native messaging pipe '{}' is not available ({err})",
                        self.pipe_name
                    ));
                }
                Err(err) => {
                    return Err(format!(
                        "ExtensionDisconnected: failed to open native messaging pipe '{}': {err}",
                        self.pipe_name
                    ));
                }
            }
        }
    }
}

async fn run_with_deadline_and_cancel<T, F>(
    deadline: tokio::time::Instant,
    token: Option<&TaskToken>,
    phase: &str,
    fut: F,
) -> Result<T, String>
where
    F: Future<Output = Result<T, String>>,
{
    tokio::select! {
        biased;
        _ = async {
            match token {
                Some(t) => t.cancelled().await,
                None => std::future::pending::<()>().await,
            }
        } => {
            Err(format!("Cancelled: task cancelled while {phase}"))
        }
        _ = tokio::time::sleep_until(deadline) => {
            Err(format!("Timeout: timed out while {phase}"))
        }
        res = fut => res,
    }
}

/// Returns `%LOCALAPPDATA%\VCA\native-messaging\vca-nm-host.json` (falling back to
/// `std::env::temp_dir()` when `LOCALAPPDATA` is unset or empty).
pub fn native_messaging_manifest_path() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .filter(|val| !val.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("VCA")
        .join("native-messaging")
        .join("vca-nm-host.json")
}

/// Builds the Chrome Native Messaging host manifest JSON.
///
/// Note: Chrome on Windows launches `"path"` directly (`vca.exe`) and passes
/// `chrome-extension://<id>/` as `argv[1]` without a subcommand flag; `main.rs`
/// auto-enters Native Messaging host mode when invoked with a `chrome-extension://` arg.
pub fn build_host_manifest_json(
    exe_path: &Path,
    extension_id: &str,
) -> Result<serde_json::Value, String> {
    let valid_id = validate_extension_id(extension_id)?;
    if exe_path.as_os_str().is_empty() {
        return Err("host executable path must not be empty".to_string());
    }
    let exe_str = exe_path
        .to_str()
        .ok_or_else(|| "host executable path is not valid UTF-8".to_string())?;

    Ok(serde_json::json!({
        "name": VCA_NATIVE_HOST_NAME,
        "description": "VCA Chrome Native Messaging Bridge",
        "path": exe_str,
        "type": "stdio",
        "allowed_origins": [format!("chrome-extension://{valid_id}/")]
    }))
}

static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(1);

fn write_file_atomically(target: &Path, contents: &[u8]) -> Result<(), String> {
    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| {
            format!(
                "manifest path '{}' has no parent directory",
                target.display()
            )
        })?;
    std::fs::create_dir_all(parent).map_err(|e| {
        format!(
            "failed to create manifest directory '{}': {e}",
            parent.display()
        )
    })?;

    let file_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("vca-nm-host.json");
    let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!("{file_name}.{}.{seq}.tmp", std::process::id()));

    let write_res = (|| -> std::io::Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        std::io::Write::write_all(&mut file, contents)?;
        file.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!(
            "failed to write temporary manifest file '{}': {err}",
            tmp_path.display()
        ));
    }

    if let Err(err) = std::fs::rename(&tmp_path, target) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!(
            "failed to atomically replace manifest '{}': {err}",
            target.display()
        ));
    }
    Ok(())
}

/// Writes the Chrome Native Messaging host manifest to `manifest_path` atomically and,
/// when `reg_subkey` is `Some(subkey)`, registers `HKCU\<subkey>`'s default value to
/// point to `manifest_path`.
pub fn install_native_messaging_host_to(
    manifest_path: &Path,
    reg_subkey: Option<&str>,
    exe_path: Option<PathBuf>,
    extension_id: Option<&str>,
) -> Result<PathBuf, String> {
    let resolved_exe = match exe_path {
        Some(path) => path,
        None => std::env::current_exe()
            .map_err(|e| format!("failed to resolve current executable path: {e}"))?,
    };
    let ext_id = extension_id.unwrap_or(VCA_EXTENSION_ID);
    let manifest = build_host_manifest_json(&resolved_exe, ext_id)?;
    let pretty = serde_json::to_vec_pretty(&manifest)
        .map_err(|e| format!("failed to serialize host manifest JSON: {e}"))?;

    write_file_atomically(manifest_path, &pretty)?;

    if let Some(subkey) = reg_subkey {
        let trimmed = subkey.trim();
        if trimmed.is_empty() {
            return Err("registry subkey must not be empty".to_string());
        }
        register_hkcu_manifest_subkey(trimmed, manifest_path)?;
    }

    Ok(manifest_path.to_path_buf())
}

#[cfg(windows)]
fn register_hkcu_manifest_subkey(subkey: &str, manifest_path: &Path) -> Result<(), String> {
    let manifest_str = manifest_path
        .to_str()
        .ok_or_else(|| "manifest path is not valid UTF-8".to_string())?;
    let hkcu = winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER);
    let (key, _) = hkcu
        .create_subkey(subkey)
        .map_err(|e| format!("failed to create HKCU\\{subkey}: {e}"))?;
    key.set_value("", &manifest_str)
        .map_err(|e| format!("failed to write HKCU\\{subkey} default value: {e}"))?;
    Ok(())
}

#[cfg(not(windows))]
fn register_hkcu_manifest_subkey(_subkey: &str, _manifest_path: &Path) -> Result<(), String> {
    Err("Chrome Native Messaging HKCU registration is only supported on Windows".to_string())
}

/// Installs `vca-nm-host.json` to `%LOCALAPPDATA%\VCA\native-messaging\vca-nm-host.json`
/// and registers `HKCU\SOFTWARE\Google\Chrome\NativeMessagingHosts\com.vca.bridge`.
pub fn install_native_messaging_host(
    exe_path: Option<PathBuf>,
    extension_id: Option<&str>,
) -> Result<PathBuf, String> {
    let manifest_path = native_messaging_manifest_path();
    install_native_messaging_host_to(
        &manifest_path,
        Some(CHROME_NATIVE_MESSAGING_HOST_SUBKEY),
        exe_path,
        extension_id,
    )
}

/// Entry point for `vca nm-host` / Chrome-launched Native Messaging host mode.
///
/// Validates any `chrome-extension://<id>/` origin argument in `std::env::args()` against
/// `VCA_EXTENSION_ID` (requiring an origin arg unless explicitly invoked via `nm-host`
/// subcommand) and bridges `stdin`/`stdout` with the local Named Pipe server.
pub async fn run_native_messaging_host_stdio(pipe_name: Option<&str>) -> Result<(), String> {
    let pipe = pipe_name.unwrap_or(DEFAULT_PIPE_NAME);
    let host = NativeMessagingHost::new(pipe, VCA_EXTENSION_ID)?;

    let args: Vec<String> = std::env::args().skip(1).collect();
    let has_origin_arg = args.iter().any(|a| {
        a.trim()
            .to_ascii_lowercase()
            .starts_with("chrome-extension://")
    });
    let is_manual_subcommand = args.iter().any(|a| a.trim() == "nm-host");

    if args.iter().any(|a| a.contains('*')) {
        return Err("wildcard origins are strictly forbidden".to_string());
    }
    if has_origin_arg || !is_manual_subcommand {
        let origin = host.validate_origin_args(&args)?;
        info!(origin = %origin, pipe = %host.pipe_name(), "validated Chrome extension origin");
    } else {
        info!(pipe = %host.pipe_name(), "starting Native Messaging host via manual nm-host subcommand");
    }

    host.run_stdio().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::cancellation::CancellationController;
    use tokio::io::duplex;

    fn test_pipe_name(suffix: &str) -> String {
        format!(
            r"\\.\pipe\vca-chrome-bridge-test-{}-{suffix}",
            std::process::id()
        )
    }

    #[tokio::test]
    async fn native_framing_round_trip_and_eof() {
        let (mut writer, mut reader) = duplex(1024);
        let msg1 = br#"{"hello":"world"}"#;
        let msg2 = br#"{"seq":2}"#;

        write_native_message(&mut writer, msg1)
            .await
            .expect("write 1");
        write_native_message(&mut writer, msg2)
            .await
            .expect("write 2");
        drop(writer);

        assert_eq!(
            read_native_message(&mut reader).await.expect("read 1"),
            Some(msg1.to_vec())
        );
        assert_eq!(
            read_native_message(&mut reader).await.expect("read 2"),
            Some(msg2.to_vec())
        );
        assert_eq!(read_native_message(&mut reader).await.expect("eof"), None);
    }

    #[tokio::test]
    async fn native_framing_rejects_zero_and_oversized_and_truncated() {
        // Zero-length header
        let (mut writer, mut reader) = duplex(64);
        writer.write_all(&0u32.to_le_bytes()).await.unwrap();
        drop(writer);
        let err = read_native_message(&mut reader).await.unwrap_err();
        assert!(err.contains("zero"), "unexpected error: {err}");

        // > 1 MiB header on read
        let (mut writer, mut reader) = duplex(64);
        let too_big = (MAX_NM_MESSAGE_BYTES as u32) + 1;
        writer.write_all(&too_big.to_le_bytes()).await.unwrap();
        drop(writer);
        let err = read_native_message(&mut reader).await.unwrap_err();
        assert!(err.contains("exceeds maximum"), "unexpected error: {err}");

        // > 1 MiB payload on write
        let (mut writer, _reader) = duplex(64);
        let oversized = vec![b'a'; MAX_NM_MESSAGE_BYTES + 1];
        let err = write_native_message(&mut writer, &oversized)
            .await
            .unwrap_err();
        assert!(err.contains("exceeds maximum"), "unexpected error: {err}");

        // Truncated header (2/4 bytes)
        let (mut writer, mut reader) = duplex(64);
        writer.write_all(&[1, 2]).await.unwrap();
        drop(writer);
        let err = read_native_message(&mut reader).await.unwrap_err();
        assert!(err.contains("2/4"), "unexpected error: {err}");
    }

    #[test]
    fn origin_validation_rejects_wildcard_and_wrong_id() {
        let host = NativeMessagingHost::default();
        let valid_origin = format!("chrome-extension://{VCA_EXTENSION_ID}/");

        assert_eq!(
            host.validate_origin_args(["--parent-window=42", valid_origin.as_str()])
                .expect("valid origin"),
            valid_origin
        );

        let err = host
            .validate_origin_args(["chrome-extension://*/"])
            .unwrap_err();
        assert!(err.contains("wildcard"), "unexpected error: {err}");

        let err = host
            .validate_origin_args(["chrome-extension://bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb/"])
            .unwrap_err();
        assert!(
            err.contains("unexpected extension origin"),
            "unexpected error: {err}"
        );

        let err = host
            .validate_origin_args(["--parent-window=99"])
            .unwrap_err();
        assert!(err.contains("missing"), "unexpected error: {err}");
    }

    #[tokio::test]
    async fn bridge_loop_rejects_bad_version_and_blocked_cdp_without_forwarding() {
        let host = NativeMessagingHost::default();
        let (chrome_in_tx, chrome_in_rx) = duplex(4096);
        let (chrome_out_tx, mut chrome_out_rx) = duplex(4096);
        let (mut pipe_client_tx, pipe_in_rx) = duplex(4096);
        let (pipe_out_tx, mut pipe_client_rx) = duplex(4096);

        let bridge = tokio::spawn(async move {
            host.run_bridge_loop(chrome_in_rx, chrome_out_tx, pipe_in_rx, pipe_out_tx)
                .await
        });

        // 1. Protocol version mismatch
        let bad_ver = NmRequest {
            version: 99,
            id: "bad-ver-1".to_string(),
            timeout_ms: 1000,
            command: NmCommand::Ping,
        };
        write_json_message(&mut pipe_client_tx, &bad_ver)
            .await
            .unwrap();
        let resp: NmResponse = read_json_message(&mut pipe_client_rx)
            .await
            .unwrap()
            .expect("response for bad version");
        assert!(!resp.ok);
        assert_eq!(resp.id, "bad-ver-1");
        assert_eq!(
            resp.error.as_ref().map(|e| e.code),
            Some(NmErrorCode::InvalidProtocol)
        );

        // 2. Blocked CDP method
        let blocked_cdp = NmRequest::new(
            "blocked-1",
            1000,
            NmCommand::SendCdpCommand {
                tab_id: "tab-1".to_string(),
                method: "Runtime.evaluate".to_string(),
                params: serde_json::json!({"expression": "alert(1)"}),
            },
        );
        write_json_message(&mut pipe_client_tx, &blocked_cdp)
            .await
            .unwrap();
        let resp: NmResponse = read_json_message(&mut pipe_client_rx)
            .await
            .unwrap()
            .expect("response for blocked CDP");
        assert!(!resp.ok);
        assert_eq!(resp.id, "blocked-1");
        assert_eq!(
            resp.error.as_ref().map(|e| e.code),
            Some(NmErrorCode::ArbitraryJsBlocked)
        );

        // 3. Oversized request ID
        let oversized_id = "x".repeat(MAX_REQUEST_ID_LEN + 1);
        let oversized_req = NmRequest::new(oversized_id, 1000, NmCommand::Ping);
        write_json_message(&mut pipe_client_tx, &oversized_req)
            .await
            .unwrap();
        let resp: NmResponse = read_json_message(&mut pipe_client_rx)
            .await
            .unwrap()
            .expect("response for oversized id");
        assert!(!resp.ok);
        assert_eq!(
            resp.error.as_ref().map(|e| e.code),
            Some(NmErrorCode::InvalidProtocol)
        );

        // Close pipe & chrome_in cleanly and verify nothing was forwarded to Chrome stdout.
        drop(pipe_client_tx);
        drop(chrome_in_tx);
        bridge.await.unwrap().expect("clean shutdown");
        assert_eq!(read_native_message(&mut chrome_out_rx).await.unwrap(), None);
    }

    #[tokio::test]
    async fn bridge_loop_rejects_duplicate_inflight_id() {
        let host = NativeMessagingHost::default();
        let (mut chrome_in_tx, chrome_in_rx) = duplex(4096);
        let (chrome_out_tx, mut chrome_out_rx) = duplex(4096);
        let (mut pipe_client_tx, pipe_in_rx) = duplex(4096);
        let (pipe_out_tx, mut pipe_client_rx) = duplex(4096);

        let bridge = tokio::spawn(async move {
            host.run_bridge_loop(chrome_in_rx, chrome_out_tx, pipe_in_rx, pipe_out_tx)
                .await
        });

        let req1 = NmRequest::new("dup-1", 5000, NmCommand::Ping);
        let req1_dup = NmRequest::new("dup-1", 5000, NmCommand::GetStatus);
        write_json_message(&mut pipe_client_tx, &req1)
            .await
            .unwrap();
        let fwd: NmRequest = read_json_message(&mut chrome_out_rx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(fwd.id, "dup-1");

        write_json_message(&mut pipe_client_tx, &req1_dup)
            .await
            .unwrap();
        let dup_resp: NmResponse = read_json_message(&mut pipe_client_rx)
            .await
            .unwrap()
            .unwrap();
        assert!(!dup_resp.ok);
        assert_eq!(dup_resp.id, "dup-1");
        assert_eq!(
            dup_resp.error.as_ref().map(|e| e.code),
            Some(NmErrorCode::InvalidProtocol)
        );

        // Now complete the original inflight request.
        write_json_message(
            &mut chrome_in_tx,
            &NmResponse {
                version: NM_PROTOCOL_VERSION,
                id: "dup-1".to_string(),
                ok: true,
                result: Some(serde_json::json!({"ok": true})),
                error: None,
            },
        )
        .await
        .unwrap();
        let ok_resp: NmResponse = read_json_message(&mut pipe_client_rx)
            .await
            .unwrap()
            .unwrap();
        assert!(ok_resp.ok);
        assert_eq!(ok_resp.id, "dup-1");

        drop(pipe_client_tx);
        drop(chrome_in_tx);
        bridge.await.unwrap().expect("clean shutdown");
    }

    #[tokio::test]
    async fn bridge_loop_correlates_responses_cancels_and_handles_chrome_eof() {
        let host = NativeMessagingHost::default();
        let (mut chrome_in_tx, chrome_in_rx) = duplex(8192);
        let (chrome_out_tx, mut chrome_out_rx) = duplex(8192);
        let (mut pipe_client_tx, pipe_in_rx) = duplex(8192);
        let (pipe_out_tx, mut pipe_client_rx) = duplex(8192);

        let bridge = tokio::spawn(async move {
            host.run_bridge_loop(chrome_in_rx, chrome_out_tx, pipe_in_rx, pipe_out_tx)
                .await
        });

        // Send a request that will be answered out-of-order after req-2.
        let req1 = NmRequest::new("req-1", 2000, NmCommand::Ping);
        let req2 = NmRequest::new("req-2", 2000, NmCommand::GetStatus);
        write_json_message(&mut pipe_client_tx, &req1)
            .await
            .unwrap();
        write_json_message(&mut pipe_client_tx, &req2)
            .await
            .unwrap();

        let fwd1: NmRequest = read_json_message(&mut chrome_out_rx)
            .await
            .unwrap()
            .unwrap();
        let fwd2: NmRequest = read_json_message(&mut chrome_out_rx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(fwd1.id, "req-1");
        assert_eq!(fwd2.id, "req-2");

        // Respond to req-2 first, then req-1.
        write_json_message(
            &mut chrome_in_tx,
            &NmResponse {
                version: NM_PROTOCOL_VERSION,
                id: "req-2".to_string(),
                ok: true,
                result: Some(serde_json::json!({"connected": true})),
                error: None,
            },
        )
        .await
        .unwrap();
        write_json_message(
            &mut chrome_in_tx,
            &NmResponse {
                version: NM_PROTOCOL_VERSION,
                id: "req-1".to_string(),
                ok: true,
                result: Some(serde_json::json!({"pong": true})),
                error: None,
            },
        )
        .await
        .unwrap();

        let r_a: NmResponse = read_json_message(&mut pipe_client_rx)
            .await
            .unwrap()
            .unwrap();
        let r_b: NmResponse = read_json_message(&mut pipe_client_rx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(r_a.id, "req-2");
        assert_eq!(r_b.id, "req-1");

        // Send slow req-3, then CancelRequest targeting req-3.
        let req3 = NmRequest::new("req-3", 5000, NmCommand::ListTabs);
        write_json_message(&mut pipe_client_tx, &req3)
            .await
            .unwrap();
        let fwd3: NmRequest = read_json_message(&mut chrome_out_rx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(fwd3.id, "req-3");

        let cancel_req = NmRequest::new(
            "cancel-3",
            1000,
            NmCommand::CancelRequest {
                target_request_id: "req-3".to_string(),
            },
        );
        write_json_message(&mut pipe_client_tx, &cancel_req)
            .await
            .unwrap();

        let mut got_req3_cancelled = false;
        let mut got_cancel_ack = false;
        for _ in 0..2 {
            let r: NmResponse = read_json_message(&mut pipe_client_rx)
                .await
                .unwrap()
                .unwrap();
            if r.id == "req-3" {
                assert!(!r.ok);
                assert_eq!(r.error.unwrap().code, NmErrorCode::Cancelled);
                got_req3_cancelled = true;
            } else if r.id == "cancel-3" {
                assert!(r.ok);
                got_cancel_ack = true;
            }
        }
        assert!(got_req3_cancelled && got_cancel_ack);

        // Drain forwarded CancelRequest from chrome_out_rx.
        let fwd_cancel: NmRequest = read_json_message(&mut chrome_out_rx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(fwd_cancel.id, "cancel-3");

        // Send req-4 and immediately close Chrome stdin (EOF) -> inflight gets ExtensionDisconnected.
        let req4 = NmRequest::new("req-4", 5000, NmCommand::Ping);
        write_json_message(&mut pipe_client_tx, &req4)
            .await
            .unwrap();
        let fwd4: NmRequest = read_json_message(&mut chrome_out_rx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(fwd4.id, "req-4");

        drop(chrome_in_tx);

        let r4: NmResponse = read_json_message(&mut pipe_client_rx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(r4.id, "req-4");
        assert!(!r4.ok);
        assert_eq!(r4.error.unwrap().code, NmErrorCode::ExtensionDisconnected);

        bridge.await.unwrap().expect("clean EOF shutdown");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn end_to_end_named_pipe_client_timeout_and_task_token_cancel() {
        let pipe_name = test_pipe_name("e2e");
        let host = NativeMessagingHost::new(&pipe_name, VCA_EXTENSION_ID).unwrap();
        let client = NativeMessagingBridgeClient::new(&pipe_name);

        let (mut chrome_in_tx, chrome_in_rx) = duplex(8192);
        let (chrome_out_tx, mut chrome_out_rx) = duplex(8192);

        let host_task = tokio::spawn(async move {
            host.run_windows_pipe_bridge(chrome_in_rx, chrome_out_tx)
                .await
        });

        // Spawn mock Chrome responder that answers "ok-*" immediately and ignores "hang-*".
        let mock_chrome = tokio::spawn(async move {
            while let Ok(Some(req)) = read_json_message::<_, NmRequest>(&mut chrome_out_rx).await {
                if req.id.starts_with("hang-") {
                    continue;
                }
                let resp = NmResponse {
                    version: NM_PROTOCOL_VERSION,
                    id: req.id,
                    ok: true,
                    result: Some(serde_json::json!({"echo": true})),
                    error: None,
                };
                if write_json_message(&mut chrome_in_tx, &resp).await.is_err() {
                    break;
                }
            }
        });

        // 1. Successful end-to-end Named Pipe <-> Chrome stdio round-trip (retrying briefly
        // while the pipe server task starts listening).
        let mut resp = None;
        for _ in 0..40 {
            match client
                .send_request(
                    NmRequest::new("ok-1", 1000, NmCommand::Ping),
                    None,
                    Duration::from_secs(2),
                )
                .await
            {
                Err(e) if e.contains("BridgeUnavailable") => {
                    tokio::time::sleep(Duration::from_millis(15)).await;
                }
                other => {
                    resp = Some(other.expect("ok-1 round-trip"));
                    break;
                }
            }
        }
        let resp = resp.expect("pipe server became ready");
        assert!(resp.ok);
        assert_eq!(resp.id, "ok-1");

        // 2. Timeout when Chrome never answers.
        let resp = client
            .send_request(
                NmRequest::new("hang-timeout", 80, NmCommand::GetStatus),
                None,
                Duration::from_secs(2),
            )
            .await
            .expect("host returns Timeout NmResponse");
        assert!(!resp.ok);
        assert_eq!(resp.error.unwrap().code, NmErrorCode::Timeout);

        // 3. TaskToken cancellation while request is inflight.
        let controller = CancellationController::new();
        let token = controller.begin_task(None);
        let cancel_handle = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(40)).await;
            controller.cancel_active("user stopped");
        });

        let err = client
            .send_request(
                NmRequest::new("hang-cancel", 5000, NmCommand::ListTabs),
                Some(&token),
                Duration::from_secs(5),
            )
            .await
            .unwrap_err();
        assert!(err.contains("Cancelled"), "unexpected error: {err}");
        cancel_handle.await.unwrap();

        // 4. Stale token rejected immediately before pipe connect.
        let err = client
            .send_request(
                NmRequest::new("stale-1", 1000, NmCommand::Ping),
                Some(&token),
                Duration::from_secs(1),
            )
            .await
            .unwrap_err();
        assert!(err.contains("Cancelled"), "unexpected error: {err}");

        // Shut down mock Chrome -> host shuts down cleanly.
        mock_chrome.abort();
        let _ = mock_chrome.await;
        host_task.await.unwrap().expect("host clean shutdown");
    }

    #[test]
    fn manifest_json_has_exact_fixed_origin_and_no_wildcards() {
        let exe = Path::new(r"C:\Program Files\VCA\vca.exe");
        let manifest = build_host_manifest_json(exe, VCA_EXTENSION_ID).expect("valid manifest");
        assert_eq!(manifest["name"], VCA_NATIVE_HOST_NAME);
        assert_eq!(manifest["type"], "stdio");
        assert_eq!(manifest["path"], r"C:\Program Files\VCA\vca.exe");

        let origins = manifest["allowed_origins"].as_array().unwrap();
        assert_eq!(origins.len(), 1);
        let expected = format!("chrome-extension://{VCA_EXTENSION_ID}/");
        assert_eq!(origins[0].as_str().unwrap(), expected);
        assert!(!manifest.to_string().contains('*'));

        assert!(build_host_manifest_json(exe, "*").is_err());
        assert!(build_host_manifest_json(exe, "not-valid-id").is_err());
    }

    #[cfg(windows)]
    #[test]
    fn install_native_messaging_host_to_writes_manifest_and_cleans_test_registry() {
        struct RegCleanup(String);
        impl Drop for RegCleanup {
            fn drop(&mut self) {
                let hkcu = winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER);
                let _ = hkcu.delete_subkey_all(&self.0);
            }
        }

        let temp_dir = tempfile::tempdir().expect("tempdir");
        let manifest_path = temp_dir.path().join("nested").join("vca-nm-host.json");
        let fake_exe = temp_dir.path().join("vca.exe");
        let test_root = format!(r"SOFTWARE\VCA_Test_NM_{}", std::process::id());
        let test_subkey = format!(r"{test_root}\com.vca.bridge");
        let _cleanup = RegCleanup(test_root);

        let written = install_native_messaging_host_to(
            &manifest_path,
            Some(&test_subkey),
            Some(fake_exe.clone()),
            Some(VCA_EXTENSION_ID),
        )
        .expect("install to test path and subkey");

        assert_eq!(written, manifest_path);
        let raw = std::fs::read_to_string(&manifest_path).expect("read manifest");
        let json: serde_json::Value = serde_json::from_str(&raw).expect("parse manifest");
        assert_eq!(json["path"], fake_exe.to_string_lossy().as_ref());
        assert_eq!(
            json["allowed_origins"][0],
            format!("chrome-extension://{VCA_EXTENSION_ID}/")
        );

        let hkcu = winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER);
        let key = hkcu.open_subkey(&test_subkey).expect("open test subkey");
        let reg_val: String = key.get_value("").expect("read default value");
        assert_eq!(reg_val, manifest_path.to_string_lossy());
    }

    #[tokio::test]
    async fn bridge_forwards_large_chrome_ax_tree_responses_over_1mib() {
        let host = NativeMessagingHost::default();
        let (chrome_in_tx, chrome_in_rx) = duplex(64 * 1024);
        let (chrome_out_tx, mut chrome_out_rx) = duplex(64 * 1024);
        let (mut pipe_client_tx, pipe_server_rx) = duplex(64 * 1024);
        let (pipe_server_tx, mut pipe_client_rx) = duplex(64 * 1024);

        let loop_task = tokio::spawn(async move {
            host.run_bridge_loop(chrome_in_rx, chrome_out_tx, pipe_server_rx, pipe_server_tx)
                .await
        });

        let large_blob = "a".repeat(MAX_NM_MESSAGE_BYTES + 256 * 1024);
        let chrome_task = tokio::spawn(async move {
            let mut chrome_in_tx = chrome_in_tx;
            let req: NmRequest = read_json_message(&mut chrome_out_rx)
                .await
                .unwrap()
                .expect("ax request");
            let resp = NmResponse {
                version: NM_PROTOCOL_VERSION,
                id: req.id,
                ok: true,
                result: Some(serde_json::json!({ "nodes": [], "blob": large_blob })),
                error: None,
            };
            write_json_message_with_limit(&mut chrome_in_tx, &resp, MAX_NM_CHROME_RESPONSE_BYTES)
                .await
                .expect("write >1 MiB Chrome response");
        });

        let req = NmRequest::new(
            "ax-large-1",
            2000,
            NmCommand::SendCdpCommand {
                tab_id: "137750761".to_string(),
                method: "Accessibility.getFullAXTree".to_string(),
                params: serde_json::json!({}),
            },
        );
        write_json_message(&mut pipe_client_tx, &req)
            .await
            .expect("send request");
        drop(pipe_client_tx);

        let resp: NmResponse =
            read_json_message_with_limit(&mut pipe_client_rx, MAX_NM_CHROME_RESPONSE_BYTES)
                .await
                .expect("read >1 MiB response")
                .expect("non-eof response");
        assert!(resp.ok);
        assert_eq!(resp.id, "ax-large-1");
        assert!(resp.result.unwrap()["blob"].as_str().unwrap().len() > MAX_NM_MESSAGE_BYTES);

        chrome_task.await.unwrap();
        loop_task.await.unwrap().expect("clean shutdown");
    }
}
