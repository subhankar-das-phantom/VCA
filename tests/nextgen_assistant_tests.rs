//! Reliability and regression tests for next-generation VCA assistant workflows.
//! Covers P0 multi-window ambiguity rollback, numbered selection lifecycle, failed focus safety,
//! offline Ollama fallback, disconnected browser honesty, dictation controls, TTS controls and
//! response styles, desktop productivity + undo, routines partial failure, opt-in clipboard
//! history, action history / retry / command catalog, and build metadata.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use vca::automation::application::ApplicationRegistry;
use vca::automation::platform::{
    AutomationError, EditableControlInfo, InteractiveControlInfo, LaunchResult, MonitorInfo,
    PlatformAutomation, PlatformCapabilities, UiAutomationBackend, UiaPatternSupport,
    UiaSearchOptions, WindowInfo, WindowPlacementSnapshot, WindowQuery,
};
use vca::build_info::{app_version, build_date, build_identifier, build_profile, git_commit};
use vca::config::{
    ApplicationsConfig, ResponseStyle, RoutineConfig, RoutineStepConfig, UserPreferences,
    VcaConfig, built_in_app_defaults,
};
use vca::conversation::{
    ClipboardHistoryBuffer, NumberedSelectionList, SelectionCandidate, TaskHistoryStatus,
    context::MAX_CLIPBOARD_HISTORY,
};
use vca::execution::action::{ActionKind, KeyChord, SelectionKind, WindowLayoutOp};
use vca::execution::cancellation::TaskToken;
use vca::intent::parser::built_in_command_catalog;
use vca::intent::{DeterministicParser, ParsedIntent};
use vca::planner::VcaSession;
use vca::reasoning::{
    ReasoningConfig, ReasoningError, ReasoningFuture, ReasoningHealth, ReasoningProvider,
    ReasoningRequest, ReasoningResponse,
};
use vca::speech::{LocalTtsController, TtsBackend, TtsPlaybackState, TtsStatusSnapshot};

#[derive(Debug, Default)]
struct NextGenUiaState {
    editable_hwnds: Vec<isize>,
    focus_hwnd: Option<isize>,
    window_texts: BTreeMap<isize, Vec<String>>,
}

struct NextGenUia {
    state: Arc<Mutex<NextGenUiaState>>,
}

impl NextGenUia {
    fn control_for(&self, hwnd: isize, focused: bool) -> EditableControlInfo {
        EditableControlInfo {
            name: "Text Editor".to_string(),
            automation_id: "NotepadEditor".to_string(),
            control_type: "Document".to_string(),
            class_name: "RichEditD2DPT".to_string(),
            is_enabled: true,
            is_offscreen: false,
            is_keyboard_focusable: true,
            has_keyboard_focus: focused,
            is_read_only: false,
            is_password: false,
            supports_text_or_value: true,
            hwnd,
            pid: 7000 + (hwnd as u32 % 100),
            runtime_id: vec![hwnd as i32, 1],
        }
    }
}

impl UiAutomationBackend for NextGenUia {
    fn discover_editable_controls(
        &self,
        hwnd: isize,
        _options: &UiaSearchOptions,
        _token: Option<&TaskToken>,
    ) -> Result<Vec<EditableControlInfo>, AutomationError> {
        let st = self.state.lock().unwrap();
        if !st.editable_hwnds.contains(&hwnd) {
            return Ok(Vec::new());
        }
        Ok(vec![self.control_for(hwnd, st.focus_hwnd == Some(hwnd))])
    }

    fn focused_control(
        &self,
        hwnd: isize,
        options: &UiaSearchOptions,
        token: Option<&TaskToken>,
    ) -> Result<Option<EditableControlInfo>, AutomationError> {
        Ok(self
            .discover_editable_controls(hwnd, options, token)?
            .into_iter()
            .next())
    }

    fn focus_control(
        &self,
        control: &EditableControlInfo,
        _options: &UiaSearchOptions,
        _token: Option<&TaskToken>,
    ) -> Result<EditableControlInfo, AutomationError> {
        let mut st = self.state.lock().unwrap();
        if st.editable_hwnds.contains(&control.hwnd) {
            st.focus_hwnd = Some(control.hwnd);
            Ok(self.control_for(control.hwnd, true))
        } else {
            Err(AutomationError::WindowNotFound(control.hwnd.to_string()))
        }
    }

    fn discover_interactive_controls(
        &self,
        hwnd: isize,
        options: &UiaSearchOptions,
        token: Option<&TaskToken>,
    ) -> Result<Vec<InteractiveControlInfo>, AutomationError> {
        let editables = self.discover_editable_controls(hwnd, options, token)?;
        Ok(editables
            .into_iter()
            .map(|e| {
                let mut info = InteractiveControlInfo::from_editable(&e);
                info.patterns = UiaPatternSupport {
                    value: true,
                    text: true,
                    keyboard_focus: true,
                    ..UiaPatternSupport::default()
                };
                info
            })
            .collect())
    }

    fn inspect_window_text(
        &self,
        hwnd: isize,
        _max_chars: usize,
        _options: &UiaSearchOptions,
        _token: Option<&TaskToken>,
    ) -> Result<Vec<String>, AutomationError> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .window_texts
            .get(&hwnd)
            .cloned()
            .unwrap_or_default())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PlatformEvent {
    Launch(String),
    Focus(isize),
    TypeText { hwnd: Option<isize>, text: String },
    PressKey { hwnd: Option<isize>, chord: String },
    MinimizeAll,
    SetLayout { hwnd: isize, layout: WindowLayoutOp },
    MoveToMonitor { hwnd: isize, direction: i8 },
    RestorePlacement(WindowPlacementSnapshot),
}

struct NextGenPlatform {
    windows: Mutex<Vec<WindowInfo>>,
    placements: Mutex<BTreeMap<isize, WindowPlacementSnapshot>>,
    monitors: Mutex<Vec<MonitorInfo>>,
    foreground: Mutex<Option<isize>>,
    events: Mutex<Vec<PlatformEvent>>,
    clipboard: Mutex<Option<String>>,
    focus_should_fail: AtomicBool,
    uia_state: Arc<Mutex<NextGenUiaState>>,
    uia: NextGenUia,
}

impl NextGenPlatform {
    fn new() -> Arc<Self> {
        let uia_state = Arc::new(Mutex::new(NextGenUiaState::default()));
        let monitors = vec![
            MonitorInfo {
                index: 0,
                is_primary: true,
                work_left: 0,
                work_top: 0,
                work_right: 1920,
                work_bottom: 1040,
            },
            MonitorInfo {
                index: 1,
                is_primary: false,
                work_left: 1920,
                work_top: 0,
                work_right: 3840,
                work_bottom: 1040,
            },
        ];
        Arc::new(Self {
            windows: Mutex::new(Vec::new()),
            placements: Mutex::new(BTreeMap::new()),
            monitors: Mutex::new(monitors),
            foreground: Mutex::new(None),
            events: Mutex::new(Vec::new()),
            clipboard: Mutex::new(None),
            focus_should_fail: AtomicBool::new(false),
            uia: NextGenUia {
                state: Arc::clone(&uia_state),
            },
            uia_state,
        })
    }

