# VCA Autonomous Engineering Journal

Persistent engineering log maintained across autonomous evolution cycles on host:
- **Host:** Windows 11 x64 (`x86_64-pc-windows-msvc`), AMD Ryzen 5 4600G (6 cores / 12 threads), 16 GB DDR4-3200 (`~4 GB` Radeon iGPU UMA).
- **Local Inference:** Ollama `q35-2b-igpu:latest` / `llama-server` CPU GGUF (strictly advisory; deterministic Rust parser stays primary).
- **Verification Discipline:** Always build/lint/test with `-j 2` to avoid Windows pagefile exhaustion; never skip/suppress tests or invent unverified numbers.

---

## Capability Matrix (Updated After Cycle 2)

| Capability | Status After Cycle 2 | Verified Evidence | Open Gaps / Next Priorities |
|---|---|---|---|
| Voice interaction & runtime scheduling | Verified & Live Checked | Non-blocking `pending_exec` supervision, pre-emptive `cancel_active_now`, PTT voice-correction interruption, async Speech ONNX hot-swap (`src/runtime/mod.rs`, `tests/phase7_runtime_ui_tests.rs`) | Hardware microphone PTT requires user presence (`windows_integration` live PTT ignored) |
| Speech recognition | Verified Live | `vca.exe status` confirms `Parakeet TDT 0.6B v3 (int8)` active in RAM alongside Moonshine base/tiny INT8 & Silero VAD v4 (`src/speech/`) | Optional user-triggered local Windows TTS toggle (low priority) |
| Deterministic parser & context router | Verified & Benchmarked (`< 0.02 ms`) | `DeterministicParser` + `ReferenceResolver` (`--release bench`: `parse p50 = 0.0136 ms`, `Cycle 2 workflow + alias routing warm p50 = 0.0133 ms`, `resolve p50 = 0.0145 ms`) | Complex ungrammatical multi-hop tasks remain routed to local LLM fallback |
| Local LLM reasoning (`Ollama` / `llama.cpp`) | Code-Audited & Unit-Tested | `OllamaManager` enforces loopback HTTP, `num_ctx=2048`, `temperature=0.0`, `think=false`, `format="json"`, `OwnedOllamaChild` Win32 Job cleanup, and 100% `validate_proposal_with_registry` + `SafetyPolicy` gating (`src/reasoning/ollama.rs`). Live `ollama` daemon was stopped during Cycle 2; baseline 52-case metrics recorded in [PHASE_6B_VALIDATION.md](PHASE_6B_VALIDATION.md) | Consider optional `format` JSON schema benchmarking when Ollama daemon is active (avoid changing without `eval` proof) |
| Context & task orchestration | Verified End-to-End | `TaskContext::last_extracted_content` (`ExtractedContentSnapshot`), `"Read that page"` -> `"Summarize it"` -> `"Copy important points"` -> `"Open Notepad and paste them"`, `WorkflowCoordinator` `depends_on` + bounded readiness retry + checkpoint resumption (`src/execution/workflow.rs`, `src/planner/session.rs`) | Save-dialog path entry relies on WinUI Edit focus readiness & `VerifyFileSaved` polling |
| Unified desktop UIA & inspection | Verified Live + Offline | `ActionKind::InspectControls`, `ActionKind::ReadSelectedText` (`UITextPattern::get_selection`), `ActionKind::ReadActiveWindow` (`handle_inspect_text` `else if` dedup fix verified live on WinUI 3 Notepad at `180.83 ms` STA discovery, `0.72s` Cycle 1 live check) | Parallel execution of multiple WinUI 3 Notepad `windows_integration` tests must run with `--test-threads=1` due to WinUI single-instance handoff |
| Screen understanding & OCR evaluation | UIA Verified; OCR Audited | UIA `InspectText` + `GW_ENABLEDPOPUP` modal reading verified live on WinUI 3 Notepad; `windows = 0.62.2` ships zero-download `Windows.Media.Ocr` + `Graphics_Imaging` WinRT APIs locally (`Cargo.toml` audit) | Add `Windows.Media.Ocr` bitmap fallback only behind explicit consent for canvas/owner-drawn windows where UIA yields 0 snippets |
| Chrome integration & browser workflows | Live Bridge Verified (`vca status`) | Shallow DOM discovery, `try_reuse_open_ai_chat_tab`, strict incognito isolation (`read_page` incognito metadata fix), ordinal result opening (`"Open the second result"`), and page reading/summarization (`src/browser/`, `src/interaction/coordinator.rs`) | Incognito DOM actions remain gated on user-enabled **Allow in Incognito**; Memory Saver discarded tabs deferred |
| Desktop automation & clipboard | Verified Live + Offline | `ManageWindow` (`Maximize`, `Minimize`, `Restore`, multi-monitor `SnapLeft`/`SnapRight`), read-only `read_clipboard_text`, sanitized `write_clipboard_text`, and `VerifyFileSaved` (`src/automation/windows/`) | Elevated Administrator targets blocked by UIPI unless VCA runs elevated |
| Local memory & user preferences | Implemented & Unit-Tested | `src/config/preferences.rs`: `%APPDATA%\VCA\preferences.toml` / `config/preferences.local.toml`, `#[serde(deny_unknown_fields)]`, `PREFERENCES_SCHEMA_VERSION = 1`, atomic write (`sync_all` + rename), corrupt-file `.corrupt.<epoch>` backup recovery, secret-key rejection, and in-memory 1-hop `CommandMode` alias expansion in `VcaSession` | Optional GUI Settings panel integration for editing aliases interactively |
| Automated verification | **435 passed, 0 failed, 11 ignored** (`5` live sequential Windows checks passed) | `cargo test -j 2` + `cargo test -j 2 --test windows_integration -- --ignored --test-threads=1 ...` | Hardware mic/PTT & live Chrome DOM interactive tests remain `--ignored` opt-in |

