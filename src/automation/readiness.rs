use crate::automation::platform::{AutomationError, PlatformAutomation, WindowInfo, WindowQuery};
use crate::automation::windows::window::verify_window_identity;
use crate::execution::cancellation::TaskToken;
use std::time::{Duration, Instant};

/// Result of waiting for a target window/process to become ready and optionally focused.
#[derive(Debug, Clone)]
pub struct ReadinessVerification {
    pub window: WindowInfo,
    pub focus_verified: bool,
    pub elapsed_ms: f64,
}

/// Asynchronous bounded readiness waiter, focus verifier, and process-identity checker.
pub struct WindowReadinessTracker;

impl WindowReadinessTracker {
    /// Waits for a visible, identity-verified window matching `query` within `timeout_ms`
    /// while checking `token` before every poll and sleep.
    pub async fn wait_for_ready<P: PlatformAutomation>(
        platform: &P,
        query: &WindowQuery,
        timeout_ms: u64,
        poll_interval_ms: u64,
        token: &TaskToken,
    ) -> Result<ReadinessVerification, AutomationError> {
        let (window, _effective_query, started_at) =
            wait_for_candidate(platform, query, timeout_ms, poll_interval_ms, token).await?;

        Ok(ReadinessVerification {
            window,
            focus_verified: false,
            elapsed_ms: started_at.elapsed().as_secs_f64() * 1000.0,
        })
    }

    /// Waits for a matching window to become ready, restores/focuses it, and verifies that the
    /// live `foreground_window()` matches both `query` and process identity before reporting
    /// `focus_verified: true`.
    pub async fn wait_for_ready_and_focus<P: PlatformAutomation>(
        platform: &P,
        query: &WindowQuery,
        timeout_ms: u64,
        poll_interval_ms: u64,
        token: &TaskToken,
    ) -> Result<ReadinessVerification, AutomationError> {
        let (candidate, effective_query, started_at) =
            wait_for_candidate(platform, query, timeout_ms, poll_interval_ms, token).await?;

        ensure_not_stale(token, "window readiness wait cancelled before focus")?;
        let focused = platform.focus_window(candidate.hwnd)?;
        verify_window_identity(&focused, &effective_query)?;

        ensure_not_stale(
            token,
            "window readiness wait cancelled before foreground verification",
        )?;
        let actual_fg = platform.foreground_window()?.ok_or_else(|| {
            AutomationError::FocusVerificationFailed {
                title: window_label(&focused),
            }
        })?;

        if actual_fg.is_minimized {
            return Err(AutomationError::FocusVerificationFailed {
                title: format!("{} (window remained minimized)", window_label(&actual_fg)),
            });
        }

        verify_window_identity(&actual_fg, &effective_query)?;

        if actual_fg.hwnd != focused.hwnd && (actual_fg.pid == 0 || actual_fg.pid != focused.pid) {
            return Err(AutomationError::WrongForegroundWindow {
                expected: format!(
                    "{} (hwnd {}, pid {})",
                    window_label(&focused),
                    focused.hwnd,
                    focused.pid
                ),
                actual: format!(
                    "{} (hwnd {}, pid {})",
                    window_label(&actual_fg),
                    actual_fg.hwnd,
                    actual_fg.pid
                ),
            });
        }

        Ok(ReadinessVerification {
            window: actual_fg,
            focus_verified: true,
            elapsed_ms: started_at.elapsed().as_secs_f64() * 1000.0,
        })
    }
}

async fn wait_for_candidate<P: PlatformAutomation>(
    platform: &P,
    query: &WindowQuery,
    timeout_ms: u64,
    poll_interval_ms: u64,
    token: &TaskToken,
) -> Result<(WindowInfo, WindowQuery, Instant), AutomationError> {
    let started_at = Instant::now();
    let deadline = started_at + Duration::from_millis(timeout_ms.max(1));
    let poll = Duration::from_millis(poll_interval_ms.max(10));

    loop {
        ensure_not_stale(token, "window readiness wait cancelled")?;

        if let Some((window, effective_query)) = find_candidate_window(platform, query)? {
            return Ok((window, effective_query, started_at));
        }

        let now = Instant::now();
        if now >= deadline {
            return Err(AutomationError::WaitTimeout {
                target: query.app_id.clone(),
                timeout_ms,
            });
        }

        ensure_not_stale(token, "window readiness wait cancelled")?;
        let sleep_dur = (deadline - now).min(poll);
        tokio::select! {
            _ = token.cancelled() => {
                return Err(AutomationError::UiaCancelled(
                    "window readiness wait interrupted".to_string(),
                ));
            }
            _ = tokio::time::sleep(sleep_dur) => {}
        }
    }
}