    fn add_window(&self, win: WindowInfo, editable: bool, rect: (i32, i32, i32, i32)) {
        let hwnd = win.hwnd;
        let is_min = win.is_minimized;
        self.windows.lock().unwrap().push(win);
        self.placements.lock().unwrap().insert(
            hwnd,
            WindowPlacementSnapshot {
                hwnd,
                is_minimized: is_min,
                is_maximized: false,
                rect: Some(rect),
            },
        );
        if editable {
            let mut st = self.uia_state.lock().unwrap();
            if !st.editable_hwnds.contains(&hwnd) {
                st.editable_hwnds.push(hwnd);
            }
        }
    }

    fn set_foreground(&self, hwnd: Option<isize>) {
        *self.foreground.lock().unwrap() = hwnd;
        self.uia_state.lock().unwrap().focus_hwnd = hwnd;
    }

    fn set_window_text(&self, hwnd: isize, lines: Vec<String>) {
        self.uia_state
            .lock()
            .unwrap()
            .window_texts
            .insert(hwnd, lines);
    }

    fn remove_window(&self, hwnd: isize) {
        self.windows.lock().unwrap().retain(|w| w.hwnd != hwnd);
        self.uia_state
            .lock()
            .unwrap()
            .editable_hwnds
            .retain(|h| *h != hwnd);
        if *self.foreground.lock().unwrap() == Some(hwnd) {
            self.set_foreground(None);
        }
    }

    fn events(&self) -> Vec<PlatformEvent> {
        self.events.lock().unwrap().clone()
    }

    fn clear_events(&self) {
        self.events.lock().unwrap().clear();
    }

    fn typed_texts(&self) -> Vec<(Option<isize>, String)> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| match e {
                PlatformEvent::TypeText { hwnd, text } => Some((*hwnd, text.clone())),
                _ => None,
            })
            .collect()
    }

    fn pressed_keys(&self) -> Vec<String> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| match e {
                PlatformEvent::PressKey { chord, .. } => Some(chord.clone()),
                _ => None,
            })
            .collect()
    }
}

impl PlatformAutomation for NextGenPlatform {
    fn capabilities(&self) -> PlatformCapabilities {
        PlatformCapabilities {
            platform_name: "mock-nextgen",
            can_launch_apps: true,
            can_enumerate_windows: true,
            can_focus_windows: true,
            can_inject_input: true,
            can_read_accessibility_tree: true,
            can_capture_global_ptt: false,
            notes: "Deterministic nextgen regression test double",
        }
    }

    fn uia_backend(&self) -> Option<&dyn UiAutomationBackend> {
        Some(&self.uia)
    }

