//! Loopback-only CDP RPC client implementing `CdpTransport` with strict arbitrary-JS blocking.

use crate::browser::connection::CdpConnection;
use crate::browser::errors::BrowserError;
use crate::browser::models::{
    BoxFuture, BrowserConnectionState, CdpEvent, CdpTransport, redact_sensitive_text,
    validate_loopback_http_url, validate_loopback_ws_url,
};
use crate::execution::cancellation::TaskToken;
use serde::Deserialize;
use serde_json::Value;
use std::time::Duration;
use tokio::sync::broadcast;

/// CDP methods permanently blocked by VCA's browser safety boundary.
pub const BLOCKED_CDP_JS_METHODS: &[&str] = &[
    "Runtime.evaluate",
    "Runtime.callFunctionOn",
    "Runtime.compileScript",
    "Page.addScriptToEvaluateOnNewDocument",
];

#[derive(Debug, Deserialize)]
struct JsonVersionResponse {
    #[serde(rename = "webSocketDebuggerUrl")]
    web_socket_debugger_url: Option<String>,
}

/// Returns `true` if `method` is an arbitrary JavaScript execution CDP method blocked by VCA.
pub fn is_blocked_cdp_method(method: &str) -> bool {
    let trimmed = method.trim();
    BLOCKED_CDP_JS_METHODS
        .iter()
        .any(|blocked| trimmed.eq_ignore_ascii_case(blocked))
}

/// Discovers the browser-level loopback `ws://` debugger URL from `http://127.0.0.1:{debug_port}/json/version`.
pub async fn discover_browser_ws_url(
    debug_port: u16,
    timeout: Duration,
) -> Result<String, BrowserError> {
    if debug_port == 0 {
        return Err(BrowserError::ConnectionFailed(
            "invalid CDP debug port 0".to_string(),
        ));
    }

    let raw_url = format!("http://127.0.0.1:{debug_port}/json/version");
    let parsed_url = validate_loopback_http_url(&raw_url)?;

    let client = reqwest::Client::builder()
        .timeout(timeout)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|err| {
            BrowserError::ConnectionFailed(format!(
                "failed to build loopback HTTP client for CDP discovery: {}",
                redact_sensitive_text(&err.to_string(), 200)
            ))
        })?;

    let response = client
        .get(parsed_url.as_str())
        .send()
        .await
        .map_err(|err| {
            BrowserError::ConnectionFailed(format!(
                "failed to query CDP discovery endpoint '{parsed_url}': {}",
                redact_sensitive_text(&err.to_string(), 200)
            ))
        })?;

    let status = response.status();
    if !status.is_success() {
        return Err(BrowserError::ConnectionFailed(format!(
            "CDP discovery endpoint '{parsed_url}' returned HTTP {status}"
        )));
    }

    let body = response.bytes().await.map_err(|err| {
        BrowserError::ConnectionFailed(format!(
            "failed to read CDP discovery response from '{parsed_url}': {}",
            redact_sensitive_text(&err.to_string(), 200)
        ))
    })?;

    let parsed_body: JsonVersionResponse = serde_json::from_slice(&body).map_err(|err| {
        BrowserError::ConnectionFailed(format!(
            "invalid JSON from CDP discovery endpoint '{parsed_url}': {}",
            redact_sensitive_text(&err.to_string(), 200)
        ))
    })?;

    let ws_url = parsed_body
        .web_socket_debugger_url
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            BrowserError::ConnectionFailed(format!(
                "CDP discovery endpoint '{parsed_url}' did not include webSocketDebuggerUrl"
            ))
        })?;

    let validated_ws = validate_loopback_ws_url(&ws_url)?;
    Ok(validated_ws.to_string())
}

/// High-level CDP RPC client owning a loopback [`CdpConnection`] and enforcing safety guards.
#[derive(Debug)]
pub struct CdpClient {
    connection: CdpConnection,
    op_timeout: Duration,
}

