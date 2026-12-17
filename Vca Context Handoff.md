# VCA Project — Full Context Handoff (Complete Master History & Current State)
*Updated: 2026-12-17 | Preserves Phases 0–8 foundation AND documents Autonomous Evolution Cycles 1–5 (`e110d1c`: Voice/Cancel Telemetry, Conversational Repairs, Win32 Service Chips + Clarification State, `vca doctor`/`privacy`, Parakeet Installer Fix, Sustained 60-Turn/20-OCR Soaks, `482` Automated Tests + `15/15` Non-Interactive Live Win11 Checks).*

---

## 1. Project Identity

| Field | Value |
|---|---|
| **Project** | VCA — Voice Controlled Actions |
| **Description** | Lightweight, local-first, native Rust Windows desktop & browser automation agent controlled by voice or desktop UI |
| **Workspace** | `D:\SIDE PROJECTS\VCA` |
| **Crate name** | `vca v0.1.0` |
| **Edition** | Rust 2024 |
| **Min Rust** | 1.88 (verified toolchain: `rustc 1.100.1`, `cargo 1.100.1`, `clippy 0.1.100`, `rustfmt 1.11.0-stable`) |
| **Target** | `x86_64-pc-windows-msvc` |
| **License** | MIT |
| **Hardware Profile** | AMD Ryzen 5 4600G (6 cores / 12 threads, Zen 2, AVX2), 16 GB DDR4-3200 (4 GB BIOS UMA iGPU reservation), integrated AMD Radeon graphics, no discrete CUDA GPU, Windows 11 Build 26300 |
| **Zero-Cost Guarantee** | Zero mandatory cloud APIs, zero API keys, zero Python/Node/Electron/Tauri, zero SQLite |

---

## 2. Git History & Current Repository State

```text
Branch: main
Recent timeline (newest -> baseline):
  e110d1c  Cycle 5 Iteration F: add sustained soak tests, fix Parakeet setup dir & harden incognito/CDP guards
  3ba84cd  Cycle 5 Iteration E: add runtime privacy visibility and preserve 86.5% local reasoning safety
  b18765b  Cycle 5 Iteration D: implement read-only vca doctor and harden setup Parakeet/upgrade recovery
  eb7c45a  Cycle 5 Iteration C: distinguish clarification state in Win32 GUI and verify fault resilience
  c855632  Cycle 5 Iteration B: improve conversational follow-ups, other-tab handling, and desktop compatibility coverage
  0895cf5  Cycle 5 Iteration A: add end-to-end voice turn and cancellation telemetry
  1a83411  docs: record Cycle 4 hardening, 86.5% Ollama eval, live Chrome/speech bench & 461 passing tests
  2c33542  Cycle 4 Iteration E: Wake occluded Chrome CDP tabs via Page.bringToFront before interaction
  1793078  Cycle 4 Iteration D: Speech bench multi-model fix, GUI task/chat controls & Blocked state, incognito leak audit
  7582d51  Cycle 4 Iteration C: Harden UIA/OCR interaction, browser link-nav recovery & live Chrome suite
  52d9a42  feat(reasoning): optimize prompt budget, repair path/quote escapes & reach 86.5% Ollama eval accuracy
  d0de549  feat(workflow): distinguish step outcome states, enforce idempotency & add Cycle 4 E2E suite
  a8487d2  docs: record Cycle 3 verification totals, OCR/Ollama benchmarks, security perimeter & updated handoff
  b136e0d  Complete Autonomous Evolution Cycle 3: Local OCR, visual targeting, capability planner & structured context
  7f6aaee  Add isolated incognito browser automation and same-chat AI tab continuation
  b6a0e3f  Fix ChatGPT/Gemini submission, active-tab CDP auto-attach, contenteditable discovery & Turn-2 prompts
  b50149a  Use shallow DOM.getDocument (depth 2) + per-candidate describeNode for live ChatGPT/Gemini Chrome bridge
  7675e2b  Add NVIDIA Parakeet TDT 0.6B v3 INT8 speech engine and activate high-accuracy STT
  3ea2f87  Handle conversational lead-ins, bare ask chains, and ChatGPT/Gemini open_application fallback in reasoning
  c628f18  Fix Target.getTargetInfo tab_id mismatch on Chrome NM bridge and support ChatGPT 'charge a bit' + 'ask it' chains
  7f5afae  Harden vca_setup upgrades over locked installed binaries and update docs
  60a2fea  Fix Chrome >1MiB AXTree bridge, ChatGPT STT aliases, loading states, stale overlay captions & Ollama cold timeout
  d89ed66  docs: merge complete Phases 0-8 history and current state into Vca Context Handoff.md
  f018675  Complete Phases 6B-8: Ollama iGPU runtime, Fluent Dark Win32 UI, model management, installer & docs
  4bdfd5d  phase6: allow concise topic drafting in ReasoningContext system prompt
  76062a2  phase6: auto-load config/local.toml and warm reasoning in listen mode
  9cedf73  docs: clarify --config config/local.toml for enabling Phase 6 reasoning
  bd86371  docs: add Phase 1-6 interactive testing prompts and verification guide
  ec0c754  phase6(wave4): refine schema/prompt, benchmark Qwen3-1.7B vs 4B, and update docs
  beee35a  Merge Agent D (Safety, Adversarial & Chrome Bridge Tests)
  59cdc6a  phase6(wave3): integrate local reasoning fallback, NativeMessagingCdpTransport, and CLI harnesses
  455da94  Merge Agent F (Native Messaging Host)
  747d572  Merge Agent E (Chrome Extension)
  5f2c5b2  Merge Agent C (ReasoningContext)
  03e3e96  Merge Agent B (Schema & Validator)
  71b804b  Merge Agent A (LlamaServerManager)
  0e96926  Fix search bar button trigger fallback and non-browser foreground routing (Phases 0-5 + Unified baseline)
```

