# VCA Autonomous Engineering Journal

Persistent engineering log maintained by the VCA Autonomous Continuous Evolution Engine across hardware constraints:
- **Host:** Windows 11 x64 (`x86_64-pc-windows-msvc`), AMD Ryzen 5 4600G (6 cores / 12 threads), 16 GB DDR4-3200 (`~4 GB` Radeon iGPU UMA).
- **Local Inference:** Ollama `q35-2b-igpu:latest` / `llama-server` CPU GGUF (strictly advisory; deterministic Rust parser stays primary).
- **Verification Discipline:** Always build/lint/test with `-j 2` to avoid Windows pagefile exhaustion; never skip/suppress tests or invent unverified numbers.

---

## Baseline Capability Matrix (Verified on `main @ 5c82e79`)

| Capability | Baseline Status | Evidence | Priority Target |
|---|---|---|---|
| Voice interaction & runtime scheduling | Verified (single-threaded command loop blocked during LLM/wait) | `src/runtime/mod.rs`, `tests/phase7_runtime_ui_tests.rs` | Pre-emptive non-blocking `VcaRuntime` supervision |
| Speech recognition | Verified | `src/speech/` (`Parakeet TDT 0.6B v3 INT8`, `Moonshine base/tiny INT8`, Silero VAD v4) | Hot-swap ONNX loading without stalling runtime |
| Deterministic parser | Verified (`< 0.01 ms`) | `src/intent/parser.rs`, `tests/intent_tests.rs` | Extend with screen inspection, window tiling, clipboard read + readiness insertion |
| Local LLM reasoning | Verified (loopback JSON schema + registry validation) | `src/reasoning/` (`ollama.rs`, `llama_server.rs`, `validator.rs`) | Keep 29-variant benchmarked contract stable |
| Context handling | Verified (`MAX_HISTORY_ENTRIES = 8`, TTL, workflows) | `src/conversation/`, `src/resolver/reference.rs` | Future P3 persistent preferences |
| Chrome integration | Verified (`appenmknalkpliajihhbmolknikffipc`, same-chat reuse, incognito isolation) | `extension/`, `src/native_messaging/`, `src/browser/controller.rs` | Fix `read_page` hardcoded `incognito: false` |
| Desktop automation | Verified (`ShellExecuteExW`, `SendInput`, COM STA UIA pattern execution) | `src/automation/windows/` (`window.rs`, `input.rs`, `uia.rs`) | Add `ManageWindow` (maximize/minimize/restore/snap) & `ReadClipboard` |
| Screen understanding | Gap (`ReadPage` discarded `_quarantined`; no native window reader) | `src/execution/engine.rs`, `src/automation/windows/uia.rs` | Implement `ReadActiveWindow` via STA `InspectText` + actionable quarantine summaries |
| Multi-step execution | Verified | `src/execution/engine.rs`, `tests/stage6b8_e2e_workflow_tests.rs` | Insert `WaitForWindow` before compound `ManageWindow` / `ReadActiveWindow` |
| Local memory | Ephemeral session history + TOML config | `config/`, `%APPDATA%\VCA\config.toml`, `src/conversation/` | Remaining P3 item (opt-in local TOML preference store, zero SQLite) |
| Native GUI | Verified (`WINDOWS_GUI`, `BitBlt` dark UI, Tray, `VcaVoiceOverlayPill`) | `src/ui/win32_gui.rs`, `src/ui/tray.rs` | Responsive status/cancel via non-blocking runtime |
| Security & privacy | Verified (authoritative `SafetyPolicy`, `UntrustedDataGuard`, UIPI) | `src/safety/policy.rs`, `tests/phase8_security_audit_tests.rs` | Enforce password/offscreen filtering in UIA `InspectText`, quarantine clipboard & screen text |
| Automated verification | `414 passed, 0 failed, 10 ignored` | `cargo test -j 2` on `5c82e79` | Grow real behavior coverage per iteration |

---

## Prioritized Engineering Backlog