    fn launch_application(
        &self,
        executable: &Path,
        _args: &[String],
    ) -> Result<LaunchResult, AutomationError> {
        let exe_str = executable.to_string_lossy().to_string();
        let lower = exe_str.to_ascii_lowercase();
        self.events
            .lock()
            .unwrap()
            .push(PlatformEvent::Launch(exe_str.clone()));
        let proc_name = executable
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("app.exe")
            .to_string();
        let next_hwnd = 9000 + self.windows.lock().unwrap().len() as isize;
        let pid = 8000 + self.windows.lock().unwrap().len() as u32;
        let (title, editable) = if lower.contains("notepad") {
            ("Untitled - Notepad".to_string(), true)
        } else if lower.contains("calc") {
            ("Calculator".to_string(), false)
        } else {
            (proc_name.clone(), false)
        };
        let win = WindowInfo {
            hwnd: next_hwnd,
            pid,
            process_name: proc_name,
            exe_path: Some(executable.to_path_buf()),
            title,
            class_name: "MockClass".to_string(),
            is_visible: true,
            is_minimized: false,
            is_elevated: false,
        };
        self.add_window(win, editable, (100, 100, 900, 700));
        self.set_foreground(Some(next_hwnd));
        Ok(LaunchResult {
            pid: Some(pid),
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
        Ok(self.windows.lock().unwrap().clone())
    }

    fn foreground_window(&self) -> Result<Option<WindowInfo>, AutomationError> {
        let fg = *self.foreground.lock().unwrap();
        Ok(fg.and_then(|h| {
            self.windows
                .lock()
                .unwrap()
                .iter()
                .find(|w| w.hwnd == h)
                .cloned()
        }))
    }

    fn focus_window(&self, hwnd: isize) -> Result<WindowInfo, AutomationError> {
        if self.focus_should_fail.load(Ordering::SeqCst) {
            return Err(AutomationError::FocusVerificationFailed {
                title: format!("hwnd {hwnd}"),
            });
        }
        let wins = self.windows.lock().unwrap();
        let found = wins
            .iter()
            .find(|w| w.hwnd == hwnd)
            .cloned()
            .ok_or_else(|| AutomationError::WindowNotFound(hwnd.to_string()))?;
        drop(wins);
        self.events.lock().unwrap().push(PlatformEvent::Focus(hwnd));
        self.set_foreground(Some(hwnd));
        Ok(found)
    }

    fn close_window(&self, hwnd: isize) -> Result<(), AutomationError> {
        self.remove_window(hwnd);
        Ok(())
    }

    fn type_text(
        &self,
        text: &str,
        expected_target: Option<&WindowQuery>,
    ) -> Result<(), AutomationError> {
        let fg = self
            .foreground_window()?
            .ok_or_else(|| AutomationError::WindowNotFound("no foreground window".into()))?;
        if let Some(q) = expected_target
            && !q.matches(&fg)
        {
            return Err(AutomationError::WrongForegroundWindow {
                expected: q.app_id.clone(),
                actual: fg.process_name,
            });
        }
        self.events.lock().unwrap().push(PlatformEvent::TypeText {
            hwnd: Some(fg.hwnd),
            text: text.to_string(),
        });
        Ok(())
    }

    fn press_key(
        &self,
        chord: &KeyChord,
        expected_target: Option<&WindowQuery>,
    ) -> Result<(), AutomationError> {
        let fg = self
            .foreground_window()?
            .ok_or_else(|| AutomationError::WindowNotFound("no foreground window".into()))?;
        if let Some(q) = expected_target
            && !q.matches(&fg)
        {
            return Err(AutomationError::WrongForegroundWindow {
                expected: q.app_id.clone(),
                actual: fg.process_name,
            });
        }
        self.events.lock().unwrap().push(PlatformEvent::PressKey {
            hwnd: Some(fg.hwnd),
            chord: chord.to_string(),
        });
        Ok(())
    }

    fn set_window_layout(
        &self,
        hwnd: isize,
        layout: WindowLayoutOp,
    ) -> Result<WindowInfo, AutomationError> {
        self.events
            .lock()
            .unwrap()
            .push(PlatformEvent::SetLayout { hwnd, layout });
        let mut wins = self.windows.lock().unwrap();
        let win = wins
            .iter_mut()
            .find(|w| w.hwnd == hwnd)
            .ok_or_else(|| AutomationError::WindowNotFound(hwnd.to_string()))?;
        match layout {
            WindowLayoutOp::Minimize => win.is_minimized = true,
            WindowLayoutOp::Restore | WindowLayoutOp::Maximize => win.is_minimized = false,
            _ => {}
        }
        Ok(win.clone())
    }

    fn enumerate_monitors(&self) -> Result<Vec<MonitorInfo>, AutomationError> {
        Ok(self.monitors.lock().unwrap().clone())
    }

    fn window_placement(
        &self,
        hwnd: isize,
    ) -> Result<Option<WindowPlacementSnapshot>, AutomationError> {
        Ok(self.placements.lock().unwrap().get(&hwnd).cloned())
    }

    fn restore_window_placement(
        &self,
        snap: &WindowPlacementSnapshot,
    ) -> Result<WindowInfo, AutomationError> {
        self.events
            .lock()
            .unwrap()
            .push(PlatformEvent::RestorePlacement(snap.clone()));
        self.placements
            .lock()
            .unwrap()
            .insert(snap.hwnd, snap.clone());
        let mut wins = self.windows.lock().unwrap();
        let win = wins
            .iter_mut()
            .find(|w| w.hwnd == snap.hwnd)
            .ok_or_else(|| AutomationError::WindowNotFound(snap.hwnd.to_string()))?;
        win.is_minimized = snap.is_minimized;
        Ok(win.clone())
    }

    fn move_window_to_monitor(
        &self,
        hwnd: isize,
        direction: i8,
    ) -> Result<WindowInfo, AutomationError> {
        self.events
            .lock()
            .unwrap()
            .push(PlatformEvent::MoveToMonitor { hwnd, direction });
        let mut placements = self.placements.lock().unwrap();
        if let Some(snap) = placements.get_mut(&hwnd) {
            snap.rect = if direction >= 0 {
                Some((2000, 100, 2900, 700))
            } else {
                Some((100, 100, 1000, 700))
            };
        }
        let wins = self.windows.lock().unwrap();
        wins.iter()
            .find(|w| w.hwnd == hwnd)
            .cloned()
            .ok_or_else(|| AutomationError::WindowNotFound(hwnd.to_string()))
    }

    fn minimize_all_windows(&self) -> Result<usize, AutomationError> {
        self.events.lock().unwrap().push(PlatformEvent::MinimizeAll);
        let mut wins = self.windows.lock().unwrap();
        let mut count = 0usize;
        for w in wins.iter_mut() {
            if w.is_visible && !w.is_minimized {
                w.is_minimized = true;
                count += 1;
            }
        }
        Ok(count)
    }

    fn read_clipboard_text(&self, max_chars: usize) -> Result<Option<String>, AutomationError> {
        Ok(self
            .clipboard
            .lock()
            .unwrap()
            .as_ref()
            .map(|s| s.chars().take(max_chars).collect()))
    }

    fn write_clipboard_text(&self, text: &str) -> Result<(), AutomationError> {
        *self.clipboard.lock().unwrap() = Some(text.to_string());
        Ok(())
    }
}

#[derive(Default)]
struct MockTtsBackend {
    spoken: Mutex<Vec<String>>,
    last_rate: Mutex<Option<i32>>,
    last_volume: Mutex<Option<u32>>,
    muted: AtomicBool,
    stops: AtomicUsize,
}

impl TtsBackend for MockTtsBackend {
    fn speak(&self, text: &str) -> Result<(), String> {
        self.spoken.lock().unwrap().push(text.to_string());
        Ok(())
    }

    fn stop(&self) -> Result<(), String> {
        self.stops.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn pause(&self) -> Result<(), String> {
        Ok(())
    }

    fn resume(&self) -> Result<(), String> {
        Ok(())
    }

    fn status(&self) -> TtsStatusSnapshot {
        TtsStatusSnapshot {
            state: TtsPlaybackState::Idle,
            active_chars: 0,
            last_error: None,
            backend_label: "mock-tts".to_string(),
            rate: 0,
            volume: 100,
            muted: self.muted.load(Ordering::Relaxed),
            has_last_spoken: !self.spoken.lock().unwrap().is_empty(),
        }
    }

    fn set_rate(&self, rate: i32) -> Result<(), String> {
        *self.last_rate.lock().unwrap() = Some(rate);
        Ok(())
    }

    fn set_volume(&self, volume: u32) -> Result<(), String> {
        *self.last_volume.lock().unwrap() = Some(volume);
        Ok(())
    }

    fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Relaxed);
    }
}

fn build_registry() -> ApplicationRegistry {
    let cfg = ApplicationsConfig {
        applications: built_in_app_defaults(),
        folders: BTreeMap::new(),
    };
    let mut discovered = BTreeMap::new();
    discovered.insert(
        "notepad".to_string(),
        (
            PathBuf::from(r"C:\MockApps\notepad.exe"),
            "mock".to_string(),
        ),
    );
    discovered.insert(
        "calculator".to_string(),
        (PathBuf::from(r"C:\MockApps\calc.exe"), "mock".to_string()),
    );
    discovered.insert(
        "chrome".to_string(),
        (PathBuf::from(r"C:\MockApps\chrome.exe"), "mock".to_string()),
    );
    discovered.insert(
        "vscode".to_string(),
        (PathBuf::from(r"C:\MockApps\Code.exe"), "mock".to_string()),
    );
    ApplicationRegistry::from_config(&cfg, &discovered)
}

fn notepad_window(hwnd: isize, pid: u32, title: &str) -> WindowInfo {
    WindowInfo {
        hwnd,
        pid,
        process_name: "notepad.exe".to_string(),
        exe_path: Some(PathBuf::from(r"C:\MockApps\notepad.exe")),
        title: title.to_string(),
        class_name: "Notepad".to_string(),
        is_visible: true,
        is_minimized: false,
        is_elevated: false,
    }
}

fn chrome_window(hwnd: isize, pid: u32, title: &str) -> WindowInfo {
    WindowInfo {
        hwnd,
        pid,
        process_name: "chrome.exe".to_string(),
        exe_path: Some(PathBuf::from(r"C:\MockApps\chrome.exe")),
        title: title.to_string(),
        class_name: "Chrome_WidgetWin_1".to_string(),
        is_visible: true,
        is_minimized: false,
        is_elevated: false,
    }
}

#[tokio::test]
async fn multiple_notepad_windows_reject_dictation_until_numbered_selection() {
    let platform = NextGenPlatform::new();
    for i in 1..=4 {
        platform.add_window(
            notepad_window(100 + i, 5000 + i as u32, &format!("Note {i} - Notepad")),
            true,
            (100 * i as i32, 100, 700, 600),
        );
    }
    let chrome = chrome_window(50, 4000, "Docs - Google Chrome");
    platform.add_window(chrome, false, (0, 0, 1200, 900));
    platform.set_foreground(Some(50));

    let mut session = VcaSession::new(
        Arc::clone(&platform),
        VcaConfig::default(),
        build_registry(),
    );

    // Ensure pre-turn context is clean (not Notepad).
    assert!(session.context.active_app.is_none());
    assert!(session.context.active_input_target.is_none());

    // Focusing Notepad with 4 open windows must report ambiguity & populate numbered selection.
    let focus_report = session
        .handle_utterance("Focus Notepad.")
        .await
        .expect("ambiguity returns failed TaskReport");
    assert!(
        focus_report.outcomes.iter().any(|o| !o.is_completed()),
        "expected failed outcome for ambiguous Focus Notepad, got: {focus_report:#?}"
    );
    let last_msg = focus_report
        .outcomes
        .last()
        .unwrap()
        .message
        .to_ascii_lowercase();
    assert!(
        last_msg.contains("multiple"),
        "expected ambiguous window message, got: {last_msg}"
    );

    let sel = session
        .context
        .active_selection
        .as_ref()
        .expect("active_selection must be populated for 4 Notepad windows");
    assert_eq!(sel.kind, SelectionKind::Window);
    assert_eq!(sel.items.len(), 4);

    // P0: target verification failed and active_app/active_input_target must stay rolled back.
    assert!(session.context.last_target_verification_failed);
    assert_ne!(session.context.active_app.as_deref(), Some("notepad"));
    assert!(session.context.active_input_target.is_none());

    // Immediately trying to dictate must be refused with zero text typed.
    let enter_err = session
        .handle_utterance("Type the prompt")
        .await
        .expect_err("EnterDictation must be refused while target verification failed");
    assert!(
        enter_err.to_ascii_lowercase().contains("not verified")
            || enter_err
                .to_ascii_lowercase()
                .contains("verification failed")
    );
    session.state_machine.enter_dictation();
    let dictate_err = session
        .handle_utterance("secret blind dictation text")
        .await
        .expect_err("ordinary dictation text must be refused while unverified");
    assert!(
        dictate_err.to_ascii_lowercase().contains("not verified")
            || dictate_err
                .to_ascii_lowercase()
                .contains("verification failed")
    );
    session.state_machine.exit_dictation();
    assert!(
        platform.typed_texts().is_empty(),
        "zero text must be typed when target is ambiguous/unverified"
    );

    // Show options again lists all 4 Notepad windows.
    let show_rep = session
        .handle_utterance("Show options again.")
        .await
        .expect("show options should succeed");
    let show_msg = &show_rep.outcomes[0].message;
    for i in 1..=4 {
        assert!(
            show_msg.contains(&format!("{i}. Note {i} - Notepad")),
            "expected option {i} in '{show_msg}'"
        );
    }

    // Select window #2 explicitly.
    let select_rep = session
        .handle_utterance("Select two.")
        .await
        .expect("selecting option 2 should succeed");
    assert!(select_rep.outcomes[0].is_completed());
    assert_eq!(platform.foreground_window().unwrap().unwrap().hwnd, 102);
    assert!(!session.context.last_target_verification_failed);
    assert_eq!(
        session
            .context
            .active_input_target
            .as_ref()
            .and_then(|t| t.hwnd_raw),
        Some(102)
    );
    assert!(session.context.active_selection.is_none());

    // Now entering dictation succeeds against verified window #2.
    let dict_rep = session
        .handle_utterance("Type the prompt")
        .await
        .expect("Type the prompt should now succeed on verified window #2");
    assert!(
        dict_rep.outcomes.iter().all(|o| o.is_completed()),
        "expected EnterDictation completed on window #2, got: {dict_rep:#?}"
    );
    assert!(session.state_machine.is_dictating());

    let text_rep = session
        .handle_utterance("Hello verified window two")
        .await
        .expect("dictation text should succeed on verified window #2");
    assert!(text_rep.outcomes.iter().all(|o| o.is_completed()));
    assert_eq!(
        platform.typed_texts(),
        vec![(Some(102), "Hello verified window two".to_string())]
    );
}

#[tokio::test]
async fn numbered_selection_expiration_and_cancel() {
    let platform = NextGenPlatform::new();
    platform.add_window(
        notepad_window(201, 6101, "Alpha - Notepad"),
        true,
        (0, 0, 500, 400),
    );
    platform.add_window(
        notepad_window(202, 6102, "Beta - Notepad"),
        true,
        (100, 0, 600, 400),
    );

    let mut session = VcaSession::new(
        Arc::clone(&platform),
        VcaConfig::default(),
        build_registry(),
    );

    // Expired selection list must refuse "Select one." without focusing any window.
    session.context.active_selection = Some(NumberedSelectionList {
        kind: SelectionKind::Window,
        items: vec![SelectionCandidate {
            index: 1,
            label: "Alpha - Notepad".to_string(),
            hwnd: Some(201),
            pid: Some(6101),
            app_id: Some("notepad".to_string()),
            tab_id: None,
            url: None,
            result_index: None,
        }],
        created_at: Instant::now() - Duration::from_secs(300),
        ttl: Duration::from_secs(60),
        generation: session.cancellation.current_generation(),
    });
    platform.clear_events();

    let err = session
        .handle_utterance("Select one.")
        .await
        .expect_err("expired selection must fail cleanly");
    assert!(err.to_ascii_lowercase().contains("expired"));
    assert!(
        platform.events().is_empty(),
        "must never focus stale window from expired selection"
    );

    // Fresh selection cleared cleanly by "Cancel selection."
    session.context.active_selection = Some(NumberedSelectionList {
        kind: SelectionKind::Window,
        items: vec![SelectionCandidate {
            index: 1,
            label: "Beta - Notepad".to_string(),
            hwnd: Some(202),
            pid: Some(6102),
            app_id: Some("notepad".to_string()),
            tab_id: None,
            url: None,
            result_index: None,
        }],
        created_at: Instant::now(),
        ttl: Duration::from_secs(120),
        generation: session.cancellation.current_generation(),
    });
    session.state_machine.enter_dictation();
    session.state_machine.exit_dictation();

    let cancel_rep = session
        .handle_utterance("Cancel selection.")
        .await
        .expect("cancel selection should succeed");
    assert!(cancel_rep.outcomes[0].is_completed());
    assert!(session.context.active_selection.is_none());
}

#[tokio::test]
async fn failed_focus_never_types_and_preserves_clean_context() {
    let platform = NextGenPlatform::new();
    let mut session = VcaSession::new(
        Arc::clone(&platform),
        VcaConfig::default(),
        build_registry(),
    );

    let open_rep = session
        .handle_utterance("Open Notepad.")
        .await
        .expect("Open Notepad should succeed");
    assert!(open_rep.outcomes.iter().all(|o| o.is_completed()));
    let notepad_hwnd = platform.foreground_window().unwrap().unwrap().hwnd;

    // Target disappears and focus fails.
    platform.remove_window(notepad_hwnd);
    platform.focus_should_fail.store(true, Ordering::SeqCst);
    platform.clear_events();

    let type_result = session.handle_utterance("Type hello.").await;
    match type_result {
        Ok(report) => {
            assert!(
                report.outcomes.iter().any(|o| !o.is_completed()),
                "expected failure when target disappeared, got: {report:#?}"
            );
        }
        Err(msg) => {
            let lower = msg.to_ascii_lowercase();
            assert!(
                lower.contains("not verified")
                    || lower.contains("verification failed")
                    || lower.contains("no matching visible window")
                    || lower.contains("not found"),
                "unexpected error message: {msg}"
            );
        }
    }
    assert!(
        platform.typed_texts().is_empty(),
        "zero keystrokes must be dispatched when target is unverified/gone"
    );
    assert!(
        platform.pressed_keys().is_empty(),
        "zero key presses must be dispatched when target is unverified/gone"
    );
}

#[tokio::test]
async fn deterministic_commands_work_without_ollama_and_summarize_reports_honestly() {
    let platform = NextGenPlatform::new();
    let mut session = VcaSession::new(
        Arc::clone(&platform),
        VcaConfig::default(),
        build_registry(),
    );
    assert!(session.reasoning_provider().is_none());

    // Deterministic command works offline without Ollama.
    let calc_rep = session
        .handle_utterance("Open Calculator.")
        .await
        .expect("Open Calculator must work without Ollama");
    assert!(calc_rep.outcomes.iter().all(|o| o.is_completed()));
    assert!(platform.events().iter().any(|e| match e {
        PlatformEvent::Launch(path) => path.to_ascii_lowercase().contains("calc"),
        _ => false,
    }));

    // Summarize with no extracted content must fail/explain honestly rather than fabricating.
    let sum_res = session.handle_utterance("Summarize this page.").await;
    match sum_res {
        Err(msg) => {
            let lower = msg.to_ascii_lowercase();
            assert!(
                lower.contains("no ")
                    || lower.contains("read")
                    || lower.contains("nothing")
                    || lower.contains("unavailable")
                    || lower.contains("not "),
                "expected honest explanation for missing page content, got: {msg}"
            );
        }
        Ok(report) => {
            assert!(
                report.outcomes.iter().any(|o| !o.is_completed()),
                "must not fabricate a completed summary when nothing was read: {report:#?}"
            );
        }
    }
}

#[tokio::test]
async fn browser_disconnected_gives_honest_failure() {
    let platform = NextGenPlatform::new();
    let mut session = VcaSession::new(
        Arc::clone(&platform),
        VcaConfig::default(),
        build_registry(),
    );
    assert!(session.engine.browser().is_none());

    for utterance in [
        "Open a new tab.",
        "List open tabs.",
        "Next tab.",
        "Go to the top.",
        "Read the next section.",
    ] {
        let res = session.handle_utterance(utterance).await;
        match res {
            Err(msg) => {
                assert!(
                    !msg.trim().is_empty(),
                    "expected honest failure message for '{utterance}'"
                );
            }
            Ok(report) => {
                assert!(
                    report.outcomes.iter().any(|o| !o.is_completed()),
                    "command '{utterance}' must fail honestly when browser is disconnected, got: {report:#?}"
                );
            }
        }
    }
}

#[tokio::test]
async fn dictation_pause_resume_edit_and_ordinary_text_isolation() {
    let platform = NextGenPlatform::new();
    platform.add_window(
        notepad_window(301, 6201, "Draft - Notepad"),
        true,
        (0, 0, 800, 600),
    );
    platform.set_foreground(Some(301));

    let mut session = VcaSession::new(
        Arc::clone(&platform),
        VcaConfig::default(),
        build_registry(),
    );
    session.context.active_app = Some("notepad".to_string());
    session.context.active_input_target = Some(vca::conversation::InputTargetHint {
        app_id: "notepad".to_string(),
        window_title_hint: Some("Draft - Notepad".to_string()),
        hwnd_raw: Some(301),
    });

    // Ordinary words remain literal DictationText in DictationMode.
    for word in ["save", "don't save", "toggle"] {
        let parsed = DeterministicParser::parse_with_dictation(
            word,
            true,
            &session.config.dictation,
            &session.context,
            &session.registry,
            "chrome",
        );
        assert_eq!(
            parsed,
            ParsedIntent::DictationText(word.to_string()),
            "ordinary word '{word}' must stay literal dictation text"
        );
    }

    session.state_machine.enter_dictation();
    assert!(session.state_machine.is_dictating());

    // Edit controls fire real keys while staying in DictationMode.
    let nl = session.handle_utterance("New line").await.unwrap();
    assert!(nl.outcomes[0].is_completed());
    assert!(session.state_machine.is_dictating());

    let np = session.handle_utterance("New paragraph").await.unwrap();
    assert!(np.outcomes[0].is_completed());
    assert!(session.state_machine.is_dictating());

    let dlw = session.handle_utterance("Delete last word").await.unwrap();
    assert!(dlw.outcomes[0].is_completed());
    assert!(session.state_machine.is_dictating());

    let keys = platform.pressed_keys();
    assert!(keys.iter().filter(|k| k.as_str() == "Enter").count() >= 3);
    assert!(
        keys.iter().any(|k| k == "Ctrl+Backspace"),
        "expected Ctrl+Backspace for Delete last word, got: {keys:?}"
    );

    // Pause / Resume dictation toggle state cleanly.
    let pause_rep = session.handle_utterance("Pause dictation").await.unwrap();
    assert!(pause_rep.outcomes[0].is_completed());
    assert!(!session.state_machine.is_dictating());

    let resume_rep = session.handle_utterance("Resume dictation").await.unwrap();
    assert!(resume_rep.outcomes[0].is_completed());
    assert!(session.state_machine.is_dictating());

    // Cancel dictation exits dictation cleanly.
    let cancel_rep = session.handle_utterance("Cancel dictation").await.unwrap();
    assert!(cancel_rep.cancelled);
    assert!(!session.state_machine.is_dictating());
}

#[tokio::test]
async fn tts_controls_and_response_styles_lifecycle() {
    let platform = NextGenPlatform::new();
    let backend = Arc::new(MockTtsBackend::default());
    let tts = Arc::new(LocalTtsController::with_backend(
        Arc::clone(&backend) as Arc<dyn TtsBackend>
    ));
    tts.speak_bounded("Initial spoken response").unwrap();

    let mut session = VcaSession::new(
        Arc::clone(&platform),
        VcaConfig::default(),
        build_registry(),
    );
    session.engine.set_tts(Some(Arc::clone(&tts)));

    assert!(
        session
            .handle_utterance("Speak faster.")
            .await
            .unwrap()
            .outcomes[0]
            .is_completed()
    );
    assert_eq!(tts.status().rate, 1);

    assert!(
        session
            .handle_utterance("Speak slower.")
            .await
            .unwrap()
            .outcomes[0]
            .is_completed()
    );
    assert_eq!(tts.status().rate, 0);

    assert!(
        session
            .handle_utterance("Decrease voice volume.")
            .await
            .unwrap()
            .outcomes[0]
            .is_completed()
    );
    assert_eq!(tts.status().volume, 85);

    assert!(
        session
            .handle_utterance("Increase voice volume.")
            .await
            .unwrap()
            .outcomes[0]
            .is_completed()
    );
    assert_eq!(tts.status().volume, 100);

    assert!(
        session
            .handle_utterance("Be quiet.")
            .await
            .unwrap()
            .outcomes[0]
            .is_completed()
    );
    assert!(tts.is_muted());
    assert_eq!(tts.speak_feedback("suppressed").unwrap(), 0);

    assert!(
        session
            .handle_utterance("Turn voice responses on.")
            .await
            .unwrap()
            .outcomes[0]
            .is_completed()
    );
    assert!(!tts.is_muted());

    let before_repeat = backend.spoken.lock().unwrap().len();
    assert!(
        session
            .handle_utterance("Say that again.")
            .await
            .unwrap()
            .outcomes[0]
            .is_completed()
    );
    assert_eq!(backend.spoken.lock().unwrap().len(), before_repeat + 1);
    assert_eq!(
        backend.spoken.lock().unwrap().last().map(String::as_str),
        Some("Initial spoken response")
    );

    // Response styles update preferences and Silent mutes TTS.
    session.handle_utterance("Brief mode.").await.unwrap();
    assert_eq!(session.preferences.response_style, ResponseStyle::Brief);
    assert!(!tts.is_muted());

    session
        .handle_utterance("Conversational mode.")
        .await
        .unwrap();
    assert_eq!(
        session.preferences.response_style,
        ResponseStyle::Conversational
    );

    session.handle_utterance("Detailed mode.").await.unwrap();
    assert_eq!(session.preferences.response_style, ResponseStyle::Detailed);

    session
        .handle_utterance("Response style silent.")
        .await
        .unwrap();
    assert_eq!(session.preferences.response_style, ResponseStyle::Silent);
    assert!(tts.is_muted());
}

#[tokio::test]
async fn minimize_all_cycle_window_move_monitor_and_undo() {
    let platform = NextGenPlatform::new();
    platform.add_window(
        notepad_window(401, 6301, "Editor - Notepad"),
        true,
        (50, 50, 850, 650),
    );
    platform.add_window(
        chrome_window(402, 6302, "Browser - Google Chrome"),
        false,
        (100, 100, 1100, 800),
    );
    platform.set_foreground(Some(401));

    let mut session = VcaSession::new(
        Arc::clone(&platform),
        VcaConfig::default(),
        build_registry(),
    );

    assert_eq!(platform.enumerate_monitors().unwrap().len(), 2);

    let min_rep = session
        .handle_utterance("Minimize all windows.")
        .await
        .unwrap();
    assert!(min_rep.outcomes[0].is_completed());
    assert!(platform.events().contains(&PlatformEvent::MinimizeAll));

    // Restore visibility flags so cycling & monitor move operate on visible windows.
    for w in platform.windows.lock().unwrap().iter_mut() {
        w.is_minimized = false;
    }
    platform.set_foreground(Some(401));

    let next_rep = session.handle_utterance("Next window.").await.unwrap();
    assert!(next_rep.outcomes[0].is_completed());
    assert_eq!(platform.foreground_window().unwrap().unwrap().hwnd, 402);

    let undo_focus = session
        .handle_utterance("Undo the last action.")
        .await
        .unwrap();
    assert!(undo_focus.outcomes[0].is_completed());
    assert_eq!(platform.foreground_window().unwrap().unwrap().hwnd, 401);

    let prev_rep = session.handle_utterance("Previous window.").await.unwrap();
    assert!(prev_rep.outcomes[0].is_completed());
    assert_eq!(platform.foreground_window().unwrap().unwrap().hwnd, 402);

    // Move window to right monitor records RestoreWindowLayout undo entry.
    platform.clear_events();
    let move_rep = session
        .handle_utterance("Move window to the right monitor.")
        .await
        .unwrap();
    assert!(move_rep.outcomes[0].is_completed());
    assert!(platform.events().contains(&PlatformEvent::MoveToMonitor {
        hwnd: 402,
        direction: 1,
    }));

    let undo_layout = session
        .handle_utterance("Undo the last action.")
        .await
        .unwrap();
    assert!(undo_layout.outcomes[0].is_completed());
    assert!(
        platform
            .events()
            .iter()
            .any(|e| matches!(e, PlatformEvent::RestorePlacement(snap) if snap.hwnd == 402)),
        "expected RestoreWindowLayout to invoke restore_window_placement for hwnd 402"
    );
}

#[tokio::test]
async fn routine_validates_stops_on_failure_and_never_repeats_completed_step() {
    let mut cfg = VcaConfig::default();
    cfg.routines.insert(
        "coding_workspace".to_string(),
        RoutineConfig {
            display_name: "Coding Workspace".to_string(),
            aliases: vec!["coding workspace".to_string()],
            description: "Open notepad and calculator".to_string(),
            steps: vec![
                RoutineStepConfig::OpenApp {
                    app_id: "notepad".to_string(),
                },
                RoutineStepConfig::OpenApp {
                    app_id: "calculator".to_string(),
                },
                RoutineStepConfig::Note {
                    text: "Workspace ready".to_string(),
                },
            ],
        },
    );
    cfg.routines.insert(
        "partial_fail".to_string(),
        RoutineConfig {
            display_name: "Partial Fail".to_string(),
            aliases: vec!["partial fail".to_string()],
            description: "Second app missing".to_string(),
            steps: vec![
                RoutineStepConfig::OpenApp {
                    app_id: "notepad".to_string(),
                },
                RoutineStepConfig::OpenApp {
                    app_id: "nonexistent_app_xyz".to_string(),
                },
                RoutineStepConfig::OpenApp {
                    app_id: "calculator".to_string(),
                },
            ],
        },
    );

    // Invalid routine containing shell marker is rejected by validate().
    let bad_routine = RoutineConfig {
        display_name: "Bad".to_string(),
        aliases: Vec::new(),
        description: "Injected shell".to_string(),
        steps: vec![RoutineStepConfig::OpenApp {
            app_id: "powershell".to_string(),
        }],
    };
    assert!(bad_routine.validate().is_err());

    let bad_marker = RoutineConfig {
        display_name: "Bad Marker".to_string(),
        aliases: Vec::new(),
        description: "cmd.exe /c whoami && calc".to_string(),
        steps: vec![RoutineStepConfig::Note {
            text: "ok".to_string(),
        }],
    };
    assert!(bad_marker.validate().is_err());

    let platform = NextGenPlatform::new();
    let mut session = VcaSession::new(Arc::clone(&platform), cfg, build_registry());

    // Valid routine executes steps in order.
    let ok_rep = session
        .handle_utterance("Run routine coding workspace.")
        .await
        .expect("valid routine should run");
    assert_eq!(ok_rep.outcomes.len(), 3);
    assert!(ok_rep.outcomes.iter().all(|o| o.is_completed()));

    // Failing second step stops dependent step 3 and never repeats step 1.
    platform.clear_events();
    let partial_rep = session
        .handle_utterance("Run routine partial fail.")
        .await
        .expect("partial failure returns TaskReport");
    assert_eq!(partial_rep.outcomes.len(), 2);
    assert!(partial_rep.outcomes[0].is_completed());
    assert!(!partial_rep.outcomes[1].is_completed());

    let launches: Vec<String> = platform
        .events()
        .into_iter()
        .filter_map(|e| match e {
            PlatformEvent::Launch(p) => Some(p.to_ascii_lowercase()),
            _ => None,
        })
        .collect();
    assert_eq!(
        launches.iter().filter(|p| p.contains("notepad")).count(),
        1,
        "completed step 1 (notepad) must never be repeated"
    );
    assert!(
        launches.iter().all(|p| !p.contains("calc")),
        "dependent step 3 (calculator) must not execute after step 2 failure"
    );
}

#[tokio::test]
async fn clipboard_history_disabled_by_default_bounded_case_and_clear() {
    let platform = NextGenPlatform::new();
    let mut session = VcaSession::new(
        Arc::clone(&platform),
        VcaConfig::default(),
        build_registry(),
    );
    assert!(!session.config.general.clipboard_history_enabled);
    assert!(!session.preferences.clipboard_history_enabled);

    // Disabled by default: buffer rejects entries and Show returns error.
    session
        .context
        .clipboard_history
        .push("should not be stored".to_string(), false);
    assert!(session.context.clipboard_history.list().is_empty());
    let show_disabled_err = session
        .handle_utterance("Show clipboard history.")
        .await
        .expect_err("clipboard history must be disabled by default");
    assert!(show_disabled_err.to_ascii_lowercase().contains("disabled"));

    // Enable via preferences.
    let prefs = UserPreferences {
        clipboard_history_enabled: true,
        ..UserPreferences::default()
    };
    session.set_user_preferences(prefs).unwrap();

    // Unit-check boundedness (16) and consecutive dedup directly.
    let mut buf = ClipboardHistoryBuffer::new();
    buf.push("dup".to_string(), true);
    buf.push("dup".to_string(), true);
    assert_eq!(buf.list().len(), 1);
    for i in 0..25 {
        buf.push(format!("item-{i}"), true);
    }
    assert_eq!(buf.list().len(), MAX_CLIPBOARD_HISTORY);
    assert_eq!(MAX_CLIPBOARD_HISTORY, 16);
    assert_eq!(buf.get(1), Some("item-24"));

    // Populate session history + clipboard text and exercise voice commands.
    session
        .context
        .clipboard_history
        .push("First entry".to_string(), true);
    session
        .context
        .clipboard_history
        .push("Second entry".to_string(), true);
    *platform.clipboard.lock().unwrap() = Some("Hello World".to_string());

    let show_rep = session
        .handle_utterance("Show clipboard history.")
        .await
        .unwrap();
    assert!(show_rep.outcomes[0].is_completed());
    assert!(show_rep.outcomes[0].message.contains("2 item(s)"));

    let upper_rep = session
        .handle_utterance("Convert clipboard text to uppercase.")
        .await
        .unwrap();
    assert!(upper_rep.outcomes[0].is_completed());
    assert_eq!(
        platform.clipboard.lock().unwrap().as_deref(),
        Some("HELLO WORLD")
    );

    let lower_rep = session
        .handle_utterance("Convert clipboard text to lowercase.")
        .await
        .unwrap();
    assert!(lower_rep.outcomes[0].is_completed());
    assert_eq!(
        platform.clipboard.lock().unwrap().as_deref(),
        Some("hello world")
    );

    let clear_rep = session
        .handle_utterance("Clear clipboard history.")
        .await
        .unwrap();
    assert!(clear_rep.outcomes[0].is_completed());
    assert!(session.context.clipboard_history.list().is_empty());
}

#[tokio::test]
async fn query_history_retry_guard_and_command_catalog() {
    let platform = NextGenPlatform::new();
    let mut session = VcaSession::new(
        Arc::clone(&platform),
        VcaConfig::default(),
        build_registry(),
    );

    // Retry with no failed action fails cleanly.
    let no_retry_err = session
        .handle_utterance("Retry that")
        .await
        .expect_err("retry with nothing failed should error cleanly");
    assert!(no_retry_err.to_ascii_lowercase().contains("no failed"));

    // Run a command, then inspect "What happened?".
    session
        .context
        .record_action_outcome("Opened Calculator", TaskHistoryStatus::Succeeded);
    let hist_rep = session.handle_utterance("What happened?").await.unwrap();
    assert!(hist_rep.outcomes[0].is_completed());
    assert!(hist_rep.outcomes[0].message.contains("Opened Calculator"));

    // Trigger a real failed Focus Notepad (no Notepad window open).
    let fail_rep = session.handle_utterance("Focus Notepad.").await.unwrap();
    assert!(!fail_rep.outcomes.last().unwrap().is_completed());

    // Add Notepad window, then "Retry that" revalidates and succeeds.
    platform.add_window(
        notepad_window(501, 6401, "Retried - Notepad"),
        true,
        (0, 0, 700, 500),
    );
    let retry_rep = session.handle_utterance("Retry that").await.unwrap();
    assert!(
        retry_rep.outcomes.iter().all(|o| o.is_completed()),
        "retry should succeed once target window exists: {retry_rep:#?}"
    );
    assert_eq!(platform.foreground_window().unwrap().unwrap().hwnd, 501);

    // "What can I say?" stays synchronized with built_in_command_catalog().
    let help_rep = session.handle_utterance("What can I say?").await.unwrap();
    assert!(help_rep.outcomes[0].is_completed());
    let help_text = &help_rep.outcomes[0].message;
    for entry in built_in_command_catalog() {
        assert!(
            help_text.contains(entry.category) && help_text.contains(entry.phrase),
            "help text missing catalog entry {}: {}",
            entry.category,
            entry.phrase
        );
    }
    assert!(matches!(
        DeterministicParser::parse_with_dictation(
            "What can I say?",
            false,
            &session.config.dictation,
            &session.context,
            &session.registry,
            "chrome",
        ),
        ParsedIntent::Actions { ref actions, .. } if matches!(actions.as_slice(), [ActionKind::ShowHelp { .. }])
    ));
}

#[test]
fn build_identifier_is_populated_and_formatted() {
    let id = build_identifier();
    assert!(!id.trim().is_empty());
    assert!(id.starts_with(&format!("v{}", app_version())));
    assert!(id.contains(git_commit()));
    assert!(id.contains(build_profile()));
    assert!(id.contains(build_date()));
    assert_eq!(
        id,
        format!(
            "v{} ({}, {}, {})",
            app_version(),
            git_commit(),
            build_profile(),
            build_date()
        )
    );
}

struct MockSummarizingProvider {
    config: ReasoningConfig,
    calls: Mutex<Vec<(String, String, bool)>>,
    normal_summary: String,
    concise_summary: String,
}

impl MockSummarizingProvider {
    fn new(normal_summary: &str, concise_summary: &str) -> Self {
        Self {
            config: ReasoningConfig {
                enabled: true,
                ..ReasoningConfig::default()
            },
            calls: Mutex::new(Vec::new()),
            normal_summary: normal_summary.to_string(),
            concise_summary: concise_summary.to_string(),
        }
    }
}

impl ReasoningProvider for MockSummarizingProvider {
    fn config(&self) -> &ReasoningConfig {
        &self.config
    }