fn ensure_not_stale(token: &TaskToken, message: &str) -> Result<(), AutomationError> {
    if token.is_stale() {
        return Err(AutomationError::UiaCancelled(message.to_string()));
    }
    Ok(())
}

/// Finds the best visible candidate window, preferring an exact `query.pid` match when known
/// and falling back to `query.process_names` for multi-process or single-instance applications.
fn find_candidate_window<P: PlatformAutomation>(
    platform: &P,
    query: &WindowQuery,
) -> Result<Option<(WindowInfo, WindowQuery)>, AutomationError> {
    let windows = platform.enumerate_windows()?;

    if let Some(win) = pick_verified_candidate(&windows, query)? {
        return Ok(Some((win, query.clone())));
    }

    if query.pid.is_some() && !query.process_names.is_empty() {
        let fallback_query = WindowQuery {
            pid: None,
            ..query.clone()
        };
        if let Some(win) = pick_verified_candidate(&windows, &fallback_query)? {
            return Ok(Some((win, fallback_query)));
        }
    }

    Ok(None)
}

fn pick_verified_candidate(
    windows: &[WindowInfo],
    query: &WindowQuery,
) -> Result<Option<WindowInfo>, AutomationError> {
    let mut candidates: Vec<&WindowInfo> = windows
        .iter()
        .filter(|w| matches_query_strict(w, query))
        .collect();
    candidates.sort_by_key(|w| (w.title.trim().is_empty(), w.is_minimized));

    for candidate in candidates {
        match verify_window_identity(candidate, query) {
            Ok(()) => return Ok(Some(candidate.clone())),
            Err(err @ AutomationError::ElevatedTargetBlocked { .. }) => return Err(err),
            Err(_) => continue,
        }
    }

    Ok(None)
}

fn matches_query_strict(win: &WindowInfo, query: &WindowQuery) -> bool {
    if !win.is_visible {
        return false;
    }

    if let Some(expected_pid) = query.pid
        && win.pid != expected_pid
    {
        return false;
    }

    if !query.process_names.is_empty() {
        return !win.process_name.trim().is_empty()
            && query
                .process_names
                .iter()
                .any(|p| p.eq_ignore_ascii_case(&win.process_name));
    }

    if query.pid.is_some() {
        return true;
    }

    let title_lower = win.title.to_ascii_lowercase();
    !win.title.trim().is_empty()
        && query
            .title_contains
            .iter()
            .any(|t| title_lower.contains(&t.to_ascii_lowercase()))
}

