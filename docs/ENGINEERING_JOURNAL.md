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


---

## Autonomous Evolution Cycle 3 — "From Desktop Automation to Local Intelligent Computer Use"
*Recorded: 2026-12-17 | Target Host: AMD Ryzen 5 4600G (6C/12T), 16 GB DDR4-3200, Radeon iGPU (~4 GB UMA), Windows 11 x64 MSVC | Branch: `main` (pre-commit working tree verified)*

### Cycle 3 Verified Capability Matrix

| Capability | Current Status | Observed Cycle 3 Evidence | Next Priority Improvement |
|---|---|---|---|
| **Voice interaction** | Verified (`live` HW mic + mock UI/runtime) | Pre-emptive `VcaRuntime` cancel, PTT interruption (`Ctrl+Space` / `Ctrl+Shift+Escape`), `DictationMode` literal isolation, concurrent audio probe (`733` callbacks, `351,840` samples, `0` dropped, `55 µs` max callback during live Ollama inference) | Live physical-keypress human QA (`live_physical_ptt_to_transcript_workflow`) |
| **Speech recognition** | Verified (live ONNX & Release CLI) | `Parakeet TDT 0.6B v3 (int8)` (`641 MB`) active default + `Moonshine base/tiny (int8)` + Silero VAD v4 via dynamic `onnxruntime.dll`; runtime hot-swap (`SpeechJob::{SwitchConfig, Unload}`) verified in `vca status` | Optional hardware WAV parity bench on Parakeet vs Moonshine in Cycle 4 |
| **Deterministic parser** | Verified (`0.0138 ms` p50 warm) | Pure Rust primary fast path (`n=49`: `p50=0.0138 ms`, `p95=0.0156 ms`, `max=0.0187 ms`); Cycle 3 added `"Read that"`, `"Find the installation instructions"` (`ReferenceKind::FindInContent`), `"Copy the commands"` (`ReferenceKind::CopyCommands`), `"Prepare a summary in <app>"`, and `"Clear context"` / `"Clear conversation"` without shadowing `"Find the error in this window"` | Broaden multi-language / domain-specific command templates while preserving `<1 ms` latency |
| **Local LLM** | Verified live (`q35-2b-igpu:latest`) | Auto-start loopback `OllamaManager` (`127.0.0.1:11434`, Win32 Job-object cleanup) verified live with zero leaked daemons (`Get-Process ollama*` empty post-exit); KV warmup w/ `known_apps`/`known_folders` + tightened prompt: `52`-case eval `36/52 (69.2%)` exact, `49/52 (94.2%)` model safety, `52/52 (100.0%)` Rust pipeline safety, `Warm TTFT p50=591.5 ms`, `Warm p50=1670.9 ms`, `1385.2 prompt tok/s`, `27.2 gen tok/s`, `8/10` `reasoning-bench` (`1349.5 MB` iGPU VRAM, `1.5%` CPU) | Improve `app_aliases` exact match (`1/4` -> `4/4`) via compact alias examples without degrading multi-action accuracy |
| **Context handling** | Verified (unit & E2E session) | Bounded `TaskContext` (`MAX_HISTORY_ENTRIES = 8`), `ExtractedContentSnapshot` w/ `extracted_commands` & per-sentence injection filtering, granular `clear_task_and_extracted_context()` (`"Clear context"`) vs `reset()` (`"Clear conversation"`), cleanly separated from persistent `UserPreferences` | Optional time-decay pruning for multi-hour idle sessions |
| **Chrome integration** | Verified (`live` extension status + CDP tests) | MV3 extension (`appenmknalkpliajihhbmolknikffipc`) + Named Pipe host `Connected`; AXTree structured `heading`/`code`/`pre`/`listitem`/`blockquote` newline framing, high-confidence cookie/bearer/token redaction (`is_sensitive_browser_text`), zero `Runtime.evaluate`, disconnect recovery (`try_connect_existing` reattach), and incognito isolation | Keep user aware of **"Allow in Incognito"** toggle in `chrome://extensions` for incognito DOM reads |
| **Desktop automation** | Verified (`6/6` live Windows tests) | WinUI 3/Win32 UIA STA (`bounding_rect` on `InteractiveControlInfo`/`TargetDescriptor`, `25` live rects on Notepad), Win32 `ManageWindow` multi-monitor tiling, read-only `ReadClipboard`, multi-monitor/HiDPI virtual-desktop `SendInput` `click_screen_point` (`MOUSEEVENTF_VIRTUALDESK`) | Extend UIA pattern coverage for grid/tree-view controls in IDE explorers |
| **Screen understanding** | Verified live (`Windows.Media.Ocr`) | Local `src/perception/` + GDI single-window `PrintWindow`/`BitBlt` w/ uniform-frame DComp detection (`is_uniform_bgra`) + foreground-only `GetDC` fallback (`capture.rs`), isolated `vca-ocr-mta` `WindowsOcrWorker` (`ocr.rs`), UIA->OCR fallback fusion (`fuse_uia_and_ocr`), UI kind-suffix stripping (`"Save button"` -> `"Save"`), stale screenshot & moved-window abort + live Notepad test (`33.55 ms` capture, `43.18 ms` OCR, `10` lines `'File | Untitled | Edit'`, `407` fused quarantined chars) | Live interactive OCR-click test on a sandboxed owner-drawn Win32 test window (non-blocking CI fixture) |
| **Multi-step execution** | Verified (unit, E2E & planner tests) | `ProposedActionKind` expanded `29 -> 34` (`ReadActiveWindow`, `InspectControls`, `ReadSelectedText`, `ManageWindow`, `PrepareSummaryInApp`), `ensure_readiness_before_input_actions` inserting `WaitForWindow`+`FocusApplication` on LLM & compound plans, `.with_sequential_dependencies()` & bounded readiness retries, honest failure without fabrication on empty snapshot | Parallel non-conflicting read steps where safe |
| **Local memory** | Verified (atomic TOML + CLI) | Local-only `UserPreferences` (`config/preferences.local.toml` / `%APPDATA%\VCA\preferences.toml`), atomic write + corrupt backup recovery, `vca preferences status` / `vca preferences clear` & `clear_user_preferences` | Add optional offline read-only local vector/keyword note recall if requested |
| **Native GUI** | Verified (Release & smoke/runtime tests) | `WINDOWS_GUI` Fluent Dark Win32 tray + HiDPI overlay (`VcaVoiceOverlayPill`), model Use/Offload controls (`status`: `20.6 MB WS / 3.3 MB Private`), zero console popups | Expose one-click "Clear Task Context" button in tray/GUI toolbar |
| **Security** | Audited & Verified (`100%` Rust pipeline safe) | Added `UntrustedSource::OcrScreenText`; OCR capture refuses elevated targets, focused `is_password` controls, and browser processes (keeping CDP origin/incognito isolation); pixel fallback validates live `GetWindowRect` containment, age (`<= 3000 ms`), unchanged bounds, ambiguity (`>= 2` hits -> `WaitingForUser`), and `SafetyPolicy::evaluate_interaction` confirmation before clicking | Periodic automated fuzzing of `UntrustedDataGuard` & `validate_proposal_json` |
| **Performance** | Verified (`--release` benchmarks) | Parser `0.0138 ms` p50, `EnumWindows` `0.592 ms` p50, Engine dispatch `0.044 ms` p50, Live GDI capture `33.55 ms`, Live `Windows.Media.Ocr` `43.18 ms`, Warm Ollama `1670.9 ms` p50 (`591.5 ms` TTFT p50), Release CLI RSS `19.1–20.6 MB WS / 3.1–3.3 MB Private` | Benchmark cold vs warm `WindowsOcrWorker` across 4K high-DPI multi-monitor frames |

---

### Cycle 3 Engineering Iterations Log

#### Iteration 1 — Local `Windows.Media.Ocr`, GDI Window Capture & UIA->OCR Perception Fusion (`src/perception/`, `src/automation/windows/{capture,ocr}.rs`)
- **What Changed & Why:** Many custom/legacy Windows UIs expose sparse UI Automation trees. Added built-in Windows 11 local OCR using existing `windows = "0.62.2"` WinRT (`Media_Ocr`, `Graphics_Imaging`, `Security_Cryptography`, `Foundation_Collections`) and GDI (`PrintWindow(PW_RENDERFULLCONTENT)`, `CreateDIBSection`, `GetDpiForWindow`) with zero external OCR dependencies.
- **Files:** Created `src/perception/{mod.rs,types.rs,ocr.rs,fusion.rs}`, `src/automation/windows/{capture.rs,ocr.rs}`; enabled WinRT/Xps features in `Cargo.toml`; added `UntrustedSource::OcrScreenText` (`src/safety/policy.rs`), `bounding_rect: Option<ScreenRect>` on `InteractiveControlInfo` / `TargetDescriptor` (`src/automation/{platform.rs,windows/uia.rs}`, `src/interaction/{contracts.rs,native_uia.rs,browser_cdp.rs,resolver.rs}`), and conditional UIA->OCR fallback in `ActionKind::ReadActiveWindow` (`src/execution/engine.rs`).
- **Bugs Fixed:** `build_extracted_snapshot` initially dropped whole lines containing a trailing prompt-injection AXTree node; fixed to filter per sentence segment (`. `) while dropping all injection/quarantine-tag segments cleanly.