    fn health(&self) -> ReasoningFuture<'_, ReasoningHealth> {
        Box::pin(async {
            ReasoningHealth {
                available: true,
                ready: true,
                endpoint: Some("http://127.0.0.1:11434".to_string()),
                model_path: None,
                pid: None,
                last_error: None,
            }
        })
    }

    fn warm_up<'a>(
        &'a self,
        _token: &'a TaskToken,
    ) -> ReasoningFuture<'a, Result<(), ReasoningError>> {
        Box::pin(async { Ok(()) })
    }

    fn propose_actions(
        &self,
        _request: ReasoningRequest,
    ) -> ReasoningFuture<'_, Result<ReasoningResponse, ReasoningError>> {
        Box::pin(async {
            Err(ReasoningError::Disabled(
                "action planning unused in summarize test".to_string(),
            ))
        })
    }

    fn summarize_text<'a>(
        &'a self,
        source_label: &'a str,
        sanitized_text: &'a str,
        concise: bool,
        _token: &'a TaskToken,
        _timeout: Duration,
    ) -> ReasoningFuture<'a, Result<String, ReasoningError>> {
        self.calls.lock().unwrap().push((
            source_label.to_string(),
            sanitized_text.to_string(),
            concise,
        ));
        let out = if concise {
            self.concise_summary.clone()
        } else {
            self.normal_summary.clone()
        };
        Box::pin(async move { Ok(out) })
    }

    fn shutdown(&self) -> ReasoningFuture<'_, Result<(), ReasoningError>> {
        Box::pin(async { Ok(()) })
    }
}

