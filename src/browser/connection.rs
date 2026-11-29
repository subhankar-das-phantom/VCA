//! Dedicated async Tokio WebSocket actor managing the loopback-only CDP connection lifecycle.

use crate::browser::errors::BrowserError;
use crate::browser::models::{
    BrowserConnectionState, CdpEvent, redact_sensitive_text, validate_loopback_ws_url,
};
use crate::execution::cancellation::TaskToken;
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use serde::Serialize;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

/// Capacity of the broadcast channel for asynchronous CDP events.
pub const CDP_EVENT_CHANNEL_CAPACITY: usize = 256;

/// Maximum number of concurrent in-flight CDP JSON-RPC requests awaiting responses.
pub const MAX_INFLIGHT_CDP_REQUESTS: usize = 1024;

const OUTBOUND_QUEUE_CAPACITY: usize = 256;
const CLOSE_ACK_TIMEOUT: Duration = Duration::from_secs(2);

type WsStreamHalf = SplitStream<WebSocketStream<MaybeTlsStream<TcpStream>>>;
type WsSinkHalf = SplitSink<WebSocketStream<MaybeTlsStream<TcpStream>>, Message>;

#[derive(Debug)]
struct PendingRequest {
    method: String,
    tx: oneshot::Sender<Result<Value, BrowserError>>,
}

#[derive(Debug)]
struct SharedConnectionState {
    state: BrowserConnectionState,
    pending: HashMap<u64, PendingRequest>,
}

#[derive(Debug)]
enum ActorCommand {
    SendText(String),
    Close(oneshot::Sender<()>),
}

#[derive(Serialize)]
struct CdpRpcRequest<'a> {
    id: u64,
    method: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    params: Option<Value>,
    #[serde(rename = "sessionId", skip_serializing_if = "Option::is_none")]
    session_id: Option<&'a str>,
}

/// Ensures cancelled or timed-out in-flight entries are always removed from the bounded map.
struct PendingCleanupGuard {
    id: u64,
    shared: Arc<Mutex<SharedConnectionState>>,
}

impl Drop for PendingCleanupGuard {
    fn drop(&mut self) {
        let mut guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        guard.pending.remove(&self.id);
    }
}

/// Dedicated async CDP WebSocket actor handle with correlated RPC dispatch and event broadcasting.
#[derive(Debug)]
pub struct CdpConnection {
    ws_endpoint: String,
    next_id: AtomicU64,
    shared: Arc<Mutex<SharedConnectionState>>,
    cmd_tx: mpsc::Sender<ActorCommand>,
    events_tx: broadcast::Sender<CdpEvent>,
}

impl CdpConnection {
    /// Connects strictly to a validated loopback `ws://` CDP endpoint within `connect_timeout`.
    pub async fn connect(ws_url: &str, connect_timeout: Duration) -> Result<Self, BrowserError> {
        let parsed = validate_loopback_ws_url(ws_url)?;
        let endpoint = parsed.to_string();

        let (ws_stream, _response) =
            tokio::time::timeout(connect_timeout, tokio_tungstenite::connect_async(&endpoint))
                .await
                .map_err(|_| {
                    BrowserError::ConnectionFailed(format!(
                        "timed out connecting to CDP endpoint '{endpoint}' after {} ms",
                        connect_timeout.as_millis()
                    ))
                })?
                .map_err(|err| {
                    BrowserError::ConnectionFailed(format!(
                        "failed to connect to CDP endpoint '{endpoint}': {}",
                        redact_sensitive_text(&err.to_string(), 240)
                    ))
                })?;

        let (ws_sink, ws_stream_half) = ws_stream.split();
        let (cmd_tx, cmd_rx) = mpsc::channel(OUTBOUND_QUEUE_CAPACITY);
        let (events_tx, _) = broadcast::channel(CDP_EVENT_CHANNEL_CAPACITY);
        let shared = Arc::new(Mutex::new(SharedConnectionState {
            state: BrowserConnectionState::Connected,
            pending: HashMap::new(),
        }));

        let actor_shared = Arc::clone(&shared);
        let actor_events = events_tx.clone();
        tokio::spawn(async move {
            run_actor(ws_sink, ws_stream_half, cmd_rx, actor_shared, actor_events).await;
        });

        tracing::info!(endpoint = %endpoint, "connected to loopback CDP WebSocket");

        Ok(Self {
            ws_endpoint: endpoint,
            next_id: AtomicU64::new(1),
            shared,
            cmd_tx,
            events_tx,
        })
    }

