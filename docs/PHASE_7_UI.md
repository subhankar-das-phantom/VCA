# VCA Phase 7 — Native Windows Desktop UI & System Tray

## 1. Architecture & Threading Model

VCA Phase 7 implements a native Windows 11 desktop application using Rust + direct Win32/GDI/Shell/DWM APIs (`windows = "0.62.2"`). No Electron, Tauri, WebView2, or Python GUI dependencies are introduced. Both `vca.exe` and `vca_setup.exe` compile with `#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]` plus `AttachConsole(ATTACH_PARENT_PROCESS)` so launching VCA from Explorer, Start Menu, or a shortcut never flashes a console/PowerShell window, while piped or terminal CLI subcommands continue writing to stdout/stderr.

```
┌──────────────────────────────────────────────────────────┐
│ Dedicated Win32 UI Thread (src/ui/win32_gui.rs)          │
│ - GetMessageW / TranslateMessage / DispatchMessageW      │
│ - Main Window, Settings Dialog, Confirmation Modal       │
│ - Setup/Diagnostics Window, System Tray (Shell_NotifyIconW) │
│ - Zero blocking STT / LLM / UIA / CDP calls              │
└──────────────▲───────────────────────────┬───────────────┘
   PostMessageW│ (WM_VCA_RUNTIME_EVENT)    │ mpsc::channel(64)
   + Snapshot  │                           ▼ (bounded RuntimeCommand)
┌──────────────────────────────────────────────────────────┐
│ Shared VcaRuntime Coordinator (src/runtime/mod.rs)       │
│ - Shared by CLI (`vca listen`) and Desktop GUI (`vca gui`)│
│ - VoicePipelineCoordinator, VcaSession, SafetyPolicy     │
│ - SpeechPipelineWorker thread, WindowsHotkeyListener     │
│ - ExecutionEngine, COM STA UIA Worker, BrowserController │
│ - Optional ReasoningProvider (Ollama / llama-server)     │
└──────────────────────────────────────────────────────────┘
```

### Bounded Channels & Critical Event Preservation

- Commands from the Win32 window, System Tray menu, global hotkeys, and CLI dispatch over `tokio::sync::mpsc::channel(64)` (`RuntimeCommand`).
- If `try_send` hits channel saturation, it returns an immediate non-blocking backpressure error instead of freezing the UI message loop.
- Critical state changes (`RuntimePhase::ConfirmationRequired`, `ConfirmationPromptInfo`, `last_error`, `recent_errors`, `recent_activity`, and `shutdown_completed`) are stored atomically in `Arc<Mutex<RuntimeSnapshot>>` before `PostMessageW(hwnd, WM_VCA_RUNTIME_EVENT, 0, 0)` wakes the UI thread, guaranteeing confirmation requests and failures never silently drop even under bounded event-channel load.

---

## 2. Main Desktop Interface & Visual Design

- **HiDPI & Windows 11 Dark Chrome:** Enables `DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2`, `DWMWA_USE_IMMERSIVE_DARK_MODE`, `DWMWA_WINDOW_CORNER_PREFERENCE` (`DWMWCP_ROUND`), `DWMWA_BORDER_COLOR`, and double-buffered GDI rendering (`BitBlt` offscreen compositing for flicker-free repainting).
- **Fluent Carbon Dark Palette & Owner-Drawn Controls:** Canvas `#0D1117`, elevated `#161B22` bento cards with `1px` `#2A3441` borders, `#0B0F14` recessed inputs (`#3B82F6` focus accent), owner-drawn `BS_OWNERDRAW` rounded buttons (`#2563EB` primary CTA, `#DC2626` live stop state, `#059669` approval CTA, `#21262D` secondary pills), and custom capsule toggle switches in Settings.
- **Live Controls & Readouts:**
  - Top App Bar: Brand badge, live semantic status pill (`Idle`, `Listening`, `Recognizing`, `Interpreting`, `Waiting for Application`, `Executing`, `Confirmation Required`, `Completed`, `Cancelled`, `Failed`, plus non-blocking model-loading status during async **Use** switches), `Start Listening` / `Stop Listening`, `Cancel`, `Settings`, `Diagnostics`, `Tray` / hide button.
  - Readiness status chips: custom painted status pills with live indicator dots (`Mic`, `Voice ONNX`, `Ollama / Reasoning`, `Chrome`, `Apps`).
  - **Floating Listening Waveform Overlay Pill (`VcaVoiceOverlayPill`):** Topmost non-activating (`WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW`, `SW_SHOWNOACTIVATE`) bottom-center floating equalizer pill that displays animated voice waveform bars and resets stale captions cleanly across each new turn, cancellation, or completion without ever stealing foreground focus.
  - Spotlight `COMMAND INPUT` card: hotkey summary, dark input box (`Enter` or `Run` dispatches via `RuntimeCommand::SubmitUtterance`; VCA-GUI foreground identity is allowed cleanly when the Chrome extension bridge targets an open browser tab), and safety policy banner (`DT_NOPREFIX` rendering).
  - **`ACTIVE & AVAILABLE LOCAL MODELS` Card (`8` visible slots + `Refresh`):** Automatically discovers local Speech ONNX (`parakeet-tdt-0.6b-v3-int8`, `moonshine-base`, `moonshine-tiny`), Ollama models (live `/api/tags` + `/api/ps` plus offline `%OLLAMA_MODELS%\manifests` / `%USERPROFILE%\.ollama\models\manifests`), and local GGUF models (`models\llm\*.gguf`). Each row provides live non-blocking **Use** / **Loading...** / **Active** and **Offload** actions (`RuntimeCommand::ActivateModel`, `RuntimeCommand::OffloadModel { persist: true }`), calling `SpeechPipelineWorker::unload_models` / `switch_config` or `unload_ollama_model` (`keep_alive: 0`) and syncing `RuntimeSnapshot::active_config`.
  - Scrollable `RECENT ACTIVITY` timeline showing `Heard "<transcript>" -> ...` command outcomes alongside redacted dictation entries (`"Dictation input (<N> chars, redacted)"`). Startup `warm_up` compares against current `active_config.reasoning` so stale startup failures never overwrite newly activated models.

