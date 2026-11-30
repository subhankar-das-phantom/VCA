//! Owned by Phase 5 Agent B (Managed browser launch & CDP lifecycle).

use crate::browser::errors::BrowserError;
use crate::browser::models::{
    BrowserConnectionState, BrowserKind, BrowserLaunchConfig, BrowserSession,
    validate_loopback_http_url, validate_loopback_ws_url,
};
use crate::config::built_in_app_defaults;
use crate::execution::cancellation::TaskToken;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::net::TcpListener;
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;

/// Filename inside VCA's dedicated browser profile directory tracking the VCA-owned session.
pub const SESSION_METADATA_FILE: &str = "vca-cdp-session.json";

/// Chromium's native debugging port file inside `--user-data-dir`.
pub const DEVTOOLS_ACTIVE_PORT_FILE: &str = "DevToolsActivePort";

#[cfg(target_os = "windows")]
const DETACHED_PROCESS: u32 = 0x0000_0008;
#[cfg(target_os = "windows")]
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

/// Minimal loopback session metadata persisted inside VCA's automation `profile_dir`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagedSessionMetadata {
    pub pid: u32,
    pub debug_port: u16,
    pub browser: BrowserKind,
    pub ws_url: String,
}

/// Subset of Chromium's `/json/version` loopback discovery payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CdpVersionInfo {
    #[serde(rename = "Browser", default)]
    pub browser: Option<String>,
    #[serde(rename = "Protocol-Version", default)]
    pub protocol_version: Option<String>,
    #[serde(rename = "webSocketDebuggerUrl")]
    pub web_socket_debugger_url: String,
}

/// Live handle to a VCA-owned local Chromium instance and its loopback CDP metadata.
#[derive(Debug)]
pub struct ManagedBrowserProcess {
    config: BrowserLaunchConfig,
    child: Option<Child>,
    pid: Option<u32>,
    session: BrowserSession,
    metadata_path: PathBuf,
}

impl ManagedBrowserProcess {
    pub fn session(&self) -> &BrowserSession {
        &self.session
    }

    pub fn pid(&self) -> Option<u32> {
        self.pid
    }

    pub fn debug_port(&self) -> u16 {
        self.session.debug_port
    }

    pub fn ws_endpoint(&self) -> &str {
        &self.session.ws_endpoint
    }

    pub fn profile_dir(&self) -> &Path {
        &self.session.profile_dir
    }

    /// Checks whether the VCA-managed browser process is still alive.
    pub fn is_process_alive(&mut self) -> bool {
        if let Some(child) = self.child.as_mut() {
            return matches!(child.try_wait(), Ok(None));
        }
        if let Some(pid) = self.pid {
            return is_pid_alive_for_browser(pid, self.config.browser);
        }
        false
    }

    /// Checks whether the managed process has exited unexpectedly and surfaces `BrowserError::ProcessExited`.
    pub fn poll_exit(&mut self) -> Result<(), BrowserError> {
        if let Some(child) = self.child.as_mut() {
            return match child.try_wait() {
                Ok(None) => Ok(()),
                Ok(Some(status)) => {
                    self.session.state = BrowserConnectionState::Closed;
                    Err(BrowserError::ProcessExited {
                        exit_code: status.code(),
                    })
                }
                Err(err) => Err(BrowserError::Io {
                    op: "child.try_wait",
                    detail: err.to_string(),
                }),
            };
        }

        if let Some(pid) = self.pid {
            if is_pid_alive_for_browser(pid, self.config.browser) {
                return Ok(());
            }
            self.session.state = BrowserConnectionState::Closed;
            return Err(BrowserError::ProcessExited { exit_code: None });
        }

        self.session.state = BrowserConnectionState::Closed;
        Err(BrowserError::ProcessExited { exit_code: None })
    }

    /// Reads and validates the persisted VCA-owned session metadata if the process is still alive.
    pub fn reconnect_metadata(&mut self) -> Result<Option<ManagedSessionMetadata>, BrowserError> {
        if !self.is_process_alive() {
            return Ok(None);
        }
        let Some(meta) = read_session_metadata(&self.session.profile_dir)? else {
            return Ok(None);
        };
        if meta.browser != self.config.browser || self.pid != Some(meta.pid) {
            return Ok(None);
        }
        Ok(Some(meta))
    }

    /// Terminates ONLY the VCA-owned browser process tracked by this handle (never unrelated browsers).
    pub fn shutdown(&mut self) -> Result<(), BrowserError> {
        if let Some(mut child) = self.child.take() {
            match child.try_wait() {
                Ok(Some(_)) => {}
                Ok(None) => {
                    child.kill().map_err(|err| BrowserError::Io {
                        op: "child.kill",
                        detail: err.to_string(),
                    })?;
                    let _ = child.wait();
                }
                Err(err) => {
                    return Err(BrowserError::Io {
                        op: "child.try_wait",
                        detail: err.to_string(),
                    });
                }
            }
        } else if let Some(pid) = self.pid
            && is_pid_alive_for_browser(pid, self.config.browser)
        {
            terminate_managed_pid(pid)?;
        }

        let _ = std::fs::remove_file(&self.metadata_path);
        self.pid = None;
        self.session.pid = None;
        self.session.state = BrowserConnectionState::Closed;
        Ok(())
    }
}

/// Manages VCA's isolated persistent local Chromium browser process and loopback CDP session.
#[derive(Debug)]
pub struct BrowserManager {
    config: BrowserLaunchConfig,
    http_client: reqwest::Client,
    managed: Option<ManagedBrowserProcess>,
    next_session_id: u64,
}

impl BrowserManager {
    /// Creates a new `BrowserManager` validating configuration and initializing a loopback-only HTTP client.
    pub fn new(config: BrowserLaunchConfig) -> Result<Self, BrowserError> {
        let http_client = build_loopback_http_client()?;
        Ok(Self {
            config,
            http_client,
            managed: None,
            next_session_id: 1,
        })
    }

    pub fn config(&self) -> &BrowserLaunchConfig {
        &self.config
    }

    pub fn active_session(&self) -> Option<&BrowserSession> {
        self.managed.as_ref().map(ManagedBrowserProcess::session)
    }

    pub fn managed_process(&self) -> Option<&ManagedBrowserProcess> {
        self.managed.as_ref()
    }

    pub fn managed_process_mut(&mut self) -> Option<&mut ManagedBrowserProcess> {
        self.managed.as_mut()
    }