    /// Returns the current connection lifecycle state.
    pub fn connection_state(&self) -> BrowserConnectionState {
        self.shared.lock().unwrap_or_else(|e| e.into_inner()).state
    }

    /// Returns the validated loopback WebSocket URL this connection targets.
    pub fn ws_endpoint(&self) -> &str {
        &self.ws_endpoint
    }

    /// Subscribes to asynchronous CDP protocol events (`Page.loadEventFired`, etc.).
    pub fn subscribe_events(&self) -> broadcast::Receiver<CdpEvent> {
        self.events_tx.subscribe()
    }

    /// Dispatches a JSON-RPC CDP command and awaits its correlated response, cancellation, or timeout.
    pub async fn send_command(
        &self,
        session_id: Option<&str>,
        method: &str,
        params: Value,
        token: Option<&TaskToken>,
        timeout: Duration,
    ) -> Result<Value, BrowserError> {
        if token.is_some_and(TaskToken::is_stale) {
            return Err(BrowserError::Cancelled(format!(
                "stale task token before CDP '{method}'"
            )));
        }

        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let frame_text = serde_json::to_string(&CdpRpcRequest {
            id,
            method,
            params: if params.is_null() { None } else { Some(params) },
            session_id,
        })
        .map_err(|err| BrowserError::Io {
            op: "serialize_cdp_command",
            detail: redact_sensitive_text(&err.to_string(), 200),
        })?;

        let (resp_tx, mut resp_rx) = oneshot::channel();
        {
            let mut guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            if guard.state != BrowserConnectionState::Connected {
                return Err(BrowserError::Disconnected(format!(
                    "cannot dispatch '{method}' while connection state is {:?}",
                    guard.state
                )));
            }
            if guard.pending.len() >= MAX_INFLIGHT_CDP_REQUESTS {
                return Err(BrowserError::ConnectionFailed(format!(
                    "too many in-flight CDP requests (max {MAX_INFLIGHT_CDP_REQUESTS})"
                )));
            }
            guard.pending.insert(
                id,
                PendingRequest {
                    method: method.to_string(),
                    tx: resp_tx,
                },
            );
        }

        let _cleanup = PendingCleanupGuard {
            id,
            shared: Arc::clone(&self.shared),
        };

        tracing::debug!(
            id,
            method,
            has_session = session_id.is_some(),
            payload_bytes = frame_text.len(),
            "dispatching CDP command"
        );

        if self
            .cmd_tx
            .send(ActorCommand::SendText(frame_text))
            .await
            .is_err()
        {
            return Err(BrowserError::Disconnected(format!(
                "CDP actor stopped before sending '{method}'"
            )));
        }

        tokio::select! {
            biased;
            _ = wait_for_cancellation(token) => {
                Err(BrowserError::Cancelled(format!(
                    "task cancelled while awaiting CDP '{method}'"
                )))
            }
            resp = &mut resp_rx => {
                match resp {
                    Ok(result) => result,
                    Err(_) => Err(BrowserError::Disconnected(format!(
                        "CDP connection closed while awaiting '{method}'"
                    ))),
                }
            }
            _ = tokio::time::sleep(timeout) => {
                Err(BrowserError::OperationTimeout {
                    op: method.to_string(),
                    timeout_ms: u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
                })
            }
        }
    }

