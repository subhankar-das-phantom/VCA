# Phase 0 Research Report — Reference Projects, Rust Crates & Licenses

**Date:** 2026-11-29  
**Target Environment (Verified):**
- **OS:** Microsoft Windows 11 Enterprise (`10.0.26300`, 64-bit)
- **CPU:** AMD Ryzen 5 4600G with Radeon Graphics (6 physical cores / 12 logical threads, Zen 2, AVX2, no NVIDIA CUDA GPU)
- **RAM:** 15,744 MB (~16 GB DDR4)
- **Toolchain Installed & Verified:** `rustc 1.100.1` (`stable-x86_64-pc-windows-msvc`), `cargo 1.100.1`, `clippy 0.1.100`, `rustfmt 1.11.0-stable`, Visual Studio Build Tools 2019 (`16.11.46`, MSVC `14.29.30133`), Windows 10 SDK (`10.0.19041.0`)
- **Installed Local Apps Verified:** Chrome (`C:\Program Files\Google\Chrome\Application\chrome.exe`), Edge (`C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe`), VS Code (`D:\Users\subha\AppData\Local\Programs\Microsoft VS Code\Code.exe`), Antigravity IDE (`D:\Users\subha\AppData\Local\Programs\Antigravity IDE\Antigravity IDE.exe`), Windows Terminal (`wt.exe` AppX / App Paths)

---

## 1. Reference Open-Source Project Audit

All six specified repositories plus newer 2024–2026 Rust-native projects were inspected directly against their GitHub source trees, `LICENSE` files, package manifests, and crates.io/PyPI metadata.

### 1.1 Required Reference Repositories (#1–#6)