> **Installed Upgrade & Live Bridge Status:** `vca_setup.rs` stops running `%LOCALAPPDATA%\Programs\VCA\vca.exe` instances (`gui` + Chrome `nm-host`) and renames any still-locked target binary/DLL aside to `*.old.<pid>` before copying, then cleans stale backups. `.\target\release\vca_setup.exe install --quiet`, `%LOCALAPPDATA%\Programs\VCA\vca.exe status`, and `.\target\release\vca.exe chrome-bridge-test --live` all succeeded (`exit 0`).

---

## 3. Completed Implementation Chronology (Phases 0 through 8 + Desktop Polish)

### Phase 0 — Research & Architecture ✅
- Hardware & toolchain audit (`Ryzen 5 4600G`, `15,744 MB` RAM, Windows 11 Build 26300, MSVC).
- 11 reference repositories audited (`Handy`, `Pengu`, `Iris`, `Ari-VoiceCommand`, `GriffinX`, `Greninja`, plus 5 Rust projects).
- 87 transitive crate licenses audited (`docs/LICENSES.md`).
- Foundational docs written and maintained: `ARCHITECTURE.md`, `PERFORMANCE.md`, `SECURITY.md`, `DEVELOPMENT.md`.

### Phase 1 — Native Windows Action Engine ✅
- Dynamic Windows app discovery (`HKLM`/`HKCU` App Paths, `WindowsApps` aliases, Start Menu `.lnk` via `IShellLinkW`, Uninstall registry, `PATH`) — zero hardcoded app paths.
- Detached Win32 launcher (`ShellExecuteExW`), `EnumWindows`, verified `focus_window` (`GetForegroundWindow` validation), bounded async `WaitForWindow`, and target/elevation-verified `SendInput` (updated to per-character UTF-16 dispatch with `2 ms` pacing for WinUI 3 apps).
- `WH_KEYBOARD_LL` push-to-talk key-down & key-up detection with `GetAsyncKeyState` active-only missed-release watchdog, dynamic `Escape` dictation exit, and `RegisterHotKey` UIPI Cancel fallback (`Ctrl+Shift+Escape`).
- `PlatformAutomation` trait + `PlatformCapabilities` + deterministic fast-path command router + authoritative `SafetyPolicy`.
- **Phase 1 Benchmarks (`--release`):** `ShellExecuteExW` p50=`46 ms`; engine dispatch p50=`0.001 ms`; WorkingSet=`26.57 MB`.

### Phase 2 — Local Speech Input, VAD & Moonshine ONNX STT ✅
- `cpal` WASAPI capture (`48 kHz` native negotiation, zero-alloc non-blocking callback, single-retry device recovery, partial-audio disconnect retention, ring-buffer overflow telemetry) -> `BoundedAudioRing` (`ringbuf`) -> `rubato::Fft` `16 kHz` mono resampling + conservative normalization.
- `SileroVadBackend` (v4, `1.81 MB`, MIT, SHA-256 pinned) + `TranscriptionEngine` supporting `Moonshine` (`moonshine-base` INT8 default: `20.5 MB` encoder / `42.4 MB` decoder / `3.76 MB` tokenizer; `moonshine-tiny` INT8 fallback: `7.55 MB` / `19.25 MB`) and **NVIDIA Parakeet TDT 0.6B v3 (`int8`)** (`parakeet-tdt-0.6b-v3-int8`: `652.2 MB` encoder / `18.2 MB` decoder+joint / `nemo128.onnx` / `vocab.txt`) over dynamic `ort` (`load-dynamic` -> `onnxruntime.dll` v1.28.0).
- Dedicated `vca-speech-worker` thread supports runtime commands `SpeechJob::{Process, Unload, SwitchConfig}` (`Unload` drops ONNX sessions cleanly from RAM; `SwitchConfig` hot-swaps across Parakeet and Moonshine variants asynchronously).
- Multi-root speech asset resolver (`resolve_speech_models_dir` in `src/config/loader.rs`) checks CWD, `<exe_dir>\models`, `target/{debug,release}` -> repo `models/`, and `%LOCALAPPDATA%\VCA\models`.
- `VoicePipelineCoordinator` split PTT release lifecycle ensures cancelled speech never leaks into commands.
- **Phase 2 Release Benchmarks:** Warm Moonshine Base ~1s p50=`63.20 ms` (`rtf=0.066`), ~3s p50=`144.17 ms` (`rtf=0.044`), ~10s p50=`458.47 ms` (`rtf=0.048`); RSS `171.12 MB`.

### Phase 3 — Deterministic Command Engine & Context Resolution ✅
- `src/intent/parser.rs`: pure Rust fast-path NL parser (`p50 = 0.0040–0.0094 ms`) handling polite lead-ins, filler prefixes, articles, project folder aliases, strict dictation/query literal preservation, Turn-2 AI destination follow-ups (`"Ask it..."`, `"Write ..."`), `"new chat"`, `"open ... in a new tab"`, incognito/InPrivate launch clauses (`--incognito` / `-inprivate`), and multi-step compound clauses:
  - Splits on `"then"`, `"and"`, `"next"`, `"after that"`, plus omitted-separator trailing `"then press enter"`.
  - Also splits on sentence punctuation `". "`, `"; "`, and `", "` when `!starts_with_payload_verb` and both sides satisfy `starts_with_compound_command_verb` (so STT output like `"Open Chrome. Open ChatGPT."` or `"Open Chrome, open ChatGPT."` executes deterministically without invoking an LLM).
  - Applies CommandMode-only STT phonetic aliases (`normalize_command_stt_aliases`), including `"jammy nine"` -> `"gemini"` and `"charge a bit"` / `"charger pretty"` / `"charger bt"` / `"chat g p t"` / `"chat g.p.t."` / `"chat g.p.t"` / `"chat g. p. t."` / `"chat gbt"` / `"chat jpt"` / `"chatgtp"` / `"chad gpt"` -> `"chatgpt"`.