#[tokio::test]
async fn summarize_window_and_page_uses_local_llm_without_raw_read_aloud() {
    let platform = NextGenPlatform::new();
    let note_hwnd = 701;
    platform.add_window(
        notepad_window(note_hwnd, 7701, "sprint-plan.txt - Notepad"),
        true,
        (100, 100, 900, 700),
    );
    platform.set_window_text(
        note_hwnd,
        vec![
            "RAW LINE ONE: Quarterly migration checklist for the desktop voice agent.".to_string(),
            "RAW LINE TWO: Audio latency dropped below 120ms after switching ring buffers."
                .to_string(),
            "RAW LINE THREE: UIA focus verification now blocks writes into wrong windows."
                .to_string(),
        ],
    );
    platform.set_foreground(Some(note_hwnd));

    let tts_backend = Arc::new(MockTtsBackend::default());
    let tts = Arc::new(LocalTtsController::with_backend(
        Arc::clone(&tts_backend) as Arc<dyn TtsBackend>
    ));

    let llm_normal = "This note tracks the voice agent migration, noting lower audio latency and stricter UIA focus checks.";
    let llm_concise = "Tracks voice agent migration, audio latency gains, and UIA focus checks.";
    let provider = Arc::new(MockSummarizingProvider::new(llm_normal, llm_concise));

    let mut session = VcaSession::new(
        Arc::clone(&platform),
        VcaConfig::default(),
        build_registry(),
    )
    .with_reasoning(Arc::clone(&provider) as Arc<dyn ReasoningProvider>);
    session.engine.set_tts(Some(tts));

    // 1. "Summarize this window." uses local LLM without speaking raw text aloud.
    let rep = session
        .handle_utterance("Summarize this window.")
        .await
        .expect("summarize window should succeed");
    assert!(rep.outcomes.iter().all(|o| o.is_completed()));

    {
        let calls = provider.calls.lock().unwrap();
        assert_eq!(calls.len(), 1, "summarize_text must be called once");
        assert!(
            calls[0].0.contains("sprint-plan.txt"),
            "source_label should identify window: {}",
            calls[0].0
        );
        assert!(calls[0].1.contains("Quarterly migration checklist"));
        assert!(!calls[0].2, "initial summary must pass concise=false");
    }

    let last_outcome = rep.outcomes.last().expect("expected summary outcome");
    assert!(
        last_outcome.message.starts_with("Summary of "),
        "last outcome must be a summary, got: {}",
        last_outcome.message
    );
    assert!(
        last_outcome.message.contains(llm_normal),
        "last outcome must contain LLM summary, got: {}",
        last_outcome.message
    );
    assert!(
        !last_outcome.message.starts_with("Read "),
        "last outcome must not be raw Read N chars, got: {}",
        last_outcome.message
    );

    let snap = session
        .context
        .last_extracted_content
        .as_ref()
        .expect("last_extracted_content must be stored");
    assert_eq!(snap.summary, llm_normal);
    assert!(
        !snap.important_points.is_empty(),
        "important_points must be preserved for Copy the important points"
    );

    {
        let spoken = tts_backend.spoken.lock().unwrap();
        assert_eq!(
            spoken.len(),
            1,
            "only the concise LLM summary should be spoken aloud, got: {spoken:?}"
        );
        assert_eq!(spoken[0], llm_normal);
        assert!(
            !spoken[0].contains("RAW LINE ONE"),
            "raw window text must NOT be spoken during summarization"
        );
    }

    // 2. "Make it shorter." calls summarize_text with concise=true and returns shorter summary.
    let short_rep = session
        .handle_utterance("Make it shorter.")
        .await
        .expect("shorten summary should succeed");
    assert!(short_rep.outcomes.iter().all(|o| o.is_completed()));
    {
        let calls = provider.calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert!(calls[1].2, "Make it shorter must pass concise=true");
    }
    let short_last = short_rep.outcomes.last().expect("expected short outcome");
    assert!(
        short_last.message.contains(llm_concise),
        "short outcome must contain concise LLM summary, got: {}",
        short_last.message
    );
    assert!(
        llm_concise.len() < llm_normal.len(),
        "test invariant: concise summary shorter than normal summary"
    );
    assert_eq!(
        session
            .context
            .last_extracted_content
            .as_ref()
            .unwrap()
            .summary,
        llm_concise
    );
    {
        let spoken = tts_backend.spoken.lock().unwrap();
        assert_eq!(spoken.len(), 2);
        assert_eq!(spoken[1], llm_concise);
    }

    // 3. "Read the active window." still reads raw window text aloud as before!
    let read_rep = session
        .handle_utterance("Read the active window.")
        .await
        .expect("read active window should succeed");
    assert!(read_rep.outcomes.iter().all(|o| o.is_completed()));
    assert_eq!(
        provider.calls.lock().unwrap().len(),
        2,
        "Read the active window must not call summarize_text"
    );
    {
        let spoken = tts_backend.spoken.lock().unwrap();
        assert_eq!(spoken.len(), 3, "expected raw read-aloud TTS entry");
        assert!(
            spoken[2].contains("RAW LINE ONE"),
            "Read the active window must still speak raw window text, got: {}",
            spoken[2]
        );
    }
}