    /// Gracefully closes the CDP WebSocket connection and fails any remaining in-flight requests.
    pub async fn close(&self) -> Result<(), BrowserError> {
        fail_all_pending(
            &self.shared,
            BrowserConnectionState::Closed,
            "CDP connection closed",
        );

        let (ack_tx, ack_rx) = oneshot::channel();
        if self.cmd_tx.send(ActorCommand::Close(ack_tx)).await.is_ok() {
            let _ = tokio::time::timeout(CLOSE_ACK_TIMEOUT, ack_rx).await;
        }
        Ok(())
    }
}

async fn wait_for_cancellation(token: Option<&TaskToken>) {
    match token {
        Some(t) => {
            if t.is_stale() {
                return;
            }
            t.cancelled().await;
        }
        None => std::future::pending::<()>().await,
    }
}

async fn run_actor(
    mut ws_sink: WsSinkHalf,
    mut ws_stream: WsStreamHalf,
    mut cmd_rx: mpsc::Receiver<ActorCommand>,
    shared: Arc<Mutex<SharedConnectionState>>,
    events_tx: broadcast::Sender<CdpEvent>,
) {
    loop {
        tokio::select! {
            maybe_cmd = cmd_rx.recv() => {
                match maybe_cmd {
                    Some(ActorCommand::SendText(text)) => {
                        if let Err(err) = ws_sink.send(Message::Text(text.into())).await {
                            let reason = format!(
                                "CDP WebSocket write failed: {}",
                                redact_sensitive_text(&err.to_string(), 200)
                            );
                            tracing::warn!(detail = %reason, "CDP actor write failure");
                            fail_all_pending(&shared, BrowserConnectionState::Disconnected, &reason);
                            break;
                        }
                    }
                    Some(ActorCommand::Close(ack_tx)) => {
                        let _ = ws_sink.send(Message::Close(None)).await;
                        let _ = ws_sink.close().await;
                        fail_all_pending(&shared, BrowserConnectionState::Closed, "CDP connection closed");
                        let _ = ack_tx.send(());
                        break;
                    }
                    None => {
                        let _ = ws_sink.send(Message::Close(None)).await;
                        let _ = ws_sink.close().await;
                        fail_all_pending(
                            &shared,
                            BrowserConnectionState::Closed,
                            "CDP connection dropped",
                        );
                        break;
                    }
                }
            }
            maybe_msg = ws_stream.next() => {
                match maybe_msg {
                    Some(Ok(Message::Text(text))) => {
                        handle_incoming_text(text.as_str(), &shared, &events_tx);
                    }
                    Some(Ok(Message::Binary(bytes))) => {
                        if let Ok(text) = std::str::from_utf8(&bytes) {
                            handle_incoming_text(text, &shared, &events_tx);
                        } else {
                            tracing::debug!(byte_len = bytes.len(), "ignoring non-UTF8 CDP binary frame");
                        }
                    }
                    Some(Ok(Message::Ping(_))) => {
                        if let Err(err) = ws_sink.flush().await {
                            let reason = format!(
                                "CDP WebSocket pong flush failed: {}",
                                redact_sensitive_text(&err.to_string(), 200)
                            );
                            tracing::warn!(detail = %reason, "CDP actor ping/pong flush failure");
                            fail_all_pending(&shared, BrowserConnectionState::Disconnected, &reason);
                            break;
                        }
                    }
                    Some(Ok(Message::Pong(_))) | Some(Ok(Message::Frame(_))) => {}
                    Some(Ok(Message::Close(frame))) => {
                        let detail = frame
                            .map(|f| redact_sensitive_text(f.reason.as_str(), 160))
                            .filter(|s| !s.is_empty())
                            .unwrap_or_else(|| "remote peer closed WebSocket".to_string());
                        let reason = format!("CDP WebSocket closed: {detail}");
                        tracing::info!(detail = %reason, "CDP remote close received");
                        fail_all_pending(&shared, BrowserConnectionState::Disconnected, &reason);
                        break;
                    }
                    Some(Err(err)) => {
                        let reason = format!(
                            "CDP WebSocket read failed: {}",
                            redact_sensitive_text(&err.to_string(), 200)
                        );
                        tracing::warn!(detail = %reason, "CDP actor stream error");
                        fail_all_pending(&shared, BrowserConnectionState::Disconnected, &reason);
                        break;
                    }
                    None => {
                        let reason = "CDP WebSocket stream reached EOF".to_string();
                        tracing::info!("{reason}");
                        fail_all_pending(&shared, BrowserConnectionState::Disconnected, &reason);
                        break;
                    }
                }
            }
        }
    }
}

