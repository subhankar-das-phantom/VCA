# VCA — Final Development Audit & Stage 0 Baseline Freeze

> **Post-Audit Completion Notice (Updated 2026-12-01):** This document preserves the historical Stage 0 pre-Phase-6B/7/8 baseline audit snapshot (`374` tests). All subsequent implementation gates referenced in Section 4–6 — **Phase 6B** ([`PHASE_6B_VALIDATION.md`](PHASE_6B_VALIDATION.md)), **Phase 7** ([`PHASE_7_UI.md`](PHASE_7_UI.md)), **Phase 8 & Native Installer** ([`INSTALLATION.md`](INSTALLATION.md), [`RELEASE_CHECKLIST.md`](RELEASE_CHECKLIST.md)), and the refreshed project state ([`Vca Context Handoff.md`](../Vca%20Context%20Handoff.md)) — are now implemented (`395 passed, 0 failed, 10 ignored` on `cargo test -j 2`). Only one-time manual Chrome unpacked extension load (`chrome://extensions`) and refreshing the release build once the active GUI instance exits remain manual steps.

**Audit Date:** 2026-12-01  
**Target Platform:** Windows 11 x64 (`x86_64-pc-windows-msvc`), AMD Ryzen 5 4600G (6c/12t), 16 GB DDR4 RAM, integrated Radeon graphics (no discrete NVIDIA/CUDA GPU)  
**Crate:** `vca v0.1.0` (Rust edition `2024`, MSRV `1.88`, verified toolchain `rustc 1.100.1` / `cargo 1.100.1`)

---

## 1. Repository & Git Baseline State

- **Active branch:** `main`
- **Latest commit on `main`:** `4bdfd5d` (`phase6: allow concise topic drafting in ReasoningContext system prompt`) — 4 commits beyond `ec0c754` (`76062a2`, `bd86371`, `9cedf73`, `4bdfd5d`).
- **Uncommitted working-tree changes (post-`4bdfd5d`):**
  - Modified (`11` files):
    - `src/config/schema.rs`, `src/config/mod.rs`, `src/reasoning/mod.rs`, `src/main.rs` — added optional `ReasoningBackend::Ollama` (`ollama_endpoint`, `ollama_model`) alongside `ReasoningBackend::LlamaServer`.
    - `src/reasoning/llama_server.rs` — shared `pub(crate)` bounded error/token helpers and updated test struct default.
    - `src/automation/windows/input.rs` — changed `type_text` Win32 `SendInput` from 256-event bursts to per-character UTF-16 dispatch with `2 ms` pacing to prevent dropped/repeated keystrokes in Windows 11 WinUI 3 Notepad.
    - `src/reasoning/validator.rs` — added `normalize_action_ordering()` so leading desktop input actions reorder behind late `OpenApplication`/`FocusApplication`/`WaitForWindow` steps for the same target.
    - `src/reasoning/context.rs` — tightened Rules 1, 2, and 7 (`target` required on app actions, no unlisted ID invention, ordered `focus_application` + single `type_text` for composition).
    - `src/intent/parser.rs`, `src/resolver/reference.rs`, `src/planner/session.rs` — restricted `"go to <unknown>"` from falling back to `FocusControl`, added CommandMode-only STT phonetic alias normalization (`"jammy-nine"` -> `"gemini"`, `"charger pretty"` -> `"chatgpt"`), and added `WaitForElement` + `TypeText` + `SubmitPrompt` enrichment when a live `BrowserController` navigates to Gemini/ChatGPT with a prompt query.
  - Untracked (`2` files):
    - `src/reasoning/ollama.rs` — loopback-only `OllamaManager` implementing `ReasoningProvider` with NDJSON streaming, `/api/tags` readiness check, and automatic `ollama serve` startup/cleanup on `127.0.0.1:11434`.
    - `Vca Context Handoff.md` — legacy Phase 5 handoff document (`0e96926` snapshot) left untracked in workspace root.
- **Gitignored local config (`config/local.toml`):** Sets `[reasoning] enabled = true, backend = "ollama", ollama_endpoint = "http://127.0.0.1:11434", ollama_model = "q35-2b-igpu:latest"`. Tracked `config/default.toml` remains `[reasoning] enabled = false`.

---

## 2. Stage 0 Verification Baseline (`2026-12-01`)

