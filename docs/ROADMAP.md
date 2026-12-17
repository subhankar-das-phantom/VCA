# VCA Implementation Roadmap

## Phase 0 — Research, Environment & Architecture (Completed)
- [x] Inspect workspace & verify hardware (`Ryzen 5 4600G`, `15,744 MB RAM`, `Windows 11 Build 26300`).
- [x] Install and verify Rust toolchain (`rustc 1.100.1`, `cargo 1.100.1`, `clippy`, `rustfmt`, `x86_64-pc-windows-msvc`).
- [x] Audit 6 reference repos (`Handy`, `Pengu`, `Iris`, `Ari-VoiceCommand`, `GriffinX`, `Greninja`) + 5 newer Rust projects.
- [x] Audit all 87 transitive Rust crate licenses (`docs/LICENSES.md`) and model weight / ONNX Runtime licenses.
- [x] Update `ARCHITECTURE.md`, `PERFORMANCE.md`, `SECURITY.md`, and `DEVELOPMENT.md` for all 10 architecture review amendments.

---

## Phase 1 — Native Windows Action Engine (Completed & Verified)
- [x] Core crate skeleton (`Cargo.toml`, `config/default.toml`, `config/applications.example.toml`, `models/README.md`, `LICENSE`, `README.md`).
- [x] Dynamic Windows app discovery (`HKLM`/`HKCU` `App Paths`, `WindowsApps` aliases, Start Menu `.lnk` via `IShellLinkW`, `Uninstall` registry, `PATH`) — zero hardcoded paths.
- [x] Native Win32 launcher (`ShellExecuteExW` immediate dispatch), `EnumWindows` inspection, verified `focus_window` (checks actual `GetForegroundWindow` and returns recoverable error if focus fails), bounded async `WaitForWindow`, and target-verified/elevation-checked `SendInput`.
- [x] Native `WH_KEYBOARD_LL` push-to-talk key-down & key-up detection with dedicated hook thread ownership, clean `UnhookWindowsHookEx`, dynamic `Escape` dictation exit, and `GetAsyncKeyState` missed-release recovery (+ `RegisterHotKey` UIPI Cancel fallback).
- [x] Thin `PlatformAutomation` trait + `PlatformCapabilities` reporting for Windows & future Wayland/Linux transparency.
- [x] Deterministic fast-path command router, bounded conversation context, generation-stamped cancellation, authoritative `SafetyPolicy`, and real native Win32 `p50`/`p95`/`max` benchmark harness.

### Phase 1 Verified Metrics & Known Limitations
- **Verified Metrics (AMD Ryzen 5 4600G, Windows 11 Build 26300, `--release`):**
  - `cargo fmt --all -- --check`: passed; `cargo clippy --all-targets -- -D warnings`: passed (0 warnings).
  - Unit & mock test suite: `16/16` passed (`2` unit + `14` integration tests across `intent`, `context`, `cancellation`, `safety`, `latency`).
  - Live Windows integration (`tests/windows_integration.rs`): `3/3` passed.
  - Real `ShellExecuteExW` Notepad launch dispatch: `p50 = 46.207 ms`, `p95 = 116.728 ms`, `max = 116.728 ms` (`n = 5`).
  - Engine validate + dispatch overhead: `p50 = 0.001 ms`, `p95 = 0.037 ms`, `max = 0.037 ms` (`n = 15`).
  - Process memory footprint: `WorkingSet = 26.57 MB`, `PrivateBytes = 4.43 MB`.
- **Known Phase 1 Limitations:**
  - Speech capture, VAD, and STT (`cpal` + `transcribe-rs` ONNX) begin in Phase 2 (`vca` currently accepts typed/CLI commands and tests `WH_KEYBOARD_LL` hotkeys via `vca hotkey-test`).
  - UI Automation (`uiautomation`) and CDP browser DOM control begin in Phases 4 and 5 (`SearchWeb`/`NavigateBrowser` currently dispatch native browser URL launches).
  - Inside non-interactive sandboxed Win32 desktops (`WinSta0\exebox-...`), Windows denies `SetForegroundWindow`, so live `FocusApplication` + `SendInput` paths verify the recoverable focus-guard rejection; running `cargo run --release -- bench --iterations 15 --live` from a regular interactive user terminal exercises interactive focus + `SendInput`.