#[tokio::test]
async fn multi_window_write_populates_numbered_selection_for_select_two() {
    let platform = NextGenPlatform::new();
    platform.add_window(
        notepad_window(801, 8801, "Untitled - Notepad"),
        true,
        (0, 0, 600, 500),
    );
    platform.add_window(
        notepad_window(802, 8802, "*VCA notes - Notepad"),
        true,
        (100, 100, 700, 600),
    );
    platform.add_window(
        notepad_window(803, 8803, "Scratch - Notepad"),
        true,
        (200, 200, 800, 700),
    );
    platform.set_foreground(Some(801));

    let mut session = VcaSession::new(
        Arc::clone(&platform),
        VcaConfig::default(),
        build_registry(),
    );
    session.context.active_app = Some("notepad".to_string());

    let err = session
        .handle_utterance("Write in it, hello from test")
        .await
        .expect_err("3 open Notepad windows without pinned hwnd must ask numbered clarification");
    assert!(
        err.contains("1. ") && err.contains("2. ") && err.contains("3. "),
        "clarification must number all windows, got: {err}"
    );
    assert!(
        err.contains("select 1"),
        "clarification must instruct 'select 1', got: {err}"
    );

    let sel = session
        .context
        .active_selection
        .as_ref()
        .expect("active_selection must be populated");
    assert_eq!(sel.kind, SelectionKind::Window);
    assert_eq!(sel.items.len(), 3);
    assert_eq!(sel.items[1].hwnd, Some(802));
    assert!(session.context.last_target_verification_failed);
    assert!(
        platform.typed_texts().is_empty(),
        "must not type into any window while ambiguous"
    );

    // "Select two." immediately focuses window #2 cleanly.
    let sel_rep = session
        .handle_utterance("Select two.")
        .await
        .expect("Select two. should succeed");
    assert!(
        sel_rep.outcomes.iter().all(|o| o.is_completed()),
        "Select two. outcomes should complete: {sel_rep:#?}"
    );
    assert_eq!(
        platform.foreground_window().unwrap().unwrap().hwnd,
        802,
        "Select two. must focus window #2"
    );
}
