# VCA Development & Build Guide

## 1. Prerequisites (Windows 11 x64 MSVC)

1. **Rust Toolchain (`x86_64-pc-windows-msvc`):**
   - Verified installed: `rustc 1.100.1`, `cargo 1.100.1`, `clippy 0.1.100`, `rustfmt 1.11.0-stable`.
   - Ensure `%USERPROFILE%\.cargo\bin` is on `PATH`.
2. **Microsoft Visual Studio Build Tools + Windows 10/11 SDK:**
   - Verified installed: Visual Studio Build Tools 2019 (`16.11.46`, MSVC `14.29.30133`) and Windows 10 SDK (`10.0.19041.0`).
3. **No CMake, LLVM/Clang, NASM, CUDA, or Python required** for Phase 1 or Phases 2–5.

---

## 2. Build, Format, Lint, Test & License Audit Commands

```powershell
# Format & Chrome extension syntax check
cargo fmt --all -- --check
node --check extension\background.js

# Clippy static analysis (warnings denied; `-j 2` recommended on 16 GB Windows systems)
cargo clippy --all-targets -j 2 -- -D warnings

# Unit & non-hardware integration suite (`414 passed, 0 failed, 10 ignored`)
cargo test -j 2

# Inspect diagnostics or run non-blocking GUI smoke check (pipe `WINDOWS_GUI` binary output in PowerShell)
.\target\debug\vca.exe status | Out-String
.\target\debug\vca.exe chrome-bridge-test --live | Out-String
.\target\debug\vca.exe gui --smoke-ms 250 | Out-String

# Live Windows 11 integration tests (opt-in; launches Notepad & checks discovery)
cargo test --test windows_integration -- --ignored --nocapture

# Reproducible transitive dependency license audit
cargo metadata --format-version 1 --filter-platform x86_64-pc-windows-msvc |
  ConvertFrom-Json | Select-Object -ExpandProperty packages |
  Where-Object { $_.name -ne "vca" } |
  Group-Object license | Select-Object Count, Name

# Build release binary
cargo build --release
```

---

## 3. Running Phase 1 CLI & Native Benchmarks

```powershell
# Inspect dynamically discovered applications and registered folders
cargo run -- list-apps

# Execute a deterministic command via the Phase 1 engine
cargo run -- run "Open Chrome"
cargo run -- run "Open my Bharat Billing project" --json

# Interactive REPL (supports corrections like "No, use Edge instead", dictation mode, and "Stop")
cargo run -- interactive

# Test native WH_KEYBOARD_LL push-to-talk key-down & key-up detection
cargo run -- hotkey-test --seconds 15

# Measure real Win32 native dispatch latency (ShellExecuteExW, EnumWindows, FocusWindow, SendInput)
cargo run --release -- bench --iterations 25 --live

# Phase 2: Inspect CPAL/WASAPI microphones and optional models
cargo run -- audio-devices
cargo run -- models status

# Explicitly download optional Silero VAD v4 (MIT) + Moonshine Tiny INT8 (MIT)
cargo run -- models download

# Transcribe a local WAV file and benchmark VAD/Moonshine CPU inference
cargo run --release -- transcribe-wav path\to\clip.wav
cargo run --release -- speech-bench --iterations 5

# Benchmark Unified Desktop UIA + Chrome CDP Interaction Architecture (p50/p95/max)
cargo run --release -- unified-bench --iterations 100 --live-desktop --live-chrome

# Phase 6: Inspect reasoning config/model health and benchmark local GGUF reasoning
cargo run -- reasoning-status
cargo run --release -- reasoning-bench --iterations 5

# Phase 6: Install Chrome Native Messaging host (HKCU) and verify Chrome Extension bridge
cargo run --release -- install-nm-host
cargo run --release -- chrome-bridge-test --live

# Inspect system diagnostics (audio, ONNX, Ollama, Chrome NM bridge, config)
cargo run --release -- status

# Run Phase 6B reasoning comparison benchmark
cargo run --release -- reasoning-eval --iterations 3 --skip-llamacpp

# Launch native Win32 desktop GUI + system tray (default when invoked with no subcommand)
cargo run --release -- gui
cargo run --release -- gui --minimized

# Run live push-to-talk desktop voice agent loop in CLI mode (requires connected microphone)
cargo run --release -- listen
```

