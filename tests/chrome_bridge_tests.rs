use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use vca::browser::targets::BrowserTargetManager;
use vca::browser::{
    BrowserConnectionState, BrowserController, BrowserError, BrowserKind, BrowserTransport,
    BrowserTransportKind, CdpTransport, NativeMessagingCdpTransport,
};
use vca::execution::cancellation::CancellationController;
use vca::native_messaging::{
    NM_PROTOCOL_VERSION, NmCommand, NmError, NmErrorCode, NmRequest, NmResponse, NmTabInfo,
    VCA_EXTENSION_ID, redact_nm_summary,
};

#[cfg(windows)]
mod win_bridge {
    use super::*;
    use tokio::io::duplex;
    use tokio::net::windows::named_pipe::{PipeMode, ServerOptions};
    use tokio::sync::watch;
    use tokio::task::JoinSet;
    use vca::native_messaging::NativeMessagingHost;
    use vca::native_messaging::host::{read_native_message, write_native_message};

    pub fn unique_pipe_name(label: &str) -> String {
        format!(
            r"\\.\pipe\vca-chrome-bridge-itest-{}-{label}",
            std::process::id()
        )
    }

    pub struct SimulatedExtensionState {
        pub tabs: Mutex<Vec<NmTabInfo>>,
        pub attached_tabs: Mutex<Vec<String>>,
        pub received_commands: Mutex<Vec<NmCommand>>,
        pub stall_methods: Mutex<Vec<String>>,
        pub close_stdio_on_next_request: AtomicBool,
    }

    impl SimulatedExtensionState {
        pub fn with_tabs(tabs: Vec<NmTabInfo>) -> Arc<Self> {
            Arc::new(Self {
                tabs: Mutex::new(tabs),
                attached_tabs: Mutex::new(Vec::new()),
                received_commands: Mutex::new(Vec::new()),
                stall_methods: Mutex::new(Vec::new()),
                close_stdio_on_next_request: AtomicBool::new(false),
            })
        }

        pub fn add_tab(&self, tab: NmTabInfo) {
            self.tabs.lock().unwrap().push(tab);
        }

        pub fn stall_method(&self, method: &str) {
            self.stall_methods.lock().unwrap().push(method.to_string());
        }

        pub fn commands_snapshot(&self) -> Vec<NmCommand> {
            self.received_commands.lock().unwrap().clone()
        }
    }

    pub struct NamedPipeBridgeServer {
        shutdown_tx: watch::Sender<bool>,
        accept_task: tokio::task::JoinHandle<()>,
    }