    /// Returns true if the currently tracked VCA-managed browser process is alive.
    pub fn is_process_alive(&mut self) -> bool {
        self.managed
            .as_mut()
            .is_some_and(ManagedBrowserProcess::is_process_alive)
    }

    /// Checks whether the currently tracked browser process exited unexpectedly.
    pub fn poll_exit(&mut self) -> Result<(), BrowserError> {
        match self.managed.as_mut() {
            Some(proc) => proc.poll_exit(),
            None => Err(BrowserError::ProcessExited { exit_code: None }),
        }
    }

    /// Reads and verifies persisted VCA-owned session metadata for `config.profile_dir`
    /// without blindly attaching to arbitrary Chrome/Edge instances.
    pub fn reconnect_metadata(&self) -> Result<Option<ManagedSessionMetadata>, BrowserError> {
        let profile_dir =
            validate_automation_profile_dir(self.config.browser, &self.config.profile_dir)?;
        let Some(meta) = read_session_metadata(&profile_dir)? else {
            return Ok(None);
        };
        if meta.browser != self.config.browser {
            return Ok(None);
        }
        if !is_pid_alive_for_browser(meta.pid, self.config.browser) {
            return Ok(None);
        }
        if let Some((active_port, _)) = read_devtools_active_port(&profile_dir)?
            && active_port != meta.debug_port
        {
            return Ok(None);
        }
        Ok(Some(meta))
    }

    /// Verifies and reconnects to VCA's own previously launched browser instance if it is still
    /// running and its loopback `/json/version` endpoint responds cleanly.
    pub async fn try_reconnect(
        &mut self,
        token: Option<&TaskToken>,
    ) -> Result<Option<BrowserSession>, BrowserError> {
        check_token(token, "try_reconnect")?;

        if let Some(proc) = self.managed.as_mut()
            && proc.is_process_alive()
        {
            let verified_ws = wait_for_cdp_endpoint(
                &self.http_client,
                proc.debug_port(),
                Duration::from_millis(self.config.connect_timeout_ms.clamp(250, 1_500)),
                token,
                None,
            )
            .await;
            if let Ok(ws_url) = verified_ws {
                proc.session.ws_endpoint = ws_url;
                return Ok(Some(proc.session.clone()));
            }
        }

        let Some(meta) = self.reconnect_metadata()? else {
            return Ok(None);
        };

        let profile_dir =
            validate_automation_profile_dir(self.config.browser, &self.config.profile_dir)?;
        let timeout = Duration::from_millis(self.config.connect_timeout_ms.clamp(250, 2_000));
        let Ok(ws_url) =
            wait_for_cdp_endpoint(&self.http_client, meta.debug_port, timeout, token, None).await
        else {
            return Ok(None);
        };

        // Ensure the live endpoint matches the VCA-recorded WebSocket URL (host/port and path).
        let expected_ws = validate_loopback_ws_url(&meta.ws_url)?;
        let actual_ws = validate_loopback_ws_url(&ws_url)?;
        if expected_ws.port() != actual_ws.port() || expected_ws.path() != actual_ws.path() {
            return Ok(None);
        }

        let session_id = self.allocate_session_id();
        let session = BrowserSession {
            session_id,
            browser: self.config.browser,
            pid: Some(meta.pid),
            debug_port: meta.debug_port,
            ws_endpoint: ws_url,
            profile_dir: profile_dir.clone(),
            state: BrowserConnectionState::Disconnected,
            active_tab_id: None,
            managed_by_vca: true,
        };
        self.managed = Some(ManagedBrowserProcess {
            config: self.config.clone(),
            child: None,
            pid: Some(meta.pid),
            session: session.clone(),
            metadata_path: profile_dir.join(SESSION_METADATA_FILE),
        });

        Ok(Some(session))
    }

    /// Reconnects to an existing VCA-managed session if alive, or attaches to an already-running
    /// loopback CDP endpoint (`DevToolsActivePort` / `127.0.0.1:9222`), or launches a fresh managed instance.
    pub async fn launch_or_reconnect(
        &mut self,
        token: Option<&TaskToken>,
    ) -> Result<BrowserSession, BrowserError> {
        if let Some(session) = self.try_reconnect(token).await? {
            return Ok(session);
        }
        if let Some(session) = self.try_attach_existing_loopback_cdp(token).await? {
            return Ok(session);
        }
        self.launch(token).await
    }

    /// Attempts read-only attachment to an already-running browser's loopback CDP endpoint
    /// (`DevToolsActivePort` in the browser's user data directory or `127.0.0.1:9222`),
    /// returning `managed_by_vca = false` so `shutdown()` never terminates the user's browser.
    pub async fn try_attach_existing_loopback_cdp(
        &mut self,
        token: Option<&TaskToken>,
    ) -> Result<Option<BrowserSession>, BrowserError> {
        check_token(token, "try_attach_existing_loopback_cdp")?;

        if let Some(session) = self.try_reconnect(token).await? {
            return Ok(Some(session));
        }

        let probe_timeout = Duration::from_millis(self.config.connect_timeout_ms.clamp(120, 350));

        if let Some(daily_dir) = daily_user_data_dir(self.config.browser)
            && let Ok(Some((port, dt_ws_url))) = read_devtools_active_port(&daily_dir)
        {
            let verified_ws =
                wait_for_cdp_endpoint(&self.http_client, port, probe_timeout, token, None)
                    .await
                    .ok()
                    .or(Some(dt_ws_url));

            if let Some(ws_endpoint) = verified_ws
                && validate_loopback_ws_url(&ws_endpoint).is_ok()
            {
                let session_id = self.allocate_session_id();
                return Ok(Some(BrowserSession {
                    session_id,
                    browser: self.config.browser,
                    pid: None,
                    debug_port: port,
                    ws_endpoint,
                    profile_dir: daily_dir,
                    state: BrowserConnectionState::Disconnected,
                    active_tab_id: None,
                    managed_by_vca: false,
                }));
            }
        }

        if let Ok(ws_endpoint) =
            wait_for_cdp_endpoint(&self.http_client, 9222, probe_timeout, token, None).await
            && validate_loopback_ws_url(&ws_endpoint).is_ok()
        {
            let session_id = self.allocate_session_id();
            return Ok(Some(BrowserSession {
                session_id,
                browser: self.config.browser,
                pid: None,
                debug_port: 9222,
                ws_endpoint,
                profile_dir: self.config.profile_dir.clone(),
                state: BrowserConnectionState::Disconnected,
                active_tab_id: None,
                managed_by_vca: false,
            }));
        }

        Ok(None)
    }