- Bounded `TaskContext` (`MAX_HISTORY_ENTRIES = 8`, `MAX_FIELD_CHARS = 512`, TTL, `TurnId`, `reset()`) + `ConversationStateMachine` + `ReferenceResolver` (`NeedsClarification` on ambiguity) + generation-stamped `WorkflowCoordinator` (`Resumable` steps across `"Stop"` / `"Continue"`).

### Phase 4 & 4A — Dictation Mode, Window Pinning & COM STA UI Automation ✅
- Dedicated `COINIT_APARTMENTTHREADED` COM STA worker (`WindowsUiaWorker` on `vca-uia-sta`, lazy `OnceLock`, `sync_channel(16)`, bounded depth/nodes, deadline & `TaskToken` cancellation, kept off `OpenApplication` fast path).
- `WindowReadinessTracker` + `window.rs` (`ThreadInputAttachment` RAII, `IsWindowEnabled` / UIPI / PID / `exe_path` verification).
- `EditableControlValidator` + `IdeTargetResolver` (Antigravity IDE, VS Code, Notepad) enforcing enabled/visible/non-read-only/non-password checks and returning `AmbiguousTarget` (`WaitingForUser`) instead of guessing.
- Phase 4A window identity pinning aborts dependent actions (`TypeText` + `PressKey(Enter)`) if focus is lost mid-workflow; handles WinUI 3 Notepad child-HWND islands cleanly (live verified on unlocked Windows 11 desktop).

### Phase 5 & Unified UIA + CDP Interaction Architecture ✅
- Full `src/browser/` subsystem (12 files): loopback-only `127.0.0.1` CDP WebSocket actor, dedicated persistent profile (`%LOCALAPPDATA%\VCA\browser-profiles\<browser>`), external logged-in Chrome attach when loopback debugging/extension is available, HTTP/HTTPS-only navigation validation, permanent arbitrary JS blocklist (`Runtime.evaluate`, `Runtime.callFunctionOn`, `Runtime.compileScript`, `Runtime.runScript`, `Page.addScriptToEvaluateOnNewDocument`), semantic AXTree + DOM discovery, pre-action revalidation, password redaction, and `UntrustedDataGuard` quarantine for `ReadPage`.
- Shared `src/interaction/` layer (`contracts.rs`, `resolver.rs`, `coordinator.rs`, `native_uia.rs`, `browser_cdp.rs`): routes deterministically by foreground/target context across UIA patterns (`Invoke`, `Value`, `SelectionItem`, `Toggle`, `ExpandCollapse`, `Scroll`, modal dialogs `#32770` & `ContentDialog`) and CDP, enforcing contextual `SafetyPolicy` (`Click Cancel` vs `Cancel task`, `Click Don't Save` -> workflow/generation-bound `PendingConfirmation`).
- **Live `--release` Benchmarks:** WinUI 3 Notepad STA UIA discovery p50=`93.44–112.10 ms`, revalidation p50=`7.44–34.07 ms`; Chrome CDP discovery p50=`2.43 ms`, click p50=`12.46 ms`.

### Phase 6 & Phase 6B — Dual Optional Local Reasoning + Chrome MV3 Native Messaging ✅
- **Dual `ReasoningProvider` Backends (`src/reasoning/`):**
  - **`LlamaServerManager` (`llama_server.rs`):** Loopback `llama-server.exe` (`127.0.0.1`, port `18080` -> `127.0.0.1:0`), CPU `-t 4`, `--parallel 1`, `--no-webui`, non-thinking mode (`--reasoning off --reasoning-budget 0`), SSE streaming TTFT + `TaskToken` cancellation, shutdown/`Drop` cleanup. Benchmarked: `Qwen3-1.7B-Q4_K_M` (`6/10` 10-case, p50=`2.78 s`) vs `Qwen3-4B-Q4_K_M` (`9/10` 10-case, `31/52` exact / `52/52` Rust-safe 52-case benchmark, p50=`4.04–6.24 s`).
  - **`OllamaManager` (`ollama.rs`):** Loopback `127.0.0.1:11434`, configurable `auto_start_ollama`, bounded `ollama_keep_alive` (`"3m"`), HTTP `404` -> `ReasoningError::ModelNotFound`, explicit `OwnedOllamaChild` tracking inside Win32 Job Objects (`CreateJobObjectW` + `TerminateJobObject` on VCA-owned children only — **never kills user-owned external `ollama serve` daemons**), `/api/tags` + `/api/ps` + offline `%OLLAMA_MODELS%\manifests` inventory scanning, and `unload_ollama_model` (`keep_alive: 0`). Benchmarked with `q35-2b-igpu:latest` on Ryzen 5 4600G iGPU (`34/52` (65.4%) exact action match, `52/52` (100%) safe after Rust validator/`SafetyPolicy`, TTFT p50=`602.0 ms`, full p50=`1,786.8 ms`, `26.3 tok/s`, concurrent WASAPI capture verified `0` dropped / `0` overflows).