    impl NamedPipeBridgeServer {
        pub fn start(
            pipe_name: impl Into<String>,
            state: Arc<SimulatedExtensionState>,
        ) -> Result<Self, String> {
            let pipe_name = pipe_name.into();
            let host = NativeMessagingHost::new(&pipe_name, VCA_EXTENSION_ID)?;
            let mut current_server = ServerOptions::new()
                .first_pipe_instance(true)
                .reject_remote_clients(true)
                .pipe_mode(PipeMode::Byte)
                .create(&pipe_name)
                .map_err(|e| format!("failed to bind test pipe '{pipe_name}': {e}"))?;

            let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
            let accept_task = tokio::spawn(async move {
                let mut client_tasks = JoinSet::new();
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
                                    let next_server = match ServerOptions::new()
                                        .reject_remote_clients(true)
                                        .pipe_mode(PipeMode::Byte)
                                        .create(&pipe_name)
                                    {
                                        Ok(s) => s,
                                        Err(_) => break,
                                    };
                                    let connected = std::mem::replace(&mut current_server, next_server);
                                    let (pipe_in, pipe_out) = tokio::io::split(connected);
                                    let (chrome_in_tx, chrome_in_rx) = duplex(16_384);
                                    let (chrome_out_tx, mut chrome_out_rx) = duplex(16_384);

                                    let ext_state = Arc::clone(&state);
                                    let mut ext_shutdown = shutdown_rx.clone();
                                    client_tasks.spawn(async move {
                                        run_simulated_extension(
                                            &mut chrome_out_rx,
                                            chrome_in_tx,
                                            ext_state,
                                            &mut ext_shutdown,
                                        )
                                        .await;
                                    });

                                    let host_clone = host.clone();
                                    client_tasks.spawn(async move {
                                        let _ = host_clone
                                            .run_bridge_loop(
                                                chrome_in_rx,
                                                chrome_out_tx,
                                                pipe_in,
                                                pipe_out,
                                            )
                                            .await;
                                    });
                                }
                                Err(_) => break,
                            }
                        }
                    }
                }
                drop(current_server);
                while client_tasks.join_next().await.is_some() {}
            });

            Ok(Self {
                shutdown_tx,
                accept_task,
            })
        }

        pub async fn shutdown(self) {
            let _ = self.shutdown_tx.send(true);
            let _ = self.accept_task.await;
        }
    }

    async fn run_simulated_extension<R, W>(
        chrome_out_rx: &mut R,
        mut chrome_in_tx: W,
        state: Arc<SimulatedExtensionState>,
        shutdown_rx: &mut watch::Receiver<bool>,
    ) where
        R: tokio::io::AsyncRead + Unpin,
        W: tokio::io::AsyncWrite + Unpin,
    {
        loop {
            tokio::select! {
                biased;
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        break;
                    }
                }
                frame = read_native_message(chrome_out_rx) => {
                    let Ok(Some(bytes)) = frame else {
                        break;
                    };
                    let Ok(req) = serde_json::from_slice::<NmRequest>(&bytes) else {
                        break;
                    };
                    state.received_commands.lock().unwrap().push(req.command.clone());

                    if state.close_stdio_on_next_request.swap(false, Ordering::SeqCst) {
                        // Simulate Chrome extension / stdio closing before responding.
                        drop(chrome_in_tx);
                        return;
                    }

                    let should_stall = match &req.command {
                        NmCommand::SendCdpCommand { method, .. } => {
                            state.stall_methods.lock().unwrap().iter().any(|m| m == method)
                        }
                        NmCommand::ListTabs => {
                            state.stall_methods.lock().unwrap().iter().any(|m| m == "ListTabs")
                        }
                        _ => false,
                    };
                    if should_stall {
                        let _ = shutdown_rx.changed().await;
                        break;
                    }

                    let resp = handle_extension_request(&state, req);
                    let Ok(payload) = serde_json::to_vec(&resp) else {
                        break;
                    };
                    if write_native_message(&mut chrome_in_tx, &payload).await.is_err() {
                        break;
                    }
                }
            }
        }
    }

    fn handle_extension_request(state: &SimulatedExtensionState, req: NmRequest) -> NmResponse {
        match req.command {
            NmCommand::Ping => NmResponse {
                version: NM_PROTOCOL_VERSION,
                id: req.id,
                ok: true,
                result: Some(json!({ "pong": true })),
                error: None,
            },
            NmCommand::GetStatus => {
                let tab_count = state.tabs.lock().unwrap().len();
                NmResponse {
                    version: NM_PROTOCOL_VERSION,
                    id: req.id,
                    ok: true,
                    result: Some(json!({
                        "connected": true,
                        "extension_id": VCA_EXTENSION_ID,
                        "tab_count": tab_count,
                    })),
                    error: None,
                }
            }
            NmCommand::ListTabs => {
                let tabs = state.tabs.lock().unwrap().clone();
                NmResponse {
                    version: NM_PROTOCOL_VERSION,
                    id: req.id,
                    ok: true,
                    result: Some(json!({ "tabs": tabs })),
                    error: None,
                }
            }
            NmCommand::AttachTab { tab_id } => {
                let mut tabs = state.tabs.lock().unwrap();
                if let Some(tab) = tabs.iter_mut().find(|t| t.tab_id == tab_id) {
                    tab.attached = true;
                    state.attached_tabs.lock().unwrap().push(tab_id.clone());
                    NmResponse {
                        version: NM_PROTOCOL_VERSION,
                        id: req.id,
                        ok: true,
                        result: Some(json!({ "tab_id": tab_id, "attached": true })),
                        error: None,
                    }
                } else {
                    NmResponse {
                        version: NM_PROTOCOL_VERSION,
                        id: req.id,
                        ok: false,
                        result: None,
                        error: Some(NmError {
                            code: NmErrorCode::TabNotFound,
                            message: format!("tab '{tab_id}' not found"),
                        }),
                    }
                }
            }
            NmCommand::DetachTab { tab_id } => {
                let mut tabs = state.tabs.lock().unwrap();
                if let Some(tab) = tabs.iter_mut().find(|t| t.tab_id == tab_id) {
                    tab.attached = false;
                }
                NmResponse {
                    version: NM_PROTOCOL_VERSION,
                    id: req.id,
                    ok: true,
                    result: Some(json!({ "tab_id": tab_id, "detached": true })),
                    error: None,
                }
            }
            NmCommand::SendCdpCommand {
                tab_id,
                method,
                params: _,
            } => {
                let tab_url = state
                    .tabs
                    .lock()
                    .unwrap()
                    .iter()
                    .find(|t| t.tab_id == tab_id)
                    .map(|t| (t.url.clone(), t.title.clone()));
                let Some((url, title)) = tab_url else {
                    return NmResponse {
                        version: NM_PROTOCOL_VERSION,
                        id: req.id,
                        ok: false,
                        result: None,
                        error: Some(NmError {
                            code: NmErrorCode::TabNotFound,
                            message: format!("unknown tab '{tab_id}'"),
                        }),
                    };
                };

                let result: Value = match method.as_str() {
                    "Page.enable" => json!({}),
                    "Page.getNavigationHistory" => json!({
                        "currentIndex": 0,
                        "entries": [{ "id": 1, "url": url, "title": title }],
                    }),
                    "Accessibility.getFullAXTree" => json!({
                        "nodes": [{
                            "nodeId": "1",
                            "role": { "type": "role", "value": "RootWebArea" },
                            "name": { "type": "computedString", "value": title },
                            "backendDOMNodeId": 100
                        }]
                    }),
                    "DOM.getDocument" => json!({
                        "root": {
                            "nodeId": 1,
                            "backendNodeId": 100,
                            "nodeType": 9,
                            "nodeName": "#document",
                            "documentURL": url,
                        }
                    }),
                    "DOM.describeNode" => json!({
                        "node": {
                            "nodeId": 2,
                            "backendNodeId": 101,
                            "nodeType": 1,
                            "nodeName": "INPUT",
                            "localName": "input",
                        }
                    }),
                    other => json!({ "echo_method": other, "tab_id": tab_id }),
                };

                NmResponse {
                    version: NM_PROTOCOL_VERSION,
                    id: req.id,
                    ok: true,
                    result: Some(result),
                    error: None,
                }
            }
            NmCommand::CancelRequest { .. } => NmResponse {
                version: NM_PROTOCOL_VERSION,
                id: req.id,
                ok: true,
                result: Some(json!({ "cancelled": true })),
                error: None,
            },
        }
    }

    pub fn sample_tab(tab_id: &str, title: &str, url: &str, active: bool) -> NmTabInfo {
        NmTabInfo {
            tab_id: tab_id.to_string(),
            window_id: Some(1),
            title: title.to_string(),
            url: url.to_string(),
            active,
            attached: false,
            incognito: false,
        }
    }
}