---

## Phase 2 — Local Speech Input & VAD (Completed & Verified)
- [x] `cpal` WASAPI capture (`f32`/`i16`/`i32`/`u16` format negotiation, zero-alloc non-blocking callback, single-retry device recovery, partial-audio disconnect retention, and ring-buffer overflow telemetry) + lock-free `BoundedAudioRing` (`ringbuf`) + `rubato::Fft` 16 kHz mono resampler + DC-offset/conservative gain normalization (`normalize_speech_f32`).
- [x] `transcribe-rs` (`onnx`, `vad-silero`) + dynamic `ort` (`load-dynamic` loading official MIT `onnxruntime.dll` 1.28.0) on dedicated `vca-speech-worker` (`ort_intra_threads = 4`, lazy initialization + per-format `MonoResampler` cache) with Silero VAD v4 (`1.81 MB`, MIT, pinned SHA-256) and Moonshine Tiny INT8 (`~31.9 MB`, MIT), pre-validated before inference.
- [x] `VoicePipelineCoordinator` split PTT release lifecycle (`begin_ptt_release` / `finish_ptt_release`) wired into a non-blocking `vca listen` `tokio::select!` loop so `CancelPressed` and `FinishDictationPressed` abort active STT immediately without leaking trailing audio into commands, plus `StageTimestamps` and Win32 `GetProcessTimes` CPU delta telemetry in `vca speech-bench`.
- [x] Verified on `AMD Ryzen 5 4600G` (`Windows 11`, `--release`): `cargo test` (`50` passed, `0` failed, `6` ignored), live ONNX WAV test (`1` passed), ring buffer push `p50=0.0010 ms`, 3s 48kHz->16kHz resample `p50=1.180 ms`, warm STT `p50=64.97 ms` (~1s, `rtf=0.047`) / `229.95 ms` (~3s, `rtf=0.074`) / `749.93 ms` (~10s, `rtf=0.074`), working set `121.23 MB` / private `101.30 MB`.
- [x] Live interactive microphone & physical `WH_KEYBOARD_LL` PTT verification on `Microphone (WO Mic Device)` (`48000 Hz`, `1 ch`, default): `live_real_microphone_capture_and_disconnect_recovery` passed (`0.56s`), `wh_keyboard_ll_hook_lifecycle_installs_and_unhooks_cleanly` passed (`0.01s`), and interactive `cargo run --release -- listen` verified real hold/release `Ctrl+Space` speech capture, live Moonshine transcripts, and `Ctrl+Shift+Escape` `[CANCELLED]` handling after `8901a88`.

---

## Phase 3 — Deterministic Command Engine & Context Resolution (Completed & Verified)
- [x] Conversational natural-language deterministic parser (`src/intent/parser.rs`): polite lead-ins, filler prefixes, articles, expanded verb synonyms, folder partial aliases, ordered compound chains, and strict dictation/query literal preservation.
- [x] Bounded `TaskContext` & `ConversationStateMachine` (`src/conversation/`): monotonic `TurnId`/`ConversationTurn` history (`MAX_HISTORY_ENTRIES = 8`, `MAX_FIELD_CHARS = 512`), active workflow tracking, TTL expiration, full `reset()`, and isolated state transition guards.
- [x] `ReferenceResolver` (`src/resolver/reference.rs`): deterministic resolution of browser/app/destination corrections, query reuse, last non-cancelled repeat, and pronoun ambiguity detection (`ResolutionResult::NeedsClarification`).
- [x] `WorkflowCoordinator` (`src/execution/workflow.rs`) wired into `VcaSession` (`src/planner/session.rs`): generation-stamped sequential workflows, atomic replacement on correction, `Resumable` step tracking across `"Stop"`/`"Continue"`, and hardened `SafetyPolicy` + `UntrustedDataGuard` (`src/safety/`).
- [x] Verified on `main` (`--release`): `cargo test` (`104` passed across unit + 8 integration binaries, `0` failed, `6` ignored live desktop/hardware tests), warm Phase 3 pipeline timings (`parse p50=0.0040 ms`, `context_lookup p50=0.0001 ms`, `resolve p50=0.0145 ms`, `workflow_plan p50=0.0006 ms`).

---