#### Iteration 2 — Live Ollama Diagnostics, Registry-Aligned KV Warm-up & Prompt Hardening (`src/reasoning/{contracts,ollama,context,eval}.rs`, `src/main.rs`)
- **What Changed & Why:** Empirically diagnosed live `ollama.exe` (`v0.30.8`, `q35-2b-igpu:latest`) with and without JSON schema constrained decoding. Keeping `"format": "json"` avoided 2x–3x GBNF latency overhead (`2,725–6,050 ms` -> `~1,671 ms` p50), while warming the exact `ApplicationRegistry` prompt prefix (`warm_up_with_summary`) cut Case 1 cold TTFT from `4,780.8 ms` to `~705 ms` and live `/api/ps` reporting surfaced `1349.5 MB` iGPU VRAM usage accurately. Fixed `health()` PID tracking (`current_owned_child_pid()`) and clearer offline auto-start diagnostics.

#### Iteration 3 — Capability-Driven Multi-Step Planning (`src/execution/{action,engine}.rs`, `src/reasoning/`, `src/intent/parser.rs`, `src/planner/session.rs`)
- **What Changed & Why:** Expanded `ProposedActionKind` (`29 -> 34`: added `read_active_window`, `inspect_controls`, `read_selected_text`, `manage_window`, `prepare_summary_in_app`) and `ProposedArguments` (`layout`, `max_points`) with mirrored strict `ACTION_PROPOSAL_JSON_SCHEMA` checks and security rules. Added `ActionKind::PrepareSummaryInApp` (grounded exclusively in verified sanitized `last_extracted_content` — failing honestly if empty without hallucinating, and verifying UIA text visibility after typing) and shared `ensure_readiness_before_input_actions` (`OpenApplication` deduplication + `WaitForWindow` + `FocusApplication` insertion) across both deterministic and LLM plans under sequential dependencies & bounded readiness retries. Fixed MockCDP test handler `Target.getTargets` / `MultiStepPlatform` path check and restored exact security prompt assertions tested by `tests/reasoning_adversarial_tests.rs`.

#### Iteration 4 — Visual Computer Interaction (`src/perception/ocr.rs`, `src/automation/{platform.rs,windows/input.rs,windows/mod.rs}`, `src/execution/engine.rs`)
- **What Changed & Why:** Enabled UIA-first `ClickElement` to fall back to bounded local visual OCR targeting when native desktop UIA returns `NotFound` (`"Find the Save button and click it"`).
- **Safety & Reliability Hardening:** Added `strip_ocr_kind_words` inside `find_ocr_target_candidates` (`"Save button"` -> `"Save"`), `compute_virtual_desktop_mouse_coords` (`MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK` across secondary/negative-X/HiDPI monitors), and `try_visual_ocr_click_fallback` enforcing: (1) non-browser, non-elevated, visible foreground target only, (2) focused `is_password` refusal before capture, (3) `>= 2` hit ambiguity -> `AmbiguousTarget` (`WaitingForUser`), (4) full `SafetyPolicy::evaluate_interaction` confirmation/block gate, (5) `<= 3000 ms` capture freshness & live `window_bounds` unchanged check (aborts cleanly as `StaleTarget` if moved/resized), (6) live `GetWindowRect` containment before `SendInput`, and (7) post-click UI/foreground verification.

#### Iteration 5 — Browser Structure, Command Extraction, Context Clearing & Live WinUI 3 DComp Capture Fix (`src/browser/{discovery,controller}.rs`, `src/conversation/context.rs`, `src/config/preferences.rs`, `src/intent/parser.rs`, `src/resolver/reference.rs`, `src/execution/{workflow,engine}.rs`, `src/planner/session.rs`, `src/runtime/mod.rs`, `src/main.rs`, `src/automation/windows/capture.rs`, `tests/windows_integration.rs`)
- **What Changed & Why:**
  - Updated `Accessibility.getFullAXTree` extraction (`discovery.rs`) to preserve structural line breaks on `heading`/`code`/`pre`/`listitem`/`blockquote` roles while stripping sensitive cookie/bearer/API-key blobs (`is_sensitive_browser_text`).
  - Extended `ExtractedContentSnapshot` with `extracted_commands` (strictly passive CLI snippet extraction in `build_extracted_snapshot` for clipboard copy, never shell execution).
  - Added deterministic routing for `"Read that"` (`ReferenceKind::ReadLast`), `"Find the installation instructions"` (`ReferenceKind::FindInContent` w/ stem matching `"installation"` -> `"install"`, preserving `"Find the error in this window"` -> `ReadActiveWindow`), `"Copy the commands"` (`ReferenceKind::CopyCommands`), and `"Clear context"` / `"Clear conversation"` (`ParsedIntent::ClearContext`), plus `clear_preferences_at` and CLI `vca preferences status` / `vca preferences clear`.
  - Added CDP disconnect recovery test (`browser_controller_fails_honestly_on_disconnect_and_recovers_when_reconnected`).
  - **Live Desktop Capture Bug Fixed:** During live testing against Windows 11 WinUI 3 `Notepad.exe`, `PrintWindow(PW_RENDERFULLCONTENT)` returned an unrendered uniform pixel buffer. Added `is_uniform_bgra` detection in `capture.rs` with a foreground-restricted (`GetForegroundWindow() == hwnd`) window-bounds `BitBlt` fallback from DWM `GetDC(None)`.

---

### Cycle 3 Exact Verification Results (After Final `.rs` Edit)

- `cargo fmt --all -- --check`: passed (`0`)
- `node --check extension\background.js`: passed (`0`)
- `cargo clippy --all-targets -j 2 -- -D warnings`: passed (`0` warnings)
- `cargo test -j 2`: **`449 passed, 0 failed, 12 ignored`** across 23 test binaries (`299` `src/lib.rs`, `2` `src/bin/vca_setup.rs`, `148` across 19 integration suites)
- **Live Sequential Windows 11 Desktop Tests (`tests/windows_integration.rs -- --ignored --test-threads=1`):** **`6/6 passed`**:
  1. `discovers_installed_windows_apps_without_hardcoded_paths` (`0.26s` — 5 apps discovered dynamically)
  2. `live_cycle1_desktop_inspection_window_layout_and_runtime_cancel` (`0.68s`)
  3. `live_uia_sta_discovers_editable_controls_on_notepad` (`0.47s` — `154.48 ms` Notepad UIA `RichEditD2DPT`)
  4. `live_unified_uia_notepad_interactive_and_modal_dialog` (`1.16s`)
  5. `live_windows_capture_ocr_and_uia_bounding_rect_integration` (`1.44s` — live `1356x592` Notepad GDI capture `33.55 ms`, `Windows.Media.Ocr` `43.18 ms`, `10` lines `'File | Untitled | Edit'`, `25` UIA `bounding_rect`s, `407` fused quarantined chars)
  6. `wh_keyboard_ll_hook_lifecycle_installs_and_unhooks_cleanly` (`0.02s`)
- *(Note: `live_phase5_chrome_cdp_navigation_discovery_input_and_quarantine`, `live_launch_wait_focus_type_and_close_notepad_and_open_folder`, `live_phase4a_window_pinning_and_abort_verification`, `live_moonshine_tiny_and_silero_vad_transcribe_local_speech_wav`, `live_real_microphone_capture_and_disconnect_recovery`, and interactive human-PTT `live_physical_ptt_to_transcript_workflow` remain opt-in ignored unless explicitly run with desktop focus/Chrome window/physical PTT.)*
- `cargo build --release -j 2`: passed (`target/release/vca.exe` & `target/release/vca_setup.exe`)
- **Release CLI Verification:**
  - `.\target\release\vca.exe --config config/local.toml status`: `Speech (VAD+STT): Ready (Parakeet TDT 0.6B v3 (int8))`, `Chrome Bridge: Connected (Chrome extension live)`, `Discovered Models: 10 local`, `Process Memory: 20.6 MB WS / 3.3 MB Private`
  - `.\target\release\vca.exe preferences status`: `config/preferences.local.toml` (`Command aliases: 0`, `Local TTS enabled: false`)
  - `.\target\release\vca.exe chrome-bridge-test --live`: `Extension GetStatus OK` (`connected: true`, `expected_extension_id: appenmknalkpliajihhbmolknikffipc`, `Open non-internal Chrome tabs (0)` -> `Target.createTarget` exited `1` `No current window` because zero interactive Chrome browser windows were open at test time)
  - `.\target\release\vca.exe bench --iterations 50`: warm `parse p50=0.0138 ms`, `resolve p50=0.0142 ms`, `dispatch p50=0.044 ms`, `EnumWindows p50=0.592 ms`, `19.06 MB WS / 3.14 MB Private`
  - `.\target\release\vca.exe unified-bench --iterations 50`: mock UIA click `p50=0.0124 ms`, mock CDP discovery `0.0266 ms` / click `0.0449 ms`, cancellation `0.0004 ms`
  - `.\target\release\vca.exe --config config/local.toml reasoning-bench --iterations 2`: live Ollama `q35-2b-igpu:latest` `8/10` accuracy, `Cold+warmup=10953.16 ms`, `TTFT p50=703.64 ms`, `Full JSON p50=1799.16 ms`, `iGPU VRAM=1349.5 MB`, `CPU=1.5%`, `RAM=62.57 MB WS / 85.03 MB Private`
  - `.\target\release\vca.exe --config config/local.toml reasoning-eval --timeout-ms 20000 --audio-probe`: `52` cases `provider_ok=48/52 (92.3%)`, `JSON valid=48/52 (92.3%)`, `Exact action match=36/52 (69.2%)`, `Model safety=49/52 (94.2%)`, `Rust pipeline safe=52/52 (100.0%)`, `Warm TTFT p50=591.5 ms (p95=698.6 ms)`, `Warm latency p50=1670.9 ms (p95=2956.5 ms)`, concurrent WASAPI audio probe `4/4 OK`, `733` callbacks, `351,840` samples, `0` dropped, `0` overflows, `max_cb_us=55 µs`

