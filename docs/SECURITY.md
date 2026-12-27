# VCA Security, Safety & Untrusted-Data Policy

## 1. Authoritative Rust Safety Boundary

1. **Non-Bypassable Safety Policy:** Every `ActionKind` passes `SafetyPolicy::evaluate(&action, &safety_config, &registry)` in Rust prior to dispatch. Neither speech transcripts nor Phase 6 local models can execute OS actions directly or bypass `SafetyPolicy`.
2. **Untrusted Data Quarantine:** All webpage text, search snippets, browser DOM/accessibility trees, desktop UIA labels, external files, and clipboard contents are strictly **untrusted data**.
   - Untrusted text is never parsed as VCA commands, never converted into `ActionKind` values, and—when inspected by optional Phase 6 reasoning—must be wrapped in explicit data delimiters with tag escaping so injected prompt text cannot override user instructions.
   - Only validated, user-authorized actions originating from the user's command pipeline may reach `ExecutionEngine`.
3. **No Arbitrary Shell Execution:** VCA launches resolved executables and explicit directories via `ShellExecuteExW` without `cmd.exe /c` shell interpolation. Model-proposed arbitrary shell commands are hard-blocked (`RiskLevel::Blocked`).
4. **Strict Foreground, Process & Editable-Control Verification:** Before sending any `SendInput` keystroke or prompt submission, VCA enforces:
   1. `WindowReadinessTracker` + `verify_foreground_target` confirm a valid visible foreground `HWND`, non-elevated integrity level (failing with `ElevatedTargetBlocked` rather than dropping UIPI-blocked input), and matching `expected_app_id` / PID / executable identity.
   2. When UI Automation is active (`WindowsUiaWorker`), `EditableControlValidator` / `IdeTargetResolver` verify an enabled, visible, non-read-only, non-password target control supporting text/value entry—refusing blind typing when zero controls match or when multiple plausible controls are ambiguous (`AmbiguousTarget` -> `WaitingForUser` clarification).
   3. On any verification failure, **zero keystrokes are dispatched** and a recoverable error is returned.
5. **Dictation Safety, Speech Isolation & Explicit Prompt Submission:**
   - Hardware `Escape` (active only during `DictationMode`) or configured finish hotkey exits dictation deterministically; spoken exit phrases are configurable convenience triggers.
   - `DictationSessionManager` locks active dictation to the verified target window (`matches_target`), blocks premature auto-submit, tracks literal segments, and strips CR/LF and unsafe control characters so dictated text can never execute command verbs or `Enter`.
   - Speech transcription (`TranscriptionEngine`: Moonshine / NVIDIA Parakeet TDT ONNX) produces text only—partial or unstable hypotheses never reach `VcaSession`, and only finalized non-cancelled transcripts execute.
   - Optional local models are never silently downloaded during normal startup; only explicit `vca models download` fetches documented MIT weights.
   - A separate, explicit `"Submit the prompt"` instruction directly authorizes prompt submission to the verified target without unnecessary duplicate confirmation prompts (unless `require_confirm_for_submit = true`), while sensitive external actions keep mandatory confirmation.
6. **Dedicated Loopback Browser Automation Profile:**
   - Phase 5 CDP automation uses a dedicated persistent VCA browser profile (`%LOCALAPPDATA%\VCA\browser-profiles\<browser>`) with `--remote-debugging-address=127.0.0.1` only.
   - Users sign in manually inside that persistent profile without modifying or locking their everyday browser profile, and VCA never silently spawns unrelated throwaway profiles or bypasses logins/CAPTCHAs.

---

## 2. Action Risk Classification Matrix

