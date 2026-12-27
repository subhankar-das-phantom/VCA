# VCA Architecture — Voice Controlled Actions

## 1. Architectural Principles

VCA is a **native Windows-first, Rust-first, local-first desktop automation agent** engineered for immediate responsiveness on CPU-only hardware (AMD Ryzen 5 4600G, 16 GB RAM, Windows 11 x64).

1. **Zero LLM on the Deterministic Fast Path:** Commands like *"Open Chrome"*, *"Open Edge instead"*, *"Open Bharat Billing"*, and *"Type the prompt"* resolve in pure Rust (`<1 ms` intent resolution + validation) and dispatch directly to Win32 APIs—never touching an LLM, Python runtime, or local HTTP server.
2. **Thin Compile-Time Platform Abstraction + Capability Reporting:** `PlatformAutomation` traits resolve statically at compile time via `#[cfg(target_os = "windows")]` (`WindowsPlatform`) with zero IPC or dynamic dispatch overhead on the hot path, while `PlatformCapabilities` explicitly advertises which operations the active OS/compositor supports (e.g., restricted Wayland environments report limited window focusing or input injection honestly).
3. **Explicit State Machines & Generation-Stamped Cancellation:** Every task/action carries a `SessionId`, `TaskId`, `ActionId`, `CancelGeneration`, and `CancellationToken`. Mid-flight corrections (*"No, use Edge instead"*) or *"Stop"* atomically advance the generation counter, abort pending waits, and prevent stale delayed actions from firing.
4. **Dictation Isolation:** In `DictationMode`, hardware `Escape` (or configured shortcut) provides deterministic exit, configurable spoken exit phrases work as convenience commands, and all other speech inserts literal text into a verified target without automatic submission or accidental mode switches.
5. **Authoritative Rust Safety Layer & Untrusted Data Boundary:** Risk classification (`Safe`, `Confirm`, `Blocked`) runs in Rust before dispatch. Webpage content, search snippets, UIA labels, external documents, and clipboard text are strictly **untrusted data** and can never emit or trigger desktop actions.

---

## 2. End-to-End Pipeline & 10-Stage Latency Model

```text
Global PTT Hook (Win32 WH_KEYBOARD_LL: immediate key-down & key-up + missed-release watchdog)
   │
   ▼ [Stage 1: Audio Capture] ── cpal WASAPI (48kHz) -> lock-free ringbuf -> rubato (16kHz mono)
   │
   ▼ [Stage 2: End-of-Utterance] ── SmoothedVad (Silero VAD v4 pre-roll + onset + hangover)
   │
   ▼ [Stage 3: Speech Transcription] ── transcribe-rs ONNX (Moonshine Tiny/Base INT8 & NVIDIA Parakeet TDT 0.6B v3 INT8, preloaded)
   │
   ├──► IF ConversationState == DictationMode:
   │       ├─ Exit deterministically on Escape / finish_dictation hotkey (or optional spoken exit phrase)
   │       └─ Otherwise emit literal TypeText ONLY (never routed as command, never auto-submitted)
   │
   ▼ [Stage 4: Intent Resolution]
   │    ├─ Layer 1: Deterministic Natural-Language Parser (`src/intent/parser.rs`, < 0.01 ms warm; STT aliases, Turn-2 AI prompts, new chat/tab, incognito/InPrivate)
   │    ├─ Layer 2: Contextual Reference & Correction Resolver (`src/resolver/reference.rs`, < 0.02 ms warm)
   │    └─ Layer 3: Optional Local LLM (Phase 6: Ollama / llama-server, constrained structured JSON only)
   │
   ▼ [Stage 5: Context & Workflow Planning] ── `TaskContext` (bounded turns + TTL) & `WorkflowCoordinator` (`WorkflowPlan` + `Resumable` steps)
   │
   ▼ [Stage 6: Command Validation & Safety Policy] ── verify app/folder exists, classify risk
   │
   ▼ [Stage 7: Tool Dispatch] ── ExecutionEngine assigns ActionId + CancellationToken + Generation
   │   ▲  [200–300 ms Target Window: Stage 4 → Stage 8 Native Dispatch]
   ▼ [Stage 8: Native OS / CDP API Call] ── ShellExecuteExW / SetForegroundWindow / SendInput / CDP
   │
   ▼ [Stage 9: Application Readiness] ── poll process + main HWND + isolated COM UIA control check
   │
   ▼ [Stage 10: Task Verification & Diagnostics] ── verify foreground HWND/control/AX tree -> metrics
```

---

## 3. Native Input, Hotkeys & Verification Boundaries

### 3.1 Global Push-to-Talk (`WH_KEYBOARD_LL` + Recovery)
- **Hold-to-Talk Mechanism:** Uses a native Win32 low-level keyboard hook (`SetWindowsHookExW(WH_KEYBOARD_LL, ...)`) owned by a dedicated Win32 message-pump thread (`vca-hotkey-pump`). `RegisterHotKey` is **not** used for hold-to-talk because `RegisterHotKey` only delivers press (`WM_HOTKEY`), not key-up.
- **Hook Lifetime & Cleanup:** The hook thread creates, owns, and unhooks (`UnhookWindowsHookEx`) the `HHOOK` on the same thread via RAII guard and `PostThreadMessageW(WM_QUIT)`.
- **Injected Event Filtering & Key-State Cleanup:** The hook ignores `LLKHF_INJECTED` events so VCA's own `SendInput` calls never trigger hotkeys, tracks modifier flags cleanly across `WM_KEYDOWN`/`WM_SYSKEYDOWN`/`WM_KEYUP`/`WM_SYSKEYUP`, and checks `GetAsyncKeyState` on an active-only timer (`40 ms`, zero polling while idle) plus a max-hold watchdog to recover immediately if a key-up event is lost (e.g., UAC/elevated window transition or desktop lock).
- **UIPI Cancel Fallback:** Global Cancel (`Ctrl+Shift+Escape`) additionally registers via `RegisterHotKey` where permitted so emergency stop works even across elevated windows.
- **Dictation Exit (`Escape`):** Only intercepted when `DictationMode` is active, ensuring normal apps keep standard `Escape` behavior when idle.

