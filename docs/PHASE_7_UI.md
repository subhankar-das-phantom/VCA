# VCA Phase 7 — Native Windows Desktop UI & System Tray

## 1. Architecture & Threading Model

VCA ships a dual-backend Windows 11 desktop shell with zero Electron, Tauri, Node.js, or Python dependencies. Both `vca.exe` and `vca_setup.exe` compile with `#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]` plus `AttachConsole(ATTACH_PARENT_PROCESS)` so launching VCA from Explorer, Start Menu, or a shortcut never flashes a console/PowerShell window, while piped or terminal CLI subcommands continue writing to stdout/stderr.

- **Default UI — Embedded Windows 11 Edge WebView2 (`src/ui/webview_gui.rs`, `src/ui/ipc.rs`, `src/ui/diagnostics.rs`, `assets/ui/{index.html,styles.css,app.js}`):** Powered by `wry = "0.58"` (`default-features = false`) using the system Edge WebView2 runtime with a matte dark zinc/charcoal 2-zone shell (`#0F1012` matching `DWMWA_CAPTION_COLOR`), collapsible left navigation rail + bottom Health popover, sticky command bar with live 7-bar RMS equalizer (`__vcaReceiveMicLevel`), DIP-scaled topmost compact palette mode (`WM_DPICHANGED`), cached `OnceLock` HTML & pill backbuffer, 4×4 supersampled premultiplied BGRA tray/window icon, strict Content-Security-Policy (`default-src 'none'`), and 32 KiB delta-cached typed JSON IPC (`OutboundCache`, `#[serde(deny_unknown_fields)]`, plus explicit per-variant key validation).
- **Automatic Fallback UI — Native Win32/GDI (`src/ui/win32_gui.rs`):** Direct Win32/GDI/Shell/DWM UI (`windows = "0.62.2"`). Used automatically if WebView2 initialization fails, when `--smoke-ms` is passed (unless `VCA_UI_BACKEND=webview2` is set), or when `VCA_UI_BACKEND=gdi` is set. All `WM_CTLCOLOR` handlers use `OPAQUE` background mode (`76617c7`) to prevent scroll-smear artifacts in `EDIT` controls.
- **Floating Voice Overlay Pill & Single-Click Restore:** Both UI backends keep the topmost non-activating `VcaVoiceOverlayPill` waveform equalizer (`WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW`, `SW_SHOWNOACTIVATE`) active during listening/recognizing without stealing focus, and support single-click restore from both the system tray icon (tooltip-deduped, with tray balloon hint) and the floating pill (`95d7c46`, `071d6d1`, `8d85bb3`).