#[cfg(windows)]
#[tokio::test]
async fn get_status_and_list_tabs_detects_existing_and_newly_added_tabs() {
    use win_bridge::*;

    let pipe_name = unique_pipe_name("tabs");
    let state = SimulatedExtensionState::with_tabs(vec![
        sample_tab("tab-1", "Inbox - Gmail", "https://mail.google.com/", false),
        sample_tab("tab-2", "Rust Docs", "https://doc.rust-lang.org/", true),
    ]);
    let server = NamedPipeBridgeServer::start(&pipe_name, Arc::clone(&state)).unwrap();

    let transport = NativeMessagingCdpTransport::new(&pipe_name, Duration::from_secs(2));
    let status = transport.probe_status(None).await.unwrap();
    assert_eq!(status["connected"], true);
    assert_eq!(status["tab_count"], 2);
    assert_eq!(
        BrowserTransport::connection_state(&transport),
        BrowserConnectionState::Connected
    );

    let tabs_before = transport.list_tabs(None).await.unwrap();
    assert_eq!(tabs_before.len(), 2);
    assert_eq!(tabs_before[0].tab_id, "tab-1");
    assert_eq!(tabs_before[1].tab_id, "tab-2");
    assert!(tabs_before[1].active);

    // Dynamically open a new tab in Chrome and verify ListTabs picks it up.
    state.add_tab(sample_tab(
        "tab-3",
        "GitHub - VCA",
        "https://github.com/example/vca",
        false,
    ));

    let tabs_after = transport.list_tabs(None).await.unwrap();
    assert_eq!(tabs_after.len(), 3);
    assert!(
        tabs_after
            .iter()
            .any(|t| t.tab_id == "tab-3" && t.title == "GitHub - VCA")
    );

    server.shutdown().await;
}