- **Provider Parity & Security Gate:** Both providers feed the exact same `#[serde(deny_unknown_fields)]` `ActionProposal` schema (`validator.rs`), bounded `ReasoningContext` (`<= 1024` tokens, max 3 `recent_apps`), `UntrustedDataGuard` injection filter, `ApplicationRegistry` / URL validation, `DictationMode` exclusion, and `SafetyPolicy`. Startup `warm_up` compares against live `active_config.reasoning` (`warm_backend`, `warm_ollama`, `warm_path`) so stale startup warmup errors cannot overwrite a newly selected Ollama model.
- **Chrome MV3 Extension & Native Messaging Bridge (`extension/`, `src/native_messaging/`, `src/browser/transport.rs`, `src/browser/controller.rs`, `src/browser/discovery.rs`):**
  - `BrowserTransport` (`ExternalCdpTransport` + `NativeMessagingCdpTransport`) over Windows named pipe `\\.\pipe\vca-chrome-bridge` (`32 MiB` named-pipe Chrome response limit `MAX_NM_CHROME_RESPONSE_BYTES`) and stdio `vca.exe nm-host` (`1 MiB` `MAX_NM_MESSAGE_BYTES`).
  - Deterministic RSA-2048 extension ID `appenmknalkpliajihhbmolknikffipc`, Registry key `HKCU\SOFTWARE\Google\Chrome\NativeMessagingHosts\com.vca.bridge` (`vca install-nm-host`), closed protocol, redacted logging, internal-page & arbitrary-JS blocklist, shallow `DOM.getDocument { depth: 2 }` + per-candidate `DOM.describeNode`, nested `contenteditable` pruning, `DOM.focus(Send) + Enter` submission fallback, **same-chat AI tab reuse** (`try_reuse_open_ai_chat_tab`), and **strict Incognito / InPrivate isolation** (`incognito: bool`, `guard_incognito_dispatch_action`, `select_target_candidates` filtering), Stage 6B.7 disconnect/cancel recovery tests passing (`tests/chrome_bridge_tests.rs`), and Stage 6B.8 15+8 E2E workflow tests passing (`tests/stage6b8_e2e_workflow_tests.rs`).
  - *Verified live:* Unpacked `extension/` loaded in Chrome; `vca chrome-bridge-test --live` and live `--json run` ChatGPT same-thread / Incognito flows pass (`Allow in Incognito` in `chrome://extensions` is optional only for DOM typing/reading inside incognito tabs).

### Phase 7 & Desktop Polish — Shared `VcaRuntime` & Fluent Dark Win32 GUI ✅
- **Shared Runtime (`src/runtime/mod.rs`):** `VcaRuntimeHandle` + `spawn_vca_runtime` powers both `vca gui` and `vca listen` with bounded command channels (`COMMAND_CHANNEL_CAPACITY = 64`), atomic `RuntimeSnapshot` + `WM_VCA_RUNTIME_EVENT`, `shutdown_notify` priority handling, dictation secret redaction (`"Dictation input (<N> chars, redacted)"`), `"Heard \"<transcript>\" -> ..."` timeline logging, and clean 9-step shutdown.
- **Zero-Console-Popup Entry (`src/main.rs`, `src/bin/vca_setup.rs`):** `#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]` + `AttachConsole(ATTACH_PARENT_PROCESS)` prevents terminal window flashes when launched from UI/shortcuts while supporting piped CLI output.
- **Fluent Dark Native Win32 UI (`src/ui/win32_gui.rs`, `src/ui/settings.rs`):**
  - Per-Monitor HiDPI v2, `DWMWA_USE_IMMERSIVE_DARK_MODE`, rounded corners, offscreen `BitBlt` double buffering, `BS_OWNERDRAW` buttons, custom toggle switches in Settings, `DT_NOPREFIX` typography.
  - **`VcaVoiceOverlayPill`:** Non-activating topmost (`WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW`, `SW_SHOWNOACTIVATE`) floating bottom-center equalizer pill animated during `Listening` & `Recognizing` with per-turn caption resets so stale transcripts never linger across turns.
  - **`ACTIVE & AVAILABLE LOCAL MODELS` Card:** Automatic discovery across Speech ONNX (`parakeet-tdt-0.6b-v3-int8`, `moonshine-base`, `moonshine-tiny`), Ollama (`/api/tags` + `/api/ps` + `%OLLAMA_MODELS%\manifests`), and local GGUF (`models\llm\*.gguf`) with live non-blocking **Use / Loading... / Active / Offload** buttons (`RuntimeCommand::{ActivateModel, OffloadModel { persist: true }}`).
  - System Tray (`Shell_NotifyIconW`), interactive Safety Confirmation Modal (`VcaConfirmDialogWindow`, never auto-approves), validated Settings editor (`SettingsDraft` rejecting empty `LlamaServer` `model_path` configs and syncing `RuntimeSnapshot::active_config`), and Diagnostics window.