fn window_label(win: &WindowInfo) -> String {
    if !win.title.trim().is_empty() {
        win.title.clone()
    } else if !win.process_name.trim().is_empty() {
        win.process_name.clone()
    } else {
        format!("HWND {}", win.hwnd)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::automation::platform::{LaunchResult, PlatformCapabilities};
    use crate::automation::windows::window::is_current_process_elevated;
    use crate::execution::action::KeyChord;
    use crate::execution::cancellation::CancellationController;
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Debug)]
    enum FocusBehavior {
        ActivateTarget,
        RefuseFocusLock,
        StealForeground(WindowInfo),
        ClearForeground,
        KeepMinimized,
    }

    struct MockPlatform {
        windows: Mutex<Vec<WindowInfo>>,
        foreground: Mutex<Option<WindowInfo>>,
        focus_behavior: Mutex<FocusBehavior>,
        enumerate_calls: AtomicUsize,
        spawn_on_poll: Option<(usize, WindowInfo)>,
    }

    impl MockPlatform {
        fn new(initial_windows: Vec<WindowInfo>, initial_fg: Option<WindowInfo>) -> Self {
            Self {
                windows: Mutex::new(initial_windows),
                foreground: Mutex::new(initial_fg),
                focus_behavior: Mutex::new(FocusBehavior::ActivateTarget),
                enumerate_calls: AtomicUsize::new(0),
                spawn_on_poll: None,
            }
        }

        fn with_delayed_spawn(mut self, spawn_at_poll: usize, window: WindowInfo) -> Self {
            self.spawn_on_poll = Some((spawn_at_poll, window));
            self
        }

        fn with_focus_behavior(self, behavior: FocusBehavior) -> Self {
            *self.focus_behavior.lock().unwrap() = behavior;
            self
        }

        fn poll_count(&self) -> usize {
            self.enumerate_calls.load(Ordering::Acquire)
        }
    }

    impl PlatformAutomation for MockPlatform {
        fn capabilities(&self) -> PlatformCapabilities {
            PlatformCapabilities {
                platform_name: "mock-win32",
                can_launch_apps: true,
                can_enumerate_windows: true,
                can_focus_windows: true,
                can_inject_input: true,
                can_read_accessibility_tree: false,
                can_capture_global_ptt: false,
                notes: "unit test mock",
            }
        }

        fn launch_application(
            &self,
            executable: &Path,
            _args: &[String],
        ) -> Result<LaunchResult, AutomationError> {
            Ok(LaunchResult {
                pid: Some(1000),
                launched_target: executable.to_path_buf(),
            })
        }

        fn open_folder(&self, _path: &Path) -> Result<(), AutomationError> {
            Ok(())
        }

        fn open_file(&self, _path: &Path) -> Result<(), AutomationError> {
            Ok(())
        }

        fn enumerate_windows(&self) -> Result<Vec<WindowInfo>, AutomationError> {
            let poll = self.enumerate_calls.fetch_add(1, Ordering::AcqRel) + 1;
            let mut guard = self.windows.lock().unwrap();
            if let Some((spawn_poll, ref win)) = self.spawn_on_poll
                && poll >= spawn_poll
                && !guard.iter().any(|existing| existing.hwnd == win.hwnd)
            {
                guard.push(win.clone());
            }
            Ok(guard.clone())
        }

        fn foreground_window(&self) -> Result<Option<WindowInfo>, AutomationError> {
            Ok(self.foreground.lock().unwrap().clone())
        }

        fn focus_window(&self, hwnd: isize) -> Result<WindowInfo, AutomationError> {
            let target = {
                let mut windows = self.windows.lock().unwrap();
                let found = windows
                    .iter_mut()
                    .find(|w| w.hwnd == hwnd)
                    .ok_or_else(|| AutomationError::WindowNotFound(format!("HWND {hwnd}")))?;
                found.clone()
            };

            let behavior = self.focus_behavior.lock().unwrap();
            match &*behavior {
                FocusBehavior::ActivateTarget => {
                    let mut restored = target;
                    restored.is_minimized = false;
                    {
                        let mut windows = self.windows.lock().unwrap();
                        if let Some(slot) = windows.iter_mut().find(|w| w.hwnd == hwnd) {
                            slot.is_minimized = false;
                        }
                    }
                    *self.foreground.lock().unwrap() = Some(restored.clone());
                    Ok(restored)
                }
                FocusBehavior::RefuseFocusLock => Err(AutomationError::FocusVerificationFailed {
                    title: target.title,
                }),
                FocusBehavior::StealForeground(thief) => {
                    *self.foreground.lock().unwrap() = Some(thief.clone());
                    Ok(target)
                }
                FocusBehavior::ClearForeground => {
                    *self.foreground.lock().unwrap() = None;
                    Ok(target)
                }
                FocusBehavior::KeepMinimized => {
                    *self.foreground.lock().unwrap() = Some(target.clone());
                    Ok(target)
                }
            }
        }

        fn close_window(&self, _hwnd: isize) -> Result<(), AutomationError> {
            Ok(())
        }

        fn type_text(
            &self,
            _text: &str,
            _expected_target: Option<&WindowQuery>,
        ) -> Result<(), AutomationError> {
            Ok(())
        }

        fn press_key(
            &self,
            _chord: &KeyChord,
            _expected_target: Option<&WindowQuery>,
        ) -> Result<(), AutomationError> {
            Ok(())
        }
    }

    fn make_window(hwnd: isize, pid: u32, proc_name: &str, title: &str) -> WindowInfo {
        WindowInfo {
            hwnd,
            pid,
            process_name: proc_name.to_string(),
            exe_path: Some(PathBuf::from(format!(r"C:\Apps\{proc_name}"))),
            title: title.to_string(),
            class_name: "MockClass".to_string(),
            is_visible: true,
            is_minimized: false,
            is_elevated: false,
        }
    }

    fn notepad_query(pid: Option<u32>) -> WindowQuery {
        WindowQuery {
            app_id: "notepad".to_string(),
            process_names: vec!["notepad.exe".to_string()],
            title_contains: vec!["Notepad".to_string()],
            pid,
        }
    }

    #[tokio::test]
    async fn wait_for_ready_succeeds_once_window_spawns_after_delay() {
        let target = make_window(101, 5001, "notepad.exe", "Untitled - Notepad");
        let platform = MockPlatform::new(vec![], None).with_delayed_spawn(3, target.clone());
        let cancel = CancellationController::new();
        let token = cancel.begin_task(None);

        let verification = WindowReadinessTracker::wait_for_ready(
            &platform,
            &notepad_query(Some(5001)),
            500,
            10,
            &token,
        )
        .await
        .expect("delayed window spawn should succeed");

        assert_eq!(verification.window.hwnd, 101);
        assert_eq!(verification.window.pid, 5001);
        assert!(!verification.focus_verified);
        assert!(platform.poll_count() >= 3);
    }

    #[tokio::test]
    async fn wait_for_ready_and_focus_restores_and_verifies_foreground_after_delay() {
        let mut target = make_window(202, 6001, "notepad.exe", "Notes - Notepad");
        target.is_minimized = true;
        let unrelated = make_window(10, 100, "explorer.exe", "Desktop");
        let platform = MockPlatform::new(vec![unrelated.clone()], Some(unrelated))
            .with_delayed_spawn(3, target);
        let cancel = CancellationController::new();
        let token = cancel.begin_task(None);

        let verification = WindowReadinessTracker::wait_for_ready_and_focus(
            &platform,
            &notepad_query(Some(6001)),
            500,
            10,
            &token,
        )
        .await
        .expect("readiness and focus should verify once spawned");

        assert_eq!(verification.window.hwnd, 202);
        assert!(verification.focus_verified);
        assert!(!verification.window.is_minimized);
        assert!(verification.elapsed_ms >= 0.0);
    }

    #[tokio::test]
    async fn pid_matching_prefers_exact_pid_and_falls_back_to_process_names() {
        let older_instance = make_window(11, 2001, "notepad.exe", "Old - Notepad");
        let launched_instance = make_window(22, 2002, "notepad.exe", "New - Notepad");
        let platform = MockPlatform::new(vec![older_instance, launched_instance], None);
        let cancel = CancellationController::new();
        let token = cancel.begin_task(None);

        let exact = WindowReadinessTracker::wait_for_ready_and_focus(
            &platform,
            &notepad_query(Some(2002)),
            200,
            10,
            &token,
        )
        .await
        .expect("exact PID should be preferred over older instance");
        assert_eq!(exact.window.pid, 2002);
        assert!(exact.focus_verified);

        // Launcher PID 9999 exited and delegated to existing single-instance PID 2001.
        let fallback = WindowReadinessTracker::wait_for_ready_and_focus(
            &platform,
            &notepad_query(Some(9999)),
            200,
            10,
            &token,
        )
        .await
        .expect("should fall back to process_names when launcher PID has no window");
        assert_eq!(fallback.window.pid, 2001);
        assert!(fallback.focus_verified);
    }

    #[tokio::test]
    async fn rejected_focus_and_stolen_foreground_never_report_focus_verified() {
        let target = make_window(301, 7001, "notepad.exe", "Untitled - Notepad");
        let cancel = CancellationController::new();
        let token = cancel.begin_task(None);

        let refused_platform = MockPlatform::new(vec![target.clone()], None)
            .with_focus_behavior(FocusBehavior::RefuseFocusLock);
        let err = WindowReadinessTracker::wait_for_ready_and_focus(
            &refused_platform,
            &notepad_query(Some(7001)),
            200,
            10,
            &token,
        )
        .await
        .unwrap_err();
        assert!(matches!(
            err,
            AutomationError::FocusVerificationFailed { .. }
        ));

        let thief = make_window(999, 8888, "powershell.exe", "Administrator: PowerShell");
        let stolen_platform = MockPlatform::new(vec![target.clone()], None)
            .with_focus_behavior(FocusBehavior::StealForeground(thief));
        let err = WindowReadinessTracker::wait_for_ready_and_focus(
            &stolen_platform,
            &notepad_query(Some(7001)),
            200,
            10,
            &token,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, AutomationError::WrongForegroundWindow { .. }));

        let empty_fg_platform = MockPlatform::new(vec![target.clone()], None)
            .with_focus_behavior(FocusBehavior::ClearForeground);
        let err = WindowReadinessTracker::wait_for_ready_and_focus(
            &empty_fg_platform,
            &notepad_query(Some(7001)),
            200,
            10,
            &token,
        )
        .await
        .unwrap_err();
        assert!(matches!(
            err,
            AutomationError::FocusVerificationFailed { .. }
        ));

        let mut minimized_target = target;
        minimized_target.is_minimized = true;
        let minimized_platform = MockPlatform::new(vec![minimized_target], None)
            .with_focus_behavior(FocusBehavior::KeepMinimized);
        let err = WindowReadinessTracker::wait_for_ready_and_focus(
            &minimized_platform,
            &notepad_query(Some(7001)),
            200,
            10,
            &token,
        )
        .await
        .unwrap_err();
        assert!(matches!(
            err,
            AutomationError::FocusVerificationFailed { .. }
        ));
    }

    #[tokio::test]
    async fn process_identity_mismatch_never_succeeds() {
        let mut spoofed = make_window(401, 7002, "notepad.exe", "Untitled - Notepad");
        spoofed.exe_path = Some(PathBuf::from(r"C:\Temp\evil.exe"));
        let platform = MockPlatform::new(vec![spoofed], None);
        let cancel = CancellationController::new();
        let token = cancel.begin_task(None);

        let err = WindowReadinessTracker::wait_for_ready_and_focus(
            &platform,
            &notepad_query(Some(7002)),
            60,
            10,
            &token,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, AutomationError::WaitTimeout { .. }));

        // Also verify foreground identity mismatch when foreground window shares PID/name
        // but has inconsistent exe_path.
        let valid_target = make_window(402, 7003, "notepad.exe", "Untitled - Notepad");
        let mut mismatched_fg = valid_target.clone();
        mismatched_fg.exe_path = Some(PathBuf::from(r"C:\Temp\other.exe"));
        let fg_mismatch_platform = MockPlatform::new(vec![valid_target], None)
            .with_focus_behavior(FocusBehavior::StealForeground(mismatched_fg));
        let err = WindowReadinessTracker::wait_for_ready_and_focus(
            &fg_mismatch_platform,
            &notepad_query(Some(7003)),
            200,
            10,
            &token,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, AutomationError::WrongForegroundWindow { .. }));

        if !is_current_process_elevated() {
            let mut elevated_target = make_window(403, 7004, "notepad.exe", "Admin - Notepad");
            elevated_target.is_elevated = true;
            let elevated_platform = MockPlatform::new(vec![elevated_target], None);
            let err = WindowReadinessTracker::wait_for_ready_and_focus(
                &elevated_platform,
                &notepad_query(Some(7004)),
                200,
                10,
                &token,
            )
            .await
            .unwrap_err();
            assert!(matches!(err, AutomationError::ElevatedTargetBlocked { .. }));
        }
    }

    #[tokio::test]
    async fn cancellation_via_task_token_aborts_immediately() {
        let platform = std::sync::Arc::new(MockPlatform::new(vec![], None));
        let cancel = CancellationController::new();
        let stale_token = cancel.begin_task(None);
        cancel.cancel_active("user said stop");

        let err = WindowReadinessTracker::wait_for_ready_and_focus(
            platform.as_ref(),
            &notepad_query(None),
            2000,
            20,
            &stale_token,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, AutomationError::UiaCancelled(_)));
        assert_eq!(platform.poll_count(), 0);

        let active_token = cancel.begin_task(None);
        let cancel_clone = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(25)).await;
            cancel_clone.cancel_active("superseded");
        });

        let started = Instant::now();
        let err = WindowReadinessTracker::wait_for_ready_and_focus(
            platform.as_ref(),
            &notepad_query(None),
            5000,
            20,
            &active_token,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, AutomationError::UiaCancelled(_)));
        assert!(started.elapsed() < Duration::from_millis(500));
    }

    #[tokio::test]
    async fn bounded_timeout_returns_wait_timeout_cleanly() {
        let unrelated = make_window(501, 111, "explorer.exe", "File Explorer");
        let platform = MockPlatform::new(vec![unrelated], None);
        let cancel = CancellationController::new();
        let token = cancel.begin_task(None);

        let err = WindowReadinessTracker::wait_for_ready_and_focus(
            &platform,
            &notepad_query(Some(9999)),
            45,
            10,
            &token,
        )
        .await
        .unwrap_err();

        match err {
            AutomationError::WaitTimeout { target, timeout_ms } => {
                assert_eq!(target, "notepad");
                assert_eq!(timeout_ms, 45);
            }
            other => panic!("expected WaitTimeout, got {other:?}"),
        }
    }
}