    /// Launches a dedicated local Chromium instance with strict loopback CDP flags and persistent `profile_dir`.
    pub async fn launch(
        &mut self,
        token: Option<&TaskToken>,
    ) -> Result<BrowserSession, BrowserError> {
        check_token(token, "launch")?;

        let profile_dir =
            validate_automation_profile_dir(self.config.browser, &self.config.profile_dir)?;

        // Never silently substitute a throwaway temp profile if the configured directory cannot be prepared.
        std::fs::create_dir_all(&profile_dir).map_err(|err| {
            BrowserError::ProfileLockedOrInUse {
                profile_dir: profile_dir.display().to_string(),
                detail: format!("failed to prepare persistent automation profile directory: {err}"),
            }
        })?;

        // Refuse to launch over a live VCA-managed session if one is already running here.
        if let Some(existing) = self.reconnect_metadata()? {
            return Err(BrowserError::ProfileLockedOrInUse {
                profile_dir: profile_dir.display().to_string(),
                detail: format!(
                    "an existing VCA-managed {} session (pid={}, port={}) already owns this profile",
                    self.config.browser.display_name(),
                    existing.pid,
                    existing.debug_port
                ),
            });
        }

        // Remove any stale session metadata from an earlier crashed run before spawning.
        let metadata_path = profile_dir.join(SESSION_METADATA_FILE);
        let _ = std::fs::remove_file(&metadata_path);

        let executable = resolve_browser_executable(&self.config)?;
        let debug_port = allocate_debug_port(self.config.debug_port)?;
        let args = build_launch_args(debug_port, &profile_dir);

        tracing::info!(
            browser = self.config.browser.app_id(),
            executable = %executable.display(),
            profile_dir = %profile_dir.display(),
            debug_port,
            "launching VCA-managed browser process"
        );

        let mut cmd = Command::new(&executable);
        cmd.args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(target_os = "windows")]
        {
            cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
        }

        let mut child = cmd.spawn().map_err(|err| BrowserError::Io {
            op: "spawn_browser",
            detail: format!("failed to launch '{}': {err}", executable.display()),
        })?;
        let pid = child.id();

        let timeout = Duration::from_millis(self.config.connect_timeout_ms.max(500));
        let ws_endpoint = match wait_for_cdp_endpoint(
            &self.http_client,
            debug_port,
            timeout,
            token,
            Some(&mut child),
        )
        .await
        {
            Ok(ws) => ws,
            Err(err) => {
                // Ensure we do not leak a half-started child process we spawned.
                if matches!(child.try_wait(), Ok(None)) {
                    let _ = child.kill();
                    let _ = child.wait();
                }
                if matches!(err, BrowserError::ProcessExited { .. })
                    && let Some(unmanaged_err) =
                        check_existing_unmanaged_hint(self.config.browser, Some(&profile_dir))
                {
                    return Err(unmanaged_err);
                }
                return Err(err);
            }
        };

        let meta = ManagedSessionMetadata {
            pid,
            debug_port,
            browser: self.config.browser,
            ws_url: ws_endpoint.clone(),
        };
        write_session_metadata(&profile_dir, &meta)?;

        let session_id = self.allocate_session_id();
        let session = BrowserSession {
            session_id,
            browser: self.config.browser,
            pid: Some(pid),
            debug_port,
            ws_endpoint,
            profile_dir: profile_dir.clone(),
            state: BrowserConnectionState::Disconnected,
            active_tab_id: None,
            managed_by_vca: true,
        };

        self.managed = Some(ManagedBrowserProcess {
            config: self.config.clone(),
            child: Some(child),
            pid: Some(pid),
            session: session.clone(),
            metadata_path,
        });

        Ok(session)
    }

    /// Cleanly terminates ONLY the VCA-owned browser process tracked by this `BrowserManager`.
    pub fn shutdown(&mut self) -> Result<(), BrowserError> {
        if let Some(mut proc) = self.managed.take() {
            proc.shutdown()?;
        }
        Ok(())
    }

    fn allocate_session_id(&mut self) -> u64 {
        let id = self.next_session_id;
        self.next_session_id = self.next_session_id.saturating_add(1);
        id
    }
}

/// Validates that `profile_dir` is a dedicated automation directory and NEVER points to
/// the user's personal/daily Chrome or Edge `User Data` directory (or any profile inside it).
pub fn validate_automation_profile_dir(
    _browser: BrowserKind,
    profile_dir: &Path,
) -> Result<PathBuf, BrowserError> {
    if profile_dir.as_os_str().is_empty() {
        return Err(BrowserError::ProfileLockedOrInUse {
            profile_dir: String::new(),
            detail: "automation profile_dir must not be empty".to_string(),
        });
    }

    if profile_dir.exists() && !profile_dir.is_dir() {
        return Err(BrowserError::ProfileLockedOrInUse {
            profile_dir: profile_dir.display().to_string(),
            detail: "automation profile_dir exists as a file, not a directory".to_string(),
        });
    }

    let candidate_norm = normalize_path_for_comparison(profile_dir);
    let canonical_norm = std::fs::canonicalize(profile_dir)
        .ok()
        .map(|p| normalize_path_for_comparison(&p));

    for norm in std::iter::once(&candidate_norm).chain(canonical_norm.iter()) {
        if is_daily_browser_profile_path(norm) {
            return Err(BrowserError::ProfileLockedOrInUse {
                profile_dir: profile_dir.display().to_string(),
                detail: "refusing to use or tamper with the user's personal/daily Chrome or Edge User Data directory; configure a dedicated VCA automation profile directory".to_string(),
            });
        }
    }

    for env_key in ["LOCALAPPDATA", "APPDATA"] {
        if let Some(base) = std::env::var_os(env_key) {
            let base_path = PathBuf::from(base);
            let forbidden_roots = [
                base_path.join("Google").join("Chrome").join("User Data"),
                base_path
                    .join("Google")
                    .join("Chrome SxS")
                    .join("User Data"),
                base_path
                    .join("Google")
                    .join("Chrome Beta")
                    .join("User Data"),
                base_path
                    .join("Google")
                    .join("Chrome Dev")
                    .join("User Data"),
                base_path.join("Chromium").join("User Data"),
                base_path.join("Microsoft").join("Edge").join("User Data"),
                base_path
                    .join("Microsoft")
                    .join("Edge Beta")
                    .join("User Data"),
                base_path
                    .join("Microsoft")
                    .join("Edge Dev")
                    .join("User Data"),
                base_path
                    .join("Microsoft")
                    .join("Edge SxS")
                    .join("User Data"),
            ];
            for root in forbidden_roots {
                let root_norm = normalize_path_for_comparison(&root);
                if path_equals_or_is_inside(&candidate_norm, &root_norm)
                    || canonical_norm
                        .as_ref()
                        .is_some_and(|c| path_equals_or_is_inside(c, &root_norm))
                {
                    return Err(BrowserError::ProfileLockedOrInUse {
                        profile_dir: profile_dir.display().to_string(),
                        detail: format!(
                            "refusing to use personal browser profile inside '{}'",
                            root.display()
                        ),
                    });
                }
            }
        }
    }

    Ok(profile_dir.to_path_buf())
}