---

## Prioritized Backlog History

1. **[Completed — Cycle 1 Iteration 1]** Non-blocking `VcaRuntime` execution supervision, caller-thread `CancelActive` / PTT voice correction preemption, async Speech ONNX hot-swap, and bounded shutdown.
2. **[Completed — Cycle 1 Iteration 2]** Fix `BrowserController::read_page` incognito metadata bug; native COM STA UIA screen/window text inspection (`ReadActiveWindow`) + quarantined error/content summarization (`ReadPage` / `ReadActiveWindow`).
3. **[Completed — Cycle 1 Iteration 3]** Native Win32 window tiling (`ManageWindow`), non-mutating `ReadClipboard` (`UntrustedSource::Clipboard`), and compound `WaitForWindow` readiness insertion.
4. **[Completed — Cycle 2 Step 1]** Live sequential Windows 11 desktop validation (`windows_integration` live UIA, WH_KEYBOARD_LL, app discovery, and `live_cycle1_desktop_inspection_window_layout_and_runtime_cancel`); diagnosed parallel WinUI 3 Notepad single-instance handoff race and eliminated duplicate UIA `UIValuePattern` re-read when `UITextPattern` already extracted text.
5. **[Completed — Cycle 2 Step 2]** Unified accessible UI control inspection (`ActionKind::InspectControls` across `NativeUiaBackend` & `BrowserCdpBackend` via `InteractionCoordinator::inspect_targets`), COM STA selected-text extraction (`ActionKind::ReadSelectedText` with `is_password` refusal), `"Enter ... into the active search field"`, and `"Open the settings panel"`.
6. **[Completed — Cycle 2 Step 3]** Contextual content memory (`TaskContext::last_extracted_content` -> `ExtractedContentSnapshot`), `SummarizeLast` (`"Summarize it"`), `CopyPoints` + sanitized `WriteClipboard` (`"Copy the important points"` + `"Open Notepad and paste them"`), `VerifyFileSaved` multi-step Notepad note+save workflow, and `WorkflowCoordinator` `depends_on` step dependency gates + bounded idempotent readiness retry policy.
7. **[Completed — Cycle 2 Step 4]** Atomic schema-validated local TOML preferences & user command aliases (`src/config/preferences.rs`), corrupt-file `.corrupt.<epoch>` backup recovery, strict secret/injection rejection, and non-blocking `CommandMode`-only expansion integrated into `VcaSession`, `VcaRuntime`, and `main.rs`.
8. **[Completed — Cycle 2 Step 5]** Ollama payload/safety audit, `Windows.Media.Ocr` zero-download WinRT feasibility audit, `--release` Cycle 2 workflow benchmarks (`vca.exe bench --iterations 50`), full verification gate, documentation, and engineering journal update.
9. **[Open Backlog]**
   - Optional interactive Preferences / Alias editor tab in Win32 GUI Settings (`src/ui/win32_gui.rs`).
   - Conditional `Windows.Media.Ocr` WinRT fallback gated on user-permitted capture ONLY when UIA returns 0 snippets on owner-drawn windows.
   - Optional local Windows SAPI / offline TTS feedback toggle (`local_tts_enabled`, interrupted automatically on PTT press).
   - Future `#[cfg(target_os = "linux")]` backend (`X11` / Wayland portals).