---

## 3. System Tray (`Shell_NotifyIconW`)

- Custom 16x16 rendered GDI tray icon (`NIM_ADD` / `NIM_MODIFY` / `NIM_DELETE`) with live tooltip (`VCA — <Phase>`).
- Closing the main window (`[X]`) hides to the system tray cleanly; `Exit VCA` initiates full 9-step shutdown.
- Right-click context menu:
  - `Open VCA`
  - `Start Listening` / `Stop Listening`
  - `Cancel Active`
  - `Status: <Phase>`
  - `Settings...`
  - `Setup & Diagnostics...`
  - `Exit VCA`

---

## 4. Safety Confirmation Modal (`ConfirmationPromptInfo`)

When `SafetyPolicy` returns `RequiresConfirmation`, VCA surfaces both an inline banner and a dedicated native Win32 confirmation dialog (`VcaConfirmDialogWindow`) displaying:

- **Proposed Action**
- **Target App**
- **Target Window**
- **Safety Reason**
- **`Approve & Execute`** / **`Cancel Action`** buttons bound strictly to `(workflow_id, generation)`.

Closing the dialog via `[X]` or pressing `Cancel Action` sends `approved: false`. When running headless without a GUI, confirmations remain unapproved.

---

## 5. Settings Persistence (`src/ui/settings.rs`)

Editable controls persisted atomically to `config/local.toml` (when running in repo/portable directory) or `%APPDATA%\VCA\config.toml` (when installed) and optionally `%APPDATA%\VCA\applications.toml` for project folders:

- Hotkeys: Push-to-Talk, Cancel, Finish Dictation.
- Audio & Speech: Preferred input device, Sample Rate (`8000–48000 Hz`), VAD Threshold (`0.05–0.95`).
- Reasoning: Enable/disable toggle, Backend (`ollama` / `llama_server`), Ollama model tag, GGUF path, Context size (`512–8192`), Max output tokens (`64–1024`), Request timeout ms (`500–120000`), Keep-Alive (`3m`), Auto-Start Ollama toggle.
- General & Startup: Default browser (`chrome`/`edge`/`firefox`), Log level, Start minimized to tray, Optional Windows sign-in startup (`HKCU\Software\Microsoft\Windows\CurrentVersion\Run\VCA`).
- Project Folder quick-add (`Name`, `Path`).
- Intentionally exposes **no** toggle or control that disables or bypasses `SafetyPolicy`.

---

## 6. Clean 9-Step Shutdown

1. Stop accepting new commands (`accepting_commands = false`).
2. Cancel active workflows (`coord.on_cancel`).
3. Stop active audio capture.
4. Abort pending STT jobs and stop global `WH_KEYBOARD_LL` hotkey listener + `SpeechPipelineWorker`.
5. Drop `ExecutionEngine` / Windows COM STA UIA worker resources.
6. Close browser CDP connections (`browser.shutdown()`).
7. Terminate **only VCA-owned** reasoning child processes (`provider.shutdown()`; user-owned `ollama serve` daemons are never terminated).
8. Destroy confirmation/settings/setup child windows and remove tray icon (`NIM_DELETE`).
9. Exit message loop (`PostQuitMessage(0)`) cleanly.

---

## 7. Verification Scope

Verified in `tests/phase7_runtime_ui_tests.rs`, `src/intent/parser.rs`, and `src/ui/settings.rs` (`414 passed, 0 failed, 10 ignored` full `cargo test -j 2`):
- Real Win32 HWND + GDI + tray + overlay pill startup and timed clean shutdown (`headless_smoke_ms`) integrated with `VcaRuntimeHandle`.
- Voice cycle parity (`StartListening` -> `StopListening` -> `Completed`), stale overlay caption reset across turns, audio overflow handling, microphone disconnect/reconnect recovery, STT failure recovery, and offline deterministic execution without Ollama.
- Non-blocking async model loading/activation & offload transitions (`phase7_model_offload_and_switch_updates_diagnostics`), empty-`model_path` Ollama adoption (`phase7_empty_gguf_path_adopts_loaded_ollama_without_crashing`), strict `(workflow_id, generation)` confirmation enforcement, negative confirmation rejection, bounded queue backpressure (`COMMAND_CHANNEL_CAPACITY = 64`), and `SettingsDraft` validation/persistence.