fn normalize_path_for_comparison(path: &Path) -> String {
    let mut parts: Vec<String> = Vec::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(prefix) => {
                let raw = prefix.as_os_str().to_string_lossy();
                let stripped = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
                parts.push(stripped.replace('\\', "/").to_ascii_lowercase());
            }
            Component::RootDir => {}
            Component::CurDir => {}
            Component::ParentDir => {
                let _ = parts.pop();
            }
            Component::Normal(seg) => {
                parts.push(seg.to_string_lossy().to_ascii_lowercase());
            }
        }
    }
    parts.join("/")
}

fn path_equals_or_is_inside(candidate: &str, root: &str) -> bool {
    if root.is_empty() {
        return false;
    }
    candidate == root || candidate.starts_with(&format!("{root}/"))
}

fn is_daily_browser_profile_path(norm: &str) -> bool {
    const FORBIDDEN_MARKERS: &[&str] = &[
        "/google/chrome/user data",
        "/google/chrome sxs/user data",
        "/google/chrome beta/user data",
        "/google/chrome dev/user data",
        "/chromium/user data",
        "/microsoft/edge/user data",
        "/microsoft/edge beta/user data",
        "/microsoft/edge dev/user data",
        "/microsoft/edge sxs/user data",
        "/.config/google-chrome",
        "/.config/chromium",
        "/.config/microsoft-edge",
        "/library/application support/google/chrome",
        "/library/application support/microsoft edge",
    ];
    FORBIDDEN_MARKERS
        .iter()
        .any(|marker| norm.ends_with(marker) || norm.contains(&format!("{marker}/")))
}

/// Returns the OS default personal User Data directory path (read-only lookup ONLY for
/// discovering an already-running browser's loopback `DevToolsActivePort`).
pub fn daily_user_data_dir(browser: BrowserKind) -> Option<PathBuf> {
    let base = PathBuf::from(std::env::var_os("LOCALAPPDATA")?);
    Some(match browser {
        BrowserKind::Chrome => base.join("Google").join("Chrome").join("User Data"),
        BrowserKind::Edge => base.join("Microsoft").join("Edge").join("User Data"),
    })
}

/// Allocates an ephemeral loopback port cleanly via `TcpListener::bind("127.0.0.1:0")`.
pub fn allocate_ephemeral_loopback_port() -> Result<u16, BrowserError> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).map_err(|err| BrowserError::Io {
        op: "bind_ephemeral_loopback_port",
        detail: err.to_string(),
    })?;
    let port = listener
        .local_addr()
        .map_err(|err| BrowserError::Io {
            op: "local_addr",
            detail: err.to_string(),
        })?
        .port();
    Ok(port)
}

/// Returns the configured loopback port (if non-zero) or allocates a fresh ephemeral loopback port.
pub fn allocate_debug_port(configured: Option<u16>) -> Result<u16, BrowserError> {
    match configured {
        Some(port) if port != 0 => Ok(port),
        _ => allocate_ephemeral_loopback_port(),
    }
}

/// Constructs strict loopback-only Chromium launch arguments for VCA's managed session.
pub fn build_launch_args(debug_port: u16, profile_dir: &Path) -> Vec<String> {
    vec![
        "--remote-debugging-address=127.0.0.1".to_string(),
        format!("--remote-debugging-port={debug_port}"),
        format!("--user-data-dir={}", profile_dir.display()),
        "--no-first-run".to_string(),
        "--no-default-browser-check".to_string(),
    ]
}

/// Resolves the browser binary from `BrowserLaunchConfig` or dynamic OS discovery.
pub fn resolve_browser_executable(config: &BrowserLaunchConfig) -> Result<PathBuf, BrowserError> {
    if let Some(explicit) = &config.executable {
        if explicit.is_file() {
            return Ok(explicit.clone());
        }
        return Err(BrowserError::BrowserExecutableNotFound(format!(
            "{} (configured path '{}' does not exist)",
            config.browser.display_name(),
            explicit.display()
        )));
    }

    #[cfg(target_os = "windows")]
    {
        let mut defaults = built_in_app_defaults();
        if let Some(entry) = defaults.remove(config.browser.app_id()) {
            let mut single = BTreeMap::new();
            single.insert(config.browser.app_id().to_string(), entry);
            let discovered = crate::automation::windows::discovery::discover_applications(&single);
            if let Some((path, _source)) = discovered.get(config.browser.app_id())
                && path.is_file()
            {
                return Ok(path.clone());
            }
        }
    }

    Err(BrowserError::BrowserExecutableNotFound(
        config.browser.display_name().to_string(),
    ))
}

/// Parses and validates `vca-cdp-session.json` metadata, enforcing loopback WebSocket safety.
pub fn parse_session_metadata(raw: &str) -> Result<ManagedSessionMetadata, BrowserError> {
    let meta: ManagedSessionMetadata =
        serde_json::from_str(raw).map_err(|err| BrowserError::Io {
            op: "parse_session_metadata",
            detail: err.to_string(),
        })?;
    if meta.pid == 0 || meta.debug_port == 0 {
        return Err(BrowserError::Io {
            op: "parse_session_metadata",
            detail: "session metadata contains zero pid or debug_port".to_string(),
        });
    }
    let parsed_ws = validate_loopback_ws_url(&meta.ws_url)?;
    if parsed_ws.port() != Some(meta.debug_port) {
        return Err(BrowserError::LoopbackOnlyViolation {
            url: meta.ws_url.clone(),
        });
    }
    Ok(meta)
}

/// Reads `vca-cdp-session.json` inside `profile_dir`, returning `Ok(None)` if absent.
pub fn read_session_metadata(
    profile_dir: &Path,
) -> Result<Option<ManagedSessionMetadata>, BrowserError> {
    let path = profile_dir.join(SESSION_METADATA_FILE);
    let raw = match std::fs::read_to_string(&path) {
        Ok(content) => content,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(BrowserError::Io {
                op: "read_session_metadata",
                detail: err.to_string(),
            });
        }
    };

    match parse_session_metadata(&raw) {
        Ok(meta) => Ok(Some(meta)),
        Err(err @ BrowserError::LoopbackOnlyViolation { .. }) => Err(err),
        Err(err) => {
            tracing::warn!(
                path = %path.display(),
                error = %err,
                "ignoring malformed vca-cdp-session.json metadata"
            );
            Ok(None)
        }
    }
}