---

## Cycle 2 Engineering & Validation Log

### Step 1 — Live Cycle 1 Validation & UIA Text Deduplication Fix
- Added `live_cycle1_desktop_inspection_window_layout_and_runtime_cancel` (`tests/windows_integration.rs`).
- **Real desktop discovery:** Running multiple Notepad tests concurrently triggered single-instance WinUI 3 Notepad process handoff contention (`WaitTimeout` at 1500 ms), whereas running `windows_integration` with `-- --ignored --test-threads=1` passed cleanly (`5 passed, 0 failed`).
- Fixed redundant `UIValuePattern::get_value()` call in `handle_inspect_text` (`src/automation/windows/uia.rs`) whenever `UITextPattern` already extracted non-empty document text on the same element.

### Step 2 — Unified UI Control Discovery & Selected Text Reading (`InspectControls`, `ReadSelectedText`)
- **Files Modified:** `src/automation/platform.rs`, `src/automation/windows/uia.rs`, `src/interaction/{resolver.rs, native_uia.rs, coordinator.rs}`, `src/execution/{action.rs, engine.rs}`, `src/safety/policy.rs`, `src/intent/parser.rs`.
- Added read-only `NativeUiaBackend::discover_targets_readonly_window` + `InteractionCoordinator::inspect_targets` so accessible element queries (`"Tell me what buttons are available in this window"`, `"Find the Save button"`, `"What links are on this page?"`) work seamlessly across Win32 UIA and live CDP tabs without stealing focus when VCA's own UI is active, while strictly enforcing UIPI elevation guards and `UntrustedDataGuard` wrapping.
- Added COM STA `handle_inspect_selection` (`UITextPattern::get_selection`) enforcing `elem.is_password()` refusal before any `UITextPattern` query.
- Added deterministic `"Enter <text> into <active> <field>"` (`ClickElement` + `TypeText`) and `"Open the settings panel"`.

### Step 3 — Contextual Content Memory, Save Verification & Workflow Dependency/Retry Orchestration
- **Files Modified:** `src/conversation/{context.rs, mod.rs}`, `src/execution/{action.rs, engine.rs, workflow.rs}`, `src/automation/{platform.rs, windows/input.rs, windows/mod.rs}`, `src/safety/policy.rs`, `src/intent/parser.rs`, `src/resolver/reference.rs`, `src/planner/session.rs`.
- Added `ExtractedContentSnapshot` on `TaskContext` (TTL-cleared & `reset()`-cleared), filtering out prompt-injection / quarantine lines cleanly before summarizing or building key bullet points.
- Added `ActionKind::{WriteClipboard, ReportContextSummary, VerifyFileSaved}`, native RAII `write_clipboard_text` (`EmptyClipboard` + `GlobalAlloc(GMEM_MOVEABLE)` + `SetClipboardData(CF_UNICODETEXT)` + `GlobalFree` cleanup on error), `ReferenceKind::{SummarizeLast, CopyPoints}`, `"Paste it"` / `"Paste them"` (`Ctrl+V`), and verified multi-step Notepad note creation + save (`"Open Notepad, write a short development note, save it on my desktop, and tell me when it is done"`).
- Extended `WorkflowStep` (`depends_on`, `max_retries`, `attempts`) and `WorkflowExecutionOptions::with_readiness_retries` in `src/execution/workflow.rs` to enforce prerequisite completion and permit bounded retries strictly on safe idempotent readiness/inspection steps.

### Step 4 — Persistent Local TOML Preferences & User Aliases
- **Files Created / Modified:** `src/config/{preferences.rs, mod.rs}`, `src/planner/session.rs`, `src/runtime/mod.rs`, `src/main.rs`.
- Implemented `UserPreferences` (`#[serde(deny_unknown_fields)]`, `PREFERENCES_SCHEMA_VERSION = 1`, `MAX_COMMAND_ALIASES = 64`), atomic write (`OpenOptions` + `sync_all` + rename), corrupt/invalid-schema recovery (quarantining corrupt files to `<name>.corrupt.<epoch>` and falling back cleanly to defaults), secret-key & untrusted-marker rejection, and non-blocking in-memory single-hop alias lookup executed strictly in `CommandMode` (never `DictationMode`, never bypassing `SafetyPolicy`).