## Phase 4 — Dictation Mode & Isolated UI Automation (Completed & Hardened in Phase 4A; Interactive Desktop Typing Verified in `WinSta0` User Session)
- [x] Added `uiautomation 0.25.3` (`Apache-2.0`, sharing `windows 0.62.2`) and dedicated `COINIT_APARTMENTTHREADED` COM STA worker (`WindowsUiaWorker` on `vca-uia-sta` via lazy `OnceLock`, `sync_channel(16)`, bounded depth/nodes, deadlines, `TaskToken` cancellation, never on `OpenApplication` fast path).
- [x] Implemented `WindowReadinessTracker` (`src/automation/readiness.rs`) + hardened `window.rs` (`ThreadInputAttachment` RAII cleanup, `IsWindowEnabled` / UIPI / PID / `exe_path` identity verification, `SetLastError(0)` before `EnumWindows`, out-of-callback HWND inspection).
- [x] Implemented `EditableControlValidator` (`src/automation/controls.rs`) + hardened `input.rs` + `IdeTargetResolver` (`src/automation/ide.rs` for Antigravity IDE, VS Code, Notepad) enforcing enabled/visible/non-read-only/non-password checks and returning `AmbiguousTarget` (`WaitingForUser`) clarification when multiple plausible controls exist—keeping browser DOM/address-bar automation strictly separate for Phase 5 CDP.
- [x] Added Phase 4A conditional execution & identity pinning (`eb1093c`), detached GUI exe launching (`bff2085`), safe dictation recovery (`d9edd66`), and `moonshine-base` INT8 upgrade (`87b084d`, `20.5 MB` encoder / `42.4 MB` decoder / `3.76 MB` tokenizer + Silero VAD v4 SHA-256 verified).
- [x] Live COM STA Notepad UIA check (`live_uia_sta_discovers_editable_controls_on_notepad`) verified real `RichEditD2DPT` `"Text editor"` discovery (`322.26 ms`), and `live_phase4a_window_pinning_and_abort_verification` confirmed focus-failure stops both `TypeText` and `PressKey(Enter)` cleanly in non-active sandbox desktop.
- [x] Unlocked interactive Windows 11 desktop sign-off completed (`3150f6e`): `live_phase4a_window_pinning_and_abort_verification` passed all 5 workflow steps (`Phase 4A live unlocked desktop Notepad + Enter passed.`, `0.51s`), handling same-PID WinUI 3 Notepad window handoff cleanly while preserving strict exact-`HWND` validation on clarification resumes.

---

## Phase 5 — Local Browser Automation (Dedicated CDP Profile — Implemented & Live Chrome CDP Verified)
- [x] Added `src/browser/` subsystem (`client.rs`, `connection.rs`, `browser_manager.rs`, `targets.rs`, `navigation.rs`, `discovery.rs`, `readiness.rs`, `interaction.rs`, `controller.rs`, `models.rs`, `errors.rs`) backed by `tokio-tungstenite 0.28.0` (`MIT`), `futures-util 0.3.34` (`MIT OR Apache-2.0`), and `url 2.5` (`MIT OR Apache-2.0`).
- [x] Strict CDP security perimeter: loopback-only binding (`127.0.0.1`), ephemeral debug ports, dedicated persistent automation profile (`%LOCALAPPDATA%\VCA\browser-profiles\<browser>`) refusing daily personal `User Data` directories, explicit non-managed browser notice, HTTP/HTTPS-only navigation validation, permanent blocklist against `Runtime.evaluate` / `Runtime.callFunctionOn` / `Runtime.compileScript` / `Page.addScriptToEvaluateOnNewDocument`, newline sanitization, and password redaction.
- [x] Semantic AXTree + DOM discovery (`Accessibility.getFullAXTree`, `DOM.describeNode`, `DOM.getContentQuads` / `DOM.getBoxModel`), pre-action revalidation, bounded async readiness (`BrowserReadinessWaiter`), ambiguity clarification, `ReadPage` quarantine (`UntrustedDataGuard`), and voice/parser/safety integration.
- [x] Live real Chrome CDP verification (`live_phase5_chrome_cdp_navigation_discovery_input_and_quarantine`) and Stage 6/7 adversarial & end-to-end integration tests passed cleanly (`browser_adversarial_tests`, `phase5_integration_tests`, and live Chrome launch/attach/navigate/type/click/read/shutdown).