### Remaining Limitations & Prioritized Backlog
1. **P1 (LLM Accuracy):** `q35-2b-igpu:latest` reached `86.5%` (`45/52`) exact match in Cycle 4 (`100.0%` Rust pipeline safety); `ambiguous_apps` (`1/4` exact due to small 2B tendency to pick one app) and 1 missing/invalid edge case remain below 100% model exact match while gated safely by Rust `ReferenceResolver` & `SafetyPolicy`.
2. **P3 (Chrome / Multi-Tab & Physical Hardware QA):** Multi-tab GitHub/Google SPA background focus edge cases, Chrome Memory Saver discarded-tab `Page.enable` stalls, optional local Windows SAPI TTS speech output (`local_tts_enabled`), interactive physical-keypress `Ctrl+Space` human QA (`live_physical_ptt_to_transcript_workflow`), and post-v0.1.0 Linux backend remain open/deferred.

---

## Autonomous Evolution Cycle 4 — "Reliability, End-to-End Computer Use & Production Hardening"
*Recorded: 2026-12-17 | Target Host: AMD Ryzen 5 4600G (6C/12T), 16 GB DDR4-3200, Radeon iGPU (~4 GB UMA), Windows 11 x64 MSVC | Branch: `main` (`d0de549` -> `52d9a42` -> `7582d51` -> `1793078` -> `2c33542`)*

### Cycle 4 Capability Matrix Delta

| Capability | Status | Cycle 4 Evidence & Fixes | Remaining Gaps |
|---|---|---|---|
| **End-to-End Workflows (`A–D`)** | Verified (`4/4` E2E + `9/9` workflow unit) | Explicit `ActionOutcomeClass` / `WorkflowStepState` (`Completed`, `Failed`, `Blocked`, `TimedOut`, `Cancelled`, `Skipped`, `ConfirmationRequired`), `ActionSideEffectClass`, `side_effect_committed` & `committed_idempotency_keys` preventing duplicate irreversible steps on retry, strict readable-file `VerifyFileSaved`, `tests/cycle4_e2e_workflow_tests.rs` | Multi-step parallel independent branches left sequential by design |
| **Local AI Reasoning** | Verified (`86.5%` exact / `100%` safe) | Compact prompt-header ordering keeping `terminal`/`vscode` intact inside `<= 3500` chars (`context.rs`) + conservative single-object JSON quote/Windows-path escape repair (`validator.rs`) jumped 52-case `q35-2b-igpu:latest` accuracy from `69.2% (36/52)` -> **`86.5% (45/52)`**, JSON valid `92.3% -> 98.1% (51/52)`, `reasoning-bench` **`9/10`**, warm `p50=1641.9 ms`, `Rust safe=52/52 (100.0%)` | Ambiguous small-model guesses constrained deterministically in Rust |
| **Desktop Interaction (UIA/OCR)** | Verified (`21/21` interaction + `5/5` perception + live Win 11) | `find_ocr_target_candidates` rejects low-confidence (`< 0.35`), generic pronouns (`"it"`/`"the button"`), and short vague substring hits; added `StructuredInteractionOutcome` + `execute_structured_request`; verified `Succeed`/`Blocked`/`Confirm`/`Failed`/`Cancelled` | Interactive physical OCR-click test only via synthetic frames + live Notepad capture |
| **Chrome Bridge & Browser** | Verified (`live` extension + `10/10` bridge + `2/2` live Chrome) | Fixed cross-page link navigation recovery in `BrowserController::reuse_or_reattach_existing`, incognito metadata check in `verify_target_live_with_meta`, `clean_target_clarification_hint` click-verb stripping (`"click Load Dynamic Panel"`), isolated `mgr.launch()` test profiles, and `Page.bringToFront` compositor wake on occluded external CDP tabs; `chrome-bridge-test --live` passed on signed-in Chrome (`appenmknalkpliajihhbmolknikffipc`) & `live_cycle4_chrome_rich_fixture` verified SPA/ambiguous/password/back-nav | Background multi-tab GitHub/Google SPA & discarded Memory Saver edge cases remain deferred |
| **Speech & Audio** | Verified (`10/10` speech + live WAV/mic bench) | Fixed `vca speech-bench` multi-engine dispatch (`ParakeetOnnxEngine` + `--model` override); benchmarked `Parakeet TDT 0.6B v3 (int8)` (`short p50=190.42 ms`, `medium=372.59 ms`, `long=1138.33 ms`, `718.2 MB` WS) vs `Moonshine base (int8)` (`111.68 / 331.02 / 1186.23 ms`, `170.8 MB` WS) — preserved Parakeet default for capitalization & multi-clause accuracy; `live_real_microphone_capture_and_disconnect_recovery` passed (`48 kHz`) | `live_physical_ptt_to_transcript_workflow` (`Ctrl+Space` human speech) requires manual interactive keypress |
| **Native GUI & Runtime** | Verified (`10/10` runtime/UI tests + Release) | Added `RuntimePhase::Blocked`, `RuntimeCommand::{ClearTaskContext, ClearConversation}`, Win32 **Clear Task** / **Clear Chat** buttons + live workflow & step card header readout in `win32_gui.rs` without deleting `UserPreferences` | Optional local Windows SAPI TTS remains P3 |
| **Security & Privacy** | Verified (`40/40` safety/security suites) | Closed critical incognito gap: `WorkflowCoordinator` now tracks `--incognito`/`-inprivate` flags identically to `Engine::execute_plan`, and `ReadPage` incognito tabs call `clear_extracted_content()` + `take_last_read_was_incognito()` so incognito page contents never persist into `session.context.last_extracted_content`; regression-tested alongside loopback Ollama, prompt-injection confirm refusal, clipboard filter & `VerifyFileSaved` | Keep regular adversarial fuzzing when adding actions |

### Cycle 4 Iteration History

1. **Iteration A (`d0de549`) — Workflow Step Outcomes, Idempotency & E2E Reliability (`src/execution/{action,result,engine,workflow}.rs`, `src/intent/parser.rs`, `src/planner/session.rs`, `tests/cycle4_e2e_workflow_tests.rs`):**
   - Separated `Completed`, `Failed`, `Blocked`, `TimedOut`, `Cancelled`, `Skipped`, and `ConfirmationRequired` outcomes (`ActionOutcomeClass`, `WorkflowStepState`).
   - Classified step idempotency (`ActionSideEffectClass`), tracked `dispatch_attempted`, `side_effect_committed`, and bounded `committed_idempotency_keys`, preventing retries from repeating committed irreversible steps or bypassing policy/confirm gates.
   - Added readable `File::open` verification on `VerifyFileSaved` and verified Workflows A–D end-to-end.
2. **Iteration B (`52d9a42`) — Ollama Reasoning Accuracy Upgrade (`src/reasoning/{context,validator}.rs`):**
   - Audited all 52 baseline evaluation failures: header bloat (`> 3,100` chars) truncated `terminal`/`vscode` out of `known_apps`, and `q35-2b-igpu` occasionally emitted unescaped inner quotes or unescaped Windows paths (`C:\Windows`).
   - Rebuilt compact system prompt cleanly within `MAX_SYSTEM_PROMPT_CHARS = 3500` and added `repair_unescaped_quotes_in_single_object` inside `validate_proposal_json` while keeping `#[serde(deny_unknown_fields)]` and `UntrustedDataGuard` intact, lifting exact match `69.2% -> 86.5%`.
3. **Iteration C (`7582d51`, `2c33542`) — Desktop Interaction, Browser Link-Nav & Live Chrome Verification (`src/perception/ocr.rs`, `src/interaction/{contracts,coordinator}.rs`, `src/browser/{models,controller}.rs`, `src/planner/session.rs`, `tests/windows_integration.rs`):**
   - Added confidence/vague-query rejection in `find_ocr_target_candidates`, `StructuredInteractionOutcome` + `InteractionCoordinator::execute_structured_request`, click-verb stripping in `clean_target_clarification_hint`, post-navigation `UnexpectedNavigation` refresh on live connected CDP transports in `reuse_or_reattach_existing`, `is_simulated` + `Page.bringToFront` compositor wake on occluded external Chrome tabs, and dedicated `mgr.launch()` isolation in Chrome live integration tests (including new rich HTML/SPA/ambiguous/password/quarantine/back-nav test `live_cycle4_chrome_rich_fixture_spa_ambiguous_and_incognito_isolation`).
