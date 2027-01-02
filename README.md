# VCA — Voice Controlled Actions

Native Rust, local-first, low-latency desktop and browser automation assistant for Windows 11 x64 (`AMD Ryzen 5 4600G` target profile, zero mandatory cloud APIs, zero SQLite/Python/Electron dependencies, zero recurring costs).

## Current Status (Phases 0–8, Cycles 1–5 & Post-Next-Gen Real-World Polish)

- **Phases 0–5 (Completed):** Native Win32 launcher & focus verification (`ShellExecuteExW`, per-character `SendInput`, elevation checks), CPAL/WASAPI (with Bluetooth hot-plug retry recovery) + pure-Rust **Telegram TinyASR English (`tinyasr-en`, v11 INT4, default — `TelegramMessenger/TinyASR`)** with built-in Silero VAD v5/v6 & VCA app/command hotword biasing (`33.5 ms` ~1s / `75.6 ms` ~3s / `224.8 ms` ~10s, `62.8 MB` private RAM, zero `onnxruntime.dll` — **~5–5.7× faster** and **~11× less RAM** than Parakeet on Ryzen 5 4600G), optional **Moondream Parakeet Ultra 0.6B (`int8`)** high-accuracy fallback (plus legacy Parakeet TDT 0.6B v3 & Moonshine `base`/`tiny` ONNX), end-to-end voice/cancellation telemetry, deterministic natural-language parser & workflow coordinator (including punctuation-aware compound clauses, Turn-2 AI follow-ups, `"Make it shorter."`, `"Use the other tab."`, `"Save it as <file>"`, incognito/InPrivate phrases, British `"summarise"`, topic-first `"<app> ... summarize that"`, stray STT leading-word stripping, and CommandMode STT aliases), COM STA UI Automation (`WindowsUiaWorker`), and Chrome CDP automation.
- **Phase 6 & 6B (Implemented & Live Verified):**
  - Dual optional local reasoning providers (`OllamaManager` with `q35-2b-igpu:latest` on iGPU + Win32 Job-object cleanup + live/offline model inventory + cold-start timeout handling + plain-text streaming `summarize_text` for real window/page summaries, and `LlamaServerManager` with `Qwen3-4B-Q4_K_M` on CPU), strictly advisory beneath Rust validation & `SafetyPolicy` (including AI web app `open_application` -> `navigate_browser` normalization and safe single-object JSON quote/path repair).
  - Chrome MV3 Extension (`extension/`, ID `appenmknalkpliajihhbmolknikffipc`) + Windows Named Pipe Native Messaging Host (`\\.\pipe\vca-chrome-bridge`, `32 MiB` response framing). Live-verified (`vca chrome-bridge-test --live`) with shallow `DOM.getDocument` (`depth: 2`) + per-candidate `DOM.describeNode`, nested `contenteditable` discovery, `DOM.focus(Send) + Enter` submission fallback, **same-chat AI tab continuation** on `chatgpt.com` / `gemini.google.com` until `"new chat"` or `"in a new tab"`, cross-page link-navigation target refresh (`UnexpectedNavigation` recovery), `Page.bringToFront` compositor wake on occluded Chrome tabs, and **isolated Incognito / InPrivate execution** that preserves tab flags across switches and never leaks into `TaskContext`.