---

## Unified Desktop UIA & Browser CDP Architecture (Completed & Live Verified)
- [x] **Shared Typed Contracts (`src/interaction/{contracts.rs, resolver.rs, coordinator.rs}`):** Strongly typed `TargetDescriptor`, `TargetIdentity`, `TargetKind`, `TargetHint`, `InteractionOperation`, `InteractionResult`, `InteractionBackend`, `InteractionError`, `InteractionRisk`, `InteractionContext`, deterministic `TargetResolver` (ambiguity -> `WaitingForUser`, never guessing candidate `[0]`), and OS foreground-aware `InteractionCoordinator` routing.
- [x] **Expanded Windows UIA Discovery & Pattern Execution (`src/automation/windows/uia.rs`, `src/interaction/native_uia.rs`):** Supports `Button`, `Edit`, `CheckBox`, `RadioButton`, `ComboBox`, `ListItem`, `MenuItem`, `Hyperlink`, `Tab`, `Group`, `ScrollContainer`, and modal popups (`#32770`, WinUI `ContentDialog`, `GW_ENABLEDPOPUP`), executing `InvokePattern`, `ValuePattern`, `SelectionItemPattern`, `SelectionPattern`, `TogglePattern`, `ExpandCollapsePattern`, and `ScrollPattern` only after live element revalidation—with zero blind coordinate clicking and proper WinUI 3 child-HWND island handling.
- [x] **Decoupled CDP Interaction Backend & Logged-In Browser Preference (`src/interaction/browser_cdp.rs`, `src/browser/`):** Implements `InteractionBackend` over loopback CDP without Windows UIA dependencies or arbitrary JS eval, attaches read-only over loopback to already-running Chrome (`DevToolsActivePort` / `127.0.0.1:9222`) when enabled, and preserves regular logged-in Chrome for launch/search/navigation rather than spawning duplicate blank profiles.
- [x] **Contextual Safety, Dialogs & Workflow-Bound Confirmations (`src/safety/policy.rs`, `src/intent/parser.rs`, `src/planner/session.rs`, `src/execution/`):** Keeps *"Click Cancel"* distinct from *"Cancel task"*, treats *"Click Don't Save"* as `HighDestructive` gated by workflow/generation/target-bound `PendingConfirmation`, prevents dependent actions (such as `PressKey(Enter)`) after prerequisite failures, and preserves strict `DictationMode` isolation.
- [x] **Tests & Benchmarks (`tests/unified_safety_tests.rs`, `tests/unified_integration_tests.rs`, `vca unified-bench`):** Verified end-to-end safety/risk tests, scripted UIA + CDP workflow tests, `--release` benchmarks (`live_desktop` WinUI 3 Notepad STA `p50=112.10 ms` discovery / `7.44 ms` revalidation; `live_chrome` CDP `p50=2.43 ms` discovery / `12.46 ms` click), and live Windows integration tests (`live_unified_uia_notepad_interactive_and_modal_dialog`, `live_phase5_chrome_cdp_navigation_discovery_input_and_quarantine`, `live_phase4a_window_pinning_and_abort_verification`).

---

