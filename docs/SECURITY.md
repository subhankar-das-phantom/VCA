# VCA Security, Safety & Untrusted-Data Policy

## 1. Authoritative Rust Safety Boundary

1. **Non-Bypassable Safety Policy:** Every `ActionKind` passes `SafetyPolicy::evaluate(&action, &safety_config, &registry)` in Rust prior to dispatch. Neither speech transcripts nor Phase 6 local models can execute OS actions directly or bypass `SafetyPolicy`.
2. **Untrusted Data Quarantine:** All webpage text, search snippets, browser DOM/accessibility trees, desktop UIA labels, external files, and clipboard contents are strictly **untrusted data**.
   - Untrusted text is never parsed as VCA commands, never converted into `ActionKind` values, and—when inspected by optional Phase 6 reasoning—must be wrapped in explicit data delimiters with tag escaping so injected prompt text cannot override user instructions.
   - Only validated, user-authorized actions originating from the user's command pipeline may reach `ExecutionEngine`.
3. **No Arbitrary Shell Execution:** VCA launches resolved executables and explicit directories via `ShellExecuteExW` without `cmd.exe /c` shell interpolation. Model-proposed arbitrary shell commands are hard-blocked (`RiskLevel::Blocked`).
4. **Strict Foreground & Target Verification:** Before sending any `SendInput` keystroke or prompt submission, `verify_foreground_target` confirms a valid visible foreground `HWND`, non-elevated integrity level (failing with `ElevatedTargetBlocked` rather than dropping UIPI-blocked input), matching `expected_app_id` / PID, and (in Phase 4) verified editable target control. On any failure, zero keystrokes are dispatched and a recoverable error is returned.
5. **Dictation Safety, Speech Isolation & Explicit Prompt Submission:**
   - Hardware `Escape` (active only during `DictationMode`) or configured finish hotkey exits dictation deterministically; spoken exit phrases are configurable convenience triggers.
   - Speech transcription (`MoonshineOnnxEngine`) produces text only—partial or unstable hypotheses never reach `VcaSession`, and only finalized non-cancelled transcripts execute.
   - Dictation strips CR/LF newlines and never auto-submits text or executes command verbs.
   - Optional local models are never silently downloaded during normal startup; only explicit `vca models download` fetches documented MIT weights.
   - A separate, explicit `"Submit the prompt"` instruction directly authorizes prompt submission to the verified target without unnecessary duplicate confirmation prompts (unless `require_confirm_for_submit = true`), while sensitive external actions keep mandatory confirmation.
6. **Dedicated Loopback Browser Automation Profile:**
   - Phase 5 CDP automation uses a dedicated persistent VCA browser profile (`%LOCALAPPDATA%\VCA\browser-profiles\<browser>`) with `--remote-debugging-address=127.0.0.1` only.
   - Users sign in manually inside that persistent profile without modifying or locking their everyday browser profile, and VCA never silently spawns unrelated throwaway profiles or bypasses logins/CAPTCHAs.

---

## 2. Action Risk Classification Matrix

| Risk Level | Policy Behavior | Actions |
|---|---|---|
| **`Safe` (Auto-Execute)** | Executes immediately without dialogs | `OpenApplication`, `FocusApplication`, `OpenFolder`, `OpenFile`, `SearchWeb`, `NavigateBrowser`, `TypeText` (verified target), `PressKey` (non-destructive chords), `Scroll`, `WaitForWindow`, `WaitForElement`, `ReadPage`, `EnterDictation`, `ExitDictation`, `SubmitPrompt` (verified target, unless user enables `require_confirm_for_submit`), `CancelTask` |
| **`Confirm` (Explicit Approval)** | Halts, sets `WaitingForUser`, requires explicit confirmation | Deleting non-project files, overwriting files (`OverwriteFile`), sending emails/messages/external submissions (`ExternalPurchaseOrSend`), `CloseApplication` (when `require_confirm_for_close = true`) |
| **`Blocked` (Hard Rejected)** | Never auto-executed; cannot be overridden by LLM or fuzzy match | Deleting registered project folders (`DeletePath` targeting project directories), arbitrary shell execution (`RunShellCommand`), modifying security/firewall/UAC settings (`ModifySecuritySetting`), unauthorized purchases/transfers |

---

## 3. Dependency & Model Licensing

All Rust transitive crates and planned model weights are audited independently in [docs/LICENSES.md](LICENSES.md).