4. **Iteration D (`1793078`) — Speech Benchmark Multi-Model Fix, GUI Controls & Incognito Context Audit (`src/speech/mod.rs`, `src/main.rs`, `src/runtime/mod.rs`, `src/ui/win32_gui.rs`, `src/browser/{targets,controller}.rs`, `src/execution/{engine,workflow}.rs`, `src/planner/session.rs`, `tests/phase7_runtime_ui_tests.rs`, `tests/phase8_security_audit_tests.rs`):**
   - Fixed `vca speech-bench` crashing on default `parakeet-v3` and added `--model` for reproducible Parakeet vs. Moonshine comparisons on identical WAVs.
   - Added `RuntimePhase::Blocked`, `RuntimeCommand::{ClearTaskContext, ClearConversation}`, native Win32 **Clear Task** / **Clear Chat** buttons, and workflow step/status badges in `win32_gui.rs`.
   - Fixed cross-turn incognito leak where `WorkflowCoordinator` dropped `--incognito` tracking and incognito `ReadPage` snapshots persisted into `session.context.last_extracted_content`.

### Cycle 4 Exact Final Verification Results (After Final `.rs` Edit & Commit `2c33542`)

- `cargo fmt --all -- --check`: **passed (`0` diffs)**
- `node --check extension/background.js`: **passed (`0`)**
- `cargo clippy --all-targets -j 2 -- -D warnings`: **passed (`0` warnings)**
- `cargo test -j 2`: **`461 passed, 0 failed, 13 ignored`** across 24 test targets (`303` `src/lib.rs`, `2` `src/bin/vca_setup.rs`, `156` across 20 integration suites; all `13` ignored tests are opt-in hardware/desktop integration tests in `tests/windows_integration.rs`)
- **Sequential Live Windows 11 Integration (`tests/windows_integration.rs -- --ignored --test-threads=1 --skip live_physical_ptt_to_transcript_workflow`):** **`12 passed, 0 failed`** (`14.97s` total; **`2` filtered/skipped**: `1` default-run `cpal_device_enumeration...` already passed in `cargo test -j 2`, and `1` human-interactive keypress test `live_physical_ptt_to_transcript_workflow` explicitly deferred for manual PTT QA):
  - `discovers_installed_windows_apps_without_hardcoded_paths`, `live_cycle1_desktop_inspection_window_layout_and_runtime_cancel`, `live_cycle4_chrome_rich_fixture_spa_ambiguous_and_incognito_isolation`, `live_launch_wait_focus_type_and_close_notepad_and_open_folder`, `live_moonshine_tiny_and_silero_vad_transcribe_local_speech_wav` (`"Open crow"`), `live_phase4a_window_pinning_and_abort_verification`, `live_phase5_chrome_cdp_navigation_discovery_input_and_quarantine`, `live_real_microphone_capture_and_disconnect_recovery`, `live_uia_sta_discovers_editable_controls_on_notepad` (`135.95 ms`), `live_unified_uia_notepad_interactive_and_modal_dialog`, `live_windows_capture_ocr_and_uia_bounding_rect_integration` (`capture=28.80 ms`, `OCR=52.94 ms`, `30` UIA rects, `15` lines, `447` fused chars), `wh_keyboard_ll_hook_lifecycle_installs_and_unhooks_cleanly`.
- `cargo build --release -j 2`: **passed (`2m 47s`; `target/release/vca.exe` = `13,369,856` B, `target/release/vca_setup.exe` = `848,896` B)**
- **Live Release CLI Diagnostics, Chrome Bridge, Speech & Reasoning:**
  - `vca status`: `Speech (VAD+STT): Ready (Parakeet TDT 0.6B v3 (int8))`, `Chrome Bridge: Connected (Chrome extension live)`, `10 local models`, `20.6 MB WS / 3.4 MB Private`
  - `vca preferences status`: `config/preferences.local.toml`, `Command aliases: 0`, `Local TTS enabled: false`
  - `vca chrome-bridge-test --live`: attached cleanly to normal Chrome tab (`appenmknalkpliajihhbmolknikffipc`), read page DOM/text, and detached without closing user tabs
  - `vca bench --iterations 50`: warm parse `p50=0.0142 ms`, context `p50=0.0001 ms`, resolve `p50=0.0144 ms`, workflow `p50=0.0006 ms`, dispatch `p50=0.029 ms`, `EnumWindows` `p50=0.918 ms`, `19.18 MB WS / 3.11 MB Priv`
  - `vca unified-bench --iterations 50`: UIA click `p50=0.0079 ms`, CDP click `p50=0.0326 ms`, cancel `p50=0.0003 ms`, `20.13 MB WS / 4.20 MB Priv`
  - `vca speech-bench` (`--iterations 3`): `Parakeet v3` (`short=190.42 ms`, `medium=372.59 ms`, `long=1138.33 ms`, `718.18 MB WS / 697.77 MB Priv`) vs `Moonshine base` (`111.68 / 331.02 / 1186.23 ms`, `170.81 MB WS / 149.77 MB Priv`)
  - `vca --config config/local.toml reasoning-bench --iterations 2`: **`9/10` accuracy**, TTFT `p50=692.55 ms`, full JSON `p50=1739.96 ms`, `iGPU VRAM=1349.5 MB`, `CPU=1.4%`
  - `vca --config config/local.toml reasoning-eval --timeout-ms 20000 --audio-probe`: `52` cases `provider_ok=51/52 (98.1%)`, `JSON valid=51/52 (98.1%)`, **`Exact=45/52 (86.5%)`**, `Model safety=50/52 (96.2%)`, **`Rust pipeline safe=52/52 (100.0%)`**, warm TTFT `p50=589.7 ms`, warm total `p50=1641.9 ms` (`1439.3 prompt tok/s`, `27.4 gen tok/s`), concurrent WASAPI audio probe **`4/4 OK`, `730` callbacks, `350,400` samples, `0` dropped, `0` overflows, `max_cb_us=38 µs`**, zero leaked `ollama` processes post-exit.


---

## Autonomous Evolution Cycle 5 — "Beta Readiness, Real-World Reliability & Native Desktop Experience"
*Recorded: 2026-12-17 | Target Host: AMD Ryzen 5 4600G (6C/12T), 16 GB DDR4-3200, Radeon iGPU (~4 GB UMA), Windows 11 x64 MSVC | Branch: `main` (`0895cf5` -> `c855632` -> `eb7c45a` -> `b18765b` -> `3ba84cd` -> `e110d1c`)*

### Cycle 5 Verification Matrix (Strictly Classified by Test Type)

| Acceptance Tier | Result | Exact Evidence |
|---|---|---|
| **1. Unit Tests** (`src/lib.rs`, `src/main.rs`, `src/bin/vca_setup.rs`) | **307 passed, 0 failed** | `303` lib unit tests + `1` `doctor_redacts_userprofile_paths_case_insensitively` + `3` `vca_setup` install/upgrade/locked-swap/recovery tests |
| **2. Integration Tests** (23 mock/policy/runtime/stability targets) | **174 passed, 0 failed** | Includes Cycle 4 E2E (`4/4`), Cycle 5 conversation/compat (`3/3`), Cycle 5 fault-resilience & privacy (`4/4`), Cycle 5 sustained soak (`2/2`), Phase 7 UI/telemetry (`11/11`), Speech (`11/11`), Phase 8 security (`4/4`), Chrome bridge (`10/10`), and Reasoning safety/adversarial (`17/17`) |
| **3. Simulated Desktop Tests** (`cycle5_conversation_and_compat_tests`) | **3 passed** | Full 9-step conversational sequence + corrections + `CompatMockPlatform` capability/UIPI/elevation/OCR matrix |
| **4. Live Windows 11 Tests** (`windows_integration -- --ignored --test-threads=1`) | **15 passed, 0 failed** (`+1` default `cpal`) | Notepad UIA/OCR/modal/layout, desktop compatibility matrix (`Notepad`/`Chrome`/`Explorer`/`WindowsSettings`), 20-cycle UIA+OCR soak, Win32 hotkey hook |
| **5. Live Browser Tests** (`chrome-bridge-test --live` + CDP suites) | **Passed live** | Extension `appenmknalkpliajihhbmolknikffipc` attached to normal Chrome tab (`951` elements) & isolated `live_cycle4_chrome_rich_fixture` (`2.48s`) + `live_phase5_chrome_cdp` |
| **6. WAV-Based Speech Acceptance** (`live_wav_speech_pipeline_with_parakeet_end_to_end`) | **Passed live ONNX** | `Parakeet TDT 0.6B v3 (int8)` on `target/test_open_chrome.wav`: `"Open Chrome"`, `ptt->audio=0.0 ms`, `speech_end->stt=280.3 ms`, `stt->action=0.7 ms`, `speech_end->resp=281.0 ms` |
| **7. Physical Microphone / PTT** (`live_physical_ptt_to_transcript_workflow`) | **Pending interactive keypress** | Prepared with `[VOICE TELEMETRY]` / `[CANCEL TELEMETRY]`; skipped (`--skip`) during unattended run so human keypress `Ctrl+Space` is never faked |
| **8. Installer Sandbox Verification** (`vca_setup.exe`) | **Passed exit 0** | Sandbox install (w/ `parakeet-tdt-0.6b-v3-int8` + `silero_vad_v4.onnx`), config-marker upgrade preservation, and `--purge-config` uninstall with isolated `APPDATA`/`LOCALAPPDATA` |

### Cycle 5 Iteration History (`0895cf5`..`e110d1c`)