#[cfg(windows)]
#[tokio::test]
async fn multiple_tabs_disambiguated_and_selected_tab_stable_across_cdp_commands() {
    use win_bridge::*;

    let pipe_name = unique_pipe_name("disambiguate");
    let state = SimulatedExtensionState::with_tabs(vec![
        sample_tab(
            "tab-10",
            "Sales Dashboard",
            "https://analytics.example.com/sales",
            false,
        ),
        sample_tab(
            "tab-20",
            "Admin Dashboard",
            "https://analytics.example.com/admin",
            true,
        ),
        sample_tab(
            "tab-30",
            "GitHub Pull Requests",
            "https://github.com/org/repo/pulls",
            false,
        ),
    ]);
    let server = NamedPipeBridgeServer::start(&pipe_name, Arc::clone(&state)).unwrap();

    let transport: Arc<dyn CdpTransport> = Arc::new(NativeMessagingCdpTransport::new(
        &pipe_name,
        Duration::from_secs(2),
    ));
    let targets = BrowserTargetManager::new(Arc::clone(&transport));
    let timeout = Duration::from_secs(2);

    // Ambiguous query matching two dashboard tabs fails cleanly.
    let amb_err = targets
        .select_active_tab("Dashboard", None, timeout)
        .await
        .unwrap_err();
    assert!(matches!(amb_err, BrowserError::TargetNotFound(_)));
    assert!(amb_err.to_string().contains("ambiguous"));

    // Disambiguating query selects the exact target tab.
    let selected = targets
        .select_active_tab("Admin Dashboard", None, timeout)
        .await
        .unwrap();
    assert_eq!(selected.tab_id, "tab-20");
    assert!(selected.active);

    let session_id = targets
        .attach_to_target(&selected.tab_id, None, timeout)
        .await
        .unwrap();
    assert_eq!(session_id, "nm-tab-tab-20");

    // Selected tab remains stable across read-only inspection CDP commands.
    let nav = transport
        .send_command(
            Some(&session_id),
            "Page.getNavigationHistory",
            json!({}),
            None,
            timeout,
        )
        .await
        .unwrap();
    assert_eq!(
        nav["entries"][0]["url"],
        "https://analytics.example.com/admin"
    );

    let ax = transport
        .send_command(
            Some(&session_id),
            "Accessibility.getFullAXTree",
            json!({}),
            None,
            timeout,
        )
        .await
        .unwrap();
    assert_eq!(ax["nodes"][0]["name"]["value"], "Admin Dashboard");

    let doc = transport
        .send_command(
            Some(&session_id),
            "DOM.getDocument",
            json!({}),
            None,
            timeout,
        )
        .await
        .unwrap();
    assert_eq!(
        doc["root"]["documentURL"],
        "https://analytics.example.com/admin"
    );

    let desc = transport
        .send_command(
            Some(&session_id),
            "DOM.describeNode",
            json!({ "backendNodeId": 101 }),
            None,
            timeout,
        )
        .await
        .unwrap();
    assert_eq!(desc["node"]["localName"], "input");

    // Verify all four CDP commands targeted tab-20 exclusively.
    let cdp_tabs: Vec<(String, String)> = state
        .commands_snapshot()
        .into_iter()
        .filter_map(|cmd| match cmd {
            NmCommand::SendCdpCommand { tab_id, method, .. } => Some((tab_id, method)),
            _ => None,
        })
        .collect();
    assert_eq!(
        cdp_tabs,
        vec![
            (
                "tab-20".to_string(),
                "Page.getNavigationHistory".to_string()
            ),
            (
                "tab-20".to_string(),
                "Accessibility.getFullAXTree".to_string()
            ),
            ("tab-20".to_string(), "DOM.getDocument".to_string()),
            ("tab-20".to_string(), "DOM.describeNode".to_string()),
        ]
    );

    server.shutdown().await;
}