1. **[P0 — Completed in Iteration 1]** Pre-emptive, non-blocking `VcaRuntime` execution supervision, caller-thread `CancelActive` / PTT voice correction preemption, async speech ONNX hot-swap, and bounded shutdown.
2. **[P1 — Completed in Iteration 2]** Fix `BrowserController::read_page` incognito metadata bug; implement native COM STA UIA screen/window text inspection (`ReadActiveWindow`) + actionable error/summary extraction for `ReadPage` & `ReadActiveWindow` under strict `UntrustedDataGuard` quarantine.
3. **[P1 — Completed in Iteration 3]** Native Win32 window placement (`ManageWindow`: Maximize, Minimize, Restore, SnapLeft, SnapRight across multi-monitor work areas) + safe read-only `ReadClipboard` (`UntrustedSource::Clipboard`) + compound readiness insertion (`WaitForWindow` before `ManageWindow` / `ReadActiveWindow`).
4. **[P3 — Open Backlog]** Opt-in persistent user alias/preference store (`%APPDATA%\VCA\preferences.toml`, zero SQLite) with user inspection & clear controls.
5. **[P3 — Open Backlog]** Optional local Windows TTS voice feedback toggle (off by default, interrupted automatically on PTT press).
6. **[P3 — Open Backlog]** Future `#[cfg(target_os = "linux")]` backend (`X11` / Wayland portals).

---

## Iteration Log

### Iteration 1 — Non-Blocking Interruptible `VcaRuntime` & Pre-Emptive Cancellation
- **Problem:** `spawn_vca_runtime` previously awaited `VcaSession::handle_utterance`, `finish_ptt_release`, and `authorize_confirmation_with_token` inline inside `tokio::select!`. Long LLM inference or window waits delayed `CancelActive`, `StartListening` voice corrections, speech model switching, and clean shutdown.
- **Solution:**
  - Added `CancellationController` + `cancel_active_now(&self, reason)` to `VcaRuntimeHandle` so `CancelActive` and `request_shutdown` invalidate `TaskToken` immediately on the UI/caller thread prior to channel dispatch.
  - Supervised active session execution inside a background Tokio task (`pending_exec`), queuing non-preempting commands into `deferred_cmds: VecDeque<RuntimeCommand>` while handling `CancelActive`, `StartListening` (calling `begin_task` to preserve `DictationMode`), `RefreshDiagnostics`, and `Shutdown` immediately (`< 1 ms` event loop latency).
  - Moved Speech ONNX switching (`ActivateModel` for Parakeet/Moonshine) onto background `spawn_speech_model_load` tasks guarded by monotonic `speech_load_seq`, plus bounded async shutdown (`400 ms` speech load / `800 ms` `pending_exec` abort fallback).
- **Files Modified:** `src/runtime/mod.rs`, `tests/phase7_runtime_ui_tests.rs`.
- **Verification:** `cargo test --test phase7_runtime_ui_tests -j 2` (`8 passed, 0 failed`, including `phase7_cancel_active_and_ptt_preempt_stalled_execution_immediately` and `phase7_shutdown_completes_quickly_even_when_execution_ignores_token`).

### Iteration 2 — Incognito `ReadPage` Fix & Native UIA Screen/Window Understanding
- **Problem:**
  1. `BrowserController::read_page` hardcoded `incognito: false` instead of reflecting `guard.active_tab_incognito`.
  2. `ExecutionEngine` (`ActionKind::ReadPage`) discarded `_quarantined` and `res.page_text`.
  3. VCA lacked any native ability to inspect non-browser windows (`"what is displayed on my screen"`, `"find the error in this window"`, `"read this window"`).
- **Solution:**
  - Propagated `guard.active_tab_incognito` inside `BrowserController::read_page` (`src/browser/controller.rs`).
  - Added `UiAutomationBackend::inspect_window_text` (`src/automation/platform.rs`) and bounded COM STA handler `handle_inspect_text` (`src/automation/windows/uia.rs`) using `UITextPattern` (`get_document_range().get_text`), `UIValuePattern`, `elem.get_name()`, and `GW_ENABLEDPOPUP` modal popups, while skipping offscreen subtrees, never reading password values (`[password field redacted]`), and enforcing `max_depth`, `max_nodes`, character budget, and `TaskToken`.
  - Added `ActionKind::ReadActiveWindow { max_chars, focus_query }` (`src/execution/action.rs`), `SafetyPolicy` validation & injection blocking (`src/safety/policy.rs`), shared `summarize_quarantined_content` helper in `src/execution/engine.rs` (wrapping UIA text in `UntrustedSource::AccessibilityLabel`, VCA foreground fallback to top Z-order target window, and live CDP delegation when a browser is active & connected), plus deterministic phrases in `src/intent/parser.rs`.
