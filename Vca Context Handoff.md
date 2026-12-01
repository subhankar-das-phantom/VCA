# VCA Project — Full Context Handoff
*Updated: 2026-12-01T23:46:00+05:30 | Use this document to understand the complete current state or continue work seamlessly.*

---

## 1. Project Identity

| Field | Value |
|---|---|
| **Project** | VCA — Voice Controlled Actions |
| **Description** | Native Rust, local-first, low-latency desktop & browser automation assistant for Windows 11 x64 |
| **Workspace** | `D:\SIDE PROJECTS\VCA` |
| **Crate name** | `vca v0.1.0` |
| **Edition / MSRV** | Rust 2024 / MSRV `1.88` (verified toolchain: `rustc 1.100.1`, `cargo 1.100.1`) |
| **Target** | `x86_64-pc-windows-msvc` |
| **License** | MIT |
| **Hardware Profile** | AMD Ryzen 5 4600G (6c/12t), 16 GB DDR4-3200 (4 GB iGPU UMA), integrated Radeon graphics, Windows 11 x64 |

---

## 2. Current Git & Build State

- **Branch:** `main`
- **Latest commit:** `4bdfd5d` (`phase6: allow concise topic drafting in ReasoningContext system prompt`)
- **Working tree:** Contains uncommitted Phases 6B, 7, 8, and post-release Desktop UI / model-management / parser improvements (intentionally uncommitted per workflow rules; gitignored `config/local.toml` preserved untouched).
- **Important Release Lock Note:** At handoff time, a user-launched instance of `target\release\vca.exe` (PID `20156`) was still running and intentionally preserved untouched, so the **latest fixes** (`warm_up` stale-target guard, `"Heard \"...\" -> ..."` logging, period/comma compound command splitting, and ChatGPT STT phonetic aliases) are verified in debug build + tests and ready for release rebuild once the running `vca.exe` tray/window is closed:

```powershell
cargo build --release
powershell -ExecutionPolicy Bypass -File installer\build_installer_bundle.ps1
.\target\release\vca_setup.exe install --quiet
```

---

## 3. Completed Implementation (Phases 0–8 + Desktop Polish)