#[cfg(windows)]
#[tokio::test]
async fn extension_disconnected_reported_when_pipe_absent_or_chrome_stdio_closes() {
    use win_bridge::*;

    // 1. Pipe is absent.
    let missing_pipe = unique_pipe_name("missing");
    let missing_transport = NativeMessagingCdpTransport::new(&missing_pipe, Duration::from_secs(1));
    let err = missing_transport.probe_status(None).await.unwrap_err();
    assert!(matches!(err, BrowserError::Disconnected(_)));
    assert_eq!(
        BrowserTransport::connection_state(&missing_transport),
        BrowserConnectionState::Disconnected
    );
    let list_err = missing_transport.list_tabs(None).await.unwrap_err();
    assert!(matches!(list_err, BrowserError::Disconnected(_)));

    // 2. Chrome stdio closes mid-request.
    let pipe_name = unique_pipe_name("stdio-close");
    let state = SimulatedExtensionState::with_tabs(vec![sample_tab(
        "tab-1",
        "Example",
        "https://example.com/",
        true,
    )]);
    let server = NamedPipeBridgeServer::start(&pipe_name, Arc::clone(&state)).unwrap();

    let transport = NativeMessagingCdpTransport::new(&pipe_name, Duration::from_secs(2));
    transport.probe_status(None).await.unwrap();
    assert_eq!(
        BrowserTransport::connection_state(&transport),
        BrowserConnectionState::Connected
    );

    state
        .close_stdio_on_next_request
        .store(true, Ordering::SeqCst);
    let err = transport.probe_status(None).await.unwrap_err();
    assert!(
        matches!(err, BrowserError::Disconnected(_)),
        "expected BrowserError::Disconnected when Chrome stdio closes, got {err:?}"
    );
    assert_eq!(
        BrowserTransport::connection_state(&transport),
        BrowserConnectionState::Disconnected
    );

    server.shutdown().await;
}

#[cfg(windows)]
#[tokio::test]
async fn host_restart_reconnects_cleanly_on_new_pipe_server_instance() {
    use win_bridge::*;

    let pipe_name = unique_pipe_name("restart");
    let state_v1 = SimulatedExtensionState::with_tabs(vec![sample_tab(
        "tab-v1",
        "Before Restart",
        "https://before.example.com/",
        true,
    )]);
    let server_v1 = NamedPipeBridgeServer::start(&pipe_name, state_v1).unwrap();

    let transport = NativeMessagingCdpTransport::new(&pipe_name, Duration::from_secs(2));
    let tabs_v1 = transport.list_tabs(None).await.unwrap();
    assert_eq!(tabs_v1.len(), 1);
    assert_eq!(tabs_v1[0].tab_id, "tab-v1");

    // Shut down host v1 -> requests report Disconnected.
    server_v1.shutdown().await;
    assert!(matches!(
        transport.probe_status(None).await.unwrap_err(),
        BrowserError::Disconnected(_)
    ));

    // Start host v2 on the same pipe name -> same transport reconnects cleanly.
    let state_v2 = SimulatedExtensionState::with_tabs(vec![sample_tab(
        "tab-v2",
        "After Restart",
        "https://after.example.com/",
        true,
    )]);
    let server_v2 = NamedPipeBridgeServer::start(&pipe_name, state_v2).unwrap();

    transport.probe_status(None).await.unwrap();
    let tabs_v2 = transport.list_tabs(None).await.unwrap();
    assert_eq!(tabs_v2.len(), 1);
    assert_eq!(tabs_v2[0].tab_id, "tab-v2");
    assert_eq!(
        BrowserTransport::connection_state(&transport),
        BrowserConnectionState::Connected
    );

    server_v2.shutdown().await;
}