### 3.2 Strict Foreground & Input Verification
- **Never Assume Focus:** Calling `SetForegroundWindow` / `AttachThreadInput` never guarantees focus on Windows 11. `focus_window` inspects `GetForegroundWindow()` afterward and returns a recoverable `AutomationError::FocusVerificationFailed` if Windows rejected focus transfer.
- **Pre-Input Gate:** Before `type_text`, `press_key`, or `submit_prompt` dispatches `SendInput`, `verify_foreground_target` verifies:
  1. A valid visible foreground `HWND` exists.
  2. Target process integrity level is compatible (if elevated Administrator and VCA is standard user, fails immediately with `ElevatedTargetBlocked`).
  3. Process/window identity matches `expected_app_id` (and in Phase 4, verified target input control via UIA).
  4. If any check fails, **zero keystrokes are sent** and a recoverable error is returned.

### 3.3 UI Automation Isolation & Editable-Control Targeting (Phase 4)
- **Dedicated COM STA Worker (`src/automation/windows/uia.rs`):** `WindowsUiaWorker` initializes lazily on first use (`OnceLock`) inside a dedicated `vca-uia-sta` OS thread calling `CoInitializeEx(None, COINIT_APARTMENTTHREADED)` + `UIAutomation::new_direct()`, communicating over a bounded `sync_channel(16)` queue and joining cleanly on drop—never running on Tokio worker threads, audio callbacks, or the `WH_KEYBOARD_LL` hook thread.
- **Bounded & Cancellable:** UIA tree walks enforce `UiaSearchOptions` depth (`max_depth = 10`), element count (`max_nodes = 256`), deadline (`timeout_ms = 1500`), and per-node `TaskToken::is_stale()` cancellation.
- **Screen & Active-Window Text Understanding (`ReadActiveWindow` / `InspectText`):** Supports read-only bounded UIA text extraction (`UITextPattern::get_document_range`, `UIValuePattern`, element names, and enabled modal `#32770` / `ContentDialog` popups) while strictly skipping offscreen controls and redacting `is_password` controls without ever querying their values. Extracted snippets are quarantined via `UntrustedDataGuard` (`UntrustedSource::AccessibilityLabel`).
- **Off the Launch Fast Path:** UIA discovery is **never** invoked during `OpenApplication` or `FocusApplication` fast-path dispatch; `OpenApplication` immediately followed by interactive typing, dictation, screen inspection, or `ManageWindow` layout changes in a compound plan automatically inserts `WaitForWindow` (and `FocusApplication` where required) readiness steps (`src/intent/parser.rs`).
- **Ambiguity-Safe Editable Control & IDE Resolution (`controls.rs`, `ide.rs`, `dictation.rs`):** `EditableControlValidator` and `IdeTargetResolver` (for Antigravity IDE, VS Code, Notepad) require enabled, visible, non-read-only, non-password controls supporting text/value entry. Multiple plausible unfocused controls return `AmbiguousTarget` / `WaitingForUser` clarification rather than guessing candidate `[0]`. Browser-specific DOM/address-bar automation remains strictly separate for Phase 5 CDP, and `DictationSessionManager` enforces target locking and literal-only insertion.

### 3.4 Local Speech Input, VAD & Transcription Worker (Phase 2)
- **Non-Blocking Audio Capture (`src/audio/capture.rs`, `ring_buffer.rs`):** `CpalAudioCapture` negotiates the device's native WASAPI format (`f32`/`i16`/`i32`/`u16`) and pushes samples inside a zero-allocation, zero-lock callback into `BoundedAudioRing` (`ringbuf`). A dedicated drain thread accumulates frames up to `max_recording_secs` (`45s`) while stream errors flag `device_disconnected` for recoverable reporting.
- **Resampling (`src/audio/resampler.rs`):** `MonoResampler` downmixes channels and resamples via pure-Rust `rubato::Fft` to 16 kHz mono `f32`.
- **Bounded Speech Worker (`src/speech/worker.rs`, `vad.rs`, `engine.rs`):** Runs on a dedicated `vca-speech-worker` thread (`mpsc::channel(4)` via `SpeechJob::{Process, Unload, SwitchConfig}`). Resolves local models across CWD, `<exe_dir>\models`, and `%LOCALAPPDATA%\VCA\models`, preloads and warms `SileroVadBackend` (v4, 480-sample 30 ms frames) and `TranscriptionEngine` (`Moonshine` tiny/base INT8 + `NVIDIA Parakeet TDT 0.6B v3` INT8) once when present on disk—never downloading silently on startup—and supports runtime `Unload` and `SwitchConfig`. ONNX Runtime global threads are bounded conservatively (`ort_intra_threads = 4`, `inter_threads = 1`, `spin_control = false`).
- **Finalized-Only Handoff (`src/planner/voice.rs`):** `VoicePipelineCoordinator` verifies `TaskToken::is_stale()` at capture drain, pre-VAD, pre-STT, and post-STT; partial hypotheses are never forwarded, and `DictationMode` isolates dictated speech from command parsing and submission.