fn handle_incoming_text(
    text: &str,
    shared: &Mutex<SharedConnectionState>,
    events_tx: &broadcast::Sender<CdpEvent>,
) {
    let Ok(value) = serde_json::from_str::<Value>(text) else {
        tracing::warn!(
            byte_len = text.len(),
            "ignoring malformed JSON frame from CDP"
        );
        return;
    };

    if let Some(id) = value.get("id").and_then(Value::as_u64) {
        let pending = {
            let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
            guard.pending.remove(&id)
        };
        let Some(pending) = pending else {
            tracing::debug!(id, "received CDP response for unknown or expired request");
            return;
        };

        let outcome = if let Some(err_obj) = value.get("error").filter(|v| !v.is_null()) {
            let code = err_obj.get("code").and_then(Value::as_i64).unwrap_or(-1);
            let message = err_obj
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("unknown CDP protocol error");
            Err(BrowserError::ProtocolError {
                method: pending.method,
                code,
                message: redact_sensitive_text(message, 256),
            })
        } else {
            Ok(value
                .get("result")
                .cloned()
                .unwrap_or_else(|| serde_json::json!({})))
        };

        let _ = pending.tx.send(outcome);
        return;
    }

    if let Some(method) = value.get("method").and_then(Value::as_str) {
        let session_id = value
            .get("sessionId")
            .and_then(Value::as_str)
            .map(str::to_string);
        let params = value
            .get("params")
            .cloned()
            .unwrap_or_else(|| serde_json::json!({}));

        tracing::debug!(
            method,
            has_session = session_id.is_some(),
            "broadcasting CDP event"
        );
        let _ = events_tx.send(CdpEvent {
            session_id,
            method: method.to_string(),
            params,
        });
    }
}