| Check | Result | Scope & Notes |
|---|---|---|
| `cargo fmt --all -- --check` | **PASSED** (`0` diffs) | Whole workspace |
| `cargo clippy --all-targets -j 2 -- -D warnings` | **PASSED** (`0` warnings) | Lib, bin, and all 18 integration test targets |
| `cargo test -j 2 --tests` | **PASSED** (`374 passed`, `0 failed`, `10 ignored`) | `240` lib unit tests + `134` integration tests across `19` test binaries; `10` live Windows desktop/hardware/chrome tests in `tests/windows_integration.rs` are `#[ignore]` opt-in |
| `cargo build -j 2 --bin vca` | **PASSED** | Built `target\debug\vca.exe` |
| `cargo build --release` | **Deferred (file lock)** | `target\release\vca.exe` (`10,908,160` bytes, modified `2026-12-01 19:13:31`) is currently locked by active user process PID `14760` (`vca.exe listen`) |
| `.\target\debug\vca.exe reasoning-status` | **PASSED (`ready: true`)** | Active local config uses Ollama (`http://127.0.0.1:11434`, `q35-2b-igpu:latest`) |
| `.\target\debug\vca.exe chrome-bridge-test --live` | **NOT READY (`BridgeUnavailable`)** | Pipe `\\.\pipe\vca-chrome-bridge` absent; manifest installed at `%LOCALAPPDATA%\VCA\native-messaging\vca-nm-host.json`, Chrome unpacked `extension/` not yet loaded |

*Build note:* On this 16 GB Ryzen 5 4600G system, parallel test compilation with default job counts hit Windows pagefile exhaustion (`os error 1455`) when a local LLM was resident; `-j 2` builds and tests cleanly.

---

## 3. Codebase Inventory & Completed Functionality

| Subsystem | Location | Status | Notes |
|---|---|---|---|
| Configuration | `src/config/{mod.rs, schema.rs, loader.rs}` | Implemented (CLI-oriented) | Loads `config/local.toml` then `config/default.toml`; merges `applications.example.toml` + `applications.toml` + `%APPDATA%\VCA\applications.toml` |
| Audio capture & resample | `src/audio/{capture.rs, resampler.rs, ring_buffer.rs}` | Complete (Phase 2) | `cpal` WASAPI capture, lock-free `ringbuf`, `rubato::Fft` 16 kHz mono, disconnect retention |
| Speech VAD & STT | `src/speech/{vad.rs, engine.rs, worker.rs, model_manager.rs}` | Complete (Phase 2) | `silero_vad_v4.onnx` (`1.81 MB`), `moonshine-base` & `moonshine-tiny` INT8, `onnxruntime.dll` (`15.8 MB`), explicit `vca models download` |
| Windows automation & PTT | `src/automation/windows/{discovery.rs, hotkey.rs, input.rs, launcher.rs, uia.rs, window.rs}` | Complete (Phase 1 & 4) | Dynamic App Paths / Start Menu `.lnk` / WindowsApps / Registry / PATH discovery; `WH_KEYBOARD_LL` + `RegisterHotKey` cancel; isolated `vca-uia-sta` COM STA worker (`uiautomation 0.25.3`); elevation/PID/HWND foreground verification |
| Deterministic intent & context | `src/intent/parser.rs`, `src/conversation/{context.rs, dictation.rs, state.rs}`, `src/resolver/reference.rs` | Complete (Phase 3) | Fast-path NL parser (`< 0.1 ms`), bounded `TaskContext`, `DictationMode` literal isolation, `ReferenceResolver` disambiguation |
| Execution & workflows | `src/execution/{action.rs, cancellation.rs, engine.rs, result.rs, workflow.rs}`, `src/planner/{session.rs, voice.rs}` | Complete (Phase 1–5) | Generation-stamped cancellation, `Resumable` steps, window pinning, `VoicePipelineCoordinator` |
| Unified UIA + CDP interaction | `src/interaction/{contracts.rs, resolver.rs, coordinator.rs, native_uia.rs, browser_cdp.rs}` | Complete (Unified) | Shared `InteractionBackend` across native UIA controls/dialogs and Chrome CDP |
| Local browser & NM bridge | `src/browser/` (12 files), `src/native_messaging/` (3 files), `extension/` (4 files) | Implemented; live NM test pending | Loopback CDP actor, dedicated profile, JS blocklist, `UntrustedDataGuard` `ReadPage` quarantine, Chrome MV3 extension (`appenmknalkpliajihhbmolknikffipc`) |
| Optional Phase 6 reasoning | `src/reasoning/` (8 files) | Implemented; live Phase 6B gate pending | `LlamaServerManager` (`Qwen3-4B-Q4_K_M`, `Qwen3-1.7B-Q4_K_M`, `llama-server.exe`), `OllamaManager` (`q35-2b-igpu`), strict JSON schema + `ActionProposal` validation + injection boundary |
| Safety policy | `src/safety/{policy.rs, risk.rs}` | Complete & authoritative | `Safe` / `Confirm` / `Blocked` classification, `UntrustedDataGuard`, workflow-bound `PendingConfirmation` |
| Diagnostics | `src/diagnostics/{logging.rs, metrics.rs}` | Partial (console only) | Monotonic `StageTimestamps` & `GetProcessMemoryInfo`/`GetProcessTimes` exist; `logging.rs` only initializes stdout/stderr `tracing_subscriber` |
| CLI entry point | `src/main.rs` (`2,720` lines) | Complete (CLI only) | 17 CLI subcommands + `chrome-extension://` stdio auto-entry |
| Native Desktop UI & Tray | *(none)* | **Not started (0%)** | Zero Win32 window, system tray (`Shell_NotifyIconW`), or settings UI code exists |
| Packaging & release | *(none)* | **Not started (0%)** | No MSI/installer, uninstaller, single-instance guard, or SHA-256 release artifacts |