| Risk Level | Policy Behavior | Actions |
|---|---|---|
| **`Safe` (Auto-Execute)** | Executes immediately without dialogs | `OpenApplication`, `FocusApplication`, `ManageWindow` (UIPI-checked layout), `InspectControls` (read-only quarantined listing), `OpenFolder`, `OpenFile`, `SearchWeb`, `NavigateBrowser`, `TypeText` (verified target), `PressKey` (non-destructive chords), `Scroll`, `WaitForWindow`, `WaitForElement`, `ReadPage` (quarantined), `ReadActiveWindow` (quarantined, passwords redacted), `ReadSelectedText` (passwords refused), `ReadClipboard` (quarantined), `WriteClipboard` (injection-filtered sanitized text only), `ReportContextSummary`, `VerifyFileSaved` (read-only metadata check), `EnterDictation`, `ExitDictation`, `SubmitPrompt` (verified target, unless user enables `require_confirm_for_submit`), `CancelTask` |
| **`Confirm` (Explicit Approval)** | Halts, sets `WaitingForUser`, requires explicit confirmation | Deleting non-project files, overwriting files (`OverwriteFile`), sending emails/messages/external submissions (`ExternalPurchaseOrSend`), `CloseApplication` (when `require_confirm_for_close = true`) |
| **`Blocked` (Hard Rejected)** | Never auto-executed; cannot be overridden by LLM or fuzzy match | Deleting registered project folders (`DeletePath` targeting project directories), arbitrary shell execution (`RunShellCommand`), modifying security/firewall/UAC settings (`ModifySecuritySetting`), unauthorized purchases/transfers |

---

## 3. Dependency & Model Licensing

All Rust transitive crates and planned model weights are audited independently in [docs/LICENSES.md](LICENSES.md).

## Phase 5 Chrome DevTools Protocol (CDP) Security Perimeter

- **Loopback-Only Transport:** `--remote-debugging-address=127.0.0.1` with ephemeral port allocation, strict `validate_loopback_http_url` (`/json/version`) and `validate_loopback_ws_url` (`ws://127.0.0.1` / `ws://localhost` / `ws://[::1]`) validation; arbitrary remote WebSocket URLs and LAN exposure are rejected at the transport boundary.
- **Dedicated Persistent Automation Profile:** VCA launches managed browsers with `--user-data-dir=%LOCALAPPDATA%\VCA\browser-profiles\<browser>`, explicitly rejecting the user's daily personal `User Data` directory and never silently copying cookies or falling back to an empty throwaway profile on lock/conflict. Clean shutdown terminates only the VCA-owned PID tracked via `vca-cdp-session.json` and `ManagedBrowserProcess`.
- **No Arbitrary JS Injection:** `CdpClient` permanently blocks `Runtime.evaluate`, `Runtime.callFunctionOn`, `Runtime.compileScript`, `Runtime.runScript`, and `Page.addScriptToEvaluateOnNewDocument` (`BrowserError::ArbitraryJsBlocked`). Discovery and interaction rely strictly on `Accessibility.getFullAXTree`, `DOM.describeNode`, `DOM.getContentQuads`/`DOM.getBoxModel`, `DOM.focus`, `Input.insertText`, and `Input.dispatchMouseEvent` / `Input.dispatchKeyEvent`.
- **Navigation, Target & Sensitivity Guards:** `validate_navigation_url` enforces `http://`/`https://` schemes (`javascript:`, `vbscript:`, `file:`, `data:` rejected by both `SafetyPolicy` and navigator); target IDs, attached `sessionId`s, and origins are revalidated before actions; `ReadPage` output is wrapped via `UntrustedDataGuard` (`UntrustedSource::WebPage`); password fields reject automation unless explicitly enabled and input previews/logs redact sensitive values (`redact_sensitive_text`). When attaching read-only over loopback to an already-running browser (`DevToolsActivePort` / `127.0.0.1:9222`), `managed_by_vca` remains `false` so VCA shutdown never closes external user browsers.

---

## 4. Contextual Interaction Safety, Dialogs & Workflow-Bound Confirmations (`src/safety/policy.rs`, `src/interaction/`)

1. **Context Over Label Alone:** `SafetyPolicy::classify_interaction_risk` and `evaluate_interaction` classify unified UI interactions (`InteractionRisk::{Low, ContextDependent, HighDestructive}`) by combining the **operation**, **target kind/role**, **window/dialog context**, and **word-boundary semantic tokens** (using `UntrustedDataGuard::contains_injection_signals` to block prompt-injected accessible names/dialog titles):
   - **`Low`:** `Focus`, `Scroll`, harmless links/navigation/search buttons, expanding/collapsing controls without commit consequences.
   - **`ContextDependent`:** `Save`, `Cancel` (in a modal Save dialog dismissal is low/safe; configurable `require_confirm_for_submit`/`require_confirm_for_close` governs external `Submit`, `Send`, `Close`, `Confirm`).
   - **`HighDestructive`:** *Don't Save* / *Discard changes*, *Delete*, *Purchase* / *Checkout* / *Pay*, *Transfer*, *Security/Password/Firewall/Permission changes* — always require explicit workflow-bound confirmation (`InteractionAuthorization::AuthorizedForWorkflow { workflow_id, generation, action_signature }`).
