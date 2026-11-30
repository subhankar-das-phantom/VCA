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
# Format check
cargo fmt --all -- --check

# Clippy static analysis (warnings denied)
cargo clippy --all-targets -- -D warnings

# Unit tests (mocked PlatformAutomation; zero desktop side effects)
cargo test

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

# Run live push-to-talk desktop voice agent loop (requires connected microphone)
cargo run --release -- listen
```

---

## 4. Phase 2–6 & Unified Interaction Deployment Notes

- **ONNX Runtime Deployment (Phase 2):** Release distributions place `onnxruntime.dll` (`MIT`) alongside `vca.exe` (via `ort`'s `load-dynamic` or `download-binaries`), keeping models optional in `%LOCALAPPDATA%\VCA\models\` or `./models/` with SHA-256 verification.
- **Browser Session & Logged-In Chrome Attach:** Basic actions (*"Open Chrome"*, *"Search ..."*, *"Go to ..."*) prefer your active/default logged-in Chrome rather than launching a second empty profile. For full DOM/tab automation inside your normal logged-in Chrome without repeated external CDP approval dialogs, load `extension/` once in `chrome://extensions` (Developer mode -> Load unpacked) and run `vca install-nm-host`. Alternatively, VCA still supports loopback CDP via `chrome://inspect/#remote-debugging` (`DevToolsActivePort` / `127.0.0.1:9222`), or its dedicated persistent profile `%LOCALAPPDATA%\VCA\browser-profiles\<browser>`.
- **Optional Local Reasoning Runtime (Phase 6):** Place `llama-server.exe` (`MIT`, `ggml-org/llama.cpp`) in `models/llama/` and a local Qwen3 GGUF model in `models/llm/`, then set `enabled = true` and `model_path` under `[reasoning]` in `config/default.toml`. Reasoning remains disabled by default and never runs on deterministic commands or during dictation.