impl CdpClient {
    /// Connects strictly to a loopback CDP WebSocket URL using `connect_timeout` and stores `op_timeout`.
    pub async fn connect(
        ws_url: &str,
        connect_timeout: Duration,
        op_timeout: Duration,
    ) -> Result<Self, BrowserError> {
        let connection = CdpConnection::connect(ws_url, connect_timeout).await?;
        Ok(Self {
            connection,
            op_timeout,
        })
    }

    /// Discovers the browser-level loopback WebSocket URL via `/json/version` on `127.0.0.1:{debug_port}`.
    pub async fn discover_browser_ws_url(
        debug_port: u16,
        timeout: Duration,
    ) -> Result<String, BrowserError> {
        discover_browser_ws_url(debug_port, timeout).await
    }

    /// Returns the default per-operation timeout configured on this client.
    pub fn op_timeout(&self) -> Duration {
        self.op_timeout
    }

    /// Returns a reference to the underlying [`CdpConnection`].
    pub fn connection(&self) -> &CdpConnection {
        &self.connection
    }

    /// Returns the current connection lifecycle state.
    pub fn connection_state(&self) -> BrowserConnectionState {
        self.connection.connection_state()
    }

    /// Returns the validated loopback WebSocket endpoint URL.
    pub fn ws_endpoint(&self) -> Option<String> {
        Some(self.connection.ws_endpoint().to_string())
    }

    /// Subscribes to asynchronous CDP protocol events.
    pub fn subscribe_events(&self) -> broadcast::Receiver<CdpEvent> {
        self.connection.subscribe_events()
    }

    /// Dispatches a CDP command using the client's configured `op_timeout`.
    pub async fn send(
        &self,
        session_id: Option<&str>,
        method: &str,
        params: Value,
        token: Option<&TaskToken>,
    ) -> Result<Value, BrowserError> {
        <Self as CdpTransport>::send_command(
            self,
            session_id,
            method,
            params,
            token,
            self.op_timeout,
        )
        .await
    }

    /// Gracefully closes the underlying WebSocket connection.
    pub async fn close(&self) -> Result<(), BrowserError> {
        self.connection.close().await
    }
}

impl CdpTransport for CdpClient {
    fn connection_state(&self) -> BrowserConnectionState {
        self.connection.connection_state()
    }

    fn ws_endpoint(&self) -> Option<String> {
        Some(self.connection.ws_endpoint().to_string())
    }