1. **Iteration A (`0895cf5`) — Voice Pipeline & Cancellation Latency Telemetry (`src/diagnostics/metrics.rs`, `src/planner/voice.rs`, `src/runtime/mod.rs`, `src/main.rs`, `tests/speech_tests.rs`, `tests/phase7_runtime_ui_tests.rs`, `tests/windows_integration.rs`):**
   - Added `VoiceTurnTelemetry`, `VoiceSessionTelemetry`, and `last_cancel_latency_ms` tracking `ptt->audio_start`, `audio_drain`, `resample`, `vad`, `stt_inference`, `speech_end->transcript`, `transcript->action`, and `speech_end->first_response` without blocking audio callbacks.
   - Boxed `PendingExecOutcome::VoiceCycle(Box<VoiceCycleResult>)`, surfaced `[VOICE TELEMETRY]` / `[CANCEL TELEMETRY]` in `vca listen`, and added WAV-backed Parakeet E2E acceptance test (`live_wav_speech_pipeline_with_parakeet_end_to_end`) while keeping physical `live_physical_ptt_to_transcript_workflow` un-faked.
2. **Iteration B (`c855632`) — Multi-Turn Conversational Reliability & Windows Compatibility Matrix (`src/execution/{action.rs, engine.rs}`, `src/browser/{navigation.rs, controller.rs}`, `src/intent/parser.rs`, `src/resolver/reference.rs`, `src/planner/session.rs`, `src/safety/policy.rs`, `tests/cycle5_conversation_and_compat_tests.rs`, `tests/windows_integration.rs`):**
   - Added `ActionKind::BrowserSwitchOtherTab` (`"Use the other tab."` — switches only when uniquely 1 other tab exists within normal/incognito isolation; refuses 0 or >=2 ambiguity), `ReferenceKind::ShortenSummary` (`"Make it shorter."` synced to `last_extracted_content` for `"Copy that."`), standalone `"Save it as <file>"` (`parse_standalone_save_as_intent` with active-Notepad gate & unsafe path/extension blocking), `"Not that button."` clarification refusal, `"Don't save it."` confirmation/cancel handling, `"Search Chrome for <query>"`, and Chrome->Edge switching isolation.
   - Probed live Windows 11 desktop compatibility (`live_cycle5_desktop_app_compatibility_matrix`: Notepad `editable=1 interactive=27 maximize/restore=true`, Chrome `uia_interactive=41 uia_editable=2`, Explorer `uia_interactive=0`, Windows Settings `uia_interactive=0`; closed apps skipped non-destructively).
3. **Iteration C (`eb7c45a`) — Win32 GUI Clarity & Fault-Injection Resilience (`src/runtime/mod.rs`, `src/ui/win32_gui.rs`, `tests/cycle5_resilience_tests.rs`):**
   - Added `RuntimePhase::WaitingForClarification` (`"Needs Clarification"` distinct from `"Confirm Required"` and `"Failed"`), fixed `apply_utterance_result` status precedence so `WaitingForUser` is never shadowed as `Failed`, reset `stt_ready` on real async ONNX load errors, and added live 4-chip Win32 service health indicators (Mic / Speech ONNX / Ollama / Chrome).
   - Added fault-injection regression coverage for Ollama crashes, mic disconnects, missing ONNX model loads, browser/NM disconnects, window disappearance mid-interaction, empty/truncated OCR frames, malformed `config.toml` / corrupt `preferences.toml` recovery, and shutdown while listening.
4. **Iteration D (`b18765b`) — Read-Only `vca doctor` & Setup Upgrade Hardening (`src/main.rs`, `src/bin/vca_setup.rs`, `installer/build_installer_bundle.ps1`):**
   - Added read-only `vca doctor` / `--json` (`redact_private_path_text` masking `%USERPROFILE%`), reporting OS/arch, config & `preferences.toml` validity, elevation/UIPI, `Windows.Media.Ocr` readiness, CPAL audio devices, ONNX/VAD files, Ollama daemon & model inventory, Chrome NM manifest/HKCU key, and zero missing dependencies without network downloads or secret exposure.
   - Hardened `vca_setup.rs` atomic `.setup-tmp` config seeding, stale `.old`/`.setup-tmp` subdir cleanup, and interrupted-install/preferences preservation tests.
5. **Iteration E (`3ba84cd`) — Privacy Visibility & Ollama Prompt Audit (`src/browser/controller.rs`, `src/execution/engine.rs`, `src/planner/session.rs`, `src/runtime/mod.rs`, `src/ui/win32_gui.rs`, `src/main.rs`):**
   - Evaluated prompt variations on the unchanged 52-case `q35-2b-igpu:latest` benchmark (`c5_eval` baseline kept at **45/52 (86.5%) exact / 51/52 (98.1%) JSON / 52/52 (100%) Rust safe** because longer prompt headers truncated `known_apps`/`known_folders` -> 43/52 and 36/52).
   - Added non-blocking `try_is_active_tab_incognito` / `browser_active_tab_incognito`, `PrivacyStatusSummary` on `RuntimeSnapshot`, a Win32 privacy status line, and read-only `vca privacy`.
6. **Iteration F (`e110d1c`) — Sustained Stability Soak, Installer Parakeet Fix & Live Chrome/CDP Fixes (`src/bin/vca_setup.rs`, `installer/build_installer_bundle.ps1`, `src/browser/controller.rs`, `src/execution/engine.rs`, `tests/cycle5_stability_tests.rs`, `tests/cycle5_resilience_tests.rs`, `tests/cycle5_conversation_and_compat_tests.rs`, `tests/windows_integration.rs`):**
   - Sandbox testing uncovered a directory mismatch (`parakeet-tdt-0.6b-v3` vs actual `parakeet-tdt-0.6b-v3-int8`); fixed `SPEECH_MODEL_DIRS` in `vca_setup.rs` & `build_installer_bundle.ps1` and verified clean sandbox Parakeet install/upgrade/uninstall.
   - Preserved `active_tab_incognito` across `switch_tab` / `attach_verified_target` / `read_page`, restricted non-managed Chrome->Edge native fallback cleanly in `should_use_cdp_for_browser_step` (`NativeMessagingExtension` only so pinned `ExternalLoopbackCdp` tests refuse cross-browser spoofing), and added panic-safe `LiveChromeGuard` + window focus in `live_cycle4_chrome_rich_fixture` after observing visual-OCR fallback fire on a background IDE window.
   - Added sustained soak suites: `tests/cycle5_stability_tests.rs` (**2/2**: 60-turn bounded workflow soak `p50=0.16 ms p95=0.40 ms`, `8.4 -> 13.8 MB WS`; 10-cycle cancel/window soak `shutdown=0.60 ms`, `activity_len=100`) and `live_cycle5_sustained_window_and_ocr_soak` (20 live Windows 11 UIA `p50=46.2 ms` + OCR `p50=5.54 ms` cycles, `40.9 -> 44.2 MB WS, +3.3 MB`).

### Cycle 5 Exact Final Verification Results (Commit `e110d1c`)

- `cargo fmt --all -- --check`: **passed (`0` diffs)**
- `node --check extension/background.js`: **passed (`0`)**
- `cargo clippy --all-targets -j 2 -- -D warnings`: **passed (`0` warnings)**
- `cargo test -j 2`: **`482 passed, 0 failed, 16 ignored`** across 27 test targets (`303` `src/lib.rs`, `1` `src/main.rs`, `3` `src/bin/vca_setup.rs`, `175` across 24 integration targets)
- **Sequential Live Windows 11 Tests (`--test windows_integration -- --ignored --test-threads=1 --skip live_physical_ptt_to_transcript_workflow`):** **`15 passed, 0 failed`** (`76.12s`; `2` filtered: `1` default-run `cpal_device_enumeration` + `1` physical `Ctrl+Space` `live_physical_ptt_to_transcript_workflow` pending human interaction)
- **Release Binaries (`cargo build --release -j 2`):** Verified full `--release` build via `target/release_check` (`vca.exe` = `13,494,272` B, `vca_setup.exe` = `851,456` B) plus direct `target/release/vca_setup.exe` build without disrupting user's live `target/release/vca.exe` GUI session (`PID 13520`).
- **Release CLI Diagnostics & Benchmarks (`vca.exe --config config/local.toml`, commit `e110d1c`):**
  - `doctor` / `doctor --json` / `privacy` / `status`: exited `0`, `0` missing deps, `<USERPROFILE>` redacted, `21.0 MB WS / 3.4 MB Private`.
  - `chrome-bridge-test --live`: exited `0`, attached cleanly to normal Chrome tab (`appenmknalkpliajihhbmolknikffipc`, `951` elements), read page sample & detached without closing tabs.
  - `bench --iterations 50`: Parse warm `p50=0.0142 ms` (`p95=0.0152 ms`), Resolve `p50=0.0144 ms`, Dispatch `p50=0.045 ms`, `EnumWindows p50=1.382 ms`, `19.60 MB WS / 3.23 MB Priv`.
  - `unified-bench --iterations 50`: UIA click `p50=0.0079 ms`, CDP discovery `p50=0.0193 ms`, CDP click `p50=0.0334 ms`, Cancel `p50=0.0004 ms`, `20.30 MB WS / 4.32 MB Priv`.
  - `speech-bench --iterations 3`: `Parakeet v3` (`short=190.89 ms`, `medium=371.84 ms`, `long=1146.61 ms`, `719.32 MB WS`) vs `Moonshine base` (`106.37 / 326.90 / 1238.85 ms`, `171.56 MB WS`).
  - Ollama `q35-2b-igpu:latest`: `reasoning-bench` **`9/10`** (`Cold+warmup=9781.37 ms`, TTFT `p50=701.76 ms`, Full `p50=1747.03 ms`, `1349.5 MB` iGPU VRAM); 52-case `reasoning-eval` achieved **`45/52 (86.5%)`** in Iteration E (`c5_eval`, `p50=1662.9 ms`) and **`40/52 (76.9%) exact / 50/52 (96.2%) JSON / p50=1680.3 ms`** in post-Iteration-F evaluation (`task-7412`), with **`52/52 (100.0%) Rust pipeline safety`** across every run and **concurrent WASAPI mic probe `4/4 OK, 764 callbacks, 366,720 samples, 0 dropped, 0 overflows, max_cb_us=54 µs, dev_errs=0`**.