### Step 5 — Ollama Audit, `Windows.Media.Ocr` Feasibility & End-to-End Release Verification
- **Ollama Audit (`src/reasoning/ollama.rs`):** Confirmed `OllamaManager` enforces `validate_loopback_endpoint`, `temperature: 0.0`, `num_predict: max_tokens`, `num_ctx: 2048`, `think: false`, `format: "json"`, `keep_alive: "3m"`, `OwnedOllamaChild` Win32 Job cleanup, and 100% Rust `validate_proposal_with_registry` + `SafetyPolicy` validation. Preserved `"format": "json"` (previously benchmarked at 51/52 JSON valid, 1.79s warm median on `q35-2b-igpu:latest` in [PHASE_6B_VALIDATION.md](PHASE_6B_VALIDATION.md)) rather than altering structured decoding grammar while live `ollama` daemon was offline.
- **OCR Feasibility (`Cargo.toml` / `windows 0.62.2`):** Confirmed `windows = 0.62.2` locally includes `Media_Ocr` + `Graphics_Imaging` WinRT features (MIT / Apache-2.0, zero external weight downloads, built into Windows 11). Win32 UIA + `GW_ENABLEDPOPUP` already covers standard Win32/WinUI controls cleanly; `Windows.Media.Ocr` remains documented as an optional owner-drawn fallback without prematurely bloating binary capture paths.

---

## Cycle 2 Verified Test & Benchmark Results

- `cargo fmt --all -- --check`: passed (`0` diffs)
- `node --check extension\background.js`: exited `0`
- `cargo clippy --all-targets -j 2 -- -D warnings`: passed (`0` warnings)
- `cargo test -j 2`: **435 passed, 0 failed, 11 ignored** (`285` `src/lib.rs`, `2` `src/bin/vca_setup.rs`, `148` across 19 integration suites including `1` default-run + `11` opt-in `--ignored` in `tests/windows_integration.rs`)
- `cargo test -j 2 --test windows_integration -- --ignored --test-threads=1 discovers_installed_windows_apps_without_hardcoded_paths wh_keyboard_ll_hook_lifecycle_installs_and_unhooks_cleanly live_uia_sta_discovers_editable_controls_on_notepad live_unified_uia_notepad_interactive_and_modal_dialog live_cycle1_desktop_inspection_window_layout_and_runtime_cancel --nocapture`: **5 passed, 0 failed** (`2.45s`; live UIA STA Notepad discovery `180.83 ms`, live Cycle 1 WinUI 3 Notepad inspect/layout/clipboard/cancel `0.72s`)
- `cargo build --release -j 2`: passed (`2m 42s`; `target\release\vca.exe` = `13,042,688` B, `target\release\vca_setup.exe` = `848,896` B)
- `.\target\release\vca.exe bench --iterations 50 | Out-String`:
  - `Transcript parsing warm`: `p50=0.0136 ms`, `p95=0.0146 ms`, `max=0.0171 ms` (`n=49`)
  - `Context lookup warm`: `p50=0.0001 ms`, `p95=0.0001 ms`, `max=0.0001 ms` (`n=49`)
  - `Reference resolution warm`: `p50=0.0145 ms`, `p95=0.0151 ms`, `max=0.0187 ms` (`n=49`)
  - `Workflow planning warm`: `p50=0.0006 ms`, `p95=0.0008 ms`, `max=0.0013 ms` (`n=49`)
  - `Engine validate+dispatch`: `p50=0.029 ms`, `p95=0.064 ms`, `max=0.165 ms` (`n=50`)
  - `Win32 EnumWindows snapshot`: `p50=1.054 ms`, `p95=1.626 ms`, `max=1.807 ms` (`n=50`)
  - `Cycle 2 workflow + alias routing warm`: `p50=0.0133 ms`, `p95=0.0242 ms`, `max=0.0280 ms` (`n=49`)
  - `Process Memory`: `working_set=29.79 MB`, `private_bytes=3.23 MB`
- `.\target\release\vca.exe status | Out-String`: exited `0` (`Speech (VAD+STT): Ready (Parakeet TDT 0.6B v3 (int8))`, `Chrome Bridge: Connected (Chrome extension live)`, `20.6 MB WS / 3.3 MB Private`; Ollama daemon off cleanly reported)