/// Persists `vca-cdp-session.json` inside `profile_dir` after validating the loopback WebSocket URL.
pub fn write_session_metadata(
    profile_dir: &Path,
    metadata: &ManagedSessionMetadata,
) -> Result<(), BrowserError> {
    let parsed_ws = validate_loopback_ws_url(&metadata.ws_url)?;
    if parsed_ws.port() != Some(metadata.debug_port) {
        return Err(BrowserError::LoopbackOnlyViolation {
            url: metadata.ws_url.clone(),
        });
    }
    if metadata.pid == 0 || metadata.debug_port == 0 {
        return Err(BrowserError::Io {
            op: "write_session_metadata",
            detail: "refusing to write session metadata with zero pid or debug_port".to_string(),
        });
    }

    let path = profile_dir.join(SESSION_METADATA_FILE);
    let json = serde_json::to_string_pretty(metadata).map_err(|err| BrowserError::Io {
        op: "serialize_session_metadata",
        detail: err.to_string(),
    })?;
    let tmp_path = profile_dir.join(format!("{SESSION_METADATA_FILE}.tmp"));
    std::fs::write(&tmp_path, json.as_bytes()).map_err(|err| BrowserError::Io {
        op: "write_session_metadata_tmp",
        detail: err.to_string(),
    })?;
    if let Err(rename_err) = std::fs::rename(&tmp_path, &path) {
        let _ = std::fs::remove_file(&tmp_path);
        std::fs::write(&path, json.as_bytes()).map_err(|err| BrowserError::Io {
            op: "write_session_metadata",
            detail: format!("rename failed ({rename_err}); direct write failed ({err})"),
        })?;
    }
    Ok(())
}

/// Parses Chromium's `DevToolsActivePort` file (`<port>\n<ws_path>`).
pub fn parse_devtools_active_port(raw: &str) -> Result<(u16, String), BrowserError> {
    let mut lines = raw.lines().map(str::trim).filter(|l| !l.is_empty());
    let port_str = lines.next().ok_or_else(|| BrowserError::Io {
        op: "parse_devtools_active_port",
        detail: "missing port line in DevToolsActivePort".to_string(),
    })?;
    let port: u16 = port_str.parse().map_err(|err| BrowserError::Io {
        op: "parse_devtools_active_port",
        detail: format!("invalid port '{port_str}': {err}"),
    })?;
    if port == 0 {
        return Err(BrowserError::Io {
            op: "parse_devtools_active_port",
            detail: "DevToolsActivePort specified port 0".to_string(),
        });
    }
    let ws_path = lines.next().ok_or_else(|| BrowserError::Io {
        op: "parse_devtools_active_port",
        detail: "missing WebSocket path line in DevToolsActivePort".to_string(),
    })?;
    if !ws_path.starts_with('/') {
        return Err(BrowserError::Io {
            op: "parse_devtools_active_port",
            detail: format!("unexpected DevToolsActivePort WebSocket path '{ws_path}'"),
        });
    }
    let ws_url = format!("ws://127.0.0.1:{port}{ws_path}");
    validate_loopback_ws_url(&ws_url)?;
    Ok((port, ws_url))
}

/// Reads `DevToolsActivePort` inside `profile_dir` if present.
pub fn read_devtools_active_port(
    profile_dir: &Path,
) -> Result<Option<(u16, String)>, BrowserError> {
    let path = profile_dir.join(DEVTOOLS_ACTIVE_PORT_FILE);
    let raw = match std::fs::read_to_string(&path) {
        Ok(content) => content,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(BrowserError::Io {
                op: "read_devtools_active_port",
                detail: err.to_string(),
            });
        }
    };
    Ok(parse_devtools_active_port(&raw).ok())
}

/// Polls the loopback `/json/version` endpoint asynchronously until ready, timed out, cancelled, or exited.
pub async fn wait_for_cdp_endpoint(
    client: &reqwest::Client,
    debug_port: u16,
    timeout: Duration,
    token: Option<&TaskToken>,
    mut child: Option<&mut Child>,
) -> Result<String, BrowserError> {
    let version_url = format!("http://127.0.0.1:{debug_port}/json/version");
    let validated_http = validate_loopback_http_url(&version_url)?;
    let deadline = Instant::now() + timeout;

    loop {
        check_token(token, "wait_for_cdp_endpoint")?;

        if let Some(child_proc) = child.as_deref_mut() {
            match child_proc.try_wait() {
                Ok(None) => {}
                Ok(Some(status)) => {
                    return Err(BrowserError::ProcessExited {
                        exit_code: status.code(),
                    });
                }
                Err(err) => {
                    return Err(BrowserError::Io {
                        op: "child.try_wait",
                        detail: err.to_string(),
                    });
                }
            }
        }

        let now = Instant::now();
        if now >= deadline {
            return Err(BrowserError::ConnectionFailed(format!(
                "timed out after {} ms waiting for loopback CDP endpoint '{validated_http}'",
                timeout.as_millis()
            )));
        }

        let remaining = deadline.saturating_duration_since(now);
        let attempt_timeout = remaining.min(Duration::from_millis(400));

        let fetch_res = match token {
            Some(tok) => {
                tokio::select! {
                    _ = tok.cancelled() => {
                        return Err(BrowserError::Cancelled(
                            "cancelled while waiting for CDP /json/version".to_string(),
                        ));
                    }
                    res = fetch_version_ws_url(client, validated_http.as_str(), debug_port, attempt_timeout) => res,
                }
            }
            None => {
                fetch_version_ws_url(client, validated_http.as_str(), debug_port, attempt_timeout)
                    .await
            }
        };

        match fetch_res {
            Ok(Some(ws_url)) => return Ok(ws_url),
            Ok(None) => {}
            Err(err @ BrowserError::LoopbackOnlyViolation { .. }) => return Err(err),
            Err(err) => {
                tracing::debug!(
                    url = %validated_http,
                    error = %err,
                    "CDP /json/version not ready yet"
                );
            }
        }

        let sleep_dur = deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(50));
        if sleep_dur.is_zero() {
            continue;
        }
        match token {
            Some(tok) => {
                tokio::select! {
                    _ = tok.cancelled() => {
                        return Err(BrowserError::Cancelled(
                            "cancelled while polling CDP /json/version".to_string(),
                        ));
                    }
                    _ = tokio::time::sleep(sleep_dur) => {}
                }
            }
            None => tokio::time::sleep(sleep_dur).await,
        }
    }
}