---

## 4. Incomplete Functionality, Technical Debt & Risks

### 4.1 Phase 6B Live Validation Gate Gaps
1. **Chrome Extension Live Verification (Blocked on Manual Extension Load):**
   - `vca install-nm-host` registry key & manifest exist, and all 8 offline pipe/stdio tests in `tests/chrome_bridge_tests.rs` pass.
   - However, `extension/` has **not** yet been loaded unpacked in Chrome (`chrome://extensions`), so `chrome-bridge-test --live` fails with `BridgeUnavailable` and live normal-profile tab listing, authenticated session preservation, tab switch/close, cancellation, and `chrome://` rejection remain unverified live.
2. **Qwen3-4B Live Interactive + Contention Gate (`CHROME + IDE`):**
   - `Qwen3-4B-Q4_K_M` achieved `9/10` on `vca reasoning-bench` (`p50 = 6.24 s`, `p95 = 7.63 s`, `2.22 GB` private RAM, `32.9%` CPU) and `q35-2b-igpu` via Ollama achieved `9/10` (`p50 = 2.43 s`), while offline `tests/reasoning_safety_tests.rs` + `tests/reasoning_adversarial_tests.rs` cover schema, prompt injection, timeout, crash, and dictation exclusion.
   - Full live voice end-to-end validation specifically with `Qwen3-4B-Q4_K_M` under simultaneous Chrome + IDE memory pressure (system RAM, VCA RSS, `llama-server` RSS, audio responsiveness during inference, and UI responsiveness) is not yet recorded in `docs/PERFORMANCE.md`.
   - Note also: `q35-2b-igpu` is a uncommitted local Ollama addition (`config/local.toml`); `Qwen3-4B-Q4_K_M` remains the tracked `llama-server` accuracy baseline until Phase 6B sign-off decides default recommendations.

### 4.2 Architectural & Phase 7/8 Readiness Gaps
1. **Monolithic `src/main.rs` (`106 KB` / `2,720` lines):** Audio init, hotkey thread wiring, `VoicePipelineCoordinator` `tokio::select!` loop, and CLI diagnostics/benchmarks are tightly coupled inside `main.rs` printing directly to `stdout`. Phase 7 requires extracting a clean shared runtime/event facade so CLI (`vca listen`) and the Win32 GUI/tray drive the **exact same engine** without duplication.
2. **Configuration Write/Migration Lifecycle Missing:** `load_vca_config` reads `config/local.toml` or `config/default.toml`, with no `config_version`, no user-writable `%APPDATA%\VCA\config.toml` persistence, no startup validation/recovery backup, and no safe settings save API for the Phase 7 Settings UI.
3. **File Logging & Redacted Diagnostics Export Missing:** `src/diagnostics/logging.rs` writes only to stdout/stderr via `tracing_subscriber::fmt()`. Phase 7 (`Open logs folder` / `Diagnostics`) and Phase 8 (`8.5`) need bounded, rotating local log files with strict redaction of sensitive dictation/password fields.
4. **No Single-Instance / Power / Shutdown Integration:** `vca` lacks a Windows named mutex (`CreateMutexW`) for desktop mode, `WM_QUERYENDSESSION`/`WM_ENDSESSION` logoff handling, and `WM_POWERBROADCAST` sleep/resume recovery.
5. **Uncommitted Working Tree State:** The 11 modified files + `src/reasoning/ollama.rs` + `Vca Context Handoff.md` must be cleanly committed (after resolving whether `Vca Context Handoff.md` should be removed or archived) to freeze the Stage 0 / Phase 6B baseline before Phase 7 begins.