#[cfg(windows)]
#[tokio::test]
async fn task_token_cancellation_aborts_inflight_bridge_request_immediately() {
    use win_bridge::*;

    let pipe_name = unique_pipe_name("cancel");
    let state = SimulatedExtensionState::with_tabs(vec![sample_tab(
        "tab-1",
        "Slow Page",
        "https://slow.example.com/",
        true,
    )]);
    state.stall_method("Accessibility.getFullAXTree");
    let server = NamedPipeBridgeServer::start(&pipe_name, state).unwrap();

    let transport = NativeMessagingCdpTransport::new(&pipe_name, Duration::from_secs(5));
    let sid = transport.attach_tab("tab-1", None).await.unwrap();

    let controller = CancellationController::new();
    let token = controller.begin_task(None);
    let cancel_handle = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(40)).await;
        controller.cancel_active("user cancelled bridge command");
    });

    let start = Instant::now();
    let err = transport
        .send_command(
            Some(&sid),
            "Accessibility.getFullAXTree",
            json!({}),
            Some(&token),
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
    let elapsed = start.elapsed();
    cancel_handle.await.unwrap();

    assert!(
        elapsed < Duration::from_millis(750),
        "cancellation took too long: {elapsed:?}"
    );
    assert!(
        matches!(err, BrowserError::Cancelled(_))
            || matches!(err, BrowserError::Disconnected(ref msg) if msg.contains("Cancelled")),
        "expected cancellation error, got {err:?}"
    );

    // Stale token passed upfront is rejected with BrowserError::Cancelled before touching pipe.
    let pre_cancelled = transport
        .send_command(
            Some(&sid),
            "DOM.getDocument",
            json!({}),
            Some(&token),
            Duration::from_secs(2),
        )
        .await
        .unwrap_err();
    assert!(matches!(pre_cancelled, BrowserError::Cancelled(_)));

    server.shutdown().await;
}

#[cfg(windows)]
#[tokio::test]
async fn arbitrary_js_cdp_commands_are_hard_blocked_before_hitting_extension() {
    use win_bridge::*;

    let pipe_name = unique_pipe_name("block-js");
    let state = SimulatedExtensionState::with_tabs(vec![sample_tab(
        "tab-1",
        "Safe Page",
        "https://safe.example.com/",
        true,
    )]);
    let server = NamedPipeBridgeServer::start(&pipe_name, Arc::clone(&state)).unwrap();

    let transport = NativeMessagingCdpTransport::new(&pipe_name, Duration::from_secs(2));
    let sid = transport.attach_tab("tab-1", None).await.unwrap();

    for (method, params) in [
        (
            "Runtime.evaluate",
            json!({ "expression": "document.cookie" }),
        ),
        (
            "Runtime.callFunctionOn",
            json!({ "functionDeclaration": "function() { return 42; }" }),
        ),
        (
            "Page.addScriptToEvaluateOnNewDocument",
            json!({ "source": "window.pwn = true;" }),
        ),
    ] {
        let err = transport
            .send_command(Some(&sid), method, params, None, Duration::from_secs(2))
            .await
            .unwrap_err();
        assert!(
            matches!(err, BrowserError::ArbitraryJsBlocked(_)),
            "expected ArbitraryJsBlocked for {method}, got {err:?}"
        );
    }

    // Verify NONE of the blocked CDP methods ever reached the extension.
    let received_cdp_methods: Vec<String> = state
        .commands_snapshot()
        .into_iter()
        .filter_map(|cmd| match cmd {
            NmCommand::SendCdpCommand { method, .. } => Some(method),
            _ => None,
        })
        .collect();
    assert!(
        received_cdp_methods.is_empty(),
        "blocked JS CDP methods must never reach extension: {received_cdp_methods:?}"
    );

    server.shutdown().await;
}

#[test]
fn redact_nm_summary_never_leaks_cookies_tokens_or_secrets_in_params() {
    let req = NmRequest::new(
        "req-secret-1",
        3_000,
        NmCommand::SendCdpCommand {
            tab_id: "tab-42".to_string(),
            method: "Network.setCookie".to_string(),
            params: json!({
                "name": "session_id",
                "value": "super_secret_cookie_value_987654",
                "headers": {
                    "Authorization": "Bearer secret_jwt_token_abcdef"
                },
                "password": "hunter2_secret_password"
            }),
        },
    );

    let summary = redact_nm_summary(&req);
    assert!(summary.contains("req-secret-1"));
    assert!(summary.contains("tab-42"));
    assert!(summary.contains("Network.setCookie"));
    assert!(!summary.contains("super_secret_cookie_value_987654"));
    assert!(!summary.contains("secret_jwt_token_abcdef"));
    assert!(!summary.contains("hunter2_secret_password"));
    assert!(!summary.contains("session_id"));
}