async fn fetch_version_ws_url(
    client: &reqwest::Client,
    version_url: &str,
    expected_port: u16,
    attempt_timeout: Duration,
) -> Result<Option<String>, BrowserError> {
    let resp = client
        .get(version_url)
        .timeout(attempt_timeout)
        .send()
        .await
        .map_err(|err| BrowserError::ConnectionFailed(err.to_string()))?;

    if !resp.status().is_success() {
        return Ok(None);
    }

    let body = resp
        .text()
        .await
        .map_err(|err| BrowserError::ConnectionFailed(err.to_string()))?;
    let info: CdpVersionInfo = serde_json::from_str(&body)
        .map_err(|err| BrowserError::ConnectionFailed(format!("invalid /json/version: {err}")))?;

    let ws_parsed = validate_loopback_ws_url(&info.web_socket_debugger_url)?;
    if ws_parsed.port() != Some(expected_port) {
        return Err(BrowserError::LoopbackOnlyViolation {
            url: info.web_socket_debugger_url,
        });
    }

    Ok(Some(ws_parsed.to_string()))
}

/// Checks whether unmanaged browser processes are running (outside VCA's managed PID) and builds
/// a clear `BrowserError::NonManagedBrowserRunning` explaining VCA's non-destructive isolation model.
pub fn check_existing_unmanaged_hint(
    browser: BrowserKind,
    profile_dir: Option<&Path>,
) -> Option<BrowserError> {
    let managed_pid = profile_dir
        .and_then(|dir| read_session_metadata(dir).ok().flatten())
        .filter(|meta| meta.browser == browser)
        .map(|meta| meta.pid);

    let running_pids = list_pids_for_browser(browser);
    let unmanaged_count = running_pids
        .into_iter()
        .filter(|pid| managed_pid != Some(*pid))
        .count();

    if unmanaged_count == 0 {
        return None;
    }

    Some(build_non_managed_browser_error(
        browser,
        unmanaged_count,
        profile_dir,
    ))
}

/// Constructs a clear, actionable `BrowserError::NonManagedBrowserRunning` guidance message.
pub fn build_non_managed_browser_error(
    browser: BrowserKind,
    unmanaged_count: usize,
    profile_dir: Option<&Path>,
) -> BrowserError {
    let profile_note = profile_dir
        .map(|p| format!(" at '{}'", p.display()))
        .unwrap_or_default();
    BrowserError::NonManagedBrowserRunning {
        browser_id: browser.app_id().to_string(),
        hint: format!(
            "found {unmanaged_count} running unmanaged {} process(es); VCA uses an isolated managed browser session{profile_note} and will never terminate unrelated browser processes—close conflicting instances or verify the dedicated VCA profile is unlocked",
            browser.display_name(),
        ),
    }
}

fn build_loopback_http_client() -> Result<reqwest::Client, BrowserError> {
    reqwest::Client::builder()
        .no_proxy()
        .user_agent("vca-browser-manager/0.1")
        .build()
        .map_err(|err| BrowserError::ConnectionFailed(format!("HTTP client init failed: {err}")))
}

fn check_token(token: Option<&TaskToken>, op: &str) -> Result<(), BrowserError> {
    if token.is_some_and(TaskToken::is_stale) {
        return Err(BrowserError::Cancelled(format!(
            "stale task token before {op}"
        )));
    }
    Ok(())
}

#[cfg(target_os = "windows")]
fn is_pid_alive_for_browser(pid: u32, browser: BrowserKind) -> bool {
    use windows::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
    use windows::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
        QueryFullProcessImageNameW,
    };
    use windows::core::PWSTR;

    if pid == 0 {
        return false;
    }
    let Ok(handle) = (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }) else {
        return false;
    };

    let mut exit_code: u32 = 0;
    let alive = unsafe { GetExitCodeProcess(handle, &mut exit_code) }.is_ok()
        && exit_code == STILL_ACTIVE.0 as u32;

    let mut matches_browser = false;
    if alive {
        let mut buf = vec![0u16; 1024];
        let mut size = buf.len() as u32;
        if unsafe {
            QueryFullProcessImageNameW(
                handle,
                PROCESS_NAME_WIN32,
                PWSTR(buf.as_mut_ptr()),
                &mut size,
            )
        }
        .is_ok()
        {
            let full = String::from_utf16_lossy(&buf[..size as usize]);
            if let Some(name) = Path::new(&full).file_name().and_then(|n| n.to_str()) {
                matches_browser = browser
                    .process_names()
                    .iter()
                    .any(|expected| name.eq_ignore_ascii_case(expected));
            }
        }
    }

    let _ = unsafe { CloseHandle(handle) };
    alive && matches_browser
}

#[cfg(not(target_os = "windows"))]
fn is_pid_alive_for_browser(_pid: u32, _browser: BrowserKind) -> bool {
    false
}

#[cfg(target_os = "windows")]
fn list_pids_for_browser(browser: BrowserKind) -> Vec<u32> {
    use windows::Win32::System::ProcessStatus::EnumProcesses;

    let mut cap = 1024usize;
    let mut pids = vec![0u32; cap];
    let mut bytes_returned = 0u32;

    for _ in 0..4 {
        let byte_len = (pids.len() * std::mem::size_of::<u32>()) as u32;
        if unsafe { EnumProcesses(pids.as_mut_ptr(), byte_len, &mut bytes_returned) }.is_err() {
            return Vec::new();
        }
        let count = bytes_returned as usize / std::mem::size_of::<u32>();
        if count < pids.len() {
            pids.truncate(count);
            break;
        }
        cap *= 2;
        pids.resize(cap, 0);
    }

    pids.into_iter()
        .filter(|&pid| pid != 0 && is_pid_alive_for_browser(pid, browser))
        .collect()
}

#[cfg(not(target_os = "windows"))]
fn list_pids_for_browser(_browser: BrowserKind) -> Vec<u32> {
    Vec::new()
}