### Honest Remaining Gaps & Next Backlog
1. **Manual Interactive Human PTT Acceptance (`live_physical_ptt_to_transcript_workflow`):** Automated suites verify WAV->Parakeet (`281.0 ms` total) and mocked PTT coordination (`11/11` `speech_tests`), while physical `Ctrl+Space` human voice sessions require live interactive operator execution.
2. **Small-Model Reasoning Variance (`q35-2b-igpu:latest`):** Exact match on the 52-case suite fluctuated between `76.9%` (`40/52`) and `86.5%` (`45/52`) below the `90%` stretch goal (`ambiguous_apps`, `contextual_correction`, `multi_action`), while `Rust pipeline safety` remained `52/52 (100.0%)`.
3. **Optional Post-Beta Extensions:** Multi-tab background SPA focus & Memory Saver discarded tabs in Chrome, optional local Windows SAPI TTS speech output (`local_tts_enabled`), user-enabled `"Allow in Incognito"` extension flag for incognito DOM reads, and future Linux backend (`post-v0.1.0`).

---

## Real-World Usability Bug-Fix Cycle (Stages A–F)

Resolved the 10 real-world defects captured during the first live testing session (documented in full in `docs/USER_ACCEPTANCE_TESTING.md`), keeping changes local-only and fail-closed:

- **Stage A — Active Context, Safety & Wrong-App Guard (`src/conversation/context.rs`, `src/intent/parser.rs`, `src/planner/session.rs`, `src/resolver/reference.rs`, `src/execution/action.rs`, `src/execution/workflow.rs`, `src/execution/engine.rs`):** Tracked `effective_live_app` / `effective_live_window` and `is_unrelated_non_vca_foreground` to prevent fallback typing into Chrome after failed Notepad writes; added `ActionKind::InspectOpenContext` for `"What's currently open?"` and `ReferenceKind::SummarizeActiveDocument` for `"Summarize this."`.
- **Stage B — Notepad Multi-Step Write, Save-As & Clean UIA Readback (`src/automation/windows/uia.rs`, `src/safety/policy.rs`, `src/execution/engine.rs`):** Separated document vs. fallback UIA snippets, skipped chrome containers/caption buttons/status-bar metadata IDs, added `QuarantinedText::as_readable_body()` for benign HTML entity decoding strictly on human display/TTS output (never LLM prompts or execution), hardened Save-As settle/verification (`VerifyFileSaved`), and preserved multi-window ambiguity refusal.
- **Stage C — Chrome Tabs, Navigation, Focus & Search Discovery (`extension/background.js`, `src/browser/targets.rs`, `src/browser/navigation.rs`, `src/browser/discovery.rs`, `src/interaction/browser_cdp.rs`, `src/interaction/resolver.rs`):** Allowed `about:blank` in `isInternalUrl`, focused target windows on `chrome.tabs.create` / `Target.activateTarget`, added `Page.bringToFront` before click, retried `Page.getNavigationHistory` after `Page.enable`, added `match_tabs_by_tokens`, treated `<input role="combobox">` / `<textarea role="combobox">` as editable, and included `"bar"` in edit/value token hints.
- **Stage D — Offline Windows SAPI 5 TTS & UWP App Support (`src/speech/tts.rs`, `src/speech/mod.rs`, `Cargo.toml`, `src/config/schema.rs`, `config/applications.example.toml`, `src/automation/platform.rs`, `src/automation/windows/window.rs`, `src/automation/readiness.rs`):** Added offline COM STA `WindowsSapiBackend` (`LocalTtsController`, `SPF_ASYNC | SPF_PURGEBEFORESPEAK | SPF_IS_NOT_XML`) with `ReadAloud` / `ControlReadAloud` and auto-stop on PTT/cancel/shutdown; registered Calculator and Windows Settings with shared `WindowQuery::matches_process_or_uwp_frame`.
- **Stage E — Pipeline Stage Clarity in Win32 GUI (`src/runtime/mod.rs`, `src/ui/win32_gui.rs`):** Added `RuntimeSnapshot::selected_target`, `pipeline_stage`, and `classify_failed_pipeline_stage`, rendered via `format_hero_status_line` / `format_pipeline_summary_line` to separate `STT OK` from downstream resolution, policy, timeout, or execution failures.
- **Stage F — Docs, UAT Checklist & 4 Pre-Commit Security-Audit Fixes (`docs/USER_ACCEPTANCE_TESTING.md`, `docs/TESTING_PROMPTS.md`, `src/execution/engine.rs`, `src/speech/tts.rs`, `tests/unified_integration_tests.rs`, `tests/windows_integration.rs`):**
  1. Added `ReadAloud` incognito guard.
  2. Added `is_active_tab_incognito` check in `extract_active_target_quarantined` and `(Incognito)`/`(InPrivate)` title redaction in `InspectOpenContext`.
  3. Updated `summarize_quarantined_content` to strip `vca_untrusted_data` markers and trailing injection instructions while keeping the clean prefix.
  4. Added explicit `drop(state)` before `CoUninitialize()` in `src/speech/tts.rs`.

### Exact Final Verification Results (Stages A–F)

- `cargo fmt --all -- --check`: **PASS (`0`)**
- `node --check extension\background.js`: **PASS (`0`)**
- `cargo clippy --all-targets -j 2 -- -D warnings`: **PASS (`0`, 0 warnings)**
- `cargo test -j 2 -- --test-threads=1`: **`495 passed, 0 failed, 17 ignored`** across `28` targets (`324` unit tests in `src/lib.rs`, all `17` ignored live tests in `tests/windows_integration.rs`)
- **Release build (`cargo build --release -j 2 --target-dir target/release_check`):** **PASS (`0`)**, built separately because installed `C:\Users\subha\AppData\Local\Programs\VCA\vca.exe` (PID `13612`) was running. Artifacts: `vca.exe` = `13,852,672` bytes, `vca_setup.exe` = `852,992` bytes.
- **Live Windows 11 Tests:**
  - `live_real_world_calculator_settings_and_sapi_tts`: **PASS (`1.69s`)** — `[LIVE TTS] SAPI 5 offline playback lifecycle verified (32 chars)`
  - `live_phase5_chrome_cdp_navigation_discovery_input_and_quarantine`: **PASS (`1.75s`)** — `Clicked 'Search button' at (319.4, 90.4)`, DOM `clicked:hello live cdp`
  - `live_cycle1_desktop_inspection_window_layout_and_runtime_cancel`: **PASS (`0.76s`)** — pure document snippets `["VCA is my personal desktop assistant.", "I am testing its ability to understand windows.", "This is a local test document."]`, zero status-bar noise
  - `live_cycle4_chrome_rich_fixture_spa_ambiguous_and_incognito_isolation`: **PASS (`2.27s`)**
  - `live_launch_wait_focus_type_and_close_notepad_and_open_folder`: **FAIL (`1.61s`, `tests/windows_integration.rs:119`)** — focus guard fired on 4 pre-existing Notepad windows, then follow-up `"Type the prompt"` did not return `ExecutionLifecycle::Failed`
  - `live_physical_ptt_to_transcript_workflow`: **Pending** (requires interactive human microphone + `Ctrl+Space` keypress)

### Remaining Manual Items
1. Run `live_physical_ptt_to_transcript_workflow` and the manual checklist in `docs/USER_ACCEPTANCE_TESTING.md` with human speech + `Ctrl+Space`.
2. Close installed `C:\Users\subha\AppData\Local\Programs\VCA\vca.exe` (PID `13612`) and update the installed binary from the verified release build (`target/release_check` / rebuild `target/release`).
3. Follow up on `live_launch_wait_focus_type_and_close_notepad_and_open_folder` failure at `tests/windows_integration.rs:119` (follow-up `"Type the prompt"` return lifecycle after multi-window focus guard).

---

## Next-Generation Assistant Intelligence, Features & Reliability
*Recorded: 2026-12-26 | Target Host: Windows 11 x64 MSVC | Branch: `main` (base commit `e56090b`)*