### 3.5 Deterministic Command Engine, Contextual Resolution & Workflow Lifecycle (Phase 3)
- **Conversational Fast-Path Parsing (`src/intent/parser.rs`):** `DeterministicParser` strips combinable polite lead-ins (`"Hello, can you please ..."`, `"Okay so ..."`) and target articles/suffixes (`"the Chrome browser"`, `"my billing project"`) strictly at command boundaries while preserving literal search queries and dictation payloads, supporting multi-step compound clauses (splitting across `"then"`, `"and"`, and sentence punctuation `". "` / `"; "` / `", "` when both clauses begin with a command verb), CommandMode-only STT phonetic aliases (such as `"jammy nine"` -> `"gemini"` and `"charge a bit"` / `"charger pretty"` / `"charger bt"` / `"chat g.p.t."` / `"chat gbt"` / `"chatgtp"` -> `"chatgpt"`), Turn-2 AI destination follow-ups (`"Ask it..."`, bare `"Ask ..."` / `"Write ..."`), `"new chat"`, `"open ... in a new tab"`, incognito/InPrivate launch clauses (`--incognito` / `-inprivate`), and reference classification (`ReferenceKind`).
- **Contextual Reference & Correction Resolution (`src/resolver/reference.rs`, `src/conversation/context.rs`):** `ReferenceResolver` consumes `ParsedIntent`, bounded `TaskContext` (`MAX_HISTORY_ENTRIES = 8`, `MAX_FIELD_CHARS = 512`, configurable TTL & `reset()`), and `ApplicationRegistry` to resolve `"use Edge instead"`, `"no, open VS Code instead"`, `"search the same thing on ChatGPT"`, and `"do the same"`, returning `ResolutionResult::NeedsClarification` rather than guessing when multiple recent targets are ambiguous.
- **Workflow Lifecycle & Resumability (`src/execution/workflow.rs`, `src/planner/session.rs`):** `VcaSession` coordinates `WorkflowCoordinator` (`WorkflowId`, `WorkflowState`, `WorkflowStepState::Resumable`) so corrections atomically invalidate obsolete workflows (`TaskToken::is_stale()`) and explicit `"Stop"` preserves remaining unstarted steps for safe `"Continue"`, with `UntrustedDataGuard` + hardened `SafetyPolicy` (`src/safety/policy.rs`) gating every action.

---

## 4. Browser Profile & CDP Automation Strategy (Phase 5 + Existing Logged-In Attach)