## Phase 6 — Optional Local CPU Reasoning Model & Chrome Native Messaging Bridge (Completed & Live Verified)
- [x] **Optional Local Reasoning Runtime (`src/reasoning/llama_server.rs`):** `LlamaServerManager` implementing `ReasoningProvider` over loopback-only `llama-server.exe` (`127.0.0.1`, port `18080` -> dynamic `127.0.0.1:0`), conservative CPU threads (`n_threads = 4`, `--parallel 1`, `--no-webui`), non-thinking mode (`--reasoning off --reasoning-budget 0`, `enable_thinking: false`), lazy start + prompt/grammar warm-up, SSE TTFT telemetry, bounded request timeout, `TaskToken` cancellation, crash detection, and graceful shutdown/`Drop`.
- [x] **Strict Schema, Bounded Context & Safety Integration (`src/reasoning/{action_proposal.rs, schema.rs, validator.rs, context.rs}`, `src/planner/session.rs`):** `#[serde(deny_unknown_fields)]` `ActionProposal` + strict JSON Schema (`additionalProperties: false`, `required: ["kind", "arguments"]`), finite 29-variant `ProposedActionKind` (excluding shell commands, arbitrary file paths, deletions, overwrites, security modifications, purchases, and arbitrary JS), `ApplicationRegistry` + `validate_navigation_url` entity validation, `UntrustedDataGuard` prompt-injection checks, bounded `ReasoningContext` (`<= 1024` estimated tokens, max 3 `recent_apps`), strict `DictationMode` exclusion, and full `ReferenceResolver` -> `SafetyPolicy` -> `WorkflowCoordinator` -> `ExecutionEngine` gating (including normalizing AI web `open_application` -> `navigate_browser` in `validator.rs`).
- [x] **Model Comparison on Ryzen 5 4600G (`vca reasoning-bench`):** Benchmarked `Qwen3-1.7B-Q4_K_M` (`6/10` accuracy, `p50 = 2.78 s`, `1.07 GB` private RAM) vs. `Qwen3-4B-Q4_K_M` (`9/10` accuracy, `p50 = 6.24 s`, `p95 = 7.63 s`, `2.22 GB` private RAM, `32.9%` CPU), while `DeterministicParser` stays unchanged at `p50 = 0.0094 ms`.
- [x] **Chrome MV3 Extension & Native Messaging Bridge (`extension/`, `src/native_messaging/`, `src/browser/transport.rs`, `src/browser/controller.rs`):** `BrowserTransport` abstraction (`ExternalCdpTransport` + `NativeMessagingCdpTransport`), typed/versioned `NmRequest`/`NmResponse` protocol (`<= 1 MiB` stdio frames / `<= 32 MiB` named-pipe Chrome responses, redacted logging, internal-page & arbitrary-JS blocklist), Windows named pipe <-> stdio `NativeMessagingHost` (`vca nm-host` / `chrome-extension://` auto-detect), `vca install-nm-host` (`HKCU\SOFTWARE\Google\Chrome\NativeMessagingHosts\com.vca.bridge`), and MV3 extension with deterministic RSA-2048 ID `appenmknalkpliajihhbmolknikffipc` (`debugger`, `nativeMessaging`, `tabs`).
- [x] **Deferred Known Limitations (Unchanged in Phase 6):** Multi-tab GitHub/Google search focus/tab-match edge cases and Memory Saver discarded-tab `Page.enable` stalls remain documented and deferred.
- [x] **Live Normal-Profile Chrome Verification (`7f6aaee`):** Unpacked `extension/` loaded in `chrome://extensions`; `vca chrome-bridge-test --live` and live `--json run` ChatGPT/Incognito flows pass against signed-in normal Chrome tabs.

---

## Phase 6B — Local Ollama iGPU Lifecycle, Provider Parity, Chrome Bridge Hardening & E2E Workflows (Completed & Live Verified)
- [x] **Ollama Lifecycle & Provider Consistency (`src/reasoning/ollama.rs`, `src/reasoning/provider.rs`, `src/config/schema.rs`):** Configurable `auto_start_ollama`, bounded `ollama_keep_alive` (and cold first-request headroom), HTTP 404 -> `ReasoningError::ModelNotFound`, explicit child ownership tracking inside Win32 Job Objects (never terminating user-owned external Ollama daemons), shared schema/registry/safety validation with `llama.cpp`, conservative 16 GB RAM defaults, and hardware verification on `q35-2b-igpu:latest` (Ryzen 5 4600G integrated GPU, 52-case comparison benchmark). See [PHASE_6B_VALIDATION.md](PHASE_6B_VALIDATION.md).
- [x] **Stage 6B.7 Chrome Bridge Audit & Hardening (`src/browser/transport.rs`, `tests/chrome_bridge_tests.rs`):** Cancellation/timeout vs. pipe-disconnect classification, clean `ConnectionState::Disconnected` recovery, `Target.getTargetInfo` tab ID alignment, and stale-tab clearing on `TabNotFound`/`StaleTarget`.
- [x] **Stage 6B.8 End-to-End Deterministic & Edge Workflows (`tests/stage6b8_e2e_workflow_tests.rs`):** All 15 core desktop/browser workflows + 8 recovery/isolation scenarios (dictation isolation, multi-turn corrections, launch failure/recovery, foreground theft, target disappearance, `WaitForWindow` timeout, mid-reasoning/mid-UIA cancellation) verified end-to-end.

---