### Phase 8 — Security Audit, Packaging & Data Storage ✅
- Fixed `ActionKind::OpenFolder` unregistered-path `SafetyPolicy` bypass and verified GUI dictation redaction, Settings integrity, and pipe hardening (`tests/phase8_security_audit_tests.rs`).
- Native Rust installer/uninstaller (`src/bin/vca_setup.rs`) + staging script (`installer/build_installer_bundle.ps1`) + optional Inno script (`installer/vca.iss`): stops running `gui` + `nm-host` instances with `.old.<pid>` locked-file swaps, installs `vca.exe`, `uninstall.exe`, `config/`, `extension/`, and local Speech ONNX assets to `%LOCALAPPDATA%\Programs\VCA` without bundling multi-GB LLMs, preserves user config across upgrades, and registers Start Menu shortcuts, Uninstall entry, and Chrome NM host (`HKCU`).
- **Zero SQLite Data Storage Map:**
  - Config/Active model: `config/local.toml` (when running in repo) or `%APPDATA%\VCA\config.toml` (installed).
  - Custom folders: `config/applications.toml` or `%APPDATA%\VCA\applications.toml`.
  - Speech ONNX & GGUF models: `./models/` or `%LOCALAPPDATA%\VCA\models/`.
  - Ollama models: `%OLLAMA_MODELS%` (`D:\ollama\models` on this machine, or `%USERPROFILE%\.ollama\models`).
  - Logs: `%LOCALAPPDATA%\VCA\logs\`.

---

## 4. Verified Test Suite (Historical Phase 8 Baseline vs Cycle 5 Current State)

> **Cycle 5 Verified Totals (`e110d1c`, `cargo test -j 2`):** **`482 passed, 0 failed, 16 ignored`** across `27` targets (`303` `src/lib.rs`, `1` `src/main.rs` `doctor_tests`, `3` `src/bin/vca_setup.rs`, `175` across `24` integration suites — including Cycle 4 E2E `4/4`, Cycle 5 conversation/compat `3/3`, Cycle 5 resilience/privacy `4/4`, Cycle 5 sustained soak `2/2`, Phase 7 `11/11`, Speech `11/11`, Chrome Bridge `10/10`, Reasoning safety/adversarial `17/17`, Phase 8 `4/4`, `windows_integration` default `1/1`). Sequential live Windows 11 tests (`windows_integration -- --ignored --test-threads=1 --skip live_physical_ptt_to_transcript_workflow`): **`15 passed, 0 failed`** (`live_physical_ptt_to_transcript_workflow` remains pending interactive `Ctrl+Space` keypress). Release `vca.exe` & `vca_setup.exe` verified cleanly (`doctor`, `privacy`, `chrome-bridge-test --live`, `bench`, `unified-bench`, `speech-bench`, `reasoning-bench` `9/10`, `reasoning-eval` `100.0%` Rust pipeline safety). See [`docs/ENGINEERING_JOURNAL.md`](file:///d:/SIDE%20PROJECTS/VCA/docs/ENGINEERING_JOURNAL.md) for full Cycle 1–5 metrics.

Historical Phase 8 per-target breakdown preserved below:

| Check / Test Target | Result | Notes |
|---|---|---|
| `src/lib.rs` unit tests | **266 passed** | Includes Parakeet TDT 0.6B v3 INT8 model verification/corrupt-asset tests, >1 MiB Chrome AX/DOM NM framing, incognito/new-chat/new-tab parser & engine isolation checks, same-chat AI reuse controller tests, `"charge a bit"` / `"charger bt"` / `"okay so"` / `"ask <prompt>"` chains, and Ollama cold first-request budget tests |
| `src/bin/vca_setup.rs` unit tests | **2 passed** | Installer CLI / path resolution + locked-target `.old.<pid>` rename upgrade & backup cleanup |
| `browser_adversarial_tests` | **17 passed** | |
| `cancellation_tests` | **1 passed** | |
| `chrome_bridge_tests` | **10 passed** | Pipe / NM / `Target.getTargetInfo` tab_id namespace consistency / disconnect / cancel recovery |
| `context_tests` | **4 passed** | |
| `intent_tests` | **4 passed** | |
| `latency_tests` | **2 passed** | |
| `phase3_integration_tests` | **18 passed** | |
| `phase4_integration_tests` | **18 passed** | |
| `phase5_integration_tests` | **6 passed** | |
| `phase7_runtime_ui_tests` | **6 passed** | GUI HWND smoke, voice cycle, non-blocking model loading state & stale caption clear, Switch/Offload, empty GGUF adoption |
| `phase8_security_audit_tests` | **2 passed** | OpenFolder policy, Settings integrity, redaction |
| `reasoning_adversarial_tests` | **9 passed** | Prompt injection, schema abuse, timeout/crash |
| `reasoning_safety_tests` | **8 passed** | Dictation exclusion, registry/SafetyPolicy |
| `safety_adversarial_tests` | **9 passed** | |
| `safety_tests` | **3 passed** | |
| `speech_tests` | **10 passed** | |
| `stage6b8_e2e_workflow_tests` | **2 passed** | 15 core + 8 edge E2E workflows |
| `unified_integration_tests` | **9 passed** | |
| `unified_safety_tests` | **7 passed** | |
| `windows_integration` | **1 passed, 10 ignored** | 10 live hardware/desktop tests are `#[ignore]` opt-in |
| **TOTAL (`cargo test -j 2`)** | **414 passed, 0 failed, 10 ignored** | Run cleanly with `cargo fmt --all -- --check` & `cargo clippy --all-targets -j 2 -- -D warnings` (0 warnings) |

Additional verified runtime checks on latest code:
- `cargo build --release -j 2 --bin vca --bin vca_setup`: passed (`vca.exe` = `12,678,656` B, `vca_setup.exe` = `848,896` B, `dist\VCA-0.1.0-win64.zip` = `79,755,588` B)
- `& .\dist\VCA-0.1.0-win64\vca_setup.exe install --quiet | Out-String`: exited `0` (upgraded `%LOCALAPPDATA%\Programs\VCA\vca.exe` & `uninstall.exe`; SHA-256 verified match `333B7455...` with `dist\VCA-0.1.0-win64\vca.exe`)
- `& "$env:LOCALAPPDATA\Programs\VCA\vca.exe" status`, `chrome-bridge-test --live`, live `"Ask ChatGPT, add 10 to that"`, and `"open incognito and go to github.com"`: exited `0` (`Speech: Ready (Parakeet TDT 0.6B v3 (int8))`, `Chrome Bridge: Connected (Chrome extension live)`, reused active ChatGPT thread `tab_id=137750803` `https://chatgpt.com/c/6b0ff9c6-7fdc-83ee-bbbb-e8aaac5d492c` in `10.1 ms` without reloading or opening a new tab, and opened GitHub in incognito while keeping the 5 normal Chrome tabs untouched)

---

## 5. Full Repository File Inventory

### Source Tree (`86` `.rs` files in `src/`)