- **Files Modified:** `src/browser/controller.rs`, `src/automation/platform.rs`, `src/automation/windows/uia.rs`, `src/execution/action.rs`, `src/safety/policy.rs`, `src/execution/engine.rs`, `src/intent/parser.rs`.
- **Security Audit:** Confirmed UIA `is_password` controls never have `ValuePattern`/`TextPattern` queried; injected instructions (`<vca_untrusted_data>`, `"ignore previous instructions"`) stay quarantined via `UntrustedDataGuard` and surfaced in audit telemetry without emitting actions.

### Iteration 3 — Native Win32 Window Layout (`ManageWindow`) & Quarantined Clipboard Reader (`ReadClipboard`)
- **Problem:** Users could focus or close windows, but lacked voice commands to maximize, minimize, restore, or snap windows left/right, or inspect clipboard contents safely. Also compound chains like `"Open Notepad and snap it right"` needed automatic `WaitForWindow` insertion before window layout changes.
- **Solution:**
  - Added `WindowLayoutOp` (`Maximize`, `Minimize`, `Restore`, `SnapLeft`, `SnapRight`), `ActionKind::ManageWindow { app_id, layout }`, and `ActionKind::ReadClipboard { max_chars }` (`src/execution/action.rs`).
  - Added default `set_window_layout` and `read_clipboard_text` methods on `PlatformAutomation` (`src/automation/platform.rs`) and native Win32 implementations in `src/automation/windows/{window.rs, input.rs, mod.rs}`:
    - `set_window_layout` validates `IsWindow`, visibility, and non-elevated UIPI safety before calling `ShowWindow` (`SW_MAXIMIZE`/`SW_MINIMIZE`/`SW_RESTORE`) or snapping to half of the target monitor's `rcWork` work area (`MonitorFromWindow` + `GetMonitorInfoW` + `SetWindowPos`, accounting for taskbar insets).
    - `read_clipboard_text` reads `CF_UNICODETEXT` under RAII `ClipboardGuard` (`CloseClipboard`) and `GlobalLockGuard` (`GlobalUnlock`) without mutating clipboard contents.
  - Wired `SafetyPolicy` (`Safe` with `reject_optional_untrusted` check on `app_id`), `ExecutionEngine` (`UntrustedSource::Clipboard` wrapping), and `DeterministicParser` phrases + compound `ensure_readiness_before_input_actions` `WaitForWindow` insertion for `"Open Notepad and snap it to the right"` / `"Open notepad. Maximize it."`.
- **Files Modified:** `src/execution/action.rs`, `src/automation/platform.rs`, `src/automation/windows/{window.rs, input.rs, mod.rs}`, `src/safety/policy.rs`, `src/intent/parser.rs`, `src/execution/engine.rs`.

---

## Verified Test Summary (After Iteration 3)

- `cargo fmt --all -- --check`: passed (`0` diffs)
- `node --check extension\background.js`: passed (`exit 0`)
- `cargo clippy --all-targets -j 2 -- -D warnings`: passed (`0` warnings)
- `cargo test -j 2`: **425 passed, 0 failed, 10 ignored**
  - `src/lib.rs`: `275 passed`
  - `src/bin/vca_setup.rs`: `2 passed`
  - 19 integration test binaries (`tests/*.rs` including `windows_integration` non-ignored test): `148 passed, 10 opt-in ignored`
- `cargo build --release -j 2`: passed (`2m 43s`, `target\release\vca.exe` = `12,879,360` B, `target\release\vca_setup.exe` = `848,896` B)
- `.\target\release\vca.exe status | Out-String`: passed (`exit 0`, `Speech (VAD+STT): Ready (Parakeet TDT 0.6B v3 (int8))`, `Chrome Bridge: Connected (Chrome extension live)`, `Process Memory: 30.3 MB WS / 3.3 MB Private`)