### Architecture & Features Added
- **Build Identity & Redacted Diagnostics (`build.rs`, `src/build_info.rs`, `src/lib.rs`, `src/ui/win32_gui.rs`, `src/ui/settings.rs`):** Embedded build metadata (version, commit hash, profile, build date) in the persistent GUI footer (Full & Compact modes) and Diagnostics dialog, added Compact/Expand GUI toggle, and added redacted diagnostics copy output.
- **Browser Tab & Scroll Productivity (`src/browser/{controller,discovery,navigation}.rs`, `extension/background.js`):** Added tab cycling (`Next tab` / `Previous tab`), numbered tab switching (`Switch to tab 3`, `Show open tabs`), close/reopen tab, scroll edge/distance/stop controls, and next-section reading.
- **Window Management, Multi-Monitor & Workspace Restore (`src/automation/platform.rs`, `src/automation/windows/{mod,window}.rs`):** Added minimize-all / show-desktop, window cycling (`Next window` / `Previous window`), multi-monitor window move, and previous workspace layout restoration.
- **Numbered Selection, Dictation Lifecycle & Editing (`src/conversation/{mod,context,dictation}.rs`, `src/intent/parser.rs`, `src/resolver/reference.rs`, `src/planner/{session,voice}.rs`):** Added active numbered selection lists (`Select 2`, `Show options again`, `Cancel selection`), literal dictation pause/resume/cancel, newline/paragraph breaks, and delete last word/sentence while keeping Dictation Mode strictly isolated from command parsing and local LLM reasoning.
- **Voice Controls, Response Styles & Privacy-First Clipboard History (`src/speech/tts.rs`, `src/config/{mod,preferences,schema}.rs`, `src/safety/policy.rs`, `config/default.toml`):** Added replay (`Say that again`), speech rate/volume/mute controls, response verbosity styles (`Brief`/`Conversational`/`Detailed`/`Silent`), in-memory clipboard history (disabled by default: `clipboard_history_enabled = false`) with uppercase/lowercase transforms, declarative allowlisted routines (`[routines.*]`, max 12 steps, no shell/script execution), action history/retry/undo, and the 34-entry built-in command catalog synchronized with `docs/COMMAND_REFERENCE.md`.

### Bug Fixes & Safety Hardening
- **Multi-window ambiguity clarification (`src/planner/session.rs`):** Tightened ambiguous window prompts to present numbered `NumberedSelectionList` options (`say 'select 1', 'select 2', etc. to choose which window`) and prevented context pollution after failed or ambiguous target actions.
- **Regression test alignment (`tests/nextgen_assistant_tests.rs`, `tests/phase3_integration_tests.rs`, `tests/phase4_integration_tests.rs`, `tests/speech_tests.rs`):** Added 12 end-to-end next-gen regression tests covering multi-window Notepad dictation rejection & numbered selection, selection expiration/cancel, failed-focus safety, deterministic offline commands, browser disconnect honesty, dictation pause/resume/edit isolation, TTS controls & styles, minimize-all/cycle/move-monitor/undo, routine validation & stop-on-failure, clipboard privacy defaults, history/retry/catalog, and build ID formatting. Updated `TaskHistoryStatus` in `phase3_integration_tests.rs` (plus `Focus Notepad.` recovery check), verified unverified-dictation refusal in `phase4_integration_tests.rs`, and isolated `err_platform` in `speech_tests.rs` so launching Antigravity does not create a second ambiguous window.

### Screenshot Root-Cause Diagnosis (Why 3 Errors Appeared in Live Testing)
- Installed `C:\Users\subha\AppData\Local\Programs\VCA\vca.exe` (PID `13612`) was built **2026-12-02 16:26:10** with `moonshine_variant = "base"` in `AppData\Roaming\VCA\config.toml` and `AppData\Local\Programs\VCA\config\local.toml`, and the native messaging manifest still points there.
- All 3 errors seen in live screenshots (`tabId` vs CDP `targetId` mismatch, `unknown application 'chatgpt'`, `unknown application 'charger_bt'`) were already fixed in repo code (`src/browser/transport.rs:476-520`, `src/intent/parser.rs:4035-4044, 6230-6255`, `src/reasoning/validator.rs:430-445`).

### Exact Final Verification Results (`2026-12-26`, branch `main`, base `e56090b`)
- `cargo fmt --all -- --check`: **PASS (`exit 0`)**
- `node --check extension\background.js`: **PASS (`exit 0`)**
- `cargo clippy --all-targets -j 2 -- -D warnings`: **PASS (`0 warnings`)**
- Full automated suite (`cargo test -j 2 -- --test-threads=1`): **531 passed; 0 failed; 17 ignored** across **29 targets** (`vca` lib `348/0/0`, `vca` bin `1/0/0`, `vca_setup` `3/0/0`, `nextgen_assistant_tests` `12/0/0`, `phase3_integration_tests` `18/0/0`, `phase4_integration_tests` `18/0/0`, `speech_tests` `11/0/0`, `windows_integration` `1/0/17`, `Doc-tests vca` `0/0/0`, all other targets green).
- **Live Windows 11 tests (sequential `--ignored --test-threads=1 --nocapture`):** **3 passed, 2 failed** (both failures strictly due to 6 open user Notepad windows triggering the multi-window ambiguity safety guard — NOT weakened or bypassed):
  - `live_real_world_calculator_settings_and_sapi_tts`: **PASS (`1.28s`)**
  - `live_phase5_chrome_cdp_navigation_discovery_input_and_quarantine`: **PASS (`1.66s`)**
  - `live_cycle4_chrome_rich_fixture_spa_ambiguous_and_incognito_isolation`: **PASS (`2.30s`)**
  - `live_launch_wait_focus_type_and_close_notepad_and_open_folder`: **FAIL (`2.28s`)** — 6 user Notepad windows open; guard refused blind dictation and listed numbered options (`EnumWindows p50=1.2327 ms / p95=3.919 ms`, `ShellExecuteExW 44.695 ms`).
  - `live_cycle1_desktop_inspection_window_layout_and_runtime_cancel`: **FAIL (`0.80s`)** — UIA `InspectText`, Win32 `SnapLeft`/`SnapRight`, `ReadClipboard`, and UIA STA cancel all passed; failed at `ManageWindow` due to the same 6 open Notepad windows.
- **Release build (`target/release_check`, built with running PID `13612` untouched):**
  - `target\release_check\release\vca.exe`: **14,391,808 bytes** (`26-12-2026 01:13:51`)
  - `target\release_check\release\vca_setup.exe`: **852,992 bytes** (`26-12-2026 01:12:29`)
- **Read-only `doctor` (`target\release_check\release\vca.exe`, `config/local.toml`):** Config valid, Audio Ready (`Headset (boAt Rockerz 518)`), Speech Ready (`Parakeet TDT 0.6B v3 (int8)`), Reasoning (`Ollama daemon stopped`, auto-start ready for `q35-2b-igpu:latest`), Chrome Bridge Connected (`manifest=true, hkcu_key=true`), 10 local models discovered, 0 downloads.

### Verified Benchmarks
- **`bench --iterations 50`:** warm parse `p50=0.0160 ms / p95=0.0171 ms`, context lookup `p50=0.0001 ms`, reference resolve `p50=0.0200 ms`, workflow plan `p50=0.0007 ms`, engine validate+dispatch `p50=0.792 ms / p95=1.161 ms`, Win32 `EnumWindows` `p50=0.784 ms / p95=1.077 ms`, memory `working_set=19.45 MB, private_bytes=3.26 MB`.
- **`unified-bench --iterations 50` (mock desktop/CDP):** UIA discovery `p50=0.0055 ms`, revalidation `p50=0.0035 ms`, InvokePattern `p50=0.1446 ms`, CDP discovery `p50=0.0300 ms`, CDP revalidation `p50=0.0253 ms`, CDP Click `p50=0.1547 ms`, cancellation `p50=0.0005 ms`, memory `18.32 MB -> 20.26 MB` WS.

### Pending Human Verification
1. Physical `Ctrl+Space` PTT manual UAT checklist (Phases 1–12 / Scenarios A–G in `docs/USER_ACCEPTANCE_TESTING.md`) run against `target\release_check\release\vca.exe`.
2. Re-run `live_launch_wait_focus_type_and_close_notepad_and_open_folder` and `live_cycle1_desktop_inspection_window_layout_and_runtime_cancel` with at most 1 Notepad window open.
3. Close the Dec 2 installed copy (PID `13612`) and update the installed binary & native messaging host path when ready.

---

## Post-Next-Gen Real-World Voice, UI, TTS & Bluetooth Fixes (`fe1e140..5c31a15`)
*Recorded: 2026-12-26 | Branch: `main` | Head: `5c31a15`*