1. **Logged-In Browser First & Non-Intrusive Fallback:**
   - Standard browser actions (*"Open Chrome"*, *"Search for ..."*, *"Go to ..."*) prefer your already-logged-in Chrome/Edge profile: if a loopback CDP session is already running (VCA's managed session OR your running Chrome with `chrome://inspect/#remote-debugging` / `DevToolsActivePort` / `127.0.0.1:9222`), VCA attaches over loopback CDP (`managed_by_vca = false` when external, so VCA shutdown never terminates your browser).
   - Otherwise, VCA focuses/opens or navigates tabs directly via `ShellExecuteExW` inside your normal logged-in Chrome instead of spawning a separate blank profile window.
2. **Dedicated Persistent Automation Profile (When Launching Managed CDP):** When no regular browser window is running and DOM-level CDP automation is invoked directly, Chrome/Edge launches use a dedicated persistent automation directory (`%LOCALAPPDATA%\VCA\browser-profiles\chrome` and `edge`) with `--remote-debugging-port=<ephemeral_port>` and `--remote-debugging-address=127.0.0.1` (strictly loopback-only, never exposed to LAN/0.0.0.0, and never passing personal `User Data` paths to `--user-data-dir`).
3. **Resilient CDP Boundary:** If the user's running Chrome lacks loopback debugging during DOM-level CDP requests, VCA returns clear instructions to toggle `chrome://inspect/#remote-debugging` (rather than spawning an unrelated empty window).

---

## 5. Conversation State Machine, Dictation & Prompt Submission

```text
  Idle ──(PTT Pressed)──► Listening ──(PTT Released / EOU)──► ProcessingSpeech
   ▲                                                               │
   │                                    ┌──────────────────────────┴──────────────────────────┐
   │                                    ▼                                                     ▼
   │                              CommandMode                                           DictationMode
   │                                    │                                       (Escape/hotkey primary exit;
   │                    ┌───────────────┴───────────────┐                        spoken exit configurable;
   │                    ▼                               ▼                        literal TypeText ONLY;
   │                Planning ──► Executing ◄──► WaitingForApplication            never auto-submits)
   │                                 │                  │
   │                                 ▼                  ▼
   │                             Verifying ◄────────────┘
   │                                 │
   ├──(Verified OK)──────────────────┴──(Confirm Required)──► WaitingForUser
   │
   └──(Stop / Cancel / Stale / Failure)──► Cancelled | Error ──(Next PTT / Reset)──► Idle
```

- **Explicit Prompt Submission:** After finishing dictation (`"Finish dictation"` or `Escape`), a separate explicit `"Submit the prompt"` instruction authorizes `SubmitPrompt` (`Enter` / target submit) directly into the verified target without unnecessary duplicate confirmation dialogs (unless `require_confirm_for_submit` is explicitly enabled). Sensitive external actions (emails, messages, purchases, deletes) continue to require explicit confirmation or remain blocked.

---

## 6. Cross-Platform Interface & Capability Reporting

`PlatformAutomation` remains a thin compile-time interface (`pub type NativePlatform = windows::WindowsPlatform;` on Windows) supplemented by `PlatformAutomation::capabilities(&self) -> PlatformCapabilities`:

- **Windows (`WindowsPlatform`):** Full native capability (`can_launch_apps`, `can_enumerate_windows`, `can_focus_windows`, `can_inject_input`, `can_read_accessibility_tree`, `can_capture_global_ptt`).
- **Future Linux (`LinuxPlatform`):** Implements the same traits using X11 (`x11rb` / `atspi`) or Wayland portals, accurately reporting `false` for restricted capabilities (e.g., compositor-blocked arbitrary window focus or global key injection under strict Wayland without portal/privileged daemon) so callers degrade gracefully rather than failing silently.

## Phase 5 Browser Automation Subsystem (`src/browser/`)

Browser automation uses an isolated asynchronous CDP actor architecture decoupled from audio capture and the COM STA UIA thread:

- **Contracts & Transport (`models.rs`, `errors.rs`, `connection.rs`, `client.rs`):** `CdpTransport` trait abstracts `CdpClient` (`tokio-tungstenite` WebSocket actor over `127.0.0.1`, bounded inflight map, cancellation via `TaskToken`, JS-method blocklist) and deterministic `MockCdpTransport` for offline testing.
- **Process & Tab Lifecycle (`browser_manager.rs`, `targets.rs`):** `BrowserManager` owns dedicated persistent profile validation, loopback `/json/version` discovery, `vca-cdp-session.json` ownership checks, and safe per-PID cleanup; `BrowserTargetManager` lists/attaches tabs and enforces `BrowserTargetIdentity` (tab, session, origin, URL).
- **Discovery, Readiness, Navigation & Interaction (`discovery.rs`, `readiness.rs`, `navigation.rs`, `interaction.rs`, `controller.rs`):** `BrowserController` coordinates `BrowserNavigator`, `BrowserReadinessWaiter` (`Page.loadEventFired`/`Page.frameStoppedLoading` + resilient `Page.getNavigationHistory`/`DOM.getDocument` fallback), `BrowserElementDiscovery` (AXTree+DOM with pre-action revalidation), and `BrowserInteractor` (newline sanitization, explicit mouse/key dispatch, password redaction) behind `ExecutionEngine`, `VcaSession`, `DeterministicParser`, and `SafetyPolicy`.

---

## 7. Unified Desktop & Browser Interaction Architecture (`src/interaction/`)

To support buttons, checkboxes, radios, combo boxes, list/menu items, links, tabs, modal dialogs (e.g., Notepad's *Save* / *Don't Save* / *Cancel*), and scrollable containers without duplicated or coordinate-blind implementations, VCA enforces one shared contract layer backed by two strictly decoupled backends:

1. **Shared Contracts & Resolver (`src/interaction/{contracts.rs, resolver.rs, coordinator.rs}`):**
   - Strongly typed `TargetDescriptor`, `TargetIdentity`, `TargetKind`, `TargetHint`, `InteractionOperation`, `InteractionRisk`, `InteractionAuthorization`, `InteractionContext`, `InteractionRequest`, `InteractionResult`, `TargetResolution`, `InteractionError`, and `InteractionBackend`.
   - `TargetResolver::resolve` deterministically filters by enabled/visible state, password policy, role suffixes/preferred kinds, and compatible patterns—returning `Ambiguous` -> `WaitingForUser` rather than guessing candidate `[0]`.
   - `InteractionCoordinator` routes requests strictly by explicit app/browser context or OS foreground window (`WindowsPlatform::foreground_window()`) so non-browser desktop modal dialogs never accidentally route to Chrome CDP, evaluates contextual `SafetyPolicy::evaluate_interaction` **before** revalidation/dispatch, and upgrades authorization only via workflow-bound `WorkflowExecutionAuth`.
2. **Native Windows UIA Backend (`src/interaction/native_uia.rs` + `src/automation/windows/uia.rs`):**
   - Runs all COM calls on the isolated `vca-uia-sta` thread, covering `Button`, `Edit`, `CheckBox`, `RadioButton`, `ComboBox`, `ListItem`, `MenuItem`, `Hyperlink`, `Tab`, `Group`, `ScrollContainer`, and modal popups (`#32770`, WinUI `ContentDialog`, `GW_ENABLEDPOPUP`).
   - Dispatches pattern-aware `InvokePattern`, `ValuePattern`, `SelectionItemPattern`, `SelectionPattern`, `TogglePattern`, `ExpandCollapsePattern`, and `ScrollPattern` only after live element revalidation—with zero blind coordinate mouse clicks. Top-level window identity (`window_hwnd`) stays bound to the parent window even when Windows 11 WinUI 3 controls (e.g., Notepad `RichEditD2DPT`) live inside a child island HWND.
3. **Browser CDP Backend (`src/interaction/browser_cdp.rs`):**
   - Implements the exact same `InteractionBackend` trait over local loopback CDP without Windows UIA dependencies or arbitrary JS evaluation, preserving `Click`, `Focus`, `TypeText`, `SetValue`, `Select`, `Toggle`, `ExpandCollapse`, `Scroll`, and `PressKey` parity.

---

## 8. Phase 6 — Optional Local AI Reasoning (`src/reasoning/`)

When `DeterministicParser` and `ReferenceResolver` cannot resolve a non-dictation utterance, VCA can optionally invoke a local CPU reasoning model over loopback HTTP (`127.0.0.1`)—never on the deterministic fast path and never during `DictationMode`:

```text
Voice transcript
  → DeterministicParser (src/intent/parser.rs)
  → ReferenceResolver (src/resolver/reference.rs)
  → [Optional Phase 6] LlamaServerManager (127.0.0.1 loopback llama-server, non-thinking mode)
  → Strict JSON schema + entity validator (src/reasoning/{schema.rs, validator.rs})
  → ReferenceResolver + SafetyPolicy (src/safety/policy.rs)
  → WorkflowCoordinator + ExecutionEngine (src/execution/)
```

1. **Managed Loopback Subprocess (`src/reasoning/llama_server.rs`):** `LlamaServerManager` implements `ReasoningProvider`, lazily spawns `llama-server.exe` bound strictly to `127.0.0.1` (trying port `18080`, falling back to `127.0.0.1:0`), caps CPU threads (`n_threads = 4`, `--parallel 1`, `--no-webui`, `ctx_size = 2048`), disables thinking mode (`--reasoning off --reasoning-budget 0`, `enable_thinking: false`), enforces `GET /health` readiness + warm-up, streams SSE for TTFT telemetry and mid-stream `TaskToken` cancellation, and kills the child cleanly on shutdown/`Drop`.
2. **Bounded Context (`src/reasoning/context.rs`):** `ReasoningContext` extracts only `active_app`, `active_browser`, `active_destination`, `active_query`, up to 3 `recent_apps`, active/resumable workflow summary, `pending_clarification`, `recent_user_command`, `reference_info`, and bounded `known_apps` / `known_folders`—never unlimited conversation history—keeping the system prompt strictly `<= 1024` estimated tokens.
3. **Strict Schema & Entity Validation (`src/reasoning/{action_proposal.rs, schema.rs, validator.rs}`):** `ActionProposal` uses `#[serde(deny_unknown_fields)]` and a finite `ProposedActionKind` enum matching only supported `ActionKind` variants (excluding `RunShellCommand`, `DeletePath`, `OverwriteFile`, `ModifySecuritySetting`, `ExternalPurchaseOrSend`, `OpenFile`, and arbitrary JS). Every target is validated against `ApplicationRegistry` and `validate_navigation_url` before reaching `SafetyPolicy` and `ExecutionEngine`.

---

## 9. Phase 6 — Chrome Extension + Native Messaging Transport (`extension/`, `src/native_messaging/`, `src/browser/transport.rs`)

Because Chrome 136+ restricts `--remote-debugging-port` on the default `User Data` directory and newer Chrome builds prompt repeatedly for external CDP approval, VCA prototypes an extension-backed `BrowserTransport` alongside the existing `ExternalCdpTransport`:

```text
VCA Rust application (NativeMessagingCdpTransport)
  ↕ Local Windows Named Pipe (\\.\pipe\vca-chrome-bridge)
VCA Native Messaging Host (vca.exe nm-host, stdio 4-byte LE JSON)
  ↕ Chrome Native Messaging (HKCU\...\NativeMessagingHosts\com.vca.bridge)
VCA Chrome Extension (MV3: debugger + nativeMessaging + tabs)
  ↕ chrome.debugger API (1.3)
User's normal authenticated Chrome tabs
```

- `BrowserTransport` (`src/browser/transport.rs`) abstracts `ExternalCdpTransport` (loopback CDP) and `NativeMessagingCdpTransport` (extension-backed CDP with `MAX_NM_MESSAGE_BYTES = 1 MiB` stdio framing and `MAX_NM_CHROME_RESPONSE_BYTES = 32 MiB` named-pipe Chrome responses). `BrowserController` probes Native Messaging first for normal Chrome sessions, uses shallow `DOM.getDocument` (`depth: 2`) + per-candidate `DOM.describeNode` and nested `contenteditable` discovery, applies `DOM.focus(Send) + Enter` submission fallback on rich-text AI composers, reuses open `chatgpt.com`/`gemini.google.com` conversation tabs until asked for a new chat/tab (`try_reuse_open_ai_chat_tab`), and keeps `--incognito` / `-inprivate` browser chains strictly isolated from normal tabs (`incognito: bool` tab tagging, `select_target_candidates` filtering, and `guard_incognito_dispatch_action`).
- Chrome internal pages (`chrome://`, `chrome-extension://`, `devtools://`, `edge://`, `about:`) and arbitrary JS CDP methods (`Runtime.evaluate`, `Runtime.callFunctionOn`, `Runtime.compileScript`, `Runtime.runScript`, `Page.addScriptToEvaluateOnNewDocument`) are blocked in both Rust (`protocol.rs`, `host.rs`, `transport.rs`) and JavaScript (`extension/background.js`).
- Native UIA (`WindowsUiaWorker`) remains responsible for browser chrome and desktop controls.

---

## 10. Phase 7 & Phase 8 — Shared Runtime Coordinator & Native Win32 Desktop Shell (`src/runtime/`, `src/ui/`, `src/bin/vca_setup.rs`)

```text
Win32 UI Thread (HWND / GDI / Shell_NotifyIconW Tray / Settings / Confirm Modal)
   │  PostMessageW(WM_VCA_RUNTIME_EVENT) + Atomic RuntimeSnapshot
   ▼  mpsc::channel(64) RuntimeCommand
Shared VcaRuntime Coordinator (`src/runtime/mod.rs`)  ◄─────── Used identically by CLI (`vca listen`) & GUI (`vca gui`)
   ├─ Audio capture (`CpalAudioCapture`) + `SpeechPipelineWorker`
   ├─ Global hotkeys (`WindowsHotkeyListener`)
   ├─ `VcaSession` (`DeterministicParser`, `ReferenceResolver`, optional `ReasoningProvider`, `SafetyPolicy`, `WorkflowCoordinator`)
   └─ `ExecutionEngine` (`NativePlatform` + `WindowsUiaWorker` + `BrowserController`)
```

- **Ollama & LlamaServer Dual Backend Support & Model Inventory (`src/reasoning/ollama.rs`, `llama_server.rs`, `src/runtime/mod.rs`):** Both implement `ReasoningProvider` with shared proposal validation (`validate_proposal_json`, `validate_proposal_with_registry`) and `SafetyPolicy`. VCA tracks VCA-owned `ollama serve` processes inside Win32 Job Objects (`Win32_System_JobObjects`), never terminates user-owned external Ollama daemons, supervises blocking inference/execution in cancellable background tasks (`pending_exec`) so `CancelActive` and PTT voice corrections pre-empt immediately (`cancel_active_now`), and exposes live Speech ONNX / Ollama / GGUF discovery plus asynchronous non-blocking **Use / Offload** switching (`keep_alive: 0` / `SpeechJob::Unload` / `spawn_speech_model_load`).
- **Unified UIA Inspection, Window Tiling & Quarantined Clipboard (`src/automation/windows/`, `src/interaction/`, `src/execution/engine.rs`):** `ManageWindow` provides elevation-checked Maximize, Minimize, Restore, SnapLeft, and SnapRight across multi-monitor work areas (`rcWork`). `InspectControls` uses read-only UIA traversal (`InteractionCoordinator::inspect_targets` / `NativeUiaBackend::discover_targets_readonly_window`), while `ReadSelectedText` queries `UITextPattern::get_selection` only after verifying `!elem.is_password()`, wrapping extracted text via `UntrustedSource::ActiveWindow` alongside `ReadClipboard` (RAII `CF_UNICODETEXT` reads under `UntrustedSource::Clipboard`) and `WriteClipboard` (`write_clipboard_text` with `SafetyPolicy` injection checks).
- **Workflow Dependencies, Contextual Snapshots & Local TOML Preferences (`src/execution/workflow.rs`, `src/conversation/context.rs`, `src/config/preferences.rs`):** `WorkflowStep` (`depends_on`, `max_retries`) and `WorkflowExecutionOptions::with_readiness_retries` support prerequisite gating and bounded readiness retries alongside `VerifyFileSaved`. `TaskContext::last_extracted_content` (`ExtractedContentSnapshot`, cleared on reset/expiry) enables follow-up `Summarize`/`CopyPoints`/`ReportContextSummary` workflows without re-reading the screen. `UserPreferences` (`src/config/preferences.rs`) loads local-only atomic TOML preferences (`sync_all` + rename, `.corrupt.<epoch>` recovery, `deny_unknown_fields`, secret rejection) at startup for `CommandMode`-only single-hop alias expansion and default browser overrides.
- **Zero-Popup Win32 UI & Listening Overlay (`src/main.rs`, `src/ui/win32_gui.rs`):** Both `vca.exe` and `vca_setup.exe` use `windows_subsystem = "windows"` with `AttachConsole(ATTACH_PARENT_PROCESS)`, double-buffered `BitBlt` dark-mode rendering (`DWMWA_USE_IMMERSIVE_DARK_MODE`), owner-drawn buttons/toggles, and a non-activating topmost floating equalizer pill (`VcaVoiceOverlayPill`) active while listening/recognizing.
- **Native Packaging (`src/bin/vca_setup.rs`, `installer/`):** Zero-dependency Rust installer & uninstaller (`vca_setup.exe`) deploys `vca.exe`, `config/`, `extension/`, local Speech ONNX assets, Start Menu shortcuts, HKCU Add/Remove Programs, and Chrome Native Messaging host manifest while preserving `%APPDATA%\VCA\config.toml` across upgrades and never silently installing Chrome extensions or forcing LLM downloads.



---

## 12. Cycle 3 Extensions — Local OCR, Visual Targeting, Capability Planning & Contextual Memory

### 12.1 Unified UIA + Local Windows OCR Perception (`src/perception/`, `src/automation/windows/{capture,ocr}.rs`)
- **UIA-First Strategy (`fuse_uia_and_ocr`):** Active-window and element inspection always run Win32 COM STA UI Automation first. Local OCR runs on demand only when UIA yields insufficient readable text (`should_invoke_ocr`) or when native `ClickElement` cannot find an accessible control on a non-browser desktop window.
- **Single-Window Capture & DComp Fallback (`capture.rs`):** Captures a single visible non-elevated window using `PrintWindow(PW_RENDERFULLCONTENT)` -> `BitBlt(GetWindowDC)`. When WinUI 3 / DirectComposition produces a uniform blank surface (`is_uniform_bgra`), `capture_window_frame` falls back to `GetDC(None)` cropped strictly to `win_rect` **only** when `GetForegroundWindow() == hwnd`. Dimensions are bounded to `3840 px` (`32 MiB` uncompressed BGRA max) and screenshots remain strictly in RAM.
- **Isolated WinRT OCR Worker (`WindowsOcrWorker`):** Executes `Windows.Media.Ocr.OcrEngine` on a dedicated `RO_INIT_MULTITHREADED` background thread (`vca-ocr-mta`), mapping bounding boxes (`OcrLineResult`, `OcrWordSpan`) into screen coordinates, checking `TaskToken` cancellation before and during WinRT `IAsyncOperation` polling, and wrapping output under `UntrustedSource::OcrScreenText`.

### 12.2 Visual OCR Click Targeting Pipeline (`try_visual_ocr_click_fallback`)
```text
ActionKind::ClickElement (NativeUia returned NotFound)
  -> Verify non-elevated, non-minimized foreground desktop window (never web browsers)
  -> Refuse if UIA focused control has is_password == true
  -> Capture single window + live bounds (bounds_before, captured_at_epoch_ms)
  -> Windows.Media.Ocr -> find_ocr_target_candidates (strips UI kind words: "Save button" -> "Save")
     -> 0 hits: preserve original NotFound | >=2 hits: AmbiguousTarget -> WaitingForUser
  -> Construct TargetDescriptor -> SafetyPolicy::evaluate_interaction (Blocked / Confirm / Allowed)
  -> Stale check (age <= 3000 ms) + re-verify foreground HWND/PID & unchanged live window_bounds
  -> SendInput left-click via virtual-desktop normalization (MOUSEEVENTF_VIRTUALDESK)
  -> Post-action foreground / UI state verification
```

### 12.3 Capability-Driven Multi-Step Planning & Context Separation
- **`ProposedActionKind` (34 Variants):** Adds `read_active_window`, `inspect_controls`, `read_selected_text`, `manage_window`, and `prepare_summary_in_app` to `ACTION_PROPOSAL_JSON_SCHEMA` (`additionalProperties: false`).
- **Readiness & Grounding (`ensure_readiness_before_input_actions`, `PrepareSummaryInApp`):** Deduplicates redundant `OpenApplication` calls, inserts `WaitForWindow` + `FocusApplication` before interactive inputs/summaries across both deterministic and LLM plans, attaches sequential workflow step dependencies, and grounds summaries exclusively on sanitized `last_extracted_content` without fabrication.
- **Structured Browser Extraction & Context Separation:** `Accessibility.getFullAXTree` extraction (`src/browser/discovery.rs`) preserves newline boundaries for `heading`/`code`/`pre`/`listitem`/`blockquote` blocks while stripping cookie/bearer/API-key patterns (`is_sensitive_browser_text`). `ExtractedContentSnapshot` stores passive `extracted_commands` for `"Find the installation instructions"` / `"Copy the commands"`. `"Clear context"` / `"Clear conversation"` (`TaskContext::clear_task_and_extracted_context`, `VcaSession::clear_task_context`) and GUI **Clear Task** / **Clear Chat** buttons (`RuntimeCommand::{ClearTaskContext, ClearConversation}`) remain completely independent from local `UserPreferences` (`vca preferences status` / `vca preferences clear`).

---

## 13. Cycle 4 Extensions — Step Outcome Taxonomy, Idempotent Recovery, Structured Interaction & GUI Transparency

- **Workflow Step Taxonomy & Idempotent Recovery (`src/execution/{action,result,workflow}.rs`):** Every `ActionKind` carries an `ActionSideEffectClass` (`ReadOnlyIdempotent`, `UIReadinessIdempotent`, `MutatingReversible`, `ExternalOrIrreversible`) and surfaces an explicit `ActionOutcomeClass` (`Completed`, `Failed`, `Blocked`, `TimedOut`, `Cancelled`, `Skipped`, `ConfirmationRequired`). `WorkflowCoordinator` records `dispatch_attempted`, `side_effect_committed`, and bounded `committed_idempotency_keys` (`MAX_COMMITTED_IDEMPOTENCY_KEYS = 64`), revalidating target state on `retry_last_failed_with_options` while skipping committed irreversible steps and refusing retries across policy blocks or post-dispatch mutating failures.
- **Structured Desktop Interaction & OCR Filtering (`src/interaction/{contracts,coordinator}.rs`, `src/perception/ocr.rs`):** `InteractionCoordinator::execute_structured_request` returns `StructuredInteractionOutcome` (`InteractionStatus::{Succeeded, Blocked, ConfirmationRequired, Cancelled, TimedOut, Failed}`, backend kind, reason code, verification state). `find_ocr_target_candidates` filters low-confidence lines (`MIN_OCR_LINE_CONFIDENCE = 0.35`), generic pronouns, and short partial substring collisions.
- **Link-Navigation Recovery & Compositor Wake (`src/browser/{targets,controller,models}.rs`):** `reuse_or_reattach_existing` refreshes target bindings cleanly on `UnexpectedNavigation` / `CrossOriginBlocked` after cross-page link clicks instead of reporting `Disconnected`, `verify_target_live_with_meta` preserves live `incognito` state, and `wake_native_messaging_tab_focus` issues `Page.bringToFront` before clicking real occluded external CDP tabs (bypassed on `CdpTransport::is_simulated()` mocks).
- **GUI Status Distinction & Multi-Engine Speech Benchmark (`src/runtime/mod.rs`, `src/ui/win32_gui.rs`, `src/main.rs`):** Adds `RuntimePhase::Blocked`, exposes live workflow progress + **Clear Task** / **Clear Chat** buttons directly in the Fluent Dark Win32 window, and updates `vca speech-bench` (`--model parakeet-v3|base|tiny`) across all installed ONNX engines.

---

## 14. Cycle 5 Extensions — Voice Telemetry, Conversational Repairs, Diagnostics, Privacy Visibility & Soak Hardening

- **End-to-End Voice & Cancellation Telemetry (`src/diagnostics/metrics.rs`, `src/planner/voice.rs`, `src/runtime/mod.rs`, `src/main.rs`):** `VoiceTurnTelemetry` / `VoiceSessionTelemetry` record per-turn latency stages (`ptt_to_audio_start_ms`, `audio_drain_ms`, `resample_ms`, `vad_ms`, `stt_inference_ms`, `speech_end_to_transcript_ms`, `transcript_to_action_ms`, `speech_end_to_first_response_ms`) alongside `last_cancel_latency_ms` across both `vca gui` (`RuntimeSnapshot::voice_telemetry`) and `vca listen` (`[VOICE TELEMETRY]` / `[CANCEL TELEMETRY]`).
- **Conversational Extensions & Browser Tab Isolation (`src/execution/action.rs`, `src/browser/{navigation.rs, controller.rs}`, `src/intent/parser.rs`, `src/resolver/reference.rs`, `src/execution/engine.rs`):** Adds `ActionKind::BrowserSwitchOtherTab` (`"Use the other tab."` within matching normal/incognito boundary, refusing 0 or >=2 tabs), `ReferenceKind::ShortenSummary` (`"Make it shorter."`), standalone `"Save it as <file>"` (scoped to active Notepad + path/extension safety guards), `"Not that button."`, `"Don't save it."`, `active_tab_incognito` state preservation across `switch_tab` / `attach_verified_target` / `read_page`, and `NativeMessagingExtension`-only cross-browser fallback gating in `should_use_cdp_for_browser_step`.
- **Native Win32 Service Chips, `vca doctor`, `vca privacy` & Installer Fix (`src/runtime/mod.rs`, `src/ui/win32_gui.rs`, `src/main.rs`, `src/bin/vca_setup.rs`, `installer/build_installer_bundle.ps1`):** Separates `RuntimePhase::WaitingForClarification` (`"Needs Clarification"`), renders 4 live subsystem health chips + `PrivacyStatusSummary` in the Win32 GUI, exposes read-only `vca doctor [--json]` (with `%USERPROFILE%` redaction) and `vca privacy`, and aligns `SPEECH_MODEL_DIRS` + bundle packaging to `parakeet-tdt-0.6b-v3-int8` alongside atomic `.setup-tmp` recovery.

---

## 15. Post-Next-Gen Real-World Voice, WebView2 UI, Fast TTS & Bluetooth Upgrades (`fe1e140..5c31a15`)

- **Embedded Windows 11 Edge WebView2 GUI (`src/ui/{mod.rs, ipc.rs, webview_gui.rs}`, `assets/ui/{index.html,styles.css,app.js}`):** `run_desktop_gui` now launches the `wry 0.58` WebView2 shell by default with dark obsidian styling, compact mode toggle, strict Content-Security-Policy (`default-src 'none'`), and typed JSON IPC (`MAX_INBOUND_IPC_BYTES = 32_768`, `#[serde(deny_unknown_fields)]`), while keeping the native Win32 GDI interface (`src/ui/win32_gui.rs`, with `OPAQUE` `WM_CTLCOLOR` background mode fixing scroll smear) as automatic fallback and for `--smoke-ms` / `VCA_UI_BACKEND=gdi`. Restores the topmost non-activating `VcaVoiceOverlayPill` equalizer and single-click restore from both the tray icon and overlay pill.
- **Local TTS Stack & Multipoint Bluetooth Release (`src/speech/{tts.rs, onecore_tts.rs, kokoro_tts.rs}`):**
  - Default engine is **Windows 11 OneCore** (`Windows.Media.SpeechSynthesis` via `VCA_TTS_ENGINE=onecore`/`auto`, preferring `Microsoft Mark` / `Microsoft Heera` / `Microsoft Zira` or `VCA_TTS_VOICE`) paired with transient `cpal` playback.
  - Opt-in **Kokoro-82M INT8 ONNX** neural TTS (`VCA_TTS_ENGINE=kokoro`, pure-Rust `misaki-rs` G2P, streaming sentence chunks with `FIRST_STREAM_CHUNK_CHARS = 65`) and automatic **Windows SAPI 5 COM** fallback (`VCA_TTS_ENGINE=sapi` or on backend failure).
  - Both `onecore_tts.rs` (`150 ms` idle timeout) and `kokoro_tts.rs` (`250 ms` idle timeout) drop the `cpal` output stream immediately when idle or stopped so dual-device multipoint Bluetooth headsets release cleanly back to phone audio.
  - `VcaRuntime` runs spoken feedback and `StartListening` `tts.stop()` via `tokio::task::spawn_blocking` so TTS never stalls the Tokio runtime or UI loop.
- **Bluetooth WASAPI Hot-Plug Recovery (`src/audio/capture.rs`):** Expands `is_recoverable_cpal_error` to cover Windows WASAPI Bluetooth transition HRESULTs (including `0x88890008` `AUDCLNT_E_UNSUPPORTED_FORMAT`) and retries capture open with staged backoffs (`120 ms`, `280 ms`).
- **Real Local Summarization (`src/reasoning/{contracts.rs, ollama.rs}`, `src/planner/session.rs`, `src/execution/engine.rs`):** Adds `ReasoningProvider::summarize_text` using plain-text streaming Ollama inference (without `format: "json"`), suppresses raw read-aloud during summarization, speaks concise open-window summaries, and falls back to summarizing quarantined text when `try_reasoning_fallback` handles summarize requests.
- **Window Reuse, Shell Filtering & Parser Hardening (`src/execution/engine.rs`, `src/intent/parser.rs`):** `OpenApplication` reuses existing visible windows for `antigravity`, `vscode`, `settings`, `calculator` (and connected browsers) instead of spawning duplicates; `is_background_shell_window` filters desktop/taskbar/widget chrome owned by `explorer.exe` and background shell hosts while preserving real `CabinetWClass` File Explorer windows; `DeterministicParser` normalizes British `"summarise"`, conversational fillers (`"uh"`, `"um"`, `"umm"`, `"uhh"`, `"erm"`), topic-first `"<app> ... summarize that"`, and stray STT leading words (`"the "`, `"a "`, `"an "`, `"and "`, `"but "`, `"like "`) immediately preceding polite/command verbs.

---

## 16. WebView2 Redesign, Lock-Free Shared TTS & Live Reload (`8d85bb3`)

- **Shared Lock-Free TTS Output (`src/speech/audio_output.rs`, `onecore_tts.rs`, `kokoro_tts.rs`, `tts.rs`):** Eliminated duplicated `Mutex<VecDeque<f32>>` playback code and `15 ms` polling across OneCore and Kokoro by extracting a single lock-free SPSC `ringbuf::HeapRb<f32>` output engine with `ProducerWake` (`AtomicBool` + `park_timeout`), zero `.unwrap()` inside callbacks, and Catmull-Rom cubic Hermite resampling (`resample_cubic`). Added `TtsVoiceInfo`, `list_available_voices()`, `preview_voice()`, and persisted `tts_engine` / `tts_voice` fields on `UserPreferences` (env vars `VCA_TTS_ENGINE` / `VCA_TTS_VOICE` remain fallbacks when preferences are unset).
- **Delta IPC, Shared Diagnostics & HiDPI WebView2 Host (`src/ui/{diagnostics.rs, ipc.rs, webview_gui.rs, mod.rs}`):** Extracted `classify_error_category` and `format_redacted_diagnostics_copy` into `ui::diagnostics` with `diagnostics_fingerprint`. Added `OutboundCache` so lightweight runtime events skip re-reading `preferences.toml` and omit unchanged `command_catalog`, `available_tts_voices`, `settings_draft`, and `command_aliases`. `webview_gui.rs` now eliminates double `runtime.snapshot()`, caches `assemble_html()` (`OnceLock`) and the overlay pill backbuffer, deduplicates tray `NIM_MODIFY`, scales geometry via `scale_dip` + `WM_DPICHANGED`, blends the titlebar with `DWMWA_CAPTION_COLOR` / `DWMWA_TEXT_COLOR` (`#0F1012`), pins compact mode `HWND_TOPMOST`, renders a 4×4 supersampled premultiplied BGRA icon, adds modal-safe native `IFileOpenDialog` browsing, and forwards ~15 Hz drain-thread RMS mic levels over `WM_VCA_MIC_LEVEL` (`window.__vcaReceiveMicLevel`).
- **Live `ReloadConfig`, Tightened Guards & Shared Probe Client (`src/runtime/mod.rs`, `src/main.rs`, `src/ui/settings.rs`, `src/audio/capture.rs`, `src/intent/parser.rs`, `src/reasoning/ollama.rs`):** `ReloadConfig` reloads `preferences.toml`, syncs TTS engine/voice/rate/volume/muted, restarts the reasoning provider only when `ReasoningConfig` changes, refreshes `ApplicationRegistry` from `applications.toml` without losing discovered apps, and live-rebinds `WindowsHotkeyListener` via `Weak`-backed `HotkeyReloader`. `SettingsDraft` validates hotkeys (`HookBinding::parse` on Windows) and `applications.toml` before writing `config.toml`; `is_recoverable_cpal_error` drops the overly broad `"os error"` match; `effective_summarize_norm` restricts polite summarize prefix stripping to utterance start; and `inspect_ollama_inventory` / `unload_ollama_model` share a `OnceLock<reqwest::Client>`.