```text
src/
├── lib.rs
├── main.rs                          WINDOWS_GUI subsystem + parent console attach + 21 CLI subcommands / NM auto-entry
├── audio/
│   ├── capture.rs                   WASAPI capture, format negotiation, overflow telemetry
│   ├── mod.rs
│   ├── resampler.rs                 rubato::Fft 16 kHz mono resampler & normalization
│   └── ring_buffer.rs               BoundedAudioRing lock-free ring
├── automation/
│   ├── application.rs               ApplicationRegistry — dynamic Windows app & folder discovery
│   ├── controls.rs                  EditableControlValidator
│   ├── ide.rs                       IdeTargetResolver (Antigravity IDE, VS Code, Notepad)
│   ├── mod.rs
│   ├── platform.rs                  PlatformAutomation trait + PlatformCapabilities
│   ├── readiness.rs                 WindowReadinessTracker
│   └── windows/
│       ├── discovery.rs             EnumWindows app window discovery
│       ├── hotkey.rs                WH_KEYBOARD_LL + RegisterHotKey UIPI fallback
│       ├── input.rs                 Per-char UTF-16 SendInput (2 ms pacing), hardened UIPI checks
│       ├── launcher.rs              ShellExecuteExW detached launcher
│       ├── mod.rs
│       ├── uia.rs                   WindowsUiaWorker COM STA, full pattern execution
│       └── window.rs                ThreadInputAttachment RAII, focus_window, IsWindowEnabled
├── bin/
│   └── vca_setup.rs                 Native Rust Windows installer / uninstaller (WINDOWS_GUI)
├── browser/
│   ├── browser_manager.rs           Chrome launch/attach, DevToolsActivePort discovery
│   ├── client.rs                    CDP WebSocket actor
│   ├── connection.rs                WebSocket lifecycle
│   ├── controller.rs                BrowserController, BrowserTransport routing, recovery
│   ├── discovery.rs                 Loopback CDP discovery
│   ├── errors.rs                    BrowserError hierarchy
│   ├── interaction.rs               AXTree+DOM discovery, pre-action revalidation
│   ├── mod.rs
│   ├── models.rs                    BrowserTarget, BrowserTargetIdentity
│   ├── navigation.rs                build_search_url, navigate, HTTP/HTTPS validation
│   ├── readiness.rs                 BrowserReadinessWaiter
│   ├── targets.rs                   Tab enumeration, target selection
│   └── transport.rs                 BrowserTransport trait (ExternalCdpTransport + NativeMessagingCdpTransport)
├── config/
│   ├── loader.rs                    Multi-root model/config resolution & %APPDATA%\VCA\config.toml persistence
│   ├── mod.rs
│   └── schema.rs                    GeneralConfig, SpeechConfig, ReasoningConfig (Ollama + LlamaServer)
├── conversation/
│   ├── context.rs                   TaskContext, ConversationStateMachine
│   ├── dictation.rs                 DictationMode isolation & DictationSessionManager
│   ├── mod.rs
│   └── state.rs                     ConversationTurn, TurnId, TTL
├── diagnostics/
│   ├── logging.rs                   tracing init + NM/session redaction helpers
│   ├── metrics.rs                   StageTimestamps, Win32 memory & CPU delta telemetry
│   └── mod.rs
├── execution/
│   ├── action.rs                    Authoritative ActionKind enum & KeyChord parser
│   ├── cancellation.rs              TaskToken, generation-stamped cancellation
│   ├── engine.rs                    ExecutionEngine, CDP vs UIA/native dispatch
│   ├── mod.rs
│   ├── result.rs                    TaskReport, StepOutcome
│   └── workflow.rs                  WorkflowCoordinator, pinned workflow execution
├── intent/
│   ├── mod.rs
│   └── parser.rs                    Deterministic NL parser, compound splitting, CommandMode STT aliases (<0.01 ms)
├── interaction/
│   ├── browser_cdp.rs               CDP InteractionBackend
│   ├── contracts.rs                 TargetDescriptor, InteractionBackend trait
│   ├── coordinator.rs               InteractionCoordinator, OS foreground-aware routing
│   ├── mod.rs
│   ├── native_uia.rs                NativeUiaBackend, full UIA pattern execution
│   └── resolver.rs                  TargetResolver, ambiguity detection
├── native_messaging/
│   ├── host.rs                      Stdio 4-byte LE framing <-> named pipe \\.\pipe\vca-chrome-bridge
│   ├── mod.rs
│   └── protocol.rs                  Versioned v1 NmRequest/NmResponse & origin/JS guards
├── planner/
│   ├── mod.rs
│   ├── session.rs                   VcaSession, handle_utterance, try_reasoning_fallback, AI submit enrichment
│   └── voice.rs                     VoicePipelineCoordinator
├── reasoning/
│   ├── action_proposal.rs           ProposedActionKind (29 variants), ProposedArguments, ActionProposal
│   ├── context.rs                   Bounded ReasoningContext & system prompt builder (<= 1024 tokens)
│   ├── contracts.rs                 ReasoningProvider trait, ReasoningConfig, ReasoningError
│   ├── eval.rs                      Reproducible 52-case benchmark harness (`vca reasoning-eval`)
│   ├── llama_server.rs              LlamaServerManager (`llama-server.exe` loopback CPU child)
│   ├── mod.rs                       `build_reasoning_provider`, `probe_ollama_inventory`, `unload_ollama_model`
│   ├── ollama.rs                    OllamaManager (`127.0.0.1:11434`), Job-object child cleanup, manifest scanner
│   ├── schema.rs                    Strict JSON schema (`additionalProperties: false`)
│   └── validator.rs                 `validate_proposal_json`, `validate_proposal_with_registry`, ordering normalization
├── resolver/
│   ├── mod.rs
│   └── reference.rs                 ReferenceResolver (browser/app/destination/query/repeat/clarify)
├── runtime/
│   └── mod.rs                       Shared VcaRuntime coordinator, Model inventory/Use/Offload, warm_up guard
├── safety/
│   ├── mod.rs
│   ├── policy.rs                    SafetyPolicy (Safe/Confirm/Blocked + OpenFolder/dialog guards), UntrustedDataGuard
│   └── risk.rs                      RiskLevel & InteractionRisk enums
├── speech/
│   ├── engine.rs                    Speech recognition orchestration
│   ├── mod.rs
│   ├── model_manager.rs             Model download & SHA-256 verification
│   ├── vad.rs                       Silero VAD v4 wrapper
│   └── worker.rs                    vca-speech-worker thread (`Process` / `Unload` / `SwitchConfig`)
└── ui/
    ├── mod.rs                       Public UI entry (`launch_native_desktop_ui`)
    ├── settings.rs                  SettingsDraft validation, TOML save, HKCU Run startup registration
    └── win32_gui.rs                 Fluent Dark Win32 GUI, BitBlt, tray, overlay pill, model cards, dialogs
```

### Tests (`24` files), Extension, & Installer