#[cfg(windows)]
#[tokio::test]
async fn browser_controller_attaches_via_native_messaging_without_spawning_external_browser() {
    use win_bridge::*;

    // 1. BrowserController::try_connect_existing uses Native Messaging first for Chrome.
    let pipe_existing = unique_pipe_name("ctrl-existing");
    let state_existing = SimulatedExtensionState::with_tabs(vec![sample_tab(
        "tab-live",
        "Existing Chrome Tab",
        "https://docs.example.com/",
        true,
    )]);
    let server_existing =
        NamedPipeBridgeServer::start(&pipe_existing, Arc::clone(&state_existing)).unwrap();

    let controller =
        BrowserController::new(500, 1_500).with_native_messaging_pipe(Some(pipe_existing.clone()));
    let cancel = CancellationController::new();
    let token = cancel.begin_task(None);

    let attached_tab = controller
        .try_connect_existing(BrowserKind::Chrome, &token)
        .await
        .unwrap()
        .expect("should attach via Native Messaging extension");
    assert_eq!(attached_tab.tab_id, "tab-live");
    assert_eq!(
        controller.transport_kind().await,
        Some(BrowserTransportKind::NativeMessagingExtension)
    );
    let snap = controller.session_snapshot().await.unwrap();
    assert!(!snap.managed_by_vca);
    assert_eq!(snap.pid, None);
    assert_eq!(snap.debug_port, 0);
    assert!(snap.ws_endpoint.starts_with("native-messaging://"));
    assert_eq!(snap.state, BrowserConnectionState::Connected);
    assert_eq!(snap.active_tab_id.as_deref(), Some("tab-live"));

    server_existing.shutdown().await;

    // 2. Explicit BrowserController::try_connect_native_messaging attaches cleanly.
    let pipe_explicit = unique_pipe_name("ctrl-explicit");
    let state_explicit = SimulatedExtensionState::with_tabs(vec![sample_tab(
        "tab-nm",
        "Direct NM Tab",
        "https://portal.example.com/",
        true,
    )]);
    let server_explicit =
        NamedPipeBridgeServer::start(&pipe_explicit, Arc::clone(&state_explicit)).unwrap();

    let controller2 =
        BrowserController::new(500, 1_500).with_native_messaging_pipe(Some(pipe_explicit));
    let nm_tab = controller2
        .try_connect_native_messaging(&token)
        .await
        .unwrap()
        .expect("try_connect_native_messaging should return attached tab");
    assert_eq!(nm_tab.tab_id, "tab-nm");
    assert_eq!(
        controller2.transport_kind().await,
        Some(BrowserTransportKind::NativeMessagingExtension)
    );
    let snap2 = controller2.session_snapshot().await.unwrap();
    assert!(!snap2.managed_by_vca);
    assert_eq!(snap2.pid, None);
    assert_eq!(snap2.debug_port, 0);

    server_explicit.shutdown().await;
}

#[cfg(windows)]
#[tokio::test]
async fn extension_disconnect_and_chrome_restart_recovery_on_named_pipe() {
    use win_bridge::*;

    let pipe = unique_pipe_name("restart-recovery");
    let state1 = SimulatedExtensionState::with_tabs(vec![sample_tab(
        "101",
        "Initial Tab",
        "https://example.com/",
        true,
    )]);
    let server1 = NamedPipeBridgeServer::start(&pipe, Arc::clone(&state1)).unwrap();

    let transport = NativeMessagingCdpTransport::new(&pipe, Duration::from_millis(1_000));
    let cancel = CancellationController::new();
    let tok = cancel.begin_task(None);

    let tabs1 = transport.list_tabs(Some(&tok)).await.unwrap();
    assert_eq!(tabs1.len(), 1);
    assert_eq!(
        BrowserTransport::connection_state(&transport),
        BrowserConnectionState::Connected
    );

    // Simulate Chrome exiting / extension unloaded: pipe server shuts down.
    server1.shutdown().await;

    let disconnected_err = transport.list_tabs(Some(&tok)).await.unwrap_err();
    assert!(
        matches!(disconnected_err, BrowserError::Disconnected(_)),
        "expected Disconnected after Chrome exit, got {disconnected_err:?}"
    );
    assert_eq!(
        BrowserTransport::connection_state(&transport),
        BrowserConnectionState::Disconnected
    );

    // Pre-cancelled token must return BrowserError::Cancelled instead of Disconnected.
    let stale_tok = cancel.begin_task(None);
    cancel.cancel_active("user cancelled");
    let cancelled_err = transport.list_tabs(Some(&stale_tok)).await.unwrap_err();
    assert!(
        matches!(cancelled_err, BrowserError::Cancelled(_)),
        "expected Cancelled for cancelled token, got {cancelled_err:?}"
    );

    // Simulate Chrome restart re-spawning the Native Messaging host on the same pipe name.
    let state2 = SimulatedExtensionState::with_tabs(vec![sample_tab(
        "202",
        "Recovered Chrome Tab",
        "https://gemini.google.com/app",
        true,
    )]);
    let server2 = NamedPipeBridgeServer::start(&pipe, Arc::clone(&state2)).unwrap();

    let fresh_tok = cancel.begin_task(None);
    let tabs2 = transport.list_tabs(Some(&fresh_tok)).await.unwrap();
    assert_eq!(tabs2.len(), 1);
    assert_eq!(tabs2[0].tab_id, "202");
    assert_eq!(
        BrowserTransport::connection_state(&transport),
        BrowserConnectionState::Connected
    );

    server2.shutdown().await;
}

