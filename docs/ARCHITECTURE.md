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
   ▼ [Stage 3: Speech Transcription] ── transcribe-rs ONNX (Moonshine Tiny/Base INT8, preloaded)
   │
   ├──► IF ConversationState == DictationMode:
   │       ├─ Exit deterministically on Escape / finish_dictation hotkey (or optional spoken exit phrase)
   │       └─ Otherwise emit literal TypeText ONLY (never routed as command, never auto-submitted)
   │
   ▼ [Stage 4: Intent Resolution]
   │    ├─ Layer 1: Deterministic Natural-Language Parser (`src/intent/parser.rs`, < 0.01 ms warm)
   │    ├─ Layer 2: Contextual Reference & Correction Resolver (`src/resolver/reference.rs`, < 0.02 ms warm)
   │    └─ Layer 3: Optional Local CPU LLM (Phase 6, constrained structured JSON only)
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
- **Off the Launch Fast Path:** UIA discovery is **never** invoked during `OpenApplication` or `FocusApplication` fast-path dispatch; `OpenApplication` immediately followed by interactive typing/dictation in a compound plan automatically inserts `WaitForWindow` + `FocusApplication` readiness steps (`src/intent/parser.rs`).
- **Ambiguity-Safe Editable Control & IDE Resolution (`controls.rs`, `ide.rs`, `dictation.rs`):** `EditableControlValidator` and `IdeTargetResolver` (for Antigravity IDE, VS Code, Notepad) require enabled, visible, non-read-only, non-password controls supporting text/value entry. Multiple plausible unfocused controls return `AmbiguousTarget` / `WaitingForUser` clarification rather than guessing candidate `[0]`. Browser-specific DOM/address-bar automation remains strictly separate for Phase 5 CDP, and `DictationSessionManager` enforces target locking and literal-only insertion.

### 3.4 Local Speech Input, VAD & Transcription Worker (Phase 2)
- **Non-Blocking Audio Capture (`src/audio/capture.rs`, `ring_buffer.rs`):** `CpalAudioCapture` negotiates the device's native WASAPI format (`f32`/`i16`/`i32`/`u16`) and pushes samples inside a zero-allocation, zero-lock callback into `BoundedAudioRing` (`ringbuf`). A dedicated drain thread accumulates frames up to `max_recording_secs` (`45s`) while stream errors flag `device_disconnected` for recoverable reporting.
- **Resampling (`src/audio/resampler.rs`):** `MonoResampler` downmixes channels and resamples via pure-Rust `rubato::Fft` to 16 kHz mono `f32`.
- **Bounded Speech Worker (`src/speech/worker.rs`, `vad.rs`, `engine.rs`):** Runs on a dedicated `vca-speech-worker` thread (`mpsc::channel(4)`). Preloads and warms `SileroVadBackend` (v4, 480-sample 30 ms frames) and `MoonshineOnnxEngine` (Tiny INT8) once when present on disk—never downloading silently on startup. ONNX Runtime global threads are bounded conservatively (`ort_intra_threads = 4`, `inter_threads = 1`, `spin_control = false`).
- **Finalized-Only Handoff (`src/planner/voice.rs`):** `VoicePipelineCoordinator` verifies `TaskToken::is_stale()` at capture drain, pre-VAD, pre-STT, and post-STT; partial hypotheses are never forwarded, and `DictationMode` isolates dictated speech from command parsing and submission.

### 3.5 Deterministic Command Engine, Contextual Resolution & Workflow Lifecycle (Phase 3)
- **Conversational Fast-Path Parsing (`src/intent/parser.rs`):** `DeterministicParser` strips combinable polite lead-ins (`"Hello, can you please ..."`) and target articles/suffixes (`"the Chrome browser"`, `"my billing project"`) strictly at command boundaries while preserving literal search queries and dictation payloads, supporting multi-step compound clauses (`"Open Chrome and search for React documentation"`) and reference classification (`ReferenceKind`).
- **Contextual Reference & Correction Resolution (`src/resolver/reference.rs`, `src/conversation/context.rs`):** `ReferenceResolver` consumes `ParsedIntent`, bounded `TaskContext` (`MAX_HISTORY_ENTRIES = 8`, `MAX_FIELD_CHARS = 512`, configurable TTL & `reset()`), and `ApplicationRegistry` to resolve `"use Edge instead"`, `"no, open VS Code instead"`, `"search the same thing on ChatGPT"`, and `"do the same"`, returning `ResolutionResult::NeedsClarification` rather than guessing when multiple recent targets are ambiguous.
- **Workflow Lifecycle & Resumability (`src/execution/workflow.rs`, `src/planner/session.rs`):** `VcaSession` coordinates `WorkflowCoordinator` (`WorkflowId`, `WorkflowState`, `WorkflowStepState::Resumable`) so corrections atomically invalidate obsolete workflows (`TaskToken::is_stale()`) and explicit `"Stop"` preserves remaining unstarted steps for safe `"Continue"`, with `UntrustedDataGuard` + hardened `SafetyPolicy` (`src/safety/policy.rs`) gating every action.

---

## 4. Browser Profile & CDP Automation Strategy (Phase 5)

1. **Dedicated Persistent Automation Profile:** Chrome and Edge automation launches use a dedicated VCA automation profile directory (e.g., `%LOCALAPPDATA%\VCA\browser-profiles\chrome` and `edge`) with `--remote-debugging-port=<port>` and `--remote-debugging-address=127.0.0.1` (strictly loopback-only, never exposed to LAN/0.0.0.0).
2. **Manual Login & Session Persistence:** Because the profile is persistent and isolated from the user's daily browser profile, the user can sign into Gemini, ChatGPT, or Google once manually inside the VCA automation window and retain their session safely without interfering with or locking their regular Chrome/Edge profile, and without silently creating throwaway profiles.
3. **Graceful CDP Fallback:** If CDP attachment is unavailable (e.g., port unreachable or user launched standard browser session), VCA falls back cleanly to standard native URL/search launch (`ShellExecuteExW`) for navigation/search actions and reports a clear, recoverable notice for DOM-specific operations (`ReadPage`, semantic click) instead of hanging.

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