## Phase 7 — Native Windows Desktop Application, System Tray & Model Management (Completed & Verified)
- [x] Shared headless `VcaRuntime` coordinator (`src/runtime/mod.rs`) driving identical audio/STT, hotkey, deterministic, UIA/CDP, safety, and reasoning pipelines across `vca gui` and `vca listen`.
- [x] Zero-console-popup `WINDOWS_GUI` subsystem (`windows_subsystem = "windows"` + `AttachConsole(ATTACH_PARENT_PROCESS)`) for both `vca.exe` and `vca_setup.exe`.
- [x] Fluent Dark Native Win32 UI (`src/ui/win32_gui.rs`): Per-Monitor HiDPI v2, `DWMWA_USE_IMMERSIVE_DARK_MODE`, `BitBlt` offscreen double-buffered rendering, owner-drawn buttons/toggles, System Tray (`Shell_NotifyIconW`), interactive Safety Confirmation Modal, Diagnostics dialog, and non-activating topmost `VcaVoiceOverlayPill` waveform visualizer with stale per-turn caption clearing.
- [x] Automatic local model inventory & non-blocking async **Use / Offload** management (`DiscoveredModelInfo`, `RuntimeCommand::{ActivateModel, OffloadModel}`, `SpeechJob::{Unload, SwitchConfig}`, Parakeet TDT 0.6B v3 INT8 + Moonshine ONNX, Ollama `/api/tags` + `/api/ps` + offline `%OLLAMA_MODELS%\manifests`, `unload_ollama_model`, and `models\llm\*.gguf` scanning), plus startup `warm_up` stale-target guard and `"Heard \"<transcript>\" -> ..."` timeline logging.
- [x] Deterministic compound parser & STT robustness (`src/intent/parser.rs`): splits compound chains across `". "` / `"; "` / `", "` between command verbs and normalizes noisy ChatGPT/Gemini STT transcripts (`"charge a bit"`, `"charger pretty"`, `"charger bt"`, `"chat g.p.t."`, `"chat gbt"`, `"chat jpt"`, `"chatgtp"`, `"chad gpt"`, `"jammy nine"`).

---