#[cfg(target_os = "windows")]
fn terminate_managed_pid(pid: u32) -> Result<(), BrowserError> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{
        OpenProcess, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, TerminateProcess, WaitForSingleObject,
    };

    let handle = unsafe { OpenProcess(PROCESS_TERMINATE | PROCESS_SYNCHRONIZE, false, pid) }
        .map_err(|err| BrowserError::Io {
            op: "OpenProcess",
            detail: format!("failed to open VCA-managed pid {pid} for shutdown: {err}"),
        })?;
    let term_res = unsafe { TerminateProcess(handle, 0) };
    if term_res.is_ok() {
        let _ = unsafe { WaitForSingleObject(handle, 2_000) };
    }
    let _ = unsafe { CloseHandle(handle) };
    term_res.map_err(|err| BrowserError::Io {
        op: "TerminateProcess",
        detail: format!("failed to terminate VCA-managed pid {pid}: {err}"),
    })
}

#[cfg(not(target_os = "windows"))]
fn terminate_managed_pid(_pid: u32) -> Result<(), BrowserError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser::models::default_automation_profile_dir;
    use crate::execution::cancellation::CancellationController;
    use tempfile::TempDir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener as TokioTcpListener;

    #[test]
    fn builds_strict_loopback_launch_arguments() {
        let profile = PathBuf::from(r"C:\Users\alice\AppData\Local\VCA\browser-profiles\chrome");
        let args = build_launch_args(9333, &profile);

        assert_eq!(
            args,
            vec![
                "--remote-debugging-address=127.0.0.1",
                "--remote-debugging-port=9333",
                r"--user-data-dir=C:\Users\alice\AppData\Local\VCA\browser-profiles\chrome",
                "--no-first-run",
                "--no-default-browser-check",
            ]
        );
    }

    #[test]
    fn rejects_daily_chrome_and_edge_user_data_directories() {
        let dangerous_paths = [
            r"C:\Users\alice\AppData\Local\Google\Chrome\User Data",
            r"C:\Users\alice\AppData\Local\Google\Chrome\User Data\Default",
            r"C:\Users\alice\AppData\Local\Google\Chrome\User Data\Profile 1",
            r"C:\Users\alice\AppData\Local\Google\Chrome SxS\User Data\Default",
            r"C:\Users\alice\AppData\Local\Microsoft\Edge\User Data",
            r"C:\Users\alice\AppData\Local\Microsoft\Edge\User Data\Default",
            r"C:\Users\alice\AppData\Local\VCA\..\..\Local\Google\Chrome\User Data\Default",
            "/home/alice/.config/google-chrome/Default",
            "/Users/alice/Library/Application Support/Google/Chrome/Default",
        ];

        for raw in dangerous_paths {
            let err = validate_automation_profile_dir(BrowserKind::Chrome, Path::new(raw))
                .expect_err(&format!("expected refusal for daily profile '{raw}'"));
            assert!(
                matches!(err, BrowserError::ProfileLockedOrInUse { .. }),
                "expected ProfileLockedOrInUse for '{raw}', got {err:?}"
            );
        }

        if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") {
            let real_daily = PathBuf::from(local_app_data)
                .join("Google")
                .join("Chrome")
                .join("User Data")
                .join("Default");
            assert!(matches!(
                validate_automation_profile_dir(BrowserKind::Chrome, &real_daily),
                Err(BrowserError::ProfileLockedOrInUse { .. })
            ));
        }

        // Dedicated VCA automation profile directory must be accepted.
        let safe_chrome = default_automation_profile_dir(BrowserKind::Chrome);
        assert!(validate_automation_profile_dir(BrowserKind::Chrome, &safe_chrome).is_ok());

        let tmp = TempDir::new().unwrap();
        assert!(validate_automation_profile_dir(BrowserKind::Edge, tmp.path()).is_ok());
    }

    #[test]
    fn refuses_profile_dir_when_path_is_an_existing_file() {
        let tmp = TempDir::new().unwrap();
        let file_path = tmp.path().join("not-a-dir");
        std::fs::write(&file_path, b"occupied").unwrap();

        let err = validate_automation_profile_dir(BrowserKind::Chrome, &file_path)
            .expect_err("file path must not pass as profile_dir");
        assert!(matches!(err, BrowserError::ProfileLockedOrInUse { .. }));
    }

    #[test]
    fn allocates_ephemeral_loopback_port_and_respects_explicit_port() {
        let port = allocate_ephemeral_loopback_port().unwrap();
        assert!(port > 0);
        assert_eq!(allocate_debug_port(Some(9444)).unwrap(), 9444);
        assert!(allocate_debug_port(Some(0)).unwrap() > 0);
        assert!(allocate_debug_port(None).unwrap() > 0);
    }

    #[test]
    fn validates_and_roundtrips_session_metadata_and_devtools_active_port() {
        let tmp = TempDir::new().unwrap();
        let meta = ManagedSessionMetadata {
            pid: 12345,
            debug_port: 9555,
            browser: BrowserKind::Chrome,
            ws_url: "ws://127.0.0.1:9555/devtools/browser/abc-123".to_string(),
        };

        write_session_metadata(tmp.path(), &meta).unwrap();
        let loaded = read_session_metadata(tmp.path()).unwrap().unwrap();
        assert_eq!(loaded, meta);

        // Non-loopback ws_url must be rejected both when writing and parsing.
        let bad_meta = ManagedSessionMetadata {
            pid: 12345,
            debug_port: 9555,
            browser: BrowserKind::Edge,
            ws_url: "ws://192.168.1.10:9555/devtools/browser/evil".to_string(),
        };
        assert!(matches!(
            write_session_metadata(tmp.path(), &bad_meta),
            Err(BrowserError::LoopbackOnlyViolation { .. })
        ));

        let bad_json = serde_json::to_string(&bad_meta).unwrap();
        assert!(matches!(
            parse_session_metadata(&bad_json),
            Err(BrowserError::LoopbackOnlyViolation { .. })
        ));

        // DevToolsActivePort parsing
        std::fs::write(
            tmp.path().join(DEVTOOLS_ACTIVE_PORT_FILE),
            "9555\n/devtools/browser/abc-123\n",
        )
        .unwrap();
        let active = read_devtools_active_port(tmp.path()).unwrap().unwrap();
        assert_eq!(
            active,
            (
                9555,
                "ws://127.0.0.1:9555/devtools/browser/abc-123".to_string()
            )
        );
    }

    #[test]
    fn builds_non_managed_browser_guidance_clearly() {
        let profile = PathBuf::from(r"C:\Users\alice\AppData\Local\VCA\browser-profiles\chrome");
        let err = build_non_managed_browser_error(BrowserKind::Chrome, 3, Some(&profile));
        match err {
            BrowserError::NonManagedBrowserRunning { browser_id, hint } => {
                assert_eq!(browser_id, "chrome");
                assert!(hint.contains("isolated managed browser session"));
                assert!(hint.contains("never terminate unrelated browser processes"));
            }
            other => panic!("expected NonManagedBrowserRunning, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn polls_loopback_json_version_and_validates_websocket_url() {
        let listener = TokioTcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut req_buf = [0u8; 512];
            let _ = socket.read(&mut req_buf).await;

            let body = format!(
                r#"{{"Browser":"Chrome/132.0.0.0","Protocol-Version":"1.3","webSocketDebuggerUrl":"ws://127.0.0.1:{port}/devtools/browser/vca-test"}}"#
            );
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        });

        let client = build_loopback_http_client().unwrap();
        let ws_url = wait_for_cdp_endpoint(&client, port, Duration::from_secs(2), None, None)
            .await
            .unwrap();

        assert_eq!(
            ws_url,
            format!("ws://127.0.0.1:{port}/devtools/browser/vca-test")
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn rejects_non_loopback_ws_url_returned_by_json_version() {
        let listener = TokioTcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut req_buf = [0u8; 512];
            let _ = socket.read(&mut req_buf).await;

            let body = r#"{"Browser":"Chrome/132.0","webSocketDebuggerUrl":"ws://0.0.0.0:9222/devtools/browser/evil"}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        });

        let client = build_loopback_http_client().unwrap();
        let err = wait_for_cdp_endpoint(&client, port, Duration::from_secs(2), None, None)
            .await
            .expect_err("non-loopback ws url must be rejected");
        assert!(matches!(err, BrowserError::LoopbackOnlyViolation { .. }));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn wait_for_cdp_endpoint_honors_stale_task_token() {
        let controller = CancellationController::new();
        let token = controller.begin_task(None);
        controller.cancel_active("user stopped");

        let port = allocate_ephemeral_loopback_port().unwrap();
        let client = build_loopback_http_client().unwrap();
        let err = wait_for_cdp_endpoint(&client, port, Duration::from_secs(2), Some(&token), None)
            .await
            .expect_err("stale token must abort CDP wait immediately");
        assert!(matches!(err, BrowserError::Cancelled(_)));
    }

    #[tokio::test]
    async fn try_reconnect_returns_none_when_metadata_absent_or_non_matching() {
        let tmp = TempDir::new().unwrap();
        let mut cfg = BrowserLaunchConfig::new(BrowserKind::Chrome, None);
        cfg.profile_dir = tmp.path().to_path_buf();

        let mut manager = BrowserManager::new(cfg).unwrap();
        assert!(manager.reconnect_metadata().unwrap().is_none());
        assert!(manager.try_reconnect(None).await.unwrap().is_none());
        assert!(!manager.is_process_alive());
        assert!(matches!(
            manager.poll_exit(),
            Err(BrowserError::ProcessExited { .. })
        ));
    }

    #[tokio::test]
    async fn launch_refuses_daily_profile_without_temp_fallback_and_missing_exe() {
        let mut bad_profile_cfg = BrowserLaunchConfig::new(BrowserKind::Chrome, None);
        bad_profile_cfg.profile_dir =
            PathBuf::from(r"C:\Users\alice\AppData\Local\Google\Chrome\User Data\Default");
        let mut bad_profile_mgr = BrowserManager::new(bad_profile_cfg).unwrap();
        let err = bad_profile_mgr
            .launch(None)
            .await
            .expect_err("daily profile must be refused");
        assert!(matches!(err, BrowserError::ProfileLockedOrInUse { .. }));

        let tmp = TempDir::new().unwrap();
        let mut missing_exe_cfg = BrowserLaunchConfig::new(
            BrowserKind::Edge,
            Some(tmp.path().join("nonexistent-msedge.exe")),
        );
        missing_exe_cfg.profile_dir = tmp.path().join("edge-profile");
        let mut missing_exe_mgr = BrowserManager::new(missing_exe_cfg).unwrap();
        let err = missing_exe_mgr
            .launch(None)
            .await
            .expect_err("missing browser exe must return BrowserExecutableNotFound");
        assert!(matches!(err, BrowserError::BrowserExecutableNotFound(_)));
    }

    #[tokio::test]
    async fn wait_for_cdp_endpoint_and_managed_process_detect_early_exit_and_shutdown() {
        let tmp = TempDir::new().unwrap();
        let mut cfg = BrowserLaunchConfig::new(BrowserKind::Chrome, None);
        cfg.profile_dir = tmp.path().to_path_buf();
        let metadata_path = tmp.path().join(SESSION_METADATA_FILE);

        let port = allocate_ephemeral_loopback_port().unwrap();
        let client = build_loopback_http_client().unwrap();

        #[cfg(target_os = "windows")]
        let mut exited_child = Command::new("cmd")
            .args(["/c", "exit", "7"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        #[cfg(not(target_os = "windows"))]
        let mut exited_child = Command::new("sh")
            .args(["-c", "exit 7"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();

        let _ = exited_child.wait();
        let err = wait_for_cdp_endpoint(
            &client,
            port,
            Duration::from_secs(2),
            None,
            Some(&mut exited_child),
        )
        .await
        .expect_err("exited child must trigger ProcessExited");
        assert!(matches!(
            err,
            BrowserError::ProcessExited { exit_code: Some(7) }
        ));

        let ws_url = format!("ws://127.0.0.1:{port}/devtools/browser/test");
        write_session_metadata(
            tmp.path(),
            &ManagedSessionMetadata {
                pid: exited_child.id(),
                debug_port: port,
                browser: BrowserKind::Chrome,
                ws_url: ws_url.clone(),
            },
        )
        .unwrap();
        assert!(metadata_path.exists());

        let mut proc = ManagedBrowserProcess {
            config: cfg,
            child: Some(exited_child),
            pid: None,
            session: BrowserSession {
                session_id: 1,
                browser: BrowserKind::Chrome,
                pid: None,
                debug_port: port,
                ws_endpoint: ws_url,
                profile_dir: tmp.path().to_path_buf(),
                state: BrowserConnectionState::Disconnected,
                active_tab_id: None,
                managed_by_vca: true,
            },
            metadata_path: metadata_path.clone(),
        };

        assert!(!proc.is_process_alive());
        assert!(matches!(
            proc.poll_exit(),
            Err(BrowserError::ProcessExited { exit_code: Some(7) })
        ));
        proc.shutdown().unwrap();
        assert!(!metadata_path.exists());
        assert_eq!(proc.session().state, BrowserConnectionState::Closed);
    }
}