#[cfg(windows)]
#[tokio::test]
async fn target_get_target_info_keeps_extension_numeric_tab_id_namespace() {
    use win_bridge::*;

    let pipe = unique_pipe_name("target-info-namespace");
    let state = SimulatedExtensionState::with_tabs(vec![sample_tab(
        "137750773",
        "ChatGPT",
        "https://chatgpt.com/",
        true,
    )]);
    let server = NamedPipeBridgeServer::start(&pipe, Arc::clone(&state)).unwrap();

    let transport = Arc::new(NativeMessagingCdpTransport::new(
        &pipe,
        Duration::from_millis(1_000),
    ));
    let cancel = CancellationController::new();
    let tok = cancel.begin_task(None);

    let session_id = transport.attach_tab("137750773", Some(&tok)).await.unwrap();
    assert_eq!(session_id, "nm-tab-137750773");

    let info = transport
        .send_command(
            Some(&session_id),
            "Target.getTargetInfo",
            json!({}),
            Some(&tok),
            Duration::from_secs(2),
        )
        .await
        .unwrap();
    assert_eq!(info["targetInfo"]["targetId"], "137750773");
    assert_eq!(info["targetInfo"]["url"], "https://chatgpt.com/");
    assert!(
        !state
            .received_commands
            .lock()
            .unwrap()
            .iter()
            .any(|cmd| matches!(cmd, NmCommand::SendCdpCommand { method, .. } if method == "Target.getTargetInfo")),
        "Target.getTargetInfo must be resolved via ListTabs rather than returning Chrome's 32-hex CDP targetId"
    );

    let expected_identity = vca::browser::BrowserTargetIdentity {
        target_id: "137750773".to_string(),
        session_id: Some(session_id.clone()),
        origin: "https://chatgpt.com".to_string(),
        url: "https://chatgpt.com/".to_string(),
        title: "ChatGPT".to_string(),
    };
    let actual_identity = vca::browser::BrowserTargetIdentity {
        target_id: info["targetInfo"]["targetId"].as_str().unwrap().to_string(),
        session_id: Some(session_id.clone()),
        origin: "https://chatgpt.com".to_string(),
        url: info["targetInfo"]["url"].as_str().unwrap().to_string(),
        title: info["targetInfo"]["title"].as_str().unwrap().to_string(),
    };
    let targets = BrowserTargetManager::new(Arc::clone(&transport) as Arc<dyn CdpTransport>);
    targets
        .verify_target_identity(&expected_identity, &actual_identity)
        .unwrap();

    // Closing the tab causes Target.getTargetInfo to return TargetClosed.
    state.tabs.lock().unwrap().clear();
    let closed_err = transport
        .send_command(
            Some(&session_id),
            "Target.getTargetInfo",
            json!({}),
            Some(&tok),
            Duration::from_secs(2),
        )
        .await
        .unwrap_err();
    assert!(matches!(closed_err, BrowserError::TargetClosed(_)));

    server.shutdown().await;
}