---

## 4. Phase 2–8 Deployment, UI & Packaging Notes

- **ONNX Runtime Deployment & Model Discovery (Phase 2 & 7 + Parakeet):** Release distributions place `onnxruntime.dll` (`MIT`), `silero_vad_v4.onnx`, and Moonshine ONNX assets alongside `vca.exe` in `models/` (resolved across CWD, `<exe_dir>\models`, and `%LOCALAPPDATA%\VCA\models/`), while local GUI discovery also detects `parakeet-tdt-0.6b-v3-int8`, Ollama manifests, and `models\llm\*.gguf` with live non-blocking **Use / Offload** transitions. Never downloads weights silently on startup. `vca.exe` and `vca_setup.exe` compile as `WINDOWS_GUI` binaries with `AttachConsole(ATTACH_PARENT_PROCESS)` (no console window flash when launched from UI shortcuts; pipe stdout via `| Out-String` in PowerShell when testing CLI subcommands or installers).
- **Browser Session, Extension Bridge, Same-Chat Reuse & Incognito Isolation (Phase 5 / 6B.7+):** Normal browser actions prefer your active/default logged-in Chrome via the unpacked MV3 extension (`extension/`, ID `appenmknalkpliajihhbmolknikffipc`, `32 MiB` pipe responses, shallow `DOM.getDocument { depth: 2 }` + per-candidate `DOM.describeNode`, nested `contenteditable` typing, and `DOM.focus(Send) + Enter` submission fallback). Navigating to `chatgpt.com` or `gemini.google.com/app` reuses your existing conversation tab until you ask for `"new chat"` or `"open ... in a new tab"`, and incognito chains isolate `--incognito` / `-inprivate` flags cleanly from normal tabs. Loopback CDP (`chrome://inspect/#remote-debugging` / `DevToolsActivePort`) and `%LOCALAPPDATA%\VCA\browser-profiles\<browser>` remain supported fallbacks.
- **Optional Local Reasoning Runtime (Phase 6):** Supports both local Ollama (`backend = "ollama"`, e.g. `q35-2b-igpu:latest` with configurable `auto_start_ollama`, `ollama_keep_alive`, cold-start budget, AI web `open_application` -> `navigate_browser` normalization, and offline/live model discovery + **Use / Offload** controls) and `llama-server.exe` (`MIT`, `ggml-org/llama.cpp`) with local Qwen3 GGUF models. Reasoning remains disabled unless explicitly enabled by config and never runs on deterministic commands or during dictation.
- **Native Desktop GUI & System Tray (Phase 7):** Launching `vca.exe` with no arguments (or `vca.exe gui`) starts the Fluent Dark native Win32 desktop dashboard, topmost non-activating listening overlay pill (`VcaVoiceOverlayPill`), and tray icon (`Shell_NotifyIconW`) backed by `VcaRuntimeHandle`, persisting settings cleanly to `config/local.toml` (repo) or `%APPDATA%\VCA\config.toml` (installed) with zero SQLite dependencies.
- **Release Installer & Bundle (Phase 8):** Build release binaries (`cargo build --release -j 2 --bin vca --bin vca_setup`), assemble `dist\VCA-0.1.0-win64\vca_setup.exe` using `powershell -ExecutionPolicy Bypass -File installer\build_installer_bundle.ps1`, and upgrade via `& .\dist\VCA-0.1.0-win64\vca_setup.exe install --quiet | Out-String`. See [INSTALLATION.md](file:///d:/SIDE%20PROJECTS/VCA/docs/INSTALLATION.md).