2. **Exact Workflow/Generation/Target Binding:** `PendingConfirmation` (`src/planner/session.rs`) binds pending destructive approvals to the exact `(origin_workflow_id, origin_generation, origin_token, pinned_target, expected_app_id)`. Window closure, foreground switching (`WindowChanged`), confirmation rejection (`"No"`), cancellation (`"Cancel task"`), or a newer superseding command invalidates any pending approval so stale confirmations can never replay.
3. **UI Cancel vs Workflow Cancel Separation:** `DeterministicParser` keeps `"Click Cancel"` (`ActionKind::ClickElement { target: "Cancel" }`, modal dialog button invocation) strictly separate from `"Cancel task"` / `"Stop"` (`ActionKind::CancelTask`). Inside `DictationMode`, phrases like `"Click Don't Save"`, `"Click Cancel"`, and `"Check Auto Save"` remain literal text insertions only.

---

## 5. Phase 6 Local Reasoning Security Perimeter (`src/reasoning/`)

1. **Untrusted Model Output:** Every `ActionProposal` emitted by `LlamaServerManager` is treated as untrusted input. Unknown fields (`#[serde(deny_unknown_fields)]`), unknown `kind` values, malformed/partial JSON, and non-JSON prose are rejected in `validate_proposal_json`.
2. **Hard Capability Exclusions:** `ProposedActionKind` omits `RunShellCommand`, `DeletePath`, `OverwriteFile`, `ModifySecuritySetting`, `ExternalPurchaseOrSend`, and `OpenFile`. `OpenFolder` accepts only registered folder IDs (rejecting `/`, `\`, `:`, `..`, `*`, `?`, `~`, `%`, `$`); `NavigateBrowser` and `BrowserNewTab` enforce `http://` / `https://` only (`javascript:`, `file:`, `data:` rejected); app targets must exist in `ApplicationRegistry`.
3. **Prompt Injection & Dictation Isolation:** `ReasoningContext` strips chat-template/quarantine control markers (`<vca_untrusted_data`, `<|im_start|>`, `[inst]`, `<think>`) and caps field sizes, while `validate_proposal_json` runs `UntrustedDataGuard::reject_if_untrusted_or_injected` across every string field. Reasoning is **never** invoked in `DictationMode`, and the model cannot authorize confirmations, disable `SafetyPolicy`, or bypass MFA/CAPTCHA/login screens.
4. **Loopback Isolation:** `llama-server.exe` binds strictly to `--host 127.0.0.1` (`--no-webui`) and `reqwest` uses `.no_proxy()`.

---

## 6. Phase 6 Chrome Extension & Native Messaging Security (`extension/`, `src/native_messaging/`)

1. **Honest Permission Scope:** `extension/manifest.json` requests `["debugger", "nativeMessaging", "tabs"]` with **no** `<all_urls>` host permissions, **no** `cookies`, and **no** `scripting`. Chrome displays a broad permission warning upon extension installation and a yellow debugging infobar when attached to a tab; VCA discloses this honestly and never attempts silent/policy-forced extension installation.
2. **Exact Origin & Identity Pinning:** `extension/manifest.json` pins a deterministic RSA-2048 `"key"` (`appenmknalkpliajihhbmolknikffipc`), and `vca-nm-host.json` sets `"allowed_origins": ["chrome-extension://appenmknalkpliajihhbmolknikffipc/"]` with zero wildcards. `NativeMessagingHost` validates the `chrome-extension://<id>/` argument and rejects remote pipe clients (`reject_remote_clients(true)`).
3. **Protocol & Logging Discipline:** Versioned (`v1`), bounded (`<= 1 MiB` stdio frames via `MAX_NM_MESSAGE_BYTES` with `<= 32 MiB` named-pipe Chrome response limit `MAX_NM_CHROME_RESPONSE_BYTES` for large accessibility/DOM responses), closed `NmCommand` enum (`ping`, `get_status`, `list_tabs`, `attach_tab`, `detach_tab`, `send_cdp_command`, `cancel_request`); internal browser pages (`chrome://`, `chrome-extension://`, `devtools://`, `edge://`, `about:`) and arbitrary JS CDP methods (`Runtime.evaluate`, `Runtime.callFunctionOn`, `Runtime.compileScript`, `Runtime.runScript`, `Page.addScriptToEvaluateOnNewDocument`) are hard-blocked on both sides; `redact_nm_summary` logs only request ID, tab ID, and CDP method name (zero cookies, tokens, passwords, or DOM text).
4. **Strict Incognito / InPrivate Isolation (`src/browser/controller.rs`, `src/execution/engine.rs`):**
   - `NmTabInfo` / `BrowserTab` / `BrowserTarget` tag tabs with `incognito: bool` (backwards-compatible `#[serde(default)]`). Normal tab target selection (`select_target_candidates`) filters out incognito tabs (`!t.incognito`), and AI conversation tab reuse (`try_reuse_open_ai_chat_tab`) never crosses between normal and incognito contexts.
   - Within an incognito command chain (`--incognito` / `-inprivate`), `guard_incognito_dispatch_action` and `ensure_incognito_cdp_or_error` isolate all actions: URL navigation, searches, and new tabs dispatch via incognito launch flags unless an incognito tab is verified (`is_active_tab_incognito`), and interactive DOM/typing/reading actions fail cleanly with an actionable `"Allow in Incognito"` message rather than ever touching normal tabs or falling back to Win32 `SendInput`.

---

## 7. Phase 8 Security Audit Findings & Hardening (`tests/phase8_security_audit_tests.rs`)

1. **Unregistered Folder Enforcement Fixed (`src/safety/policy.rs`):** `ActionKind::OpenFolder` now checks `config.allow_unregistered_folder_paths` and rejects unregistered paths with `SafetyVerdict::Blocked` when `allow_unregistered_folder_paths = false`.
2. **Dictation Secret Redaction in GUI Runtime Snapshots (`src/runtime/mod.rs`):** Dictated utterances inside `DictationMode` are summarized as `"Dictation input (<N> chars, redacted)"` inside `RuntimeSnapshot::live_transcript` and `recent_activity` so sensitive dictated text never persists in UI logs.
3. **Confirmation & Settings Integrity (`src/ui/settings.rs`, `src/ui/win32_gui.rs`):**
   - Closing the native Win32 confirmation dialog via `[X]` or `Cancel Action` explicitly submits `approved: false`; auto-approval is impossible, and stale `(workflow_id, generation)` replies are rejected.
   - `SettingsDraft` validates hotkeys, ports/bounds, and browsers strictly and exposes zero options to disable `SafetyPolicy` or weaken folder/path guards.
4. **Ollama Daemon Isolation (`src/reasoning/ollama.rs`):** Loopback-only (`validate_loopback_url`) enforcement and explicit `OwnedOllamaChild` tracking ensure VCA never talks to remote inference endpoints and never terminates unrelated processes.
5. **Screen, Window & Clipboard Quarantine (`src/automation/windows/{uia.rs, input.rs, window.rs}`, `src/execution/engine.rs`):** `ReadActiveWindow` skips offscreen UIA elements and never queries values on `is_password` controls (`[password field redacted]`), `ReadClipboard` reads `CF_UNICODETEXT` read-only under RAII clipboard/heap locks without mutating user clipboard state, `ManageWindow` blocks elevated UIPI targets, and all extracted text passes through `UntrustedDataGuard` (`AccessibilityLabel` / `WebPage` / `Clipboard`) with zero path back into command parsing or execution.



---

## 8. Cycle 3 Security Perimeter — Local OCR, Visual Clicks & Context Clearing

1. **Permission-Aware & Privacy-First Local OCR (`src/automation/windows/{capture,ocr}.rs`, `src/perception/`):**
   - Captures are strictly **on-demand and single-window** (no background full-desktop continuous polling, zero screenshots saved to disk, zero remote uploads).
   - Capture refuses elevated UIPI windows (`is_elevated`), minimized/invisible windows, frames exceeding `3840 px` or `32 MiB`, and windows whose focused UIA control has `is_password == true`.
   - The `GetDC(None)` DirectComposition fallback inside `capture_dc_or_print_window` executes **only** after `PrintWindow` yields a uniform blank surface AND `GetForegroundWindow() == hwnd`, strictly bounded to the verified target `GetWindowRect`.
   - Recognized OCR text enters the pipeline exclusively as `UntrustedSource::OcrScreenText` and is stripped from `ExtractedContentSnapshot` lines if any injection signal matches.
2. **Verified Visual Computer Interaction Guardrails (`try_visual_ocr_click_fallback`, `src/automation/windows/input.rs`):**
   - Runs **only** on non-browser native desktop windows when UIA finds zero accessible elements (keeping Chrome/Edge DOM automation under `BrowserController`'s origin/tab/incognito boundary).
   - Ambiguous matches (`>= 2` OCR candidates) transition to `WaitingForUser` (`AmbiguousTarget`); VCA never guesses blindly.
   - OCR labels flow through `SafetyPolicy::evaluate_interaction` (so destructive visual buttons such as `"Delete Account"` or `"Don't Save"` still require workflow-bound user confirmation).
   - Immediately prior to `SendInput`, VCA rejects screenshots older than `3,000 ms`, foreground changes, or any window movement/resize (`bounds_now != bounds_before`), and verifies virtual-desktop pixel coordinates lie inside the live `GetWindowRect`.
3. **Browser Secret Scrubbing & Context/Preference Isolation (`src/browser/discovery.rs`, `src/execution/engine.rs`, `src/config/preferences.rs`):**
   - `collect_visible_ax_text` omits password inputs as well as credential/cookie headers/tokens (`document.cookie`, `set-cookie:`, `authorization: bearer/basic`, `x-api-key:`, `ghp_`, `github_pat_`, `sk-proj-`, `sk-live-`, `access_token=`, PEM private key headers).
   - `extract_safe_commands` stores sanitized CLI strings solely for user-requested clipboard copying (`WriteClipboard`) — never passing them to a shell.
   - `VcaSession::clear_task_context`, `clear_conversation_context`, and `clear_user_preferences` (`vca preferences clear`) allow independent clearing of transient task context vs persistent local TOML preferences (`preferences.toml`).

---

## 9. Cycle 4 Security & Privacy Audit Additions (`tests/phase8_security_audit_tests.rs`)

1. **Cross-Layer Workflow & Incognito Isolation Fixed (`src/execution/{engine,workflow}.rs`, `src/planner/session.rs`, `src/browser/{targets,controller}.rs`):**
   - Closed a Cycle 4 audit finding where `WorkflowCoordinator::execute_with_options_and_progress` dispatched workflow steps without tracking `--incognito` / `-inprivate` browser launches across subsequent steps (`incognito_flag_for_open`, `step_incognito_flag`).
   - Added `BrowserTargetManager::verify_target_live_with_meta` to preserve live `incognito: bool` tab state on reattachment, and guarded `ReadPage` / `ReadActiveWindow` (`take_last_read_was_incognito`, `clear_extracted_content`) so private incognito page text never persists into cross-turn `TaskContext::last_extracted_content`.
2. **OCR Specificity, File-Save Postcondition & Loopback LLM Guarantees (`src/perception/ocr.rs`, `src/execution/engine.rs`, `src/reasoning/validator.rs`):**
   - `find_ocr_target_candidates` refuses low-confidence (`< 0.35`), generic (`"the button"`, `"it"`), and short vague substring clicks before policy evaluation.
   - `VerifyFileSaved` checks non-empty metadata **and** readable file opening (`File::open`) rather than trusting keyboard save shortcuts alone.
   - `repair_unescaped_quotes_in_single_object` strictly repairs syntax-only single `{...}` payloads before re-running full `#[serde(deny_unknown_fields)]`, `ApplicationRegistry`/`validate_navigation_url`, and `UntrustedDataGuard` checks; remote `ollama_endpoint` URLs remain hard-blocked offline (`loopback` only).

---

## 10. Cycle 5 Security, Privacy Transparency & Diagnostic Hygiene (`tests/cycle5_resilience_tests.rs`, `src/main.rs`)

1. **Read-Only Diagnostic Path Redaction (`vca doctor`, `vca doctor --json`, `vca privacy`):** `vca doctor` inspects OS/arch, config/preferences validity, UIPI elevation, audio/speech/Ollama/Chrome readiness without triggering downloads, and `redact_private_path_text` masks case-insensitive `%USERPROFILE%` prefixes to `<USERPROFILE>`. `vca privacy` reports local-only loopback inference, on-demand screen/clipboard capture, saved preferences path, and clear commands with zero secret exposure.
2. **Real-Time Incognito & Extracted Content Visibility (`PrivacyStatusSummary`):** `BrowserController::{switch_tab, attach_verified_target, read_page}` maintain `active_tab_incognito` accurately across tab transitions; `RuntimeSnapshot::privacy` and the Win32 GUI show `browser_incognito`, active app/browser, and `extracted_chars` (`0` and `has_extracted_content=false` while incognito is active or after `ClearTaskContext`).
3. **Standalone Save-As Path Safety & Fault-Tolerant Config Recovery (`src/intent/parser.rs`, `src/execution/engine.rs`, `src/config/preferences.rs`):** Standalone `"Save it as <file>"` is accepted only when Notepad is the active application and explicitly blocks directory traversal (`..`) and executable/script extensions (`.ps1`, `.bat`, `.cmd`, `.exe`, etc.) prior to dispatch; corrupt `preferences.toml` backs up cleanly while malformed `config.toml` fails closed without guessing defaults.
4. **Scoped Non-Managed Cross-Browser Isolation:** `should_use_cdp_for_browser_step` restricts non-managed cross-browser native fallback strictly to live `NativeMessagingExtension` sessions while preserving hard refusal when a Chrome-pinned `ExternalLoopbackCdp` controller receives Edge commands.

---

## 11. WebView2 GUI IPC, Local TTS & Summarization Boundaries (`fb82aa1..8d85bb3`)

1. **WebView2 Sandbox & Strict IPC (`assets/ui/index.html`, `src/ui/ipc.rs`, `src/ui/webview_gui.rs`):** The embedded Edge WebView2 UI enforces `<meta http-equiv="Content-Security-Policy" content="default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; img-src data:;">` with zero external CDN, font, or network requests, zero `innerHTML`/dynamic code sinks, and `try/catch`-guarded `localStorage` command history. Inbound IPC payloads are capped at `MAX_INBOUND_IPC_BYTES = 32_768`, deserialized via `#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]`, and checked against explicit per-variant JSON key validation in `parse_inbound_message` (including `preview_tts`, `save_aliases`, and `browse_path`). Native `IFileOpenDialog` browsing executes strictly on explicit user clicks and passes only the chosen local path back to the form.
2. **Safe Config & Preferences Persistence (`src/ui/settings.rs`, `src/config/preferences.rs`):** `SettingsDraft` validates hotkey syntax (`HookBinding::parse` on Windows), `tts_engine`/`tts_voice` bounds and non-quarantined rules, folder alias/path pairs, and existing `applications.toml` syntax *before* writing `config.toml` (never silently overwriting corrupt `applications.toml`). `save_aliases` validates and normalizes `command_aliases` identically before atomic TOML persistence.
3. **Offline-Only TTS & Prompt-Safe Summarization (`src/speech/{audio_output.rs, onecore_tts.rs, kokoro_tts.rs, tts.rs}`, `src/reasoning/ollama.rs`):** All three local TTS backends (Windows OneCore, opt-in Kokoro-82M INT8 ONNX, and SAPI 5 COM) synthesize strictly locally over a shared lock-free SPSC `ringbuf` with zero audio or text egress and drop idle `cpal` streams immediately. `ReasoningProvider::summarize_text` streams plain-text summaries over loopback Ollama (`127.0.0.1`) only, never executes returned text as actions or commands, and preserves `QuarantinedText` separation for untrusted window/page content.
4. **Fail-Closed Parser Normalization (`src/intent/parser.rs`):** Stray STT leading words (`"the "`, `"a "`, `"an "`, `"and "`, `"but "`, `"like "`) are stripped only when immediately followed by explicit polite/command verbs, and `effective_summarize_norm` matches polite summarize prefixes strictly at utterance start (never mid-sentence `split_once`), routing all resulting actions through `SafetyPolicy`.