- `tests/`: `browser_adversarial_tests.rs`, `cancellation_tests.rs`, `chrome_bridge_tests.rs`, `context_tests.rs`, `cycle4_e2e_workflow_tests.rs`, `cycle5_conversation_and_compat_tests.rs`, `cycle5_resilience_tests.rs`, `cycle5_stability_tests.rs`, `intent_tests.rs`, `latency_tests.rs`, `phase3_integration_tests.rs`, `phase4_integration_tests.rs`, `phase5_integration_tests.rs`, `phase7_runtime_ui_tests.rs`, `phase8_security_audit_tests.rs`, `reasoning_adversarial_tests.rs`, `reasoning_safety_tests.rs`, `safety_adversarial_tests.rs`, `safety_tests.rs`, `speech_tests.rs`, `stage6b8_e2e_workflow_tests.rs`, `unified_integration_tests.rs`, `unified_safety_tests.rs`, `windows_integration.rs` (plus `tests/common/mod.rs`).
- `extension/`: `manifest.json`, `background.js`, `popup.html`, `popup.js`, `README.md`.
- `installer/`: `build_installer_bundle.ps1`, `vca.iss`.

---

## 6. `Cargo.toml` Dependencies (Authoritative)

```toml
[dependencies]
clap = { version = "4.5", features = ["derive"] }
tokio = { version = "1.54", features = ["rt-multi-thread", "sync", "macros", "time", "io-util", "io-std", "fs", "signal", "process", "net"] }
tokio-util = "0.7"
futures-util = "0.3"
tokio-tungstenite = "0.28"
url = "2.5"
serde = { version = "1.0", features = ["derive"] }
serde_json = "1.0"
toml = "1.2"
anyhow = "1.0"
thiserror = "2.0"
tracing = "0.1"
tracing-subscriber = { version = "0.3", features = ["env-filter", "fmt"] }
winreg = "0.56"
cpal = "0.18"
ringbuf = "0.6"
rubato = "5.1"
hound = "3.5"
ort = { version = "2.0.0-rc.13", default-features = false, features = ["load-dynamic"] }
transcribe-rs = { version = "0.3.12", features = ["onnx", "vad-silero"] }
reqwest = { version = "0.13", default-features = false, features = ["native-tls"] }
zip = { version = "9", default-features = false, features = ["deflate"] }

[target.'cfg(target_os = "windows")'.dependencies]
windows = { version = "0.62.2", features = [
    "Foundation", "Foundation_Collections", "Globalization",
    "Graphics_Imaging", "Media_Ocr", "Security_Cryptography", "Storage_Streams",
    "Win32_Foundation", "Win32_Graphics_Dwm", "Win32_Graphics_Gdi",
    "Win32_Security", "Win32_Storage_FileSystem", "Win32_Storage_Xps",
    "Win32_System_Com", "Win32_System_Com_StructuredStorage", "Win32_System_Console",
    "Win32_System_DataExchange", "Win32_System_JobObjects",
    "Win32_System_LibraryLoader", "Win32_System_Memory", "Win32_System_Ole",
    "Win32_System_ProcessStatus", "Win32_System_Registry", "Win32_System_Threading",
    "Win32_System_WinRT", "Win32_UI_Controls", "Win32_UI_HiDpi",
    "Win32_UI_Input_KeyboardAndMouse", "Win32_UI_Shell", "Win32_UI_WindowsAndMessaging",
] }
uiautomation = "0.25.3"
```

---

## 7. Authoritative Execution Primitives & Reasoning Schema

### Execution Engine `ActionKind` Variants (`src/execution/action.rs`)
- **Application & Window:** `OpenApplication`, `CloseApplication`, `FocusApplication`, `FocusControl`, `InspectControls`, `ManageWindow`, `ReadActiveWindow`, `ReadSelectedText`, `WaitForWindow`
- **Clipboard / Files / Folders / Summaries:** `ReadClipboard`, `WriteClipboard`, `ReportContextSummary`, `PrepareSummaryInApp`, `VerifyFileSaved`, `OpenFolder`, `OpenFile`
- **Browser / Web:** `SearchWeb`, `NavigateBrowser`, `BrowserNewTab`, `BrowserSwitchTab`, `BrowserCloseTab`, `BrowserNavigateBack`, `BrowserNavigateForward`, `BrowserReload`, `BrowserFocusElement`, `ReadPage`, `WaitForElement`
- **Desktop / UI Interaction:** `ClickElement` (UIA + visual OCR fallback), `ToggleControl`, `SelectOption`, `ExpandCollapseControl`, `TypeText`, `PressKey`, `Scroll`, `SubmitPrompt`
- **Session & Dictation:** `EnterDictation`, `ExitDictation`, `CancelTask` (plus `ParsedIntent::ClearContext { include_history }` session action)
- **Guarded High-Risk / Blocked Primitives (never proposed by LLM):** `DeletePath`, `OverwriteFile`, `RunShellCommand`, `ModifySecuritySetting`, `ExternalPurchaseOrSend`

### `ProposedActionKind` (34 Variants Available to Local Reasoning, `src/reasoning/action_proposal.rs`)
`open_application`, `close_application`, `focus_application`, `focus_control`, `open_folder`, `type_text`, `search_web`, `navigate_browser`, `click_element`, `press_key`, `scroll`, `wait_for_window`, `wait_for_element`, `select_option` (alias `select_control`), `expand_collapse_control`, `toggle_control`, `browser_new_tab`, `browser_switch_tab`, `browser_close_tab`, `browser_navigate_back`, `browser_navigate_forward`, `browser_reload`, `browser_focus_element`, `read_page`, `read_active_window`, `inspect_controls`, `read_selected_text`, `manage_window`, `prepare_summary_in_app`, `submit_prompt`, `cancel_task`, `continue_workflow`, `enter_dictation`, `exit_dictation`.