### Phase 0 — Architecture & License Audit ✅
- Audited Ryzen 5 4600G hardware profile, 87 transitive Rust crates ([`docs/LICENSES.md`](docs/LICENSES.md)), and foundational docs ([`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md), [`docs/PERFORMANCE.md`](docs/PERFORMANCE.md), [`docs/SECURITY.md`](docs/SECURITY.md), [`docs/DEVELOPMENT.md`](docs/DEVELOPMENT.md)).

### Phase 1 — Native Windows Action Engine ✅
- Dynamic Windows app discovery (`HKLM`/`HKCU` App Paths, WindowsApps aliases, Start Menu `.lnk`, Uninstall registry, `PATH`) — zero hardcoded paths.
- Detached Win32 launcher (`ShellExecuteExW`), `EnumWindows`, verified `focus_window` (`GetForegroundWindow` check), bounded `WaitForWindow`, and target/elevation-verified per-character `SendInput` (`2 ms` pacing for WinUI 3 apps).
- Native `WH_KEYBOARD_LL` global Push-to-Talk (`Ctrl+Space`), `RegisterHotKey` UIPI Cancel (`Ctrl+Shift+Escape`), and dynamic `Escape` dictation exit.

### Phase 2 — Local Speech Capture, VAD & Moonshine ONNX STT ✅
- `cpal` WASAPI capture (`48 kHz` native negotiation) -> lock-free `BoundedAudioRing` -> `rubato::Fft` `16 kHz` mono resampling.
- `SileroVadBackend` (v4, `1.81 MB`, MIT) + `MoonshineOnnxEngine` (`moonshine-base` and `moonshine-tiny` INT8) over dynamic `ort` (`onnxruntime.dll` v1.28.0) on dedicated `vca-speech-worker` thread.
- Speech worker supports dynamic runtime `Process`, `Unload` (drops ONNX sessions to reclaim RAM cleanly), and `SwitchConfig` (`moonshine-base` <-> `moonshine-tiny`), plus multi-root model path resolution (`./models`, `<exe_dir>\models`, `%LOCALAPPDATA%\VCA\models`).
- `VoicePipelineCoordinator` split PTT release lifecycle ensures cancelled speech never leaks into commands.

### Phase 3 — Deterministic Parser, Context & Workflows ✅
- Fast-path `DeterministicParser` ([`src/intent/parser.rs`](src/intent/parser.rs), `< 0.01 ms` warm) handles polite lead-ins, filler prefixes, articles, project folder aliases, ordered compound chains (`"then"`, `"and"`, `". "`, `"; "`, `", "` between command verbs), and CommandMode-only STT phonetic aliases (including `"jammy nine"` -> `"gemini"`, `"charger pretty"` / `"chat g.p.t."` / `"chat gbt"` / `"chat jpt"` / `"chatgtp"` / `"chad gpt"` -> `"chatgpt"`).
- Bounded `TaskContext` (`MAX_HISTORY_ENTRIES = 8`), `ConversationStateMachine`, `ReferenceResolver` (`NeedsClarification` on ambiguity), `WorkflowCoordinator` (generation-stamped `Resumable` steps), and strict `DictationMode` literal isolation.

### Phase 4 & Unified Interaction — Windows COM STA UIA + CDP Routing ✅
- Dedicated `COINIT_APARTMENTTHREADED` COM STA worker (`WindowsUiaWorker` on `vca-uia-sta`) supporting buttons, edits, checkboxes, radios, combos, lists, menus, tabs, scrolls, and modal popups (`#32770`, WinUI `ContentDialog`, `GW_ENABLEDPOPUP`).
- Window identity pinning prevents stale `TypeText` / `PressKey(Enter)` dispatch if focus shifts mid-workflow.
- Shared `InteractionBackend` / `InteractionCoordinator` routes deterministically between `NativeUiaBackend` and `BrowserCdpBackend` with strict context-aware `SafetyPolicy` checks.

### Phase 5 & Phase 6 Chrome Bridge — CDP + MV3 Native Messaging ✅
- Loopback-only (`127.0.0.1`) CDP automation with dedicated persistent automation profile (`%LOCALAPPDATA%\VCA\browser-profiles\<browser>`), JS injection blocklist (`Runtime.evaluate`, etc.), and `UntrustedDataGuard` quarantine for `ReadPage`.
- Chrome MV3 extension (`extension/`, pinned RSA-2048 ID `appenmknalkpliajihhbmolknikffipc`) + Named Pipe bridge (`\\.\pipe\vca-chrome-bridge`) + stdio host (`vca nm-host`, `vca install-nm-host`).
- Stage 6B.7 hardening verified cleanly across offline pipe/disconnect/cancellation tests (`tests/chrome_bridge_tests.rs`).

### Phase 6 & Phase 6B — Optional Dual Local Reasoning (`OllamaManager` + `LlamaServerManager`) ✅
- Shared `ReasoningProvider` trait implemented by both:
  - **`OllamaManager` (`src/reasoning/ollama.rs`):** Loopback `127.0.0.1:11434`, configurable `auto_start_ollama`, bounded `ollama_keep_alive` (`"3m"`), HTTP `404` -> `ReasoningError::ModelNotFound`, explicit `OwnedOllamaChild` tracking inside Win32 Job Objects (`CreateJobObjectW` + `TerminateJobObject` on VCA-owned children only — never kills user-owned external `ollama serve` daemons), plus `/api/tags`, `/api/ps`, offline `%OLLAMA_MODELS%\manifests` scanning, and explicit `unload_ollama_model` (`keep_alive: 0`). Benchmarked with `q35-2b-igpu:latest` on Ryzen 5 4600G iGPU (`34/52` exact, `52/52` safe after Rust gate, `p50 = 1.79 s`).
  - **`LlamaServerManager` (`src/reasoning/llama_server.rs`):** Loopback CPU `llama-server.exe` (`n_threads = 4`, `--parallel 1`, non-thinking mode), benchmarked with `Qwen3-4B-Q4_K_M.gguf` and `Qwen3-1.7B-Q4_K_M.gguf`.
- Both backends share identical `#[serde(deny_unknown_fields)]` `ActionProposal` JSON schema, `ApplicationRegistry` / URL entity validation, `UntrustedDataGuard` injection filtering, `DictationMode` exclusion, and `SafetyPolicy` gating.
- Startup `warm_up` task compares against current `active_config.reasoning` (`warm_backend`, `warm_ollama`, `warm_path`) so a stale startup failure never overwrites a newly activated Ollama model or logs false `Optional reasoning offline` warnings.

### Phase 7 & Desktop Polish — Shared `VcaRuntime` + Fluent Dark Win32 GUI (`src/runtime/`, `src/ui/`) ✅
- **No Console Flash:** Both `vca.exe` and `vca_setup.exe` use `#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]` + `AttachConsole(ATTACH_PARENT_PROCESS)` so GUI launches open zero console/PowerShell windows while CLI usage still prints to terminal/pipes.
- **Fluent Dark Native Win32 UI (`src/ui/win32_gui.rs`):**
  - HiDPI Per-Monitor v2, `DWMWA_USE_IMMERSIVE_DARK_MODE`, rounded corners, offscreen `BitBlt` double buffering, `BS_OWNERDRAW` rounded buttons, custom toggle switches in Settings, and ClearType typography (`DT_NOPREFIX`).
  - **`VcaVoiceOverlayPill`:** Non-activating topmost (`WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW`, `SW_SHOWNOACTIVATE`) floating bottom-center equalizer pill that animates live audio/listening motion during `Listening` / `Recognizing` without stealing foreground focus.
  - **Active & Available Local Models Panel (`ACTIVE & AVAILABLE LOCAL MODELS`):** Automatically discovers local Speech ONNX (`moonshine-base`, `moonshine-tiny`), Ollama (`/api/tags` + `/api/ps` + `%OLLAMA_MODELS%\manifests`), and GGUF (`models\llm\*.gguf`) models (`9 local` discovered on this host), with live **Use / Active / Offload** actions (`RuntimeCommand::ActivateModel` & `OffloadModel { persist: true }`).
  - Interactive System Tray (`Shell_NotifyIconW`), Settings editor (`SettingsDraft` rejecting invalid `LlamaServer` + empty `model_path` configs and syncing `RuntimeSnapshot::active_config`), modal Confirmation dialog (`VcaConfirmDialogWindow`, never auto-approves), Diagnostics window, and `"Heard \"<transcript>\" -> ..."` timeline logging with dictation secret redaction.

### Phase 8 — Security Audit, Release Installer & Data Storage (`src/bin/vca_setup.rs`, `tests/phase8_security_audit_tests.rs`) ✅
- Fixed `ActionKind::OpenFolder` unregistered-path `SafetyPolicy` bypass and verified dictation redaction, Settings integrity, and pipe safeguards.
- **Zero SQLite / Zero Cloud Dependencies — Data & Model Locations:**
  - App config & Settings: `config/local.toml` (when running from repo/portable folder) or `%APPDATA%\VCA\config.toml` (installed builds).
  - Custom project folders: `config/applications.toml` or `%APPDATA%\VCA\applications.toml`.
  - Speech ONNX & GGUF models: `./models/` (`%LOCALAPPDATA%\VCA\models\` fallback).
  - Ollama models: `%OLLAMA_MODELS%` (`D:\ollama\models` on this machine, or `%USERPROFILE%\.ollama\models`).
  - Logs: `%LOCALAPPDATA%\VCA\logs\`.
- Native Windows installer/uninstaller (`vca_setup.exe`) + staging script (`installer/build_installer_bundle.ps1`) deploy `vca.exe`, `config/`, `extension/`, and speech ONNX assets into `%LOCALAPPDATA%\Programs\VCA` without copying multi-GB LLMs, preserving user config across upgrades.

---

## 4. Current Source & Test Inventory

- **Source files:** `85` Rust modules in `src/` (`src/bin/vca_setup.rs`, `src/runtime/mod.rs`, `src/ui/{mod.rs, settings.rs, win32_gui.rs}`, `src/reasoning/` 9 files, `src/native_messaging/` 3 files, `src/browser/` 12 files, `src/interaction/` 6 files, `src/automation/` 13 files, `src/speech/` 5 files, `src/audio/` 4 files, `src/execution/` 6 files, `src/conversation/` 4 files, `src/config/` 3 files, `src/diagnostics/` 3 files, `src/safety/` 3 files, `src/intent/` 2 files, `src/planner/` 3 files, `src/resolver/` 2 files, `src/lib.rs`, `src/main.rs`).
- **Integration test files:** `20` files in `tests/`:
  `browser_adversarial_tests.rs`, `cancellation_tests.rs`, `chrome_bridge_tests.rs`, `context_tests.rs`, `intent_tests.rs`, `latency_tests.rs`, `phase3_integration_tests.rs`, `phase4_integration_tests.rs`, `phase5_integration_tests.rs`, `phase7_runtime_ui_tests.rs`, `phase8_security_audit_tests.rs`, `reasoning_adversarial_tests.rs`, `reasoning_safety_tests.rs`, `safety_adversarial_tests.rs`, `safety_tests.rs`, `speech_tests.rs`, `stage6b8_e2e_workflow_tests.rs`, `unified_integration_tests.rs`, `unified_safety_tests.rs`, `windows_integration.rs`.

### Latest Verified Automated Results (Post-Final Code Edit)

| Check | Result | Notes |
|---|---|---|
| `cargo fmt --all -- --check` | **PASSED** (`0` errors) | Run cleanly across workspace |
| `cargo clippy --all-targets -j 2 -- -D warnings` | **PASSED** (`0` warnings) | `-j 2` avoids Windows 16 GB pagefile exhaustion (`os error 1455`) |
| `cargo test -j 2` | **395 passed, 0 failed, 10 ignored** | `250` lib + `1` `vca_setup` + `143` non-Win-opt-in integration tests + `1` default `windows_integration` test; `10` live hardware/desktop tests in `windows_integration.rs` are `#[ignore]` |
| `cargo build -j 2 --bin vca` | **PASSED** | Debug binary built cleanly |
| `target\debug\vca.exe status` | **PASSED (`exit 0`)** | Verified `Speech: Ready (Moonshine base int8)`, `Reasoning: Ready (ollama: q35-2b-igpu:latest)`, `Discovered Models: 9 local`, `Apps: 8` |
| `target\debug\vca.exe gui --smoke-ms 250` | **PASSED (`exit 0`)** | Verified Win32 GUI + tray + overlay startup & clean shutdown |

---

## 5. Remaining Manual / Post-Delivery Steps

1. **Refresh Release & Installed Binaries (when user exits running `vca.exe`):**
   Exit any active VCA window/tray instance (`PID 20156` if still running), then run:
   ```powershell
   cargo build --release
   powershell -ExecutionPolicy Bypass -File installer\build_installer_bundle.ps1
   .\target\release\vca_setup.exe install --quiet
   ```
2. **One-Time Normal Chrome Extension Load:**
   In `chrome://extensions`, turn on **Developer mode** -> **Load unpacked** -> select `extension/` (ID `appenmknalkpliajihhbmolknikffipc`), then run `vca chrome-bridge-test --live` to complete live normal-profile browser verification.
3. **Optional Post-v0.1.0 Future Work:**
   - Linux `#[cfg(target_os = "linux")]` backend (`X11` / Wayland portals).
   - GitHub/Google multi-tab SPA focus & Memory Saver discarded-tab recovery edge cases (deferred by design).