## Phase 8 — Security Audit, Benchmarks, Native Installer & Documentation (Completed)
- [x] Security audit & regression tests (`tests/phase8_security_audit_tests.rs`), fixing `OpenFolder` unregistered-path `SafetyPolicy` enforcement and GUI dictation redaction.
- [x] Full automated suite verified (`cargo test -j 2`: **435 passed, 0 failed, 11 ignored**; sequential live `windows_integration -- --ignored --test-threads=1`: **5 passed**; `cargo fmt --all -- --check` & `cargo clippy --all-targets -j 2 -- -D warnings` clean; `node --check extension\background.js` clean).
- [x] Self-contained Win32 installer/uninstaller (`src/bin/vca_setup.rs`, hardened `.old.<pid>` locked-binary upgrade) and bundle script (`installer/build_installer_bundle.ps1`) persisting settings to `%APPDATA%\VCA\config.toml` and bundling speech ONNX assets without copying large LLMs. See [RELEASE_CHECKLIST.md](file:///d:/SIDE%20PROJECTS/VCA/docs/RELEASE_CHECKLIST.md) and [Vca Context Handoff.md](file:///d:/SIDE%20PROJECTS/VCA/Vca%20Context%20Handoff.md).
- [x] **Post-Phase 8 Live Browser & Speech Upgrades (Verified Live on `main`):**
  - Added NVIDIA Parakeet TDT 0.6B v3 (`int8`) speech engine alongside Moonshine (`src/speech/`).
  - Upgraded live ChatGPT/Gemini Chrome bridge (`depth: 2` shallow DOM + per-candidate `describeNode`, nested `contenteditable` pruning, `DOM.focus(Send) + Enter` submission fallback, VCA-GUI active-tab auto-attach, and Turn-2 AI prompt handling).
  - Added **same-chat AI tab continuation** (`try_reuse_open_ai_chat_tab` keeps active ChatGPT/Gemini `/c/...` or `/app/...` threads until `"new chat"` or `"open ... in a new tab"`) and **strictly isolated Incognito / InPrivate support** (`--incognito` / `-inprivate`, `guard_incognito_dispatch_action`, and `incognito: bool` tab separation).
- [x] **Autonomous Continuous Evolution Iterations 1–3 (Verified on `main` — see [ENGINEERING_JOURNAL.md](ENGINEERING_JOURNAL.md)):**
  - **Iteration 1 (Pre-Emptive Runtime):** Supervised non-blocking `VcaRuntime` task execution (`pending_exec`), caller-thread `cancel_active_now`, PTT voice-correction interruption (`begin_task`), async speech ONNX hot-swap (`spawn_speech_model_load`), and bounded shutdown.
  - **Iteration 2 (Screen & Error Understanding):** Fixed `BrowserController::read_page` incognito flag propagation; implemented UIA COM STA `inspect_window_text` (`ReadActiveWindow` with password redaction & offscreen filtering) + actionable quarantined `ReadPage`/`ReadActiveWindow` error/content summaries.
  - **Iteration 3 (Desktop Window Tiling & Quarantined Clipboard):** Native Win32 `ManageWindow` (`Maximize`, `Minimize`, `Restore`, multi-monitor `SnapLeft`/`SnapRight`), read-only `CF_UNICODETEXT` `ReadClipboard` (`UntrustedSource::Clipboard`), and compound `WaitForWindow` readiness insertion.
- [x] **Autonomous Continuous Evolution Cycle 3 (Verified on `main` — see [ENGINEERING_JOURNAL.md](ENGINEERING_JOURNAL.md)):**
  - **Iteration 1 (Local Windows OCR & Unified Perception):** `src/perception/` + `src/automation/windows/{capture.rs,ocr.rs}` (`Windows.Media.Ocr` on isolated `vca-ocr-mta` WinRT thread + single-window GDI `PrintWindow`/`BitBlt` w/ uniform DComp detection & foreground-only `GetDC` fallback), `UntrustedSource::OcrScreenText`, `bounding_rect` on `InteractiveControlInfo`/`TargetDescriptor`, and UIA->OCR fusion fallback in `ReadActiveWindow`.
  - **Iteration 2 (Live Ollama Optimization):** Exact `ApplicationRegistry` KV warmup (`warm_up_with_summary`), owned-child PID tracking, `/api/ps` iGPU VRAM reporting (`1349.5 MB`), and prompt hardening (`36/52` exact, `100%` Rust pipeline safe, `1670.9 ms` warm p50, zero leaked `ollama` daemons).
  - **Iteration 3 (Capability-Driven Multi-Step Planning):** Expanded `ProposedActionKind` (`29 -> 34`: adding `read_active_window`, `inspect_controls`, `read_selected_text`, `manage_window`, `prepare_summary_in_app`), `ActionKind::PrepareSummaryInApp` (grounded without fabrication), and shared `ensure_readiness_before_input_actions` + sequential workflow dependencies.
  - **Iteration 4 (Visual Computer Interaction):** UIA->OCR `ClickElement` fallback with UI kind-suffix stripping (`"Save button"` -> `"Save"`), multi-monitor/HiDPI `MOUSEEVENTF_VIRTUALDESK` `click_screen_point`, focused `is_password` / elevated / browser exclusion, ambiguity refusal, `SafetyPolicy::evaluate_interaction` confirmation gate, stale-capture (`<= 3000 ms`) & live window movement aborts, and post-click state verification.
  - **Iteration 5 (Browser Structure, Contextual Flows & Memory Separation):** AXTree `heading`/`code`/`pre`/`listitem` line preservation + cookie/bearer/token scrubbing, `ExtractedContentSnapshot.extracted_commands`, `"Read that"`, `"Find the installation instructions"`, `"Copy the commands"`, `"Clear context"` / `"Clear conversation"`, `vca preferences status/clear`, CDP disconnect recovery test, and **`449 passed, 0 failed, 12 ignored`** automated + **`6/6`** live Windows 11 integration checks (`33.55 ms` capture / `43.18 ms` live Notepad `Windows.Media.Ocr`).
- [ ] Optional **Allow in Incognito** extension toggle in `chrome://extensions` if DOM typing/reading inside Chrome incognito windows is desired.
- [ ] Optional local Windows SAPI TTS toggle & GUI "Clear Task Context" button (`docs/ENGINEERING_JOURNAL.md` backlog).
- [ ] Future `#[cfg(target_os = "linux")]` backend (post-v0.1.0).