```
┌──────────────────────────────────────────────────────────┐
│ Dedicated UI Thread                                      │
│ - Default: WebView2 (`webview_gui.rs` + `ipc.rs`)        │
│ - Fallback: Win32 GDI (`win32_gui.rs`)                   │
│ - Main Window, Compact Mode, Settings, Confirmation      │
│ - Voice Overlay Pill, System Tray (`Shell_NotifyIconW`)  │
│ - Zero blocking STT / TTS / LLM / UIA / CDP calls        │
└──────────────▲───────────────────────────┬───────────────┘
   PostMessageW│ (WM_VCA_RUNTIME_EVENT)    │ mpsc::channel(64)
   + Snapshot  │                           ▼ (bounded RuntimeCommand)
┌──────────────────────────────────────────────────────────┐
│ Shared VcaRuntime Coordinator (src/runtime/mod.rs)       │
│ - Shared by CLI (`vca listen`) and Desktop GUI (`vca gui`)│
│ - VoicePipelineCoordinator, VcaSession, SafetyPolicy     │
│ - SpeechPipelineWorker thread, WindowsHotkeyListener     │
│ - LocalTtsController (OneCore default / Kokoro / SAPI 5) │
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

Editable controls persisted atomically to `config/local.toml` (when running in repo/portable directory) or `%APPDATA%\VCA\config.toml` (when installed), `preferences.toml` (`UserPreferences`), and optionally `%APPDATA%\VCA\applications.toml` for project folders, reloaded live via `RuntimeCommand::ReloadConfig`:

- Hotkeys: Push-to-Talk, Cancel, Finish Dictation (click-to-record in WebView2, validated with `HookBinding::parse` on Windows, and live-rebound via `HotkeyReloader`).
- Audio & Speech: Preferred input device, Sample Rate (`8000–48000 Hz`), VAD Threshold (`0.05–0.95`).
- Voice & TTS: Response Style, `tts_engine` (`auto` / `onecore` / `kokoro` / `sapi`), `tts_voice` (filtered dropdown + **Test Voice** preview), Rate (`-5..=5`), and Volume (`0–100%`).
- Reasoning: Enable/disable toggle, Backend (`ollama` / `llama_server`), Ollama model tag, GGUF path (native `IFileOpenDialog` **Browse** button), Context size (`512–8192`), Max output tokens (`64–1024`), Request timeout ms (`500–120000`), Keep-Alive (`3m`), Auto-Start Ollama toggle.
- General & Startup: Default browser (`chrome`/`edge`/`firefox`), Log level, Start minimized to tray, Opt-in clipboard history, Optional Windows sign-in startup (`HKCU\Software\Microsoft\Windows\CurrentVersion\Run\VCA`).
- Project Folders & Aliases: Folder quick-add (`Name`, `Path` with native **Browse** button; validates pair and parses existing `applications.toml` before writing `config.toml`) and full **Command Aliases** editor (`save_aliases`).
- Keyboard shortcuts (WebView2): `Ctrl+K`/`/` focuses command bar, `Ctrl+1`–`4` switches tabs, `Ctrl+S` saves settings, `Ctrl+Shift+M` toggles compact palette mode, and `Esc` closes popovers/recorder/input.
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

Verified on `8d85bb3` (**582 passed, 0 failed, 19 ignored** across 28 test targets — `397` lib + `1` main + `3` `vca_setup` + `181` across `25` integration files, `0` doc-tests — verified in a single clean `cargo test -j 2 -- --test-threads=1` pass; `cargo fmt`, `cargo clippy --all-targets -j 2 -- -D warnings`, `node --check assets/ui/app.js`, and `cargo build --release -j 2` clean; `vca.exe gui --smoke-ms 1200` and `VCA_UI_BACKEND=webview2 vca.exe gui --smoke-ms 2500` both exited `0`):
- Non-blocking async spoken feedback: `VcaRuntime` offloads TTS playback (`speak_runtime_feedback`, `PreviewTts`) and `StartListening` `tts.stop()` onto `tokio::task::spawn_blocking` (`071d6d1`, `8d85bb3`) so audio/UI loops never stall.
- Pure-Rust unit tests for `ui::diagnostics`, `ui::ipc` delta caching & `build_mic_level_script`, `ui::webview_gui` (`scale_dip`, `assemble_html`, 4×4 icon rasterization, tray dedup, work-area clamping), `speech::audio_output` lock-free ring callback & cubic resampling, and `SettingsDraft` hotkey/TTS/corrupt-TOML guards.
- Real Win32 HWND + GDI + tray + overlay pill startup and timed clean shutdown (`headless_smoke_ms`), plus WebView2 smoke verification via `VCA_UI_BACKEND=webview2`.
- Voice cycle parity (`StartListening` -> `StopListening` -> `Completed`), stale overlay caption reset across turns, audio overflow handling, microphone disconnect/reconnect recovery, STT failure recovery, and offline deterministic execution without Ollama.
- Non-blocking async model loading/activation & offload transitions (`phase7_model_offload_and_switch_updates_diagnostics`), empty-`model_path` Ollama adoption (`phase7_empty_gguf_path_adopts_loaded_ollama_without_crashing`), strict `(workflow_id, generation)` confirmation enforcement, negative confirmation rejection, bounded queue backpressure (`COMMAND_CHANNEL_CAPACITY = 64`), and `SettingsDraft` validation/persistence.