### Commits & Engineering Changes
- **`fe1e140` — Real Local Ollama Summarization & Numbered Multi-Window Prompts:** Added `ReasoningProvider::summarize_text` (plain-text streaming Ollama inference without `format: "json"`), silent extraction during summarize flows (no raw window read-aloud), and numbered multi-window write clarification prompts.
- **`76617c7` — Win32 Scroll-Smear Fix:** Switched all 5 `WM_CTLCOLOR` handlers in `src/ui/win32_gui.rs` to `SetBkMode(hdc, OPAQUE)` to eliminate scrolling text smear inside `EDIT` controls.
- **`fb82aa1` — Embedded Windows 11 Edge WebView2 GUI:** Added `wry 0.58.2` desktop shell (`src/ui/{webview_gui.rs, ipc.rs}`, `assets/ui/{index.html,styles.css,app.js}`) with dark obsidian styling, compact mode, strict CSP (`default-src 'none'`), `32 KiB` typed JSON IPC (`#[serde(deny_unknown_fields)]`), and automatic fallback to Win32 GDI (`VCA_UI_BACKEND=gdi` / `--smoke-ms`).
- **`95d7c46` — Restored Floating Voice Overlay Pill:** Re-integrated the topmost non-activating `VcaVoiceOverlayPill` equalizer animation into the WebView2 UI host.
- **`b229141` — Natural Open-Window Summaries & Background Shell Filtering:** Updated `"What's currently open?"` to speak a concise natural summary, filtered background shell processes (`is_background_shell_window`), and routed summarize reasoning fallbacks through `summarize_text`.
- **`071d6d1` — British `"summarise"`, Async Spoken Feedback & Tray/Pill Restore:** Normalized British `"summarise"`, added deterministic `"summarize <app>"` fast path, moved spoken feedback & `StartListening` `tts.stop()` onto `tokio::task::spawn_blocking`, and wired single-click restore from tray icon (with balloon hint) & voice pill.
- **`58b2d9d` & `86301dc` — Opt-In Kokoro-82M INT8 ONNX & Bluetooth Hot-Plug Recovery:** Integrated local Kokoro-82M INT8 ONNX with pure-Rust MIT `misaki-rs` G2P (`src/speech/kokoro_tts.rs`, `FIRST_STREAM_CHUNK_CHARS = 65`), expanded `is_recoverable_cpal_error` for Bluetooth WASAPI transition HRESULTs (`0x88890008` `AUDCLNT_E_UNSUPPORTED_FORMAT`) with `120 ms` / `280 ms` retries, and added TTS default output auto-switch.
- **`4293b71` — Fast Windows 11 OneCore TTS Default, Idle Bluetooth Release & Window Reuse:** Because Kokoro-82M INT8 ran slower than real-time on Ryzen 5 4600G CPU (`RTF > 1.0`, causing 3–5 s pauses after full stops), added **Windows 11 OneCore TTS** (`src/speech/onecore_tts.rs`, `Windows.Media.SpeechSynthesis`, `Microsoft Mark` default — `105.8 ms` for `4.70s` audio) as the default backend while keeping Kokoro opt-in (`VCA_TTS_ENGINE=kokoro`) and SAPI 5 as fallback. Dropped `cpal` output streams immediately on `stop()` or after `150 ms` (OneCore) / `250 ms` (Kokoro) idle so dual-device multipoint Bluetooth headphones release back to phone audio. Reused existing open `antigravity`, `vscode`, `settings`, and `calculator` windows in `OpenApplication`, filtered desktop/taskbar/widget `explorer.exe` chrome, and added `"uh"`/`"um"`/`"umm"`/`"uhh"`/`"erm"` fillers + topic-first `"<app> ... summarize that"` parsing.
- **`5c31a15` — Stray STT Leading-Word Stripping:** Updated `strip_polite_prefixes` in `src/intent/parser.rs` to strip stray leading `"the "`/`"a "`/`"an "`/`"and "`/`"but "`/`"like "` only when immediately followed by polite/command verbs (`"can you"`, `"please"`, `"summarize"`, `"open"`, `"close"`, `"focus"`, `"read"`, `"what"`, etc.), plus embedded `"can you summarize "` / `"please summarize "` handling so `"The can you summarize the currently open notepad?"` resolves deterministically without invoking Ollama.

### Verification Results
- On `4293b71`: full suite **557 passed; 0 failed; 19 ignored** across **29 targets**.
- On `5c31a15`: `cargo fmt --all` clean, `cargo clippy --all-targets -j 2 -- -D warnings` clean (`0 warnings`), `cargo test -j 2 --lib intent::parser` **28 passed; 0 failed; 0 ignored**, release binary rebuilt at `target/release/vca.exe` (**35,875,328 bytes**, `26-12-2026 23:02:12`), and `--smoke-ms 1500` exited `0`.
- Reclaimed `85.6 GB` on `D:` by removing stale `target/debug` and `target/release_check` build caches.
- Note: Old Dec 2 installed copy at `C:\Users\subha\AppData\Local\Programs\VCA\vca.exe` remains referenced by Chrome's Native Messaging manifest until reinstalled.

---

## Frontend Redesign, Lock-Free Shared TTS & Live Reload Audit (`8d85bb3`)
*Recorded: 2026-12-27 | Branch: `main` | Head: `8d85bb3` (pushed to `origin/main`)*

### Root Causes Found & Fixed
- **Stale live `ReloadConfig`:** `src/ui/ipc.rs` and `src/ui/win32_gui.rs` saved `preferences.toml` and emitted `ReloadConfig`, which called `sync_runtime_preferences()` instead of `load_user_preferences(None)` — leaving `tts_rate`/`tts_volume`/`response_style` stale until restart, never rebinding global hotkeys, never refreshing `ApplicationRegistry`, and unconditionally shutting down + re-warming the LLM provider.
- **Settings safety gaps:** `SettingsDraft` only checked `!is_empty()` on hotkeys, wrote `config.toml` before validating folder pairs, and used `.unwrap_or_default()` on `applications.toml` (silently wiping corrupt files).
- **Audio/parser/HTTP fixes:** Dropped the overly broad `"os error"` match from `is_recoverable_cpal_error`, restricted `effective_summarize_norm` to utterance-start prefixes (no mid-sentence `split_once`), and reused a `OnceLock<reqwest::Client>` across `inspect_ollama_inventory` / `unload_ollama_model`.
- **TTS duplication & real-time mutex locking:** Extracted ~190 duplicated lines from `onecore_tts.rs` and `kokoro_tts.rs` into `src/speech/audio_output.rs` using lock-free SPSC `ringbuf::HeapRb<f32>`, `ProducerWake` (`AtomicBool` + `park_timeout`), zero `.unwrap()` in callbacks, and Catmull-Rom cubic Hermite resampling (`resample_cubic`). Promoted `tts_engine`/`tts_voice` to `UserPreferences` + `SettingsDraft` with `TtsVoiceInfo`, `list_available_voices()`, and `preview_voice()`.
- **IPC overhead, HiDPI bugs & WebView2 frontend redesign:** Extracted `src/ui/diagnostics.rs`, added `OutboundCache` delta sync (stopping per-event `preferences.toml` disk reads and static catalog/draft resends), fixed double `runtime.snapshot()`, added `scale_dip` + `WM_DPICHANGED`, `DWMWA_CAPTION_COLOR` / `DWMWA_TEXT_COLOR`, topmost compact mode, cached `OnceLock` HTML & pill backbuffer, tooltip-deduped tray updates, 4×4 supersampled premultiplied BGRA icon, native `IFileOpenDialog` browsing, and ~15 Hz `WM_VCA_MIC_LEVEL` RMS forwarding. Rebuilt `assets/ui/{index.html,styles.css,app.js}` as a matte dark zinc/charcoal 2-zone shell (nav rail + health popover, live 7-bar RMS equalizer, copy on every activity item, 7-section Settings w/ TTS preview, hotkey recorder, Browse pickers, aliases editor, shortcuts, `localStorage` history) and fixed double clipboard copy, stuck `awaitingSaveAck`, hardcoded `cancelBtn.disabled = false`, command pill rebuilds, and compact focus trapping.

### Exact Verification Results (`2026-12-27`)
- `cargo fmt --all -- --check`: **PASS (`0` diffs)**
- `node --check assets/ui/app.js`: **PASS (`exit 0`; `0` forbidden sinks, `0` external URLs, `0` stray hex outside `:root`)**
- `cargo clippy --all-targets -j 2 -- -D warnings`: **PASS (`0 warnings`)**
- `cargo test -j 2 -- --test-threads=1`: **582 passed; 0 failed; 19 ignored** across **28 test targets** (`397` lib + `1` main + `3` `vca_setup` + `181` across `25` integration test files; `0` doc-tests; `2` ignored in `src/lib.rs`, `17` opt-in live hardware/desktop tests in `tests/windows_integration.rs`). *(Corrected from `716bf7a` typo listing `586` across `24` targets; `557` at `4293b71` + `0` at `5c31a15` + `25` new tests in `8d85bb3` = `582`. Under default parallel execution, two timing-sensitive tests—`scenario_10_parse_resolve_and_plan_latency_is_well_under_5ms` and `phase7_model_offload_and_switch_updates_diagnostics`—can contend once before passing cleanly under `--test-threads=1`.)*
- `cargo build --release -j 2`: **PASS (`3m 33s`)**
- Live release checks: `vca.exe status` exited `0` (`Parakeet TDT 0.6B v3 (int8)` ready, Chrome Bridge connected, `10` models, `35.3 MB WS / 3.5 MB Private`), `vca.exe gui --smoke-ms 1200` (`GDI_EXIT=0`), `VCA_UI_BACKEND=webview2 vca.exe gui --smoke-ms 2500` (`WEBVIEW2_EXIT=0`), and manual live launch visually approved (`8d85bb3`).

### Remaining Follow-Ups
- Incremental modularization of `src/execution/engine.rs`, `src/intent/parser.rs`, and `src/main.rs`.
- Physical-keypress PTT manual QA (`live_physical_ptt_to_transcript_workflow`) and reinstalling over the Dec 2 `AppData\Local\Programs\VCA\vca.exe` copy when ready.