    fn send_command<'a>(
        &'a self,
        session_id: Option<&'a str>,
        method: &'a str,
        params: Value,
        token: Option<&'a TaskToken>,
        timeout: Duration,
    ) -> BoxFuture<'a, Result<Value, BrowserError>> {
        Box::pin(async move {
            if token.is_some_and(TaskToken::is_stale) {
                return Err(BrowserError::Cancelled(format!(
                    "stale task token before CDP '{method}'"
                )));
            }

            if is_blocked_cdp_method(method) {
                tracing::warn!(
                    method,
                    "blocked arbitrary JS CDP command per VCA safety policy"
                );
                return Err(BrowserError::ArbitraryJsBlocked(method.to_string()));
            }

            self.connection
                .send_command(session_id, method, params, token, timeout)
                .await
        })
    }

    fn subscribe_events(&self) -> broadcast::Receiver<CdpEvent> {
        self.connection.subscribe_events()
    }

    fn close(&self) -> BoxFuture<'_, Result<(), BrowserError>> {
        Box::pin(async move { self.connection.close().await })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::cancellation::CancellationController;
    use futures_util::{SinkExt, StreamExt};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio_tungstenite::accept_async;
    use tokio_tungstenite::tungstenite::Message;

    async fn spawn_mock_ws_server<F, Fut>(handler: F) -> (u16, tokio::task::JoinHandle<()>)
    where
        F: FnOnce(tokio_tungstenite::WebSocketStream<TcpStream>) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback ws server");
        let port = listener.local_addr().unwrap().port();
        let handle = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept tcp");
            let ws = accept_async(stream).await.expect("accept ws");
            handler(ws).await;
        });
        (port, handle)
    }

    async fn spawn_mock_http_json_server(body: String) -> (u16, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback http server");
        let port = listener.local_addr().unwrap().port();
        let handle = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept http tcp");
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf).await;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(response.as_bytes()).await.unwrap();
            stream.shutdown().await.unwrap();
        });
        (port, handle)
    }

    #[tokio::test]
    async fn rejects_non_loopback_ws_urls() {
        for bad in [
            "ws://192.168.1.2:9222/devtools/browser/abc",
            "ws://0.0.0.0:9222/devtools/browser/abc",
        ] {
            let err = CdpClient::connect(bad, Duration::from_secs(1), Duration::from_secs(1))
                .await
                .expect_err("non-loopback URL must be rejected");
            assert!(
                matches!(err, BrowserError::LoopbackOnlyViolation { .. }),
                "expected LoopbackOnlyViolation for {bad}, got {err:?}"
            );
        }
    }

    #[tokio::test]
    async fn roundtrip_concurrent_calls_and_events_via_cdp_transport() {
        let (port, server_handle) = spawn_mock_ws_server(|mut ws| async move {
            let mut requests = Vec::new();
            while let Some(Ok(msg)) = ws.next().await {
                if let Message::Text(txt) = msg {
                    let req: Value = serde_json::from_str(txt.as_str()).unwrap();
                    requests.push(req);
                    if requests.len() == 2 {
                        break;
                    }
                }
            }

            let event = serde_json::json!({
                "method": "Page.frameNavigated",
                "sessionId": "tab-session-1",
                "params": { "frame": { "url": "https://example.com" } }
            });
            ws.send(Message::Text(event.to_string().into()))
                .await
                .unwrap();

            for req in requests {
                let resp = serde_json::json!({
                    "id": req["id"],
                    "sessionId": req.get("sessionId").cloned(),
                    "result": { "ok": true, "method": req["method"] }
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

        let ws_url = format!("ws://127.0.0.1:{port}/devtools/browser/client-test");
        let client = CdpClient::connect(&ws_url, Duration::from_secs(2), Duration::from_secs(2))
            .await
            .unwrap();
        let transport: &dyn CdpTransport = &client;
        assert_eq!(
            transport.connection_state(),
            BrowserConnectionState::Connected
        );
        assert_eq!(transport.ws_endpoint().as_deref(), Some(ws_url.as_str()));

        let mut events = transport.subscribe_events();
        let (a, b) = tokio::join!(
            transport.send_command(
                Some("tab-session-1"),
                "Page.enable",
                serde_json::json!({}),
                None,
                Duration::from_secs(2),
            ),
            transport.send_command(
                None,
                "Browser.getVersion",
                serde_json::json!({}),
                None,
                Duration::from_secs(2),
            ),
        );

        assert_eq!(a.unwrap()["method"], "Page.enable");
        assert_eq!(b.unwrap()["method"], "Browser.getVersion");

        let ev = tokio::time::timeout(Duration::from_secs(1), events.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ev.method, "Page.frameNavigated");
        assert_eq!(ev.session_id.as_deref(), Some("tab-session-1"));

        transport.close().await.unwrap();
        assert_eq!(transport.connection_state(), BrowserConnectionState::Closed);
        server_handle.await.unwrap();
    }

    #[tokio::test]
    async fn blocks_arbitrary_js_evaluation_methods() {
        let (port, server_handle) = spawn_mock_ws_server(|mut ws| async move {
            // Blocked methods must never even be sent over the wire.
            if let Some(Ok(msg)) = ws.next().await {
                assert!(
                    matches!(msg, Message::Close(_)),
                    "unexpected message sent for blocked CDP method: {msg:?}"
                );
            }
        })
        .await;

        let ws_url = format!("ws://127.0.0.1:{port}/devtools/browser/js-block");
        let client = CdpClient::connect(&ws_url, Duration::from_secs(2), Duration::from_secs(2))
            .await
            .unwrap();

        for blocked in [
            "Runtime.evaluate",
            "Runtime.callFunctionOn",
            "Runtime.compileScript",
            "Page.addScriptToEvaluateOnNewDocument",
        ] {
            let err = client
                .send_command(
                    None,
                    blocked,
                    serde_json::json!({ "expression": "1+1" }),
                    None,
                    Duration::from_secs(1),
                )
                .await
                .expect_err("arbitrary JS method must be blocked");
            assert!(
                matches!(err, BrowserError::ArbitraryJsBlocked(ref m) if m == blocked),
                "expected ArbitraryJsBlocked({blocked}), got {err:?}"
            );
        }

        client.close().await.unwrap();
        server_handle.await.unwrap();
    }

    #[tokio::test]
    async fn task_token_cancellation_aborts_pending_client_call_early() {
        let (port, server_handle) = spawn_mock_ws_server(|mut ws| async move {
            while let Some(Ok(msg)) = ws.next().await {
                if matches!(msg, Message::Close(_)) {
                    break;
                }
            }
        })
        .await;

        let ws_url = format!("ws://127.0.0.1:{port}/devtools/browser/cancel");
        let client = CdpClient::connect(&ws_url, Duration::from_secs(2), Duration::from_secs(10))
            .await
            .unwrap();

        let controller = CancellationController::new();
        let token = controller.begin_task(None);
        let trigger = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            controller.cancel_active("cancelled in test");
        });

        let started = std::time::Instant::now();
        let err = client
            .send(None, "DOM.getDocument", serde_json::json!({}), Some(&token))
            .await
            .expect_err("expected Cancelled");

        assert!(matches!(err, BrowserError::Cancelled(_)));
        assert!(started.elapsed() < Duration::from_secs(2));

        trigger.await.unwrap();
        client.close().await.unwrap();
        server_handle.await.unwrap();
    }

    #[tokio::test]
    async fn server_disconnect_and_client_close_fail_cleanly() {
        let (port, server_handle) = spawn_mock_ws_server(|mut ws| async move {
            // Receive first command then close from server side.
            let _ = ws.next().await;
            let _ = ws.close(None).await;
        })
        .await;

        let ws_url = format!("ws://127.0.0.1:{port}/devtools/browser/close");
        let client = CdpClient::connect(&ws_url, Duration::from_secs(2), Duration::from_secs(5))
            .await
            .unwrap();

        let err = client
            .send(None, "Target.getTargets", serde_json::json!({}), None)
            .await
            .expect_err("expected Disconnected on server close");
        assert!(matches!(err, BrowserError::Disconnected(_)));
        assert_eq!(
            client.connection_state(),
            BrowserConnectionState::Disconnected
        );

        client.close().await.unwrap();
        assert_eq!(client.connection_state(), BrowserConnectionState::Closed);

        let err_after_close = client
            .send(None, "Target.getTargets", serde_json::json!({}), None)
            .await
            .expect_err("expected Disconnected after close");
        assert!(matches!(err_after_close, BrowserError::Disconnected(_)));

        server_handle.await.unwrap();
    }

    #[tokio::test]
    async fn discovers_loopback_ws_url_and_rejects_remote_debugger_url() {
        let valid_body = serde_json::json!({
            "Browser": "Chrome/130.0.0.0",
            "webSocketDebuggerUrl": "ws://127.0.0.1:9222/devtools/browser/abc-123"
        })
        .to_string();
        let (port, handle) = spawn_mock_http_json_server(valid_body).await;

        let discovered = discover_browser_ws_url(port, Duration::from_secs(2))
            .await
            .expect("discovery should succeed");
        assert_eq!(discovered, "ws://127.0.0.1:9222/devtools/browser/abc-123");
        handle.await.unwrap();

        let remote_body = serde_json::json!({
            "webSocketDebuggerUrl": "ws://192.168.1.99:9222/devtools/browser/evil"
        })
        .to_string();
        let (bad_port, bad_handle) = spawn_mock_http_json_server(remote_body).await;

        let err = CdpClient::discover_browser_ws_url(bad_port, Duration::from_secs(2))
            .await
            .expect_err("remote webSocketDebuggerUrl must be rejected");
        assert!(matches!(err, BrowserError::LoopbackOnlyViolation { .. }));
        bad_handle.await.unwrap();
    }
}