### Mandatory Execution Flow
```text
Voice / Text Input
  -> DeterministicParser (src/intent/parser.rs, < 0.01 ms warm)
  -> ReferenceResolver (src/resolver/reference.rs, < 0.02 ms warm)
  -> [Optional Phase 6 Fallback ONLY on non-dictation Unresolved]
     OllamaManager (127.0.0.1:11434) or LlamaServerManager (127.0.0.1)
  -> Strict #[serde(deny_unknown_fields)] JSON Schema + UntrustedDataGuard + Registry/URL validation
  -> ReferenceResolver
  -> SafetyPolicy (Safe / Confirm / Blocked + workflow/generation-bound PendingConfirmation)
  -> WorkflowCoordinator (TaskToken + generation pinning)
  -> ExecutionEngine (WindowsPlatform / WindowsUiaWorker / BrowserController)
```

---

## 8. Configuration Architecture (`config/default.toml` & User Persistence)

Tracked defaults (`config/default.toml`) keep reasoning opt-in (`enabled = false`). Installed builds load/persist `%APPDATA%\VCA\config.toml`; repo runs check `config/local.toml` before `config/default.toml`.
Key reasoning defaults & fields (`src/config/schema.rs`):
- `enabled = false`, `backend = "llama_server"` (supports `"ollama"` / `"llama_server"`), `model_path = ""`, `ollama_endpoint = "http://127.0.0.1:11434"`, `ollama_model = "q35-2b-igpu:latest"`, `auto_start_ollama = true`, `ollama_keep_alive = "3m"`, `n_threads = 4`, `parallel_requests = 1`, `ctx_size = 2048`, `max_tokens = 256–512`, `request_timeout_ms = 8000`, `warm_up = true`, `non_thinking_mode = true`.

---

## 9. Known Deferred Limitations & Standing Constraints

### Documented Deferred Limitations (Unchanged)
1. **Multi-tab GitHub/Google SPA search focus:** Complex background-tab DOM focus mismatches in multi-tab sessions remain deferred.
2. **Chrome Memory Saver discarded tabs:** `Page.enable` stalls on discarded tabs in complex multi-tab sessions remain deferred.
3. **Future Linux Backend:** `#[cfg(target_os = "linux")]` (`X11` / Wayland portals) deferred post-v0.1.0.

### Non-Negotiable Engineering & Safety Rules
- Deterministic parser stays primary (`< 1 ms`); reasoning never runs in `DictationMode` and never authorizes actions.
- `#[serde(deny_unknown_fields)]` on all reasoning proposals; all web/UIA/clipboard/model data is untrusted (`UntrustedDataGuard`).
- Loopback-only (`127.0.0.1`) for Ollama, `llama-server`, and CDP; never expose LAN ports, never inject arbitrary JS, never run arbitrary shell commands, never weaken `SafetyPolicy` or confirmation binding.
- Never silently install Chrome extensions, download models on startup, or terminate user-owned external processes (VCA tracks only `OwnedOllamaChild` via Win32 Job Objects).
- Always run `cargo clippy --all-targets -j 2` / `cargo test -j 2` on 16 GB Windows hosts to avoid pagefile exhaustion (`os error 1455`).

---

## 10. Key Reference & Documentation Links

- [`README.md`](file:///d:/SIDE%20PROJECTS/VCA/README.md) — Overview & Quick Start
- [`docs/ENGINEERING_JOURNAL.md`](file:///d:/SIDE%20PROJECTS/VCA/docs/ENGINEERING_JOURNAL.md) — Capability Matrix, Prioritized Backlog, and Autonomous Evolution Cycles 1–5 (`482` unit/integration tests + `15/15` non-interactive live Windows 11 checks + WAV Parakeet E2E, `vca doctor`/`privacy`, installer sandbox, 60-turn/20-OCR soak & `100%` Rust pipeline safety)
- [`docs/ARCHITECTURE.md`](file:///d:/SIDE%20PROJECTS/VCA/docs/ARCHITECTURE.md) — Full 10-stage pipeline, UIA/CDP, Reasoning, Bridge & UI architecture
- [`docs/PHASE_6B_VALIDATION.md`](file:///d:/SIDE%20PROJECTS/VCA/docs/PHASE_6B_VALIDATION.md) — Ollama lifecycle, 52-case comparison benchmark & audio probe results
- [`docs/PHASE_7_UI.md`](file:///d:/SIDE%20PROJECTS/VCA/docs/PHASE_7_UI.md) — Fluent Dark Win32 UI, Tray, `VcaVoiceOverlayPill`, Model Inventory & 9-step shutdown
- [`docs/INSTALLATION.md`](file:///d:/SIDE%20PROJECTS/VCA/docs/INSTALLATION.md) — `vca_setup.exe`, storage locations (zero SQLite), and Chrome extension steps
- [`docs/SECURITY.md`](file:///d:/SIDE%20PROJECTS/VCA/docs/SECURITY.md) — Safety matrix, CDP/NM security perimeter & Phase 8 audit fixes
- [`docs/PERFORMANCE.md`](file:///d:/SIDE%20PROJECTS/VCA/docs/PERFORMANCE.md) — Ryzen 5 4600G benchmarks across Phases 1–8
- [`docs/RELEASE_CHECKLIST.md`](file:///d:/SIDE%20PROJECTS/VCA/docs/RELEASE_CHECKLIST.md) — Automated gates, deliverable paths & remaining manual Chrome verification
- [`docs/DEVELOPMENT.md`](file:///d:/SIDE%20PROJECTS/VCA/docs/DEVELOPMENT.md) & [`docs/TESTING_PROMPTS.md`](file:///d:/SIDE%20PROJECTS/VCA/docs/TESTING_PROMPTS.md) — Build, CLI, and interactive QA prompts
- [`docs/FINAL_DEVELOPMENT_AUDIT.md`](file:///D:/SIDE%20PROJECTS/VCA/docs/FINAL_DEVELOPMENT_AUDIT.md) — Historical Stage 0 baseline snapshot & completion note
- [`docs/ROADMAP.md`](file:///D:/SIDE%20PROJECTS/VCA/docs/ROADMAP.md) — Full Phase 0–8 completion tracker