### 4.3 Security Audit Preview (Items to Verify in Phase 8)
- **Already strong:** Authoritative Rust `SafetyPolicy` + `UntrustedDataGuard`; `#[serde(deny_unknown_fields)]` `ActionProposal` omitting shell/delete/overwrite/arbitrary paths; `Runtime.evaluate` / arbitrary JS blocklist in both Rust and `extension/background.js`; pinned extension ID `appenmknalkpliajihhbmolknikffipc`; loopback-only (`127.0.0.1`) `llama-server`, `OllamaManager`, and CDP transport; elevation (UIPI) + foreground `HWND`/PID pinning; `DictationMode` literal isolation.
- **Requires explicit verification / hardening before release:**
  1. Named pipe ACL/DACL on `\\.\pipe\vca-chrome-bridge` (`src/native_messaging/host.rs`) — verify current user SID restriction in addition to `reject_remote_clients(true)`.
  2. Config TOML permission/path safety when saving user settings to `%APPDATA%\VCA\` and restoring previous config on invalid edits.
  3. Ensuring UI activity timeline and rotating file logs enforce the exact same password/dictation redaction rules (`redact_sensitive_text`, `is_password`) as `BrowserInteractor` and `NativeMessagingHost`.
  4. Auditing `OllamaManager` child-process cleanup, `OLLAMA_ORIGINS`/`127.0.0.1:11434` exposure, and `ollama` binary path resolution (`PATH` hijacking vs explicit trusted install location).

---

## 5. Phase 7 UI Architecture Decision Proposal

**Recommended Approach:** **Pure Native Win32 (`windows` crate `0.62.2` — already compiled in `Cargo.toml`)** on a dedicated `vca-ui` OS thread.

### Why Native Win32 Fits VCA Best
1. **Zero new GUI runtime / zero GPU contention:** VCA already depends on `windows = "0.62.2"` with `Win32_UI_WindowsAndMessaging` and `Win32_UI_Shell`. Unlike `eframe`/`egui` (`wgpu`/`glow`), Electron, or Tauri, pure Win32 adds **zero external runtimes**, **zero browser processes**, and **~2–5 MB UI memory**, avoiding Radeon iGPU/VRAM contention when local speech + reasoning models are loaded.
2. **Native Windows Accessibility & Keyboard Navigation:** Standard Win32 windows/controls, `WS_TABSTOP`, dialog navigation (`IsDialogMessageW`), accelerators, and native focus semantics work directly with Windows Narrator and keyboard-only control.
3. **Native System Tray & Lifecycle Integration:** `Shell_NotifyIconW`, `TrackPopupMenuEx`, `WM_DPICHANGED` (Per-Monitor DPI v2), `WM_SETTINGCHANGE` / `DwmSetWindowAttribute` (light/dark mode), and `WM_ENDSESSION` / `WM_POWERBROADCAST` integrate on one clean `GetMessageW` loop without fighting third-party event-loop abstractions.
4. **Strict Separation from Engine:**
   - Dedicated `vca-ui` thread owns only `HWND`s, tray state, and read-only view snapshots.
   - Existing `VoicePipelineCoordinator`, `VcaSession`, `ExecutionEngine`, `WindowsUiaWorker`, `BrowserController`, `SpeechPipelineWorker`, and `ReasoningProvider` stay unchanged underneath behind a shared runtime controller (`VcaRuntime`) used by both CLI (`vca listen`) and Desktop GUI.
   - Bounded async event bridge (`sync_channel`/`mpsc` capacity `128` Engine→UI + `PostMessageW(hwnd, WM_APP_VCA_EVENT, 0, 0)` wakeup; `mpsc` capacity `32` UI→Engine commands) ensures the UI thread **never** blocks on STT, LLM inference, UIA, or CDP, and engine cancellation never waits on the UI.

---

## 6. Recommended Execution Gate Order

1. **Clean Baseline Freeze:** Review and commit (or clean up `Vca Context Handoff.md`) the current post-`4bdfd5d` working tree so Git is clean at baseline.
2. **Phase 6B Live Validation Gate:**
   - User loads `extension/` unpacked in `chrome://extensions` and approves normal Chrome test run -> run `chrome-bridge-test --live` and all 8 Section B checks.
   - Run full Section A + Section C validation (`Qwen3-4B-Q4_K_M` live workflow + Ryzen 5 4600G memory/CPU/latency with Chrome + IDE open) and record real measured numbers in `docs/PERFORMANCE.md`.
3. **Begin Phase 7** only after Phase 6B gate passes and the UI architecture proposal is approved.