- **Phase 7, WebView2 Desktop UI & Local Fast TTS (Completed):** Shared `VcaRuntime` coordinator (`src/runtime/`) + **embedded Windows 11 Edge WebView2 GUI** (`wry 0.58`, matte dark zinc/charcoal 2-zone shell with collapsible nav rail, health popover, live 7-bar RMS mic equalizer, 7-section Settings with TTS engine/voice preview, click-to-record hotkeys, native `IFileOpenDialog` Browse pickers, Command Aliases editor, keyboard shortcuts, `localStorage` history, strict CSP & 32 KiB delta-cached JSON IPC, DPI-scaled topmost compact palette mode, `DWMWA_CAPTION_COLOR` chrome, 4×4 supersampled tray icon, and automatic Win32 GDI fallback via `VCA_UI_BACKEND=gdi` or default `--smoke-ms`, with `VCA_UI_BACKEND=webview2` opt-in smoke testing), non-activating floating Listening Waveform Overlay Pill (`VcaVoiceOverlayPill`) with cached backbuffer & single-click tray/pill restore, **Clear Task** / **Clear Chat** buttons preserving saved `UserPreferences`, explicit `Needs Clarification` / `Blocked` / `Failed` / `Cancelled` / `ConfirmationRequired` / `Completed` status badges, live privacy status readout, non-blocking async model loading/switching across Speech ONNX / Ollama / GGUF with **Use / Offload** controls, **fast local Windows 11 OneCore TTS default** (`Windows.Media.SpeechSynthesis`, shared lock-free SPSC `ringbuf` + cubic Hermite output in `src/speech/audio_output.rs`, idle `cpal` stream drop for multipoint Bluetooth release, opt-in Kokoro-82M INT8 ONNX, SAPI 5 fallback, live `tts_engine`/`tts_voice` preferences + `VCA_TTS_ENGINE`/`VCA_TTS_VOICE` fallbacks, non-blocking async spoken feedback), System Tray (`Shell_NotifyIconW`, tooltip-deduped), live `ReloadConfig` (reloading preferences, hotkeys, and `applications.toml` without unnecessary LLM restarts), interactive Safety Confirmation Modal, shared `ui::diagnostics`, and read-only `vca doctor [--json]` / `vca privacy`.
- **Phase 8, Cycles 1–5 & Next-Gen Release (Verified):** **584 passed, 0 failed, 19 ignored** across 28 test targets (`399` lib + `1` main + `3` `vca_setup` + `181` across `25` integration files, `0` doc-tests — verified in a single clean `cargo test -j 2 -- --test-threads=1` pass; `cargo fmt --all -- --check`, `cargo clippy --all-targets -j 2 -- -D warnings`, and `cargo build --release -j 2` clean; prior baselines: **582 passed, 0 failed, 19 ignored** on `8d85bb3`, **557 passed, 0 failed, 19 ignored** on `4293b71`, **531 passed, 0 failed, 17 ignored** on `1e19379`), sandbox-verified `vca_setup.exe` (default bundle ships **Telegram TinyASR `tinyasr-en`** + Silero VAD v5/v6 at **50.93 MB**, replacing the earlier `parakeet-tdt-0.6b-v3-int8` bundle; see [docs/PERFORMANCE.md](docs/PERFORMANCE.md#15-local-speech-engine-comparison-telegram-tinyasr-english-default-vs-parakeet-ultra--v3--moonshine-base---release-ryzen-5-4600g-4-threads-n3)), step outcome & idempotency tracking (`tests/cycle4_e2e_workflow_tests.rs`), local **`Windows.Media.Ocr`** + bounded single-window GDI capture (`17.41 ms` capture / `40.27 ms` live Notepad OCR) with UIA->OCR fallback fusion (`src/perception/`) & confidence/vague-hit rejection, visual OCR `ClickElement` targeting, live Ollama `q35-2b-igpu:latest` **52-case eval (`76.9–86.5%` exact / `100.0%` Rust pipeline safe / `1662.9–1680.3 ms` p50, `9/10` `reasoning-bench`)**, 34-variant capability planner (`PrepareSummaryInApp` + readiness waits), existing IDE/utility window reuse & `explorer.exe` shell filtering, AXTree command/section extraction & secret scrubbing, `"Clear context"` / `vca preferences clear`, and persistent engineering journal ([docs/ENGINEERING_JOURNAL.md](docs/ENGINEERING_JOURNAL.md)).

## Data & Model Storage (Zero SQLite)

VCA stores everything cleanly in lightweight local files (no SQLite database):
- **Settings:** `config/local.toml` (when running in repo) or `%APPDATA%\VCA\config.toml` (when installed via `vca_setup.exe`)
- **Custom Project Folders:** `config/applications.toml` or `%APPDATA%\VCA\applications.toml`
- **Speech ONNX & Local GGUF Weights:** `./models/` or `%LOCALAPPDATA%\VCA\models/`
- **Ollama Models:** `%OLLAMA_MODELS%` (or `%USERPROFILE%\.ollama\models`)
- **Logs:** `%LOCALAPPDATA%\VCA\logs\`

## Quick Start

```powershell
# Launch Native Windows Desktop GUI + System Tray (default)
.\target\release\vca.exe

# Diagnostics, privacy & preferences checks (pipe `WINDOWS_GUI` binary output in PowerShell)
.\target\release\vca.exe --config config/local.toml doctor | Out-String
.\target\release\vca.exe --config config/local.toml privacy | Out-String
.\target\release\vca.exe status | Out-String
.\target\release\vca.exe preferences status | Out-String
.\target\release\vca.exe chrome-bridge-test --live | Out-String

# Execute a deterministic command via CLI
.\target\release\vca.exe run "Open Chrome" | Out-String
.\target\release\vca.exe run "Open incognito and go to github.com" --json | Out-String
.\target\release\vca.exe listen

# Build portable/installer package (`dist\VCA-0.1.0-win64\vca_setup.exe`)
.\installer\build_installer_bundle.ps1
```

See [docs/INSTALLATION.md](docs/INSTALLATION.md), [docs/PHASE_7_UI.md](docs/PHASE_7_UI.md), [docs/PHASE_6B_VALIDATION.md](docs/PHASE_6B_VALIDATION.md), [docs/SECURITY.md](docs/SECURITY.md), [docs/PERFORMANCE.md](docs/PERFORMANCE.md), and [docs/RELEASE_CHECKLIST.md](docs/RELEASE_CHECKLIST.md).
