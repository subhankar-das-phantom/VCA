#![allow(dead_code)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use vca::automation::application::ApplicationRegistry;
use vca::automation::platform::{
    AutomationError, LaunchResult, PlatformAutomation, PlatformCapabilities, WindowInfo,
    WindowQuery,
};
use vca::config::{ApplicationsConfig, FolderConfigEntry, VcaConfig, built_in_app_defaults};
use vca::execution::action::KeyChord;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordedCall {
    Launch { exe: PathBuf, args: Vec<String> },
    OpenFolder(PathBuf),
    OpenFile(PathBuf),
    FocusWindow(isize),
    CloseWindow(isize),
    TypeText(String),
    PressKey(String),
}

/// Deterministic in-memory mock of `PlatformAutomation` for side-effect-free tests.
#[derive(Debug, Default)]
pub struct MockPlatform {
    pub calls: Mutex<Vec<RecordedCall>>,
    pub windows: Mutex<Vec<WindowInfo>>,
    pub foreground: Mutex<Option<WindowInfo>>,
}

impl MockPlatform {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn add_window(&self, win: WindowInfo) {
        self.windows.lock().unwrap().push(win.clone());
        *self.foreground.lock().unwrap() = Some(win);
    }

    pub fn take_calls(&self) -> Vec<RecordedCall> {
        std::mem::take(&mut *self.calls.lock().unwrap())
    }

    pub fn calls_snapshot(&self) -> Vec<RecordedCall> {
        self.calls.lock().unwrap().clone()
    }
}

impl PlatformAutomation for MockPlatform {
    fn capabilities(&self) -> PlatformCapabilities {
        PlatformCapabilities {
            platform_name: "mock-test",
            can_launch_apps: true,
            can_enumerate_windows: true,
            can_focus_windows: true,
            can_inject_input: true,
            can_read_accessibility_tree: true,
            can_capture_global_ptt: true,
            notes: "In-memory test mock",
        }
    }
    fn launch_application(
        &self,
        executable: &Path,
        args: &[String],
    ) -> Result<LaunchResult, AutomationError> {
        self.calls.lock().unwrap().push(RecordedCall::Launch {
            exe: executable.to_path_buf(),
            args: args.to_vec(),
        });

        // Simulate window appearing when an app is launched in mock mode.
        let proc_name = executable
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("mock.exe")
            .to_string();
        let win = WindowInfo {
            hwnd: 1000 + self.windows.lock().unwrap().len() as isize,
            pid: 4200,
            process_name: proc_name.clone(),
            exe_path: Some(executable.to_path_buf()),
            title: proc_name,
            class_name: "MockWindow".to_string(),
            is_visible: true,
            is_minimized: false,
            is_elevated: false,
        };
        self.add_window(win);

        Ok(LaunchResult {
            pid: Some(4200),
            launched_target: executable.to_path_buf(),
        })
    }

    fn open_folder(&self, path: &Path) -> Result<(), AutomationError> {
        self.calls
            .lock()
            .unwrap()
            .push(RecordedCall::OpenFolder(path.to_path_buf()));
        Ok(())
    }

    fn open_file(&self, path: &Path) -> Result<(), AutomationError> {
        self.calls
            .lock()
            .unwrap()
            .push(RecordedCall::OpenFile(path.to_path_buf()));
        Ok(())
    }

    fn enumerate_windows(&self) -> Result<Vec<WindowInfo>, AutomationError> {
        Ok(self.windows.lock().unwrap().clone())
    }

    fn foreground_window(&self) -> Result<Option<WindowInfo>, AutomationError> {
        Ok(self.foreground.lock().unwrap().clone())
    }

    fn focus_window(&self, hwnd: isize) -> Result<WindowInfo, AutomationError> {
        self.calls
            .lock()
            .unwrap()
            .push(RecordedCall::FocusWindow(hwnd));
        let wins = self.windows.lock().unwrap();
        let found = wins
            .iter()
            .find(|w| w.hwnd == hwnd)
            .cloned()
            .ok_or_else(|| AutomationError::WindowNotFound(hwnd.to_string()))?;
        *self.foreground.lock().unwrap() = Some(found.clone());
        Ok(found)
    }

    fn close_window(&self, hwnd: isize) -> Result<(), AutomationError> {
        self.calls
            .lock()
            .unwrap()
            .push(RecordedCall::CloseWindow(hwnd));
        Ok(())
    }

    fn type_text(
        &self,
        text: &str,
        expected_target: Option<&WindowQuery>,
    ) -> Result<(), AutomationError> {
        if let Some(query) = expected_target {
            let fg = self.foreground.lock().unwrap().clone();
            match fg {
                Some(ref w) if query.matches(w) => {}
                Some(w) => {
                    return Err(AutomationError::WrongForegroundWindow {
                        expected: query.app_id.clone(),
                        actual: w.process_name.clone(),
                    });
                }
                None => {
                    return Err(AutomationError::WrongForegroundWindow {
                        expected: query.app_id.clone(),
                        actual: "<none>".to_string(),
                    });
                }
            }
        }
        self.calls
            .lock()
            .unwrap()
            .push(RecordedCall::TypeText(text.to_string()));
        Ok(())
    }

    fn press_key(
        &self,
        chord: &KeyChord,
        expected_target: Option<&WindowQuery>,
    ) -> Result<(), AutomationError> {
        if let Some(query) = expected_target {
            let fg = self.foreground.lock().unwrap().clone();
            match fg {
                Some(ref w) if query.matches(w) => {}
                Some(w) => {
                    return Err(AutomationError::WrongForegroundWindow {
                        expected: query.app_id.clone(),
                        actual: w.process_name.clone(),
                    });
                }
                None => {
                    return Err(AutomationError::WrongForegroundWindow {
                        expected: query.app_id.clone(),
                        actual: "<none>".to_string(),
                    });
                }
            }
        }
        self.calls
            .lock()
            .unwrap()
            .push(RecordedCall::PressKey(chord.to_string()));
        Ok(())
    }
}

pub fn build_test_registry(project_dir: Option<&Path>) -> ApplicationRegistry {
    let mut cfg = ApplicationsConfig {
        applications: built_in_app_defaults(),
        folders: BTreeMap::new(),
    };
    if let Some(dir) = project_dir {
        cfg.folders.insert(
            "bharat_billing".to_string(),
            FolderConfigEntry {
                display_name: "Bharat Billing".to_string(),
                aliases: vec![
                    "bharat billing".to_string(),
                    "bharat billing project".to_string(),
                ],
                path: dir.to_path_buf(),
            },
        );
    }

    let mut discovered = BTreeMap::new();
    discovered.insert(
        "chrome".to_string(),
        (PathBuf::from(r"C:\MockApps\chrome.exe"), "mock".to_string()),
    );
    discovered.insert(
        "edge".to_string(),
        (PathBuf::from(r"C:\MockApps\msedge.exe"), "mock".to_string()),
    );
    discovered.insert(
        "vscode".to_string(),
        (PathBuf::from(r"C:\MockApps\Code.exe"), "mock".to_string()),
    );
    discovered.insert(
        "antigravity".to_string(),
        (
            PathBuf::from(r"C:\MockApps\Antigravity IDE.exe"),
            "mock".to_string(),
        ),
    );
    discovered.insert(
        "notepad".to_string(),
        (
            PathBuf::from(r"C:\MockApps\notepad.exe"),
            "mock".to_string(),
        ),
    );

    ApplicationRegistry::from_config(&cfg, &discovered)
}

pub fn default_test_config() -> VcaConfig {
    VcaConfig::default()
}