| # | Repository | Language / Stack | Repo License | Dependency / Asset License Risks | Activity & Windows Support | Speech / VAD Stack | Automation & Context | Verdict |
|---|---|---|---|---|---|---|---|---|
| 1 | [`cjpais/Handy`](https://github.com/cjpais/Handy) | Rust + Tauri v2 (React/TS UI) | **MIT** (brand assets excluded) | `symphonia` (`MPL-2.0` file-level copyleft); core Rust crates (`transcribe-cpp`, `handy-recorder`, `handy-keys`, `earshot`, `enigo`) are MIT / Apache-2.0 | Very active (`40,705` ★, `2026-11-27`). First-class Win `x86_64` & `aarch64` | `handy-recorder` + `SileroVad` (`silero-vad-v6.2-F32.gguf`) / `EarshotVad` + `SmoothedVad` + `transcribe-cpp` (Whisper, Parakeet, Moonshine, SenseVoice) | `enigo` + Win32 `WM_RENDERFORMAT` delayed clipboard + UAC elevated check. **No UIA, no browser control, no multi-turn context.** Full PTT cancellation | **Primary speech & Windows text-input reference + MIT crates** |
| 2 | [`uvv-01/pengu`](https://github.com/uvv-01/pengu) | Python ≥3.10 + FastAPI + Tkinter | **AMBIGUOUS** (`LICENSE` says Apache-2.0; `README.md` says *"Private project"*; GitHub `NOASSERTION`) | Runtime imports **LGPLv3** `edge-tts` and `pystray` | Inactive (`0` ★, `2026-09-09`). Windows-specific | `sounddevice` + RMS `AdaptiveVAD` + `faster-whisper` (`tiny` int8) | Win32 `SendInput`, PowerShell UIA stub, Playwright Chromium. `TaskContext` (`max_history=10`), TTS/mission cancel | **Do NOT copy code** (license contradiction + LGPLv3 + docs/code drift) |
| 3 | [`sklsp/iris`](https://github.com/sklsp/iris) | Python ≥3.11 + pywebview + Tkinter | **MIT** | Isolates `piper-tts` (`GPL-3.0`) via subprocess; flags pre-trained `openWakeWord` models as **`CC BY-NC-SA 4.0`** (non-commercial) | Active (`1` ★, `2026-11-24`). Windows 10/11 64-bit exclusive | `sounddevice` + `openWakeWord` / `NameWake` + RMS VAD + `faster-whisper` (`small` CPU int8 / `large-v3-turbo` CUDA) | `pywinauto` UIA (`MAX_CONTROLS=120`) → VLM fallback + **raw CDP** (`DevToolsActivePort`). Multi-turn prune (`40k` chars), `8s` follow-up, `SAFE`/`CONFIRM`/`NEVER` policy | **Strong architectural reference** (UIA-first, raw CDP, Job Objects, non-activating overlay, safety tiers) |
| 4 | [`DO0OG/Ari-VoiceCommand`](https://github.com/DO0OG/Ari-VoiceCommand) | Python 3.11 + PySide6 | **MIT** | Runtime `PySide6` (**LGPL-3.0 / GPL**); build tool `nuitka` (**AGPL-3.0**); bundled font `Galmuri14.ttf` (`SIL OFL 1.1`) | Active (`22` ★, `2026-11-23`). Windows 10/11 only | `faster-whisper` in subprocess worker (`_whisper_worker.py`) + Silero VAD + RMS wake gate | `pyautogui`, `pygetwindow`, `selenium`, FastAPI MCP server. Token-budget history, spoken-prefix interrupt marker | **Reference-only** (child-process STT isolation, `RegisterHotKey` + 20ms `GetAsyncKeyState` PTT, fullscreen/lock checks) |
| 5 | [`Felix-au/GriffinX-Your-Local-AI-Assistant`](https://github.com/Felix-au/GriffinX-Your-Local-AI-Assistant) | Python ≥3.10 + PySide6 | **MIT** | Runtime `PySide6` (**LGPL-3.0 / GPL**); unpinned `piper-tts` (PyPI 1.8.0 is **GPL-3.0-or-later**) | Dormant (`6` ★, `2026-07-23`). Windows 10/11 only | `sounddevice` + `faster-whisper-medium.en` (`vad_filter=True`) | `cmd.exe /c start`, `taskkill`, `pyautogui` (no UIA, no browser DOM). Last-5 history + 👍/👎 fuzzy intent cache | **Reference-only** (fuzzy intent cache idea; note unsafe `_resolve_app` shell fallback to avoid) |
| 6 | [`Greninja110/Greninja-Personal_Assistant`](https://github.com/Greninja110/Greninja-Personal_Assistant) | Python 3.12 (Flask) + Tauri v2 | **UNLICENSED** (no `LICENSE` file anywhere) | Default copyright prohibits reuse/redistribution | Unmaintained (`1` ★, `2026-05-11`). Windows 10/11 only | `openWakeWord` custom ONNX + NeMo 0.6B / `faster-whisper` | 14-tier `SendInput`, `pywinauto` → WinRT OCR, `snowflake-arctic-embed-m-v2.0` (`0.05` ambiguity margin). Stateless | **Strictly NO code reuse** (unlicensed; conceptual ideas only) |

### 1.2 Newer Rust-Native Projects (2024–2026)

| Project | Stack & License | Relevance to VCA |
|---|---|---|
| [`cjpais/transcribe-rs`](https://github.com/cjpais/transcribe-rs) (`v0.3.12`) | Rust (`MIT`) | **Directly reusable.** Unified `SpeechModel` trait + built-in `SileroVad` (`vad-silero` feature) + `VadChunked`. With `features = ["onnx", "vad-silero"]`, builds on Windows MSVC with **zero CMake and zero LLVM/Clang** (uses prebuilt `ort` + pure-Rust `sentencepiece-rs`) and runs **Moonshine** (MIT), **Parakeet**, **SenseVoice**, and **Cohere**. |
| [`altunenes/parakeet-rs`](https://github.com/altunenes/parakeet-rs) (`v0.4.4`) | Rust (`MIT OR Apache-2.0`) | **Directly reusable.** Supports Parakeet-TDT/CTC 0.6B and streaming **Parakeet EOU 120M** (`160ms` chunks, native `<EOU>` detection). Note: pulls `tokenizers` → `onig_sys` (needs LLVM/Clang on Windows) and pins `ort =2.0.0-rc.15`. |
| [`mediar-ai/terminator`](https://github.com/mediar-ai/terminator) (`terminator-rs v0.24.32`) | Rust (`MIT`) | **Directly reusable / reference.** Windows UIA Playwright-like `Locator`, shallow container traversal, `WindowCache`, `CancellationToken`, normalized `SendInput`. (Exclude `terminator-mcp-agent` due to default `telemetry`/`sentry`.) |
| [`leexgone/uiautomation-rs`](https://github.com/leexgone/uiautomation-rs) (`uiautomation v0.25.3`) | Rust (`Apache-2.0`) | **Directly reusable.** Actively maintained (2026-11-21) wrapper over exact `windows = "0.62.2"` with ergonomic UIA tree/pattern/matcher APIs. |
| [`mrtozner/vox`](https://github.com/mrtozner/vox) (`v0.8.0`) | Rust (`MIT OR Apache-2.0` core; **GPL-3.0** if `piper`/`kokoro`/`dist` enabled) | **Reference-only (license quarantine on TTS features).** Top-tier Rust patterns: Silero v5.1 `SpeechSegmenter` (300ms pre-pad, 30s cap), 400ms mic gate ring, `CancellationToken` barge-in, bounded audio/history buffers, `amend_last_spoken` voice-truth history. |
| [`screenpipe/screenpipe`](https://github.com/screenpipe/screenpipe) | Rust (**Screenpipe Commercial License**) | **Do NOT reuse** — current versions are non-open-source commercial software. |
| [`espanso/espanso`](https://github.com/espanso/espanso) / [`jtroo/kanata`](https://github.com/jtroo/kanata) | Rust (`GPL-3.0` / `LGPL-3.0-only`) | **Reference-only** — copyleft licenses. |

---

## 2. Why Handy's Speech Ecosystem + Native Rust Core Fits VCA

1. **Speech Backend (Handy / `transcribe-rs` Ecosystem):**
   - Handy proved on Windows `x86_64` CPU/GPU that Rust-native audio capture (`cpal` + `rubato`), smoothed VAD (`SileroVad` / `EarshotVad` + `SmoothedVad`), and local ONNX/GGUF ASR (`Moonshine`, `Parakeet`, `Whisper`) deliver low-latency dictation without Python or cloud APIs.
   - Specifically, **`transcribe-rs` (`MIT`)** with `features = ["onnx", "vad-silero"]` supports **Moonshine Tiny/Base INT8 (`MIT`)** and **Silero VAD v4 (`MIT`)** with **zero CMake and zero LLVM/Clang** on Windows MSVC, while avoiding Whisper's 30-second padding penalty on short 1–3s voice commands like *"Open Chrome"*.
   - Handy's **MIT** architectural patterns—`SmoothedVad` (pre-roll + onset + hangover), `TranscriptionCoordinator` (debounce + release grace + cancel generation), `EngineSupervisor` (optional isolated worker + idle unload), and `paste_tx/windows.rs` (`WM_RENDERFORMAT` delayed-render clipboard + UAC `foreground_window_is_elevated()` check)—are cleanly adaptable into VCA's native Windows layer.
2. **Where VCA Differs from Handy:**
   - **No Tauri/WebView2 overhead:** VCA uses lightweight native Rust UI (`eframe`/`egui` + `tray-icon`) to keep idle RAM/CPU minimal on a 16 GB Ryzen 5 4600G system.
   - **Full Desktop & Browser Automation:** VCA adds Windows app discovery (`App Paths`, `Uninstall`, Start Menu `.lnk`), Win32 window management & UI Automation (`windows` + `uiautomation`), raw CDP browser automation (`tokio-tungstenite`), deterministic fast-path routing, bounded conversational context with cancellation/correction, and an authoritative Rust safety policy.

---

## 3. Selected Dependency Set & License Verification

All selected dependencies use permissive **MIT** or **Apache-2.0** licenses (with one optional weak-copyleft check avoided), build cleanly on `x86_64-pc-windows-msvc`, and require **zero CMake, zero LLVM/Clang, and zero NASM** for Phases 1–5.

| Phase | Crate | Version | SPDX License | Build / Runtime Role & Rationale |
|---|---|---|---|---|
| **1+** | `windows` | `0.62.2` | `MIT OR Apache-2.0` | Direct Win32 APIs: `ShellExecuteExW`, `CreateProcessW`, `EnumWindows`, `SetForegroundWindow`, `SendInput`, `WH_KEYBOARD_LL` (`SetWindowsHookExW`) + `RegisterHotKey`, Clipboard, COM `IShellLinkW`, integrity-level checks |
| **1+** | `uiautomation` | `0.25.3` | `Apache-2.0` | Windows UI Automation wrapper sharing `windows = "0.62.2"` (zero duplicate `windows` crate; isolated in Phase 4 COM STA worker) |
| **1+** | `winreg` | `0.56.0` | `MIT` | Registry discovery (`App Paths`, `Uninstall`) & opt-in Windows startup (`Run` key) |
| **1+** | `tokio` | `1.54.1` | `MIT` | Scoped async runtime (`rt-multi-thread`, `sync`, `macros`, `time`, `process`, `net`, `fs`) + `tokio-util` (`CancellationToken`) |
| **1+** | `serde`, `serde_json`, `toml` | `1.0.229`, `1.0`, `1.2.3+spec-1.1.0` | `MIT OR Apache-2.0` | Typed actions, structured diagnostics, `config.toml`, `applications.toml` |
| **1+** | `tracing`, `tracing-subscriber` | `0.1.44`, `0.3.23` | `MIT` | Microsecond structured event/span diagnostics & JSON/console logs |
| **1+** | `thiserror`, `anyhow` | `2.0.21`, `1.0.105` | `MIT OR Apache-2.0` | Explicit typed module errors and CLI/top-level propagation |
| **2+** | `cpal`, `ringbuf`, `rubato` | `0.18.2`, `0.6.0`, `5.1.0` | `Apache-2.0` / `MIT OR Apache-2.0` | Lock-free WASAPI audio capture (48 kHz device native) + pure-Rust 16 kHz mono resampling |
| **2+** | `transcribe-rs` | `0.3.12` | `MIT` | `features = ["onnx", "vad-silero"]`: Silero VAD v4 + Moonshine INT8 / Parakeet ONNX STT using single prebuilt `ort` (`onnxruntime.dll`) |
| **5+** | `tokio-tungstenite`, `reqwest` | `0.30.0`, `0.13.5` | `MIT` / `MIT OR Apache-2.0` | Raw CDP over `ws://127.0.0.1`. **Important:** use `reqwest` with `default-features = false, features = ["json"]` to avoid pulling `aws-lc-rs` (CMake + NASM) |
| **6** | `llama-cpp-2` (or managed `llama-server` HTTP) | `0.1.161` | `MIT OR Apache-2.0` | Deferred to Phase 6 (behind feature flag / sidecar) so Phases 1–5 need no CMake; CPU Zen 2 AVX2 `-t 6` with Q4_K_M 0.5B–1.5B + JSON grammar |
| **7** | `eframe` / `egui`, `tray-icon` | `0.37.0`, `0.27.0` | `MIT OR Apache-2.0` | Lightweight Rust-native status overlay, settings UI, and Windows system tray (`tray-icon` with `default-features = false`) |

### Critical Dependency Conflict Guardrails
1. **Single `ort-sys` Rule:** `ort-sys` declares `links = "onnxruntime"`. Never mix `transcribe-rs` (`ort 2.0.0-rc.12`) with `voice_activity_detector` (`=2.0.0-rc.10`) or `parakeet-rs` (`=2.0.0-rc.15`) in the same build graph. Using `transcribe-rs` with `vad-silero` keeps one `ort` version.
2. **Avoid `aws-lc-rs` / NASM:** Always keep `reqwest` `default-features = false` (no HTTPS/rustls needed for localhost `/json/version` CDP or local `llama-server`).
3. **Avoid GPL/NC Leakage:** Do not add `piper-tts`, `kokoro-tts` (`espeak-ng`), `PySide6`, `CC BY-NC-SA 4.0` wake-word models, or `screenpipe` code.

---

## 4. Local Speech Model Profile (CPU-Only Ryzen 5 4600G)

| Model | On-Disk Size (INT8) | Model License | Hardware Fit | Role in VCA |
|---|---|---|---|---|
| **Silero VAD v4** (ONNX) | ~2.2 MB | **MIT** | <1% of 1 CPU core, 30ms frames @ 16 kHz | Default speech segmentation / silence trimming |
| **Moonshine Tiny / Base** (ONNX INT8) | ~40–70 MB (Tiny) / ~90–130 MB (Base) | **MIT** | Fast Zen 2 CPU inference; variable-length input (no 30s chunk padding) | **Default fast voice-command & dictation STT** |
| **Parakeet-TDT 0.6B v2/v3** (ONNX INT8) | ~600–670 MB (~1.5–2 GB RAM) | **CC-BY-4.0** (v2 En) / **NVIDIA Open Model** (v3) | Higher accuracy + punctuation/casing; heavier DDR4 memory bandwidth | **Optional high-accuracy dictation profile** |
| **Whisper `tiny.en` / `base.en` GGML** | ~32–75 MB / ~57–145 MB | **MIT** | Well-known baseline, but 30s fixed context adds latency on short commands and requires CMake+LLVM if compiled via `whisper-rs` | Optional fallback only |