fn fail_all_pending(
    shared: &Mutex<SharedConnectionState>,
    new_state: BrowserConnectionState,
    reason: &str,
) {
    let drained = {
        let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
        if guard.state != BrowserConnectionState::Closed {
            guard.state = new_state;
        }
        std::mem::take(&mut guard.pending)
    };

    for (_, pending) in drained {
        let _ = pending
            .tx
            .send(Err(BrowserError::Disconnected(reason.to_string())));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::cancellation::CancellationController;
    use futures_util::{SinkExt, StreamExt};
    use tokio::net::TcpListener;
    use tokio_tungstenite::accept_async;

    async fn spawn_mock_ws_server<F, Fut>(handler: F) -> (u16, tokio::task::JoinHandle<()>)
    where
        F: FnOnce(WebSocketStream<TcpStream>) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback test server");
        let port = listener.local_addr().unwrap().port();
        let handle = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept test ws tcp");
            let ws = accept_async(stream).await.expect("accept ws handshake");
            handler(ws).await;
        });
        (port, handle)
    }

    #[tokio::test]
    async fn rejects_non_loopback_ws_urls_before_connecting() {
        for bad in [
            "ws://192.168.1.2:9222/devtools/browser/abc",
            "ws://0.0.0.0:9222/devtools/browser/abc",
            "wss://127.0.0.1:9222/devtools/browser/abc",
        ] {
            let err = CdpConnection::connect(bad, Duration::from_secs(1))
                .await
                .expect_err("non-loopback URL must be rejected");
            assert!(
                matches!(err, BrowserError::LoopbackOnlyViolation { .. }),
                "expected LoopbackOnlyViolation for {bad}, got {err:?}"
            );
        }
    }

    #[tokio::test]
    async fn correlates_concurrent_requests_and_broadcasts_events() {
        let (port, server_handle) = spawn_mock_ws_server(|mut ws| async move {
            let mut seen = Vec::new();
            while let Some(Ok(msg)) = ws.next().await {
                if let Message::Text(txt) = msg {
                    let req: Value = serde_json::from_str(txt.as_str()).unwrap();
                    seen.push(req);
                    if seen.len() == 2 {
                        break;
                    }
                }
            }

            // Broadcast an async event before replying out-of-order.
            let event = serde_json::json!({
                "method": "Page.loadEventFired",
                "sessionId": "sess-1",
                "params": { "timestamp": 42.5 }
            });
            ws.send(Message::Text(event.to_string().into()))
                .await
                .unwrap();

            // Reply in reverse order to verify ID correlation + sessionId preservation.
            for req in seen.into_iter().rev() {
                let id = req["id"].as_u64().unwrap();
                let method = req["method"].as_str().unwrap();
                let session_id = req.get("sessionId").cloned();
                let resp = serde_json::json!({
                    "id": id,
                    "sessionId": session_id,
                    "result": { "echoMethod": method }
                });
                ws.send(Message::Text(resp.to_string().into()))
                    .await
                    .unwrap();
            }

            // Wait until client closes.
            while let Some(Ok(msg)) = ws.next().await {
                if matches!(msg, Message::Close(_)) {
                    break;
                }
            }
        })
        .await;

        let url = format!("ws://127.0.0.1:{port}/devtools/browser/test");
        let conn = CdpConnection::connect(&url, Duration::from_secs(2))
            .await
            .expect("connect to loopback mock");
        assert_eq!(conn.connection_state(), BrowserConnectionState::Connected);

        let mut events = conn.subscribe_events();

        let (r1, r2) = tokio::join!(
            conn.send_command(
                Some("sess-1"),
                "Page.getNavigationHistory",
                serde_json::json!({}),
                None,
                Duration::from_secs(2),
            ),
            conn.send_command(
                None,
                "Target.getTargets",
                serde_json::json!({}),
                None,
                Duration::from_secs(2),
            ),
        );

        assert_eq!(r1.unwrap()["echoMethod"], "Page.getNavigationHistory");
        assert_eq!(r2.unwrap()["echoMethod"], "Target.getTargets");

        let ev = tokio::time::timeout(Duration::from_secs(1), events.recv())
            .await
            .expect("event received")
            .expect("broadcast ok");
        assert_eq!(ev.method, "Page.loadEventFired");
        assert_eq!(ev.session_id.as_deref(), Some("sess-1"));
        assert_eq!(ev.params["timestamp"], 42.5);

        conn.close().await.unwrap();
        assert_eq!(conn.connection_state(), BrowserConnectionState::Closed);
        server_handle.await.unwrap();
    }

    #[tokio::test]
    async fn maps_cdp_error_payload_to_protocol_error() {
        let (port, server_handle) = spawn_mock_ws_server(|mut ws| async move {
            if let Some(Ok(Message::Text(txt))) = ws.next().await {
                let req: Value = serde_json::from_str(txt.as_str()).unwrap();
                let resp = serde_json::json!({
                    "id": req["id"],
                    "error": { "code": -32601, "message": "Method not found" }
                });
                ws.send(Message::Text(resp.to_string().into()))
                    .await
                    .unwrap();
            }
            while let Some(Ok(msg)) = ws.next().await {
                if matches!(msg, Message::Close(_)) {
                    break;
                }
            }
        })
        .await;

        let url = format!("ws://127.0.0.1:{port}/devtools/browser/err");
        let conn = CdpConnection::connect(&url, Duration::from_secs(2))
            .await
            .unwrap();

        let err = conn
            .send_command(
                None,
                "Unknown.method",
                serde_json::json!({}),
                None,
                Duration::from_secs(2),
            )
            .await
            .expect_err("expected ProtocolError");

        match err {
            BrowserError::ProtocolError {
                method,
                code,
                message,
            } => {
                assert_eq!(method, "Unknown.method");
                assert_eq!(code, -32601);
                assert_eq!(message, "Method not found");
            }
            other => panic!("expected ProtocolError, got {other:?}"),
        }

        conn.close().await.unwrap();
        server_handle.await.unwrap();
    }

    #[tokio::test]
    async fn task_token_cancellation_wakes_immediately_before_timeout() {
        let (port, server_handle) = spawn_mock_ws_server(|mut ws| async move {
            // Accept request and intentionally never respond.
            while let Some(Ok(msg)) = ws.next().await {
                if matches!(msg, Message::Close(_)) {
                    break;
                }
            }
        })
        .await;

        let url = format!("ws://127.0.0.1:{port}/devtools/browser/cancel");
        let conn = Arc::new(
            CdpConnection::connect(&url, Duration::from_secs(2))
                .await
                .unwrap(),
        );
        let controller = CancellationController::new();
        let token = controller.begin_task(None);

        let cancel_handle = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            controller.cancel_active("user said stop");
        });

        let started = std::time::Instant::now();
        let err = conn
            .send_command(
                None,
                "Page.navigate",
                serde_json::json!({ "url": "https://example.com" }),
                Some(&token),
                Duration::from_secs(10),
            )
            .await
            .expect_err("expected Cancelled");

        assert!(
            matches!(err, BrowserError::Cancelled(_)),
            "expected Cancelled, got {err:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "cancellation took too long: {:?}",
            started.elapsed()
        );

        cancel_handle.await.unwrap();
        conn.close().await.unwrap();
        server_handle.await.unwrap();
    }

    #[tokio::test]
    async fn fails_inflight_requests_with_disconnected_on_server_drop() {
        let (port, server_handle) = spawn_mock_ws_server(|mut ws| async move {
            // Wait for one request, then immediately drop the WebSocket without replying.
            let _ = ws.next().await;
            drop(ws);
        })
        .await;

        let url = format!("ws://127.0.0.1:{port}/devtools/browser/drop");
        let conn = CdpConnection::connect(&url, Duration::from_secs(2))
            .await
            .unwrap();

        let err = conn
            .send_command(
                None,
                "DOM.getDocument",
                serde_json::json!({}),
                None,
                Duration::from_secs(5),
            )
            .await
            .expect_err("expected Disconnected on server drop");

        assert!(
            matches!(err, BrowserError::Disconnected(_)),
            "expected Disconnected, got {err:?}"
        );
        assert_eq!(
            conn.connection_state(),
            BrowserConnectionState::Disconnected
        );
        server_handle.await.unwrap();
    }

    #[tokio::test]
    async fn operation_timeout_cleans_up_pending_request() {
        let (port, server_handle) = spawn_mock_ws_server(|mut ws| async move {
            while let Some(Ok(msg)) = ws.next().await {
                if matches!(msg, Message::Close(_)) {
                    break;
                }
            }
        })
        .await;

        let url = format!("ws://127.0.0.1:{port}/devtools/browser/timeout");
        let conn = CdpConnection::connect(&url, Duration::from_secs(2))
            .await
            .unwrap();

        let err = conn
            .send_command(
                None,
                "Page.captureScreenshot",
                serde_json::json!({}),
                None,
                Duration::from_millis(40),
            )
            .await
            .expect_err("expected OperationTimeout");

        assert!(
            matches!(
                err,
                BrowserError::OperationTimeout { ref op, .. } if op == "Page.captureScreenshot"
            ),
            "expected OperationTimeout, got {err:?}"
        );

        let pending_len = conn
            .shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pending
            .len();
        assert_eq!(pending_len, 0, "timed-out request must be cleaned up");

        conn.close().await.unwrap();
        server_handle.await.unwrap();
    }
}
