# VCA User Acceptance Testing & Real-World Defect Log

*Stage F usability bug-fix cycle documentation | Target Host: Windows 11 x64 MSVC | Local-only voice & desktop assistant*

> **Final Verification Status:** Automated verification passed: `cargo fmt --all -- --check` (`0`), `node --check extension\background.js` (`0`), `cargo clippy --all-targets -j 2 -- -D warnings` (`0`, 0 warnings), and `cargo test -j 2 -- --test-threads=1` (**`495 passed, 0 failed, 17 ignored`** across `28` targets; `324` unit tests in `src/lib.rs`, all `17` ignored live tests in `tests/windows_integration.rs`). Release build succeeded separately in `target/release_check` (`vca.exe` = `13,852,672` bytes, `vca_setup.exe` = `852,992` bytes) because installed `C:\Users\subha\AppData\Local\Programs\VCA\vca.exe` (PID `13612`) was running. Live Windows 11 checks, pre-commit security-audit fixes, and pending manual operator checks are tracked separately and honestly below.

---

## Verification Evidence Snapshot (Strictly Classified)

| Verification Layer | Current Status | Details & Caveats |
|---|---|---|
| **Formatting, JS syntax & lint** | **PASS** | `cargo fmt --all -- --check` (`0`), `node --check extension\background.js` (`0`), `cargo clippy --all-targets -j 2 -- -D warnings` (`0`, 0 warnings). |
| **Automated unit & integration suite** | **PASS (`495 passed, 0 failed, 17 ignored`)** | `cargo test -j 2 -- --test-threads=1` across `28` targets (`324` unit tests in `src/lib.rs`, all `17` ignored live tests in `tests/windows_integration.rs`). Covers parser, resolver, context, safety policy, workflow, runtime snapshot, Win32 formatting helpers, browser CDP mocks, Chrome bridge, and TTS controller unit/mock tests. |
| **Release build (`target/release_check`)** | **PASS** | `cargo build --release -j 2 --target-dir target/release_check` (`0`), built separately because installed `C:\Users\subha\AppData\Local\Programs\VCA\vca.exe` PID `13612` was running. Artifacts: `vca.exe` = `13,852,672` bytes, `vca_setup.exe` = `852,992` bytes. |
| **Pre-commit security-audit fixes (4)** | **PASS** | 1. `ReadAloud` incognito guard. 2. `extract_active_target_quarantined` `is_active_tab_incognito` check + `InspectOpenContext` `(Incognito)`/`(InPrivate)` redaction. 3. `summarize_quarantined_content` stripping `vca_untrusted_data` markers & trailing injection instructions while keeping clean prefix. 4. Explicit `drop(state)` before `CoUninitialize()` in `src/speech/tts.rs`. |
| **Live Windows 11 — Calculator, Settings & SAPI 5 TTS** | **PASS (`1.69s`)** | `live_real_world_calculator_settings_and_sapi_tts` verified real UWP launch/focus/close for Calculator (`CalculatorApp.exe` / `ApplicationFrameWindow`) and Settings (`SystemSettings.exe`), plus offline COM STA SAPI 5 playback (`[LIVE TTS] SAPI 5 offline playback lifecycle verified (32 chars)`). |
| **Live Windows 11 — Chrome CDP Phase 5** | **PASS (`1.75s`)** | `live_phase5_chrome_cdp_navigation_discovery_input_and_quarantine`: `Clicked 'Search button' at (319.4, 90.4)`, DOM `clicked:hello live cdp`. |
| **Live Windows 11 — Cycle 1 desktop inspection** | **PASS (`0.76s`)** | `live_cycle1_desktop_inspection_window_layout_and_runtime_cancel`: pure document snippets `["VCA is my personal desktop assistant.", "I am testing its ability to understand windows.", "This is a local test document."]`, zero status-bar noise. |
| **Live Windows 11 — Cycle 4 Chrome rich SPA & incognito isolation** | **PASS (`2.27s`)** | `live_cycle4_chrome_rich_fixture_spa_ambiguous_and_incognito_isolation` passed end-to-end. |
| **Live Windows 11 — Notepad launch/wait/focus/type/close & open folder** | **FAIL (`1.61s`)** | `live_launch_wait_focus_type_and_close_notepad_and_open_folder` (`tests/windows_integration.rs:119`): focus guard fired on 4 pre-existing Notepad windows, then follow-up `"Type the prompt"` did not return `ExecutionLifecycle::Failed`. |
| **Manual Push-to-Talk (human speech + `Ctrl+Space`)** | **Pending** | `live_physical_ptt_to_transcript_workflow` (and the manual checklist below) requires interactive human microphone + `Ctrl+Space` keypress; not faked or automated. |

---

## First Real-World Testing Session — Defects and Reproduction Steps

### Defect 1 — P0: Wrong-Application Switch After Failed Dictation/Write Command

| Field | Detail |
|---|---|
| **Exact user phrase** | `"Write in it, hello, this is Vishay."` |
| **Starting application/window state** | Notepad is open/targeted as the active working app, while Google Chrome is also open or running in the background; a previous `"Write in it..."` attempt fails or loses focus. |
| **Actual behavior (before fix)** | After `"Write in it, hello, this is Vishay."` failed to resolve or execute on the intended editor, VCA fell back or routed focus onto Chrome instead of keeping task ownership anchored to the live foreground/target window (Notepad). Risk of typing user text into the wrong application. |
| **Expected behavior (after fix)** | VCA tracks the effective live application and window (`effective_live_app`, `effective_live_window`) and detects unrelated non-VCA foreground switches (`is_unrelated_non_vca_foreground`). When a write target fails or focus belongs to an unrelated app, VCA fails closed or asks for clarification — it **never** switches to Chrome or types text into the wrong app. |
| **Reproduction steps** | 1. Open both Chrome (e.g., on a blank or documentation tab) and Notepad.<br>2. Bring Notepad to the foreground and verify it is active.<br>3. Trigger `"Write in it, hello, this is Vishay."` via text or Push-to-Talk.<br>4. Also repeat after forcing a focus change or cancelling/failing a prior Notepad step and retrying `"Write in it, hello, this is Vishay."`.<br>5. Observe which window receives focus and text (or whether VCA stops/clarifies without switching apps). |
| **Test status** | Automated suite: **PASS (`495 passed, 0 failed, 17 ignored` across `28` targets)**.<br>Manual live cross-app PTT check: **Pending manual operator run**. |
| **Relevant subsystem** | `src/conversation/context.rs` (`effective_live_app`, `effective_live_window`, `is_unrelated_non_vca_foreground`), `src/intent/parser.rs`, `src/planner/session.rs`, `src/execution/engine.rs`, `src/execution/workflow.rs` |
| **Whether the fix is verified** | **Partially verified (automated suite passed: `495/0/17` across `28` targets; human PTT/live dual-window check pending).** Code guard is implemented; operator confirmation in Section 2B is required before marking closed for beta sign-off. |

---

### Defect 2 — P1: `"What's currently open?"` Asked Which App/Folder Instead of Inspecting Desktop Context

| Field | Detail |
|---|---|
| **Exact user phrase** | `"What's currently open?"` |
| **Starting application/window state** | One or more desktop applications are open (e.g., Notepad, Chrome, File Explorer, VCA GUI). |
| **Actual behavior (before fix)** | VCA misclassified the question as an incomplete open/target command and prompted the user to clarify *which* application or folder they meant, instead of reporting what is currently open on the desktop. |
| **Expected behavior (after fix)** | VCA parses `"What's currently open?"` deterministically as `ActionKind::InspectOpenContext` (allowed directly by `SafetyPolicy`), inspects open windows and active desktop context, and replies concisely with the open apps/active window without asking a clarifying question. |
| **Reproduction steps** | 1. Open Notepad and Chrome (plus optionally File Explorer).<br>2. With any normal window in focus (or from the VCA GUI), issue `"What's currently open?"`.<br>3. Verify VCA lists/summarizes currently open windows and active context instead of asking `"Which app or folder?"`. |
| **Test status** | Automated suite: **PASS (`495 passed, 0 failed, 17 ignored` across `28` targets)**.<br>Live Windows 11 desktop inspection (`live_cycle1_desktop_inspection_window_layout_and_runtime_cancel`): **PASS (`0.76s`)**.<br>Pre-commit security audit: `InspectOpenContext` redacts `(Incognito)`/`(InPrivate)` window titles.<br>Manual PTT check: **Pending manual operator run**. |
| **Relevant subsystem** | `src/execution/action.rs` (`ActionKind::InspectOpenContext`), `src/intent/parser.rs`, `src/safety/policy.rs` (`INSPECT_OPEN_CONTEXT`), `src/execution/engine.rs`, `src/execution/workflow.rs`, `src/runtime/mod.rs` |
| **Whether the fix is verified** | **Verified for desktop inspection mechanics (Cycle 1 live test passed in `0.76s`) and automated parser/policy coverage (`495/0/17` across `28` targets); pending manual operator PTT check of the exact spoken phrase.** |

---

### Defect 3 — P1: `"Summarize this."` Asked Which Text/Document While Notepad Had Content

| Field | Detail |
|---|---|
| **Exact user phrase** | `"Summarize this."` |
| **Starting application/window state** | Notepad is open with visible text content (e.g., a few lines of notes), and no prior web page or clipboard extraction was stored in session memory yet. |
| **Actual behavior (before fix)** | VCA only checked previously extracted session content and asked `"Which text or document would you like me to summarize?"` even though an active Notepad window with readable text was right in front of the user. |
| **Expected behavior (after fix)** | VCA resolves `"Summarize this."` via `ReferenceKind::SummarizeActiveDocument` when no prior extracted buffer exists, reads the active window's document text safely under `QuarantinedText`, and generates a grounded summary (or reports honestly if the active window has no readable text). |
| **Reproduction steps** | 1. Open a fresh VCA session (or click **Clear Task** in the VCA GUI so no prior extracted text exists).<br>2. Open Notepad and type or load 2–5 sentences of plain text.<br>3. Keep Notepad active/visible and say or type `"Summarize this."`.<br>4. Confirm VCA reads the Notepad text and returns a summary without asking which document to summarize. |
| **Test status** | Automated suite: **PASS (`495 passed, 0 failed, 17 ignored` across `28` targets)**.<br>Pre-commit security audit: `extract_active_target_quarantined` checks `is_active_tab_incognito`, and `summarize_quarantined_content` strips `vca_untrusted_data` markers and trailing injection instructions while preserving clean prefix text.<br>Manual live Notepad + PTT check: **Pending manual operator run**. |
| **Relevant subsystem** | `src/intent/parser.rs` (`ReferenceKind::SummarizeActiveDocument`), `src/resolver/reference.rs`, `src/planner/session.rs`, `src/execution/engine.rs` |
| **Whether the fix is verified** | **Partially verified (automated suite passed: `495/0/17` across `28` targets; live manual Notepad end-to-end check pending).** |

---

### Defect 4 — P1: `"Open another tab."` Asked Which Browser & Extension Blocked `about:blank`

| Field | Detail |
|---|---|
| **Exact user phrase** | `"Open another tab."` |
| **Starting application/window state** | Google Chrome is the active browser window with at least one tab open (including blank/new tabs on `about:blank`). |
| **Actual behavior (before fix)** | Two separate issues broke this flow:<br>1. When Chrome was already the active browser, VCA still asked the user which browser to use instead of targeting Chrome.<br>2. In `extension/background.js`, `isInternalUrl("about:blank")` treated `about:blank` as a restricted internal browser URL and blocked CDP attach/commands on blank tabs. |
| **Expected behavior (after fix)** | 1. `"Open another tab."` uses the active browser context (Chrome) without asking which browser.<br>2. `isInternalUrl(url)` in `extension/background.js` explicitly returns `false` for `normalized === "about:blank"`, allowing new/blank tabs to attach cleanly while continuing to block `chrome://`, `edge://`, and other privileged internal schemes.<br>3. Creating a tab sets `active: true` and calls `chrome.windows.update(created.windowId, { focused: true })` so the new tab is brought forward. |
| **Reproduction steps** | 1. Open Google Chrome with the VCA extension connected (ensure one tab is `about:blank` or a normal HTTP/HTTPS page).<br>2. Keep Chrome active and issue `"Open another tab."`.<br>3. Verify a new tab opens immediately in Chrome and gains focus without asking which browser.<br>4. Verify privileged URLs (e.g., `chrome://settings`) remain blocked by the extension. |
| **Test status** | Automated suite: **PASS (`495 passed, 0 failed, 17 ignored` across `28` targets)**.<br>Live Phase 5 Chrome CDP test (`live_phase5_chrome_cdp_navigation_discovery_input_and_quarantine`): **PASS (`1.75s`)**.<br>Note: Reload the unpacked extension in `chrome://extensions` before running manual checks so `extension/background.js` changes are active.<br>Manual PTT check: **Pending manual operator run**. |
| **Relevant subsystem** | `extension/background.js` (`isInternalUrl`, `handleSendCdpCommand` `chrome.tabs.create` + `chrome.windows.update`), `src/intent/parser.rs`, `src/planner/session.rs`, `src/browser/targets.rs`, `src/execution/engine.rs` |
| **Whether the fix is verified** | **Partially verified (automated suite passed: `495/0/17` across `28` targets + Phase 5 live Chrome CDP test passed in `1.75s`; manual extension-reloaded `"Open another tab."` check pending).** |

---

### Defect 5 — P1: Notepad Multi-Step Typing, Save-As Settle, Verification & Multi-Window Ambiguity

| Field | Detail |
|---|---|
| **Exact user phrase** | `"Write hello, this is Vishay."`<br>`"Write a second line saying VCA is my personal desktop assistant."`<br>`"Save it as VCA-test.txt in my VCA Testing folder."`<br>`"Write this in Notepad."` (with multiple Notepad windows open) |
| **Starting application/window state** | Single Notepad window open for the write/append/save flow; or multiple (2+) Notepad windows open for the ambiguity guard check. Target save folder: `VCA Testing`. |
| **Actual behavior (before fix)** | Multi-step Notepad workflows could lose context between writing line 1, appending line 2, and saving; Save-As dialog entry could race ahead before the dialog settled or mis-apply document UIA verification to the Save-As filename box; and ambiguous `"Write this in Notepad."` with multiple Notepad windows risked picking the wrong window instead of asking the user to clarify. |
| **Expected behavior (after fix)** | - Line 1 writes `"hello, this is Vishay."` into the active Notepad edit control and verifies via UIA post-typing readback.<br>- Line 2 appends a new line containing `"VCA is my personal desktop assistant."` without overwriting line 1.<br>- Save-As waits for the Save dialog to settle, enters `VCA-test.txt` in the `VCA Testing` folder (skipping document UIA equality checks on dialog filename boxes where `VerifyFileSaved` checks the actual file on disk), and confirms readability on disk.<br>- With 2+ Notepad windows open, `"Write this in Notepad."` triggers the multi-window ambiguity guard and stops cleanly asking which Notepad window to use. |
| **Reproduction steps** | 1. **Single-window flow:** Open one blank Notepad window.<br>2. Issue `"Write hello, this is Vishay."` and verify text appears in Notepad.<br>3. Issue `"Write a second line saying VCA is my personal desktop assistant."` and verify both lines exist.<br>4. Issue `"Save it as VCA-test.txt in my VCA Testing folder."` (create `VCA Testing` first if absent) and verify `VCA-test.txt` exists on disk with both lines.<br>5. **Multi-window ambiguity flow:** Open 2+ (e.g., 4) Notepad windows.<br>6. Issue `"Write this in Notepad."` and verify VCA pauses/clarifies instead of picking one window arbitrarily. |
| **Test status** | Automated suite: **PASS (`495 passed, 0 failed, 17 ignored` across `28` targets)**.<br>Live Windows 11 test (`live_launch_wait_focus_type_and_close_notepad_and_open_folder`): **FAIL (`1.61s`, `tests/windows_integration.rs:119`)** — focus guard fired on 4 pre-existing Notepad windows, then follow-up `"Type the prompt"` did not return `ExecutionLifecycle::Failed`.<br>Manual live write + append + Save-As file check via PTT: **Pending manual operator run**. |
| **Relevant subsystem** | `src/intent/parser.rs`, `src/planner/session.rs`, `src/execution/engine.rs` (Save-dialog settle, UIA post-typing verification, `VerifyFileSaved`), `src/automation/windows/uia.rs`, `src/conversation/context.rs` |
| **Whether the fix is verified** | **Partially verified (automated suite passed: `495/0/17` across `28` targets; focus guard triggered on 4 pre-existing Notepad windows, but `live_launch_wait_focus_type_and_close_notepad_and_open_folder` failed at `tests/windows_integration.rs:119` because follow-up `"Type the prompt"` did not return `ExecutionLifecycle::Failed`; full spoken write -> append -> save-to-folder flow pending manual operator run).** |

---

### Defect 6 — P1: Chrome Tab Matching, Back Navigation, Focus Wake & `role="combobox"` Search Bar Discovery

| Field | Detail |
|---|---|
| **Exact user phrase** | `"Go to the React documentation tab."`<br>`"Go back."`<br>`"Open another tab."`<br>`"Click the search bar."` |
| **Starting application/window state** | Google Chrome open with multiple tabs (including a React documentation tab and pages with `<input role="combobox">` search boxes, e.g., modern docs/search sites). |
| **Actual behavior (before fix)** | - `"Go to the React documentation tab."` failed to match multi-word/partial tab titles/URLs cleanly.<br>- `"Go back."` failed when `Page.getNavigationHistory` ran before the CDP `Page` domain was enabled on a newly attached tab.<br>- Tab activation/creation and CDP click did not reliably raise/focus the target Chrome window (`chrome.windows.update(..., { focused: true })` and `Page.bringToFront`).<br>- Modern search inputs marked `<input role="combobox">` / `<textarea role="combobox">` were not treated as editable targets during discovery, and `"bar"` was missing from `TargetKind::Edit` / `InteractionPattern::Value` keyword hints, causing `"Click the search bar."` to miss the search input. |
| **Expected behavior (after fix)** | - `match_tabs_by_tokens` matches tab titles/URLs by normalized token overlap while preserving ambiguity refusal if multiple tabs tie.<br>- `BrowserNavigator` enables the `Page` domain on attach and retries `Page.getNavigationHistory` once after `enable_page_domain` on `ProtocolError`.<br>- `extension/background.js` focuses the target Chrome window (`chrome.windows.update(..., { focused: true })`) on both `chrome.tabs.create` and `Target.activateTarget`.<br>- `click_backend_node` (`src/interaction/browser_cdp.rs`) sends `Page.bringToFront` before scrolling/clicking.<br>- `src/browser/discovery.rs` includes `role="combobox"` on `<input>` / `<textarea>` as editable, and `src/interaction/resolver.rs` includes `"bar"` in edit/value token matching. |
| **Reproduction steps** | 1. Reload the VCA extension in `chrome://extensions`.<br>2. Open Chrome with at least two tabs: one general page and one React docs tab (e.g., `react.dev`).<br>3. Issue `"Go to the React documentation tab."` and verify Chrome activates and focuses that tab.<br>4. Click a link on a page (or navigate to a second URL), then issue `"Go back."` and verify history navigates back.<br>5. Issue `"Open another tab."` and confirm a focused new tab opens.<br>6. Switch back to the docs page and issue `"Click the search bar."`; verify focus lands inside the search input/combobox. |
| **Test status** | Automated suite: **PASS (`495 passed, 0 failed, 17 ignored` across `28` targets)**.<br>Live Chrome CDP — Phase 5 (`live_phase5_chrome_cdp_navigation_discovery_input_and_quarantine`): **PASS (`1.75s`; `Clicked 'Search button' at (319.4, 90.4)`, DOM `clicked:hello live cdp`)**.<br>Live Chrome CDP — Cycle 4 (`live_cycle4_chrome_rich_fixture_spa_ambiguous_and_incognito_isolation`): **PASS (`2.27s`)**.<br>Manual PTT check on real Chrome tabs: **Pending manual operator run**. |
| **Relevant subsystem** | `src/browser/targets.rs` (`match_tabs_by_tokens`), `src/browser/navigation.rs` (`Page.enable` retry), `src/browser/discovery.rs` (`role="combobox"` editable check), `src/interaction/browser_cdp.rs` (`Page.bringToFront`), `src/interaction/resolver.rs` (`bar` token hint), `extension/background.js` (`chrome.windows.update(..., { focused: true })`) |
| **Whether the fix is verified** | **Partially verified (Phase 5 passed in `1.75s`, Cycle 4 passed in `2.27s`, automated suite passed `495/0/17` across `28` targets; manual multi-tab PTT checks pending).** |

---

### Defect 7 — P1: `"Read the active window."` Dumped UI Chrome Metadata, Status Bars, HTML Entities & `\r` Lines

| Field | Detail |
|---|---|
| **Exact user phrase** | `"Read the active window."` |
| **Starting application/window state** | Notepad (or another desktop window containing real document text plus title bar/caption buttons, menu bar, and status bar controls) is in the foreground. |
| **Actual behavior (before fix)** | UIA text extraction traversed into caption buttons (Minimize/Maximize/Close), UI chrome containers, status-bar/metadata IDs, emitted raw `\r`-delimited lines, and displayed escaped HTML entities (`&quot;`, `&#39;`, `&amp;`) directly to the user instead of clean document text. |
| **Expected behavior (after fix)** | - `src/automation/windows/uia.rs` separates document text (`doc_snippets`), general text (`text_snippets`), and fallback labels (`fallback_snippets`), skips UI chrome containers (`is_ui_chrome_container`), caption buttons (`is_caption_button_name`), and chrome metadata IDs (`is_ui_chrome_metadata_id`), and normalizes line breaks while keeping `[password field redacted]` safety intact.<br>- `QuarantinedText::as_readable_body()` (`src/safety/policy.rs`) reverses benign `&quot;`, `&#39;`, and `&amp;` entity escaping **only** for human presentation and offline TTS read-aloud — never for LLM prompts or execution — while keeping quarantine tag delimiters escaped. |
| **Reproduction steps** | 1. Open Notepad with multi-line text containing apostrophes, quotes, and an ampersand (e.g., `Vishay's "test" & notes`).<br>2. Issue `"Read the active window."`.<br>3. Inspect the returned text in the VCA GUI/response.<br>4. Confirm it contains the actual document text with normal punctuation and line breaks — no `Minimize`/`Maximize`/`Close` labels, no status-bar metadata, no `&#39;`/`&quot;`/`&amp;`, and no raw `\r` artifacts. |
| **Test status** | Automated suite: **PASS (`495 passed, 0 failed, 17 ignored` across `28` targets)**.<br>Live Cycle 1 (`live_cycle1_desktop_inspection_window_layout_and_runtime_cancel`): **PASS (`0.76s`)** — pure document snippets `["VCA is my personal desktop assistant.", "I am testing its ability to understand windows.", "This is a local test document."]`, zero status-bar noise.<br>Manual live Notepad + punctuation check: **Pending manual operator run**. |
| **Relevant subsystem** | `src/automation/windows/uia.rs` (`handle_inspect_text`, `is_ui_chrome_container`, `is_caption_button_name`, `is_ui_chrome_metadata_id`), `src/safety/policy.rs` (`QuarantinedText::as_readable_body`), `src/execution/engine.rs` |
| **Whether the fix is verified** | **Verified for live snippet extraction (Cycle 1 passed in `0.76s`) and automated suite (`495/0/17` across `28` targets); manual visual inspection of read-back output with quotes/apostrophes/`&` pending.** |

---

### Defect 8 — P1: No Audible Speech Output on Read-Aloud & Missing Playback Controls

| Field | Detail |
|---|---|
| **Exact user phrase** | `"Read this aloud."`<br>`"Pause reading."`<br>`"Continue reading."`<br>`"Stop reading."` |
| **Starting application/window state** | Readable content exists in the active window or session extracted text buffer; Windows 11 audio output device (speakers/headphones) is active and unmuted. |
| **Actual behavior (before fix)** | No local Windows speech synthesizer backend existed; read-aloud commands produced no audible spoken output and lacked working pause/resume/stop controls and automatic cut-off on Push-to-Talk, cancellation, or shutdown. |
| **Expected behavior (after fix)** | - `src/speech/tts.rs` provides an offline Windows SAPI 5 COM STA backend (`WindowsSapiBackend` behind `LocalTtsController`) invoking `ISpVoice` with `SPF_ASYNC \| SPF_PURGEBEFORESPEAK \| SPF_IS_NOT_XML` and text sanitization (`sanitize_for_speech`).<br>- `"Read this aloud."` speaks bounded sanitized text aloud (offline, no cloud TTS).<br>- `"Pause reading."`, `"Continue reading."`, and `"Stop reading."` execute `ActionKind::ControlReadAloud` cleanly.<br>- `src/runtime/mod.rs` automatically calls `tts.stop()` whenever Push-to-Talk starts, a task is cancelled, or the runtime shuts down so TTS never talks over the microphone. |
| **Reproduction steps** | 1. Ensure Windows speakers/headphones are on and unmuted.<br>2. Open Notepad with 3–5 sentences (enough to test mid-utterance controls).<br>3. Issue `"Read this aloud."` and confirm audible offline SAPI 5 speech starts.<br>4. While speaking, issue `"Pause reading."` (via text or UI control) and confirm speech pauses.<br>5. Issue `"Continue reading."` and confirm speech resumes.<br>6. Issue `"Stop reading."` and confirm speech halts immediately.<br>7. Start `"Read this aloud."` again, then press `Ctrl+Space` (PTT) or cancel — verify speech stops immediately before listening. |
| **Test status** | Automated suite: **PASS (`495 passed, 0 failed, 17 ignored` across `28` targets)**.<br>Live Windows 11 test (`live_real_world_calculator_settings_and_sapi_tts`): **PASS (`1.69s`; `[LIVE TTS] SAPI 5 offline playback lifecycle verified (32 chars)`)**.<br>Pre-commit security audit: added `ReadAloud` incognito guard and explicit `drop(state)` before `CoUninitialize()` in `src/speech/tts.rs`.<br>Manual human ear-check + PTT barge-in check: **Pending manual operator run**. |
| **Relevant subsystem** | `src/speech/tts.rs` (`LocalTtsController`, `WindowsSapiBackend`, `sanitize_for_speech`, `SPF_ASYNC \| SPF_PURGEBEFORESPEAK \| SPF_IS_NOT_XML`), `src/speech/mod.rs`, `src/execution/action.rs` (`ReadAloud`, `ControlReadAloud`), `src/execution/engine.rs`, `src/safety/policy.rs`, `src/runtime/mod.rs` (auto-stop hooks on PTT/cancel/shutdown) |
| **Whether the fix is verified** | **Verified via live Windows 11 SAPI 5 integration test (`live_real_world_calculator_settings_and_sapi_tts`, `PASS` in `1.69s`) and automated suite (`495/0/17` across `28` targets); pending manual operator confirmation of audio clarity, pause/resume timing, and PTT auto-stop.** |

---

### Defect 9 — P2: Calculator and Windows Settings Failed to Open / Close

| Field | Detail |
|---|---|
| **Exact user phrase** | `"Open Calculator."` / `"Close Calculator."`<br>`"Open Settings."` / `"Close Settings."` |
| **Starting application/window state** | Windows 11 desktop; Calculator and/or Windows Settings are closed (for open test) or open inside UWP `ApplicationFrameHost.exe` / `ApplicationFrameWindow` (for focus/close test). |
| **Actual behavior (before fix)** | Calculator and Settings were missing or incomplete in application schema/example config, and strict process-name matching failed to recognize UWP apps hosted inside `ApplicationFrameHost.exe` across `platform.rs`, `window.rs`, and `readiness.rs`, causing launch readiness timeouts or close/focus failures. |
| **Expected behavior (after fix)** | - `src/config/schema.rs` and `config/applications.example.toml` register `[applications.calculator]` (`calc.exe`, `CalculatorApp.exe`, `win32calc.exe`, title `"Calculator"`) and `[applications.settings]` (`ms-settings:`, `SystemSettings.exe`, title `"Settings"`).<br>- Shared helper `WindowQuery::matches_process_or_uwp_frame` is used consistently across `src/automation/platform.rs`, `src/automation/windows/window.rs` (`verify_process_identity`), and `src/automation/readiness.rs` (`matches_query_strict`) so both native and UWP-framed Calculator/Settings windows are matched accurately on wait, focus, and close. |
| **Reproduction steps** | 1. Ensure Calculator and Settings are closed.<br>2. Issue `"Open Calculator."` and verify Calculator launches and comes to focus.<br>3. Issue `"Close Calculator."` and verify Calculator closes.<br>4. Issue `"Open Settings."` and verify Windows Settings launches and comes to focus.<br>5. Issue `"Close Settings."` and verify Windows Settings closes. |
| **Test status** | Automated suite: **PASS (`495 passed, 0 failed, 17 ignored` across `28` targets)**.<br>Live Windows 11 test (`live_real_world_calculator_settings_and_sapi_tts`): **PASS (`1.69s`)**.<br>Manual spoken PTT check: **Pending manual operator run**. |
| **Relevant subsystem** | `src/config/schema.rs`, `config/applications.example.toml`, `src/automation/platform.rs` (`WindowQuery::matches_process_or_uwp_frame`), `src/automation/windows/window.rs`, `src/automation/readiness.rs` |
| **Whether the fix is verified** | **Verified via live Windows 11 integration test (`live_real_world_calculator_settings_and_sapi_tts`, `PASS` in `1.69s`) and automated suite (`495/0/17` across `28` targets); pending manual operator PTT check.** |

---

### Defect 10 — Cross-Cutting: Confusing Recognized Speech Transcript With Execution/Target Failure

| Field | Detail |
|---|---|
| **Exact user phrase** | Any spoken/typed command that succeeds in STT but fails during intent/target resolution, `SafetyPolicy`, timeout, or execution (e.g., `"Open Calculator."` when target fails, or an ambiguous command). |
| **Starting application/window state** | VCA Win32 native GUI open during voice or text command execution. |
| **Actual behavior (before fix)** | The Win32 GUI status area did not clearly separate *"did speech recognition succeed?"*, *"which target was selected?"*, and *"which pipeline stage actually failed?"*, making users think VCA misheard them when the real failure happened later in intent resolution, policy gating, timeout, or UI execution. |
| **Expected behavior (after fix)** | - `RuntimeSnapshot` exposes `selected_target` and `pipeline_stage` (e.g., `"Listening for speech"`, `"Recognizing speech"`, `"STT OK -> Clarification Needed"`, `"STT OK -> Intent OK -> SafetyPolicy Blocked"`, `"STT OK -> Intent OK -> Timed Out"`, `"STT OK -> Intent/Target Resolution Failed"`, `"STT OK -> Intent OK -> Action Execution Failed"` via `classify_failed_pipeline_stage`).<br>- `src/ui/win32_gui.rs` renders both through `format_hero_status_line` and `format_pipeline_summary_line`, clearly showing when `STT OK` succeeded and isolating the exact failing stage and selected target. |
| **Reproduction steps** | 1. Open the VCA native GUI.<br>2. Trigger a valid command that succeeds (e.g., `"Open Calculator."`) and confirm the hero/pipeline summary shows target + completed stage.<br>3. Trigger a blocked command (e.g., `"Run powershell to list files"`) and verify status reads `STT OK -> Intent OK -> SafetyPolicy Blocked` rather than implying speech failed.<br>4. Trigger an ambiguous command (e.g., `"Write this in Notepad."` with 2+ Notepad windows open) and verify status shows `STT OK -> Clarification Needed`.<br>5. Trigger a target/execution failure and verify `selected_target` and exact failing stage (`Intent/Target Resolution Failed` or `Action Execution Failed`) are displayed distinctly from the transcript. |
| **Test status** | Automated suite: **PASS (`495 passed, 0 failed, 17 ignored` across `28` targets)**.<br>Manual visual verification in live Win32 GUI: **Pending manual operator run**. |
| **Relevant subsystem** | `src/runtime/mod.rs` (`RuntimeSnapshot::selected_target`, `RuntimeSnapshot::pipeline_stage`, `classify_failed_pipeline_stage`), `src/ui/win32_gui.rs` (`format_hero_status_line`, `format_pipeline_summary_line`) |
| **Whether the fix is verified** | **Partially verified (automated suite passed: `495/0/17` across `28` targets; manual visual inspection of live Win32 GUI pending).** |

---

## Manual Push-to-Talk & Text Acceptance Checklist

This checklist is written so you can run a repeatable, end-to-end human acceptance pass **without reading source code**. Record **Pass / Fail / Notes** for each row.

### Pre-Flight Setup (2 minutes)

- [ ] Launch VCA using the **fresh repo release build** (`.\target\release_check\release\vca.exe --config config/local.toml gui`), **not** the older Dec 2 installed copy (`C:\Users\subha\AppData\Local\Programs\VCA\vca.exe`, PID `13612`, built `2026-12-02 16:26:10` with `moonshine_variant = "base"`).
- [ ] Check the top service health chips in the VCA GUI: **Mic**, **Speech ONNX**, **Ollama**, and **Chrome** (note any intentionally disabled optional services).
- [ ] Reload the unpacked VCA extension in `chrome://extensions` so the `about:blank` and window-focus updates in `extension/background.js` are loaded.
- [ ] Confirm speakers/headphones are on and unmuted for the read-aloud checks.
- [ ] Create an empty folder named `VCA Testing` (on Desktop or Documents, matching your registered folder config if applicable) for the Notepad save test.
- [ ] Run each flow below using **Text input** first (if isolating logic) or directly with **Push-to-Talk (`Ctrl+Space`)** to validate the full voice experience.

### A. Error-Stage Clarity & Desktop Inspection

| # | Action / Exact Phrase | Starting State | What You Should See | Result |
|---|---|---|---|---|
| A1 | `"What's currently open?"` | Notepad + Chrome open | Lists/summarizes open apps & active window. Does **not** ask `"Which app or folder?"`. | [ ] Pass / [ ] Fail |
| A2 | `"Run powershell to list files"` | VCA GUI visible | Blocked safely. GUI summary clearly distinguishes **`STT OK`** from **`SafetyPolicy Blocked`**. | [ ] Pass / [ ] Fail |
| A3 | Deliberately trigger an impossible/ambiguous target (e.g., `"Click the nonexistent purple button"` or `"Write this in Notepad."` with 2+ Notepads open) | VCA GUI visible | GUI shows your exact recognized transcript, the selected target (or `None`), and **`Clarification Needed`** or **`Action Execution Failed`** / **`Intent/Target Resolution Failed`** — never suggesting STT failed. | [ ] Pass / [ ] Fail |

### B. Notepad Typing, Append, Save, Wrong-App Guard & Multi-Window Ambiguity

| # | Action / Exact Phrase | Starting State | What You Should See | Result |
|---|---|---|---|---|
| B1 | `"Write in it, hello, this is Vishay."` | Chrome **and** Notepad open; Notepad active (also test once after a failed attempt) | Text goes into Notepad — or VCA stops/asks for clarification. VCA **never** switches focus onto Chrome or types into Chrome. | [ ] Pass / [ ] Fail |
| B2 | `"Write hello, this is Vishay."` | 1 blank Notepad window open | Exact text appears in Notepad. | [ ] Pass / [ ] Fail |
| B3 | `"Write a second line saying VCA is my personal desktop assistant."` | Same Notepad window with line 1 | Line 1 stays intact; line 2 is added beneath it. | [ ] Pass / [ ] Fail |
| B4 | `"Save it as VCA-test.txt in my VCA Testing folder."` | Same Notepad window; `VCA Testing` folder exists | Save dialog settles, file saves as `VCA-test.txt`, and opening the file on disk shows **both lines**. | [ ] Pass / [ ] Fail |
| B5 | `"Write this in Notepad."` | **2 or more** Notepad windows open | VCA triggers the ambiguity guard and asks which Notepad window to use. It does **not** type into a random window. | [ ] Pass / [ ] Fail |
| B6 | `"Read the active window."` | Notepad with `Vishay's "test" & notes` on multiple lines | Returns clean document text with normal quotes/apostrophes/`&` and clean line breaks. No `Minimize`/`Maximize`/`Close`, no status-bar metadata, no `&quot;`/`&#39;`/`&amp;`, no raw `\r`. | [ ] Pass / [ ] Fail |
| B7 | `"Summarize this."` | Click **Clear Task** first; Notepad active with 3–5 sentences | Reads active Notepad content and produces a summary instead of asking `"Which text or document?"`. | [ ] Pass / [ ] Fail |

### C. Chrome Tabs, Navigation, Search Bar & Incognito Isolation

| # | Action / Exact Phrase | Starting State | What You Should See | Result |
|---|---|---|---|---|
| C1 | `"Open another tab."` | Chrome active (even if current tab is `about:blank`) | Opens a new **focused** tab in Chrome immediately. Does **not** ask which browser. | [ ] Pass / [ ] Fail |
| C2 | `"Go to the React documentation tab."` | Chrome has 2+ tabs including a React docs tab (e.g., `react.dev`) | Activates and brings forward the React docs tab (not a wrong tab). | [ ] Pass / [ ] Fail |
| C3 | Click a link on the React docs tab, then `"Go back."` | On second page in Chrome history | Navigates back to the previous page cleanly without hanging or erroring. | [ ] Pass / [ ] Fail |
| C4 | `"Click the search bar."` | On a docs/search page with an `<input role="combobox">` search bar (no occluding window covering Chrome) | Focus lands inside the search bar/combobox ready for typing. *(Live Cycle 4 automated test passed in `2.27s` when un-occluded.)* | [ ] Pass / [ ] Fail |
| C5 | `"Open incognito and go to github.com"` | Normal Chrome open with your regular tabs | Opens a separate **Incognito** window and loads `github.com` there; your normal tabs stay untouched. | [ ] Pass / [ ] Fail |
| C6 | `"Open incognito and go to ChatGPT and ask hi"` | **Allow in Incognito** is **OFF** in `chrome://extensions` | Opens ChatGPT in incognito, then **stops** with an `"Allow in Incognito"` notice — never types into or reads your normal Chrome tabs. | [ ] Pass / [ ] Fail |
| C7 | Check Privacy readout in VCA GUI (or run `vca privacy`) | After C5/C6 | Incognito page content never leaks into normal session extracted content / subsequent `"Summarize this."`. | [ ] Pass / [ ] Fail |

### D. Read-Aloud Speech Output & Playback Controls (Offline SAPI 5)

| # | Action / Exact Phrase | Starting State | What You Should See / Hear | Result |
|---|---|---|---|---|
| D1 | `"Read this aloud."` | Notepad active with 3–5 sentences; audio unmuted | Audible offline Windows SAPI 5 voice begins reading the clean document text (no HTML entity names spoken like `"ampersand quote"`). | [ ] Pass / [ ] Fail |
| D2 | `"Pause reading."` | While D1 is speaking | Speech pauses cleanly mid-passage. | [ ] Pass / [ ] Fail |
| D3 | `"Continue reading."` | While D2 is paused | Speech resumes from where it paused. | [ ] Pass / [ ] Fail |
| D4 | `"Stop reading."` | While D3 is speaking | Speech stops immediately. | [ ] Pass / [ ] Fail |
| D5 | Start `"Read this aloud."`, then press **`Ctrl+Space` (PTT)** mid-sentence | While speaking | Speech stops immediately **before** the microphone begins listening — VCA never transcribes its own voice. | [ ] Pass / [ ] Fail |

### E. Calculator & Windows Settings (UWP Launch & Close)

| # | Action / Exact Phrase | Starting State | What You Should See | Result |
|---|---|---|---|---|
| E1 | `"Open Calculator."` | Calculator closed | Calculator launches and comes to focus cleanly (no timeout). | [ ] Pass / [ ] Fail |
| E2 | `"Close Calculator."` | Calculator open | Calculator closes cleanly. | [ ] Pass / [ ] Fail |
| E3 | `"Open Settings."` | Windows Settings closed | Windows Settings launches and comes to focus cleanly. | [ ] Pass / [ ] Fail |
| E4 | `"Close Settings."` | Windows Settings open | Windows Settings closes cleanly. | [ ] Pass / [ ] Fail |

### F. Cancellation & Recovery

| # | Action / Exact Phrase | Starting State | What You Should See | Result |
|---|---|---|---|---|
| F1 | Start a multi-step command or read-aloud, then say `"Stop."` or click **Cancel** | Action/TTS in progress | Cancels promptly, stops any active TTS, and returns VCA to Idle without crashing or leaving dangling focus changes. | [ ] Pass / [ ] Fail |
| F2 | Open Notepad with unsaved text, trigger `"Close Notepad"`, then say `"Click Cancel"` (modal dialog) | Save/Don't Save/Cancel dialog visible | Dismisses the dialog cleanly and keeps Notepad open with your text intact. | [ ] Pass / [ ] Fail |
| F3 | Click **Clear Task** and **Clear Chat** in the VCA GUI | After running several steps above | Clears transient task/conversation history cleanly without deleting saved `preferences.toml` settings. | [ ] Pass / [ ] Fail |

### G. Optional Interactive Hardware Verification Command

Run this once manually in PowerShell when you are ready to verify physical `Ctrl+Space` Push-to-Talk end-to-end with your microphone (press `Ctrl+Space` and speak within 10 seconds):

```powershell
cargo test -j 2 --test windows_integration live_physical_ptt_to_transcript_workflow -- --ignored --nocapture
```

---

## Next-Generation Assistant Manual UAT Checklist (Phases 1–12 / Scenarios A–G)

*Covers all next-generation productivity, navigation, dictation, voice style, privacy-first clipboard history, declarative routines, history/undo, compact GUI, build ID, and redacted diagnostics features.*

> **Important (Fresh Build Required for Manual UAT):** Run manual UAT against the fresh repo build (`target\release_check\release\vca.exe --config config/local.toml gui`), **not** the installed `C:\Users\subha\AppData\Local\Programs\VCA\vca.exe` (PID `13612`, built **2026-12-02 16:26:10** with `moonshine_variant = "base"` in `AppData\Roaming\VCA\config.toml` and `AppData\Local\Programs\VCA\config\local.toml`, where the native messaging manifest still points). The 3 errors seen in live screenshots (`tabId` vs CDP `targetId` mismatch, `unknown application 'chatgpt'`, `unknown application 'charger_bt'`) were already fixed in repo code (`src/browser/transport.rs:476-520`, `src/intent/parser.rs:4035-4044, 6230-6255`, `src/reasoning/validator.rs:430-445`).

**Verified Next-Gen Release Results (`2026-12-26`, branch `main`, base `e56090b`):**
- `cargo fmt --all -- --check`: **PASS (`exit 0`)** | `node --check extension\background.js`: **PASS (`exit 0`)** | `cargo clippy --all-targets -j 2 -- -D warnings`: **PASS (`0 warnings`)**
- Full automated suite (`cargo test -j 2 -- --test-threads=1`): **531 passed; 0 failed; 17 ignored** across **29 targets** (`vca` lib `348/0/0`, `vca` bin `1/0/0`, `vca_setup` `3/0/0`, `nextgen_assistant_tests` `12/0/0`, `phase3_integration_tests` `18/0/0`, `phase4_integration_tests` `18/0/0`, `speech_tests` `11/0/0`, `windows_integration` `1/0/17`, `Doc-tests vca` `0/0/0`, all other targets green).
- Live Windows 11 tests (sequential `--ignored --test-threads=1 --nocapture`): **3 passed, 2 failed** (both failures strictly due to 6 open user Notepad windows triggering the multi-window ambiguity safety guard — NOT weakened or bypassed):
  - `live_real_world_calculator_settings_and_sapi_tts`: **PASS (`1.28s`)**
  - `live_phase5_chrome_cdp_navigation_discovery_input_and_quarantine`: **PASS (`1.66s`)**
  - `live_cycle4_chrome_rich_fixture_spa_ambiguous_and_incognito_isolation`: **PASS (`2.30s`)**
  - `live_launch_wait_focus_type_and_close_notepad_and_open_folder`: **FAIL (`2.28s`)** — 6 user Notepad windows open; guard refused blind dictation and listed numbered options (`EnumWindows p50=1.2327 ms / p95=3.919 ms`, `ShellExecuteExW 44.695 ms`).
  - `live_cycle1_desktop_inspection_window_layout_and_runtime_cancel`: **FAIL (`0.80s`)** — UIA `InspectText`, Win32 `SnapLeft`/`SnapRight`, `ReadClipboard`, and UIA STA cancel all passed; failed at `ManageWindow` due to the same 6 open Notepad windows.
- Release build (`target/release_check`, built with PID `13612` untouched): `vca.exe` = **14,391,808 bytes** (`26-12-2026 01:13:51`), `vca_setup.exe` = **852,992 bytes** (`26-12-2026 01:12:29`).
- Read-only `doctor` (`target\release_check\release\vca.exe`, `config/local.toml`): Config valid, Audio Ready (`Headset (boAt Rockerz 518)`), Speech Ready (`Parakeet TDT 0.6B v3 (int8)`), Reasoning (`Ollama daemon stopped`, auto-start ready for `q35-2b-igpu:latest`), Chrome Bridge Connected (`manifest=true, hkcu_key=true`), 10 local models discovered, 0 downloads.
- Pending human verification: Physical `Ctrl+Space` PTT manual UAT checklist below (Phases 1–12 / Scenarios A–G) and re-running the 2 Notepad live tests with at most 1 Notepad window open.

*See [COMMAND_REFERENCE.md](file:///d:/SIDE%20PROJECTS/VCA/docs/COMMAND_REFERENCE.md) for the full catalog synchronized directly with `crate::intent::parser::built_in_command_catalog()`.*

### GUI Controls, Build Identity & Redacted Diagnostics Checks

| # | Feature / Action | Starting State | Expected Result | Result |
|---|---|---|---|---|
| U1 | **Build ID verification (Full & Compact modes + Setup dialog)** | Launch VCA GUI | Persistent footer displays `Build: v<version> (<git_commit>, <profile>, <YYYY-MM-DD>)` in both Full mode and Compact mode, and matches the `Build:` line inside **Diagnostics** (`VCA — System Diagnostics & Setup`). | [ ] Pass / [ ] Fail |
| U2 | **Compact GUI mode toggle** | VCA GUI in Full mode | Click **Compact**: window shrinks to compact assistant height (`222` px client area), button label flips to **Expand**, readiness chips/lower panels hide cleanly, while the hero spotlight card and persistent `Build:` footer remain visible and readable. Click **Expand** to restore full window height cleanly. | [ ] Pass / [ ] Fail |
| U3 | **Copy Diagnostics (Redacted)** | After running at least 1 voice/text command (and optionally copying text or opening a page) | Open **Diagnostics** and click **Copy Diagnostics**. Paste into a scratchpad and verify it contains `Build:`, component readiness (`Mic`, `STT`, `Reasoning`, `Chrome Bridge`, `TTS`, `Registry`), timing stats, privacy flags, recent activity phases, and error categories — and contains **NO** dictated transcripts, clipboard contents, credentials, URLs, window titles, or page bodies. | [ ] Pass / [ ] Fail |

### Complete New Voice Command Matrix & Expected Results

| Category | Exact Voice Command(s) | Expected Result | Result |
|---|---|---|---|
| **Browser** | `"Next tab"` / `"Previous tab"` | Cycles forward or backward through open tabs in the active browser. | [ ] Pass / [ ] Fail |
| **Browser** | `"Switch to tab 3"` | Activates tab #3 (1-based index) directly. | [ ] Pass / [ ] Fail |
| **Browser** | `"Show open tabs"` | Lists open browser tabs as a numbered selection list. | [ ] Pass / [ ] Fail |
| **Browser** | `"Close tab"` | Closes the active browser tab. | [ ] Pass / [ ] Fail |
| **Browser** | `"Reopen last closed tab"` | Restores the most recently closed browser tab. | [ ] Pass / [ ] Fail |
| **Browser** | `"Go to the top"` / `"Go to the bottom"` | Scrolls the current web page to the top or bottom edge. | [ ] Pass / [ ] Fail |
| **Browser** | `"Scroll a little"` / `"Scroll further"` / `"Stop scrolling"` | Adjusts scroll distance or halts continuous scrolling cleanly. | [ ] Pass / [ ] Fail |
| **Browser** | `"Read the next section"` | Advances to and reads the next section of the active page or document. | [ ] Pass / [ ] Fail |
| **Windows** | `"Minimize all"` / `"Show desktop"` | Minimizes all open windows to reveal the desktop. | [ ] Pass / [ ] Fail |
| **Windows** | `"Next window"` / `"Previous window"` | Cycles focus between open desktop windows. | [ ] Pass / [ ] Fail |
| **Windows** | `"Move window to the left/right/next monitor"` | Moves the active or named window to the requested display (or reports clearly on single-monitor setups). | [ ] Pass / [ ] Fail |
| **Windows** | `"Restore the previous workspace"` | Restores the last saved window layout snapshot. | [ ] Pass / [ ] Fail |
| **Selection** | `"Select 2"` / `"Option two"` / `"Switch to 3"` / `"Open the first one"` | Picks the corresponding item from the active numbered selection list. | [ ] Pass / [ ] Fail |
| **Selection** | `"Show options again"` / `"Cancel selection"` | Repeats or dismisses the active numbered selection list. | [ ] Pass / [ ] Fail |
| **Dictation** | `"Start dictation"` / `"Stop dictation"` / `"Cancel dictation"` | Enters literal dictation mode, exits cleanly (also via `Escape`), or cancels dictation. | [ ] Pass / [ ] Fail |
| **Dictation** | `"Pause dictation"` / `"Resume dictation"` | Temporarily pauses or resumes accepting dictated text without leaving dictation mode. | [ ] Pass / [ ] Fail |
| **Dictation** | `"New line"` / `"New paragraph"` | Inserts a line break or blank-line paragraph break while dictating. | [ ] Pass / [ ] Fail |
| **Dictation** | `"Delete last word"` / `"Delete last sentence"` | Removes only the most recently dictated word or sentence. | [ ] Pass / [ ] Fail |
| **Voice** | `"Say that again"` / `"Repeat response"` | Replays the last spoken assistant response. | [ ] Pass / [ ] Fail |
| **Voice** | `"Speak slower"` / `"Speak faster"` | Decreases or increases local TTS playback speed. | [ ] Pass / [ ] Fail |
| **Voice** | `"Volume up"` / `"Volume down"` | Increases or decreases assistant voice volume. | [ ] Pass / [ ] Fail |
| **Voice** | `"Mute responses"` / `"Unmute responses"` | Silences or re-enables spoken responses (also test `"Silent mode"`). | [ ] Pass / [ ] Fail |
| **Voice** | `"Brief mode"` / `"Conversational mode"` / `"Detailed mode"` | Switches assistant response verbosity style (also `"Set response style to silent"`). | [ ] Pass / [ ] Fail |
| **Clipboard** | `"Show clipboard history"` | When disabled (default): explains `clipboard_history_enabled` must be enabled first. When enabled: lists recent in-memory items. | [ ] Pass / [ ] Fail |
| **Clipboard** | `"Paste item 2"` | Pastes item #2 from in-memory clipboard history into the active text target (when enabled). | [ ] Pass / [ ] Fail |
| **Clipboard** | `"Clear clipboard history"` | Erases all in-memory clipboard history entries. | [ ] Pass / [ ] Fail |
| **Clipboard** | `"Convert clipboard text to uppercase"` / `"Convert clipboard text to lowercase"` | Transforms current clipboard text casing in place without leaking contents to logs/diagnostics. | [ ] Pass / [ ] Fail |
| **Routines** | `"List routines"` | Lists all configured declarative routines (or notes none are configured yet). | [ ] Pass / [ ] Fail |
| **Routines** | `"Show routine steps for <name>"` | Previews the allowlisted steps of `<name>` without executing them. | [ ] Pass / [ ] Fail |
| **Routines** | `"Start routine <name>"` / `"Start <name> workspace"` | Runs each validated step of `<name>` sequentially and reports status. | [ ] Pass / [ ] Fail |
| **History & Control** | `"What happened"` / `"Last action status"` | Summarizes the most recent attempted action and outcome. | [ ] Pass / [ ] Fail |
| **History & Control** | `"Retry that"` / `"Try again"` | Safely retries the most recent failed action. | [ ] Pass / [ ] Fail |
| **History & Control** | `"Undo last action"` | Reverts the last reversible focus, layout, or tab change. | [ ] Pass / [ ] Fail |
| **History & Control** | `"What can I say"` / `"Show <category> commands"` | Displays the full built-in command catalog or filters by category (`browser`, `windows`, `dictation`, `clipboard`, `routines`, `voice`, etc.). | [ ] Pass / [ ] Fail |

### End-to-End Scenarios A–G

#### Scenario A — Browser Tab Cycling, Scroll Edges & Section Reading
- **Setup:** Chrome open with 3+ tabs including a long documentation page (e.g., Rust Book or React docs) and VCA extension connected.
- **Steps:**
  1. `"Show open tabs"` -> confirm numbered list matches open tabs.
  2. `"Switch to tab 3"` -> verify tab 3 becomes active and focused.
  3. `"Previous tab"` then `"Next tab"` -> verify cycling works in both directions.
  4. `"Go to the bottom"`, then `"Go to the top"`, then `"Scroll further"`, `"Scroll a little"`, `"Stop scrolling"` -> verify smooth scrolling and clean stop.
  5. `"Read the next section"` -> verify section advances cleanly.
  6. `"Close tab"`, then `"Reopen last closed tab"` -> verify closed tab is restored.
- **Result:** [ ] Pass / [ ] Fail | Notes:

#### Scenario B — Desktop Windows, Multi-Monitor Move & Workspace Restore
- **Setup:** At least 2 desktop windows open (e.g., Notepad + Chrome); optional 2nd monitor for move test.
- **Steps:**
  1. `"Next window"` / `"Previous window"` -> verify focus cycles cleanly between windows.
  2. `"Minimize all"` / `"Show desktop"` -> verify desktop is revealed.
  3. `"Restore the previous workspace"` -> verify previous layout/windows return cleanly.
  4. *(Multi-monitor only)* `"Move window to the right monitor"` then `"Move window to the left monitor"` (or `"Move window to the next monitor"`) -> verify window moves cleanly between displays. On single-monitor setups, verify VCA reports gracefully instead of crashing.
- **Result:** [ ] Pass / [ ] Fail | Notes:

#### Scenario C — Numbered Selection Disambiguation & Cancellation
- **Setup:** Open 3+ Chrome tabs (or trigger any numbered option list).
- **Steps:**
  1. `"Show open tabs"` -> numbered list appears.
  2. `"Show options again"` -> same numbered options repeat clearly.
  3. `"Select 2"` (also test `"Option two"`, `"Switch to 3"`, `"Open the first one"` on subsequent runs) -> selects the exact numbered item.
  4. Repeat step 1, then `"Cancel selection"` -> dismisses active selection list without changing windows/tabs.
- **Result:** [ ] Pass / [ ] Fail | Notes:

#### Scenario D — Literal Dictation Lifecycle & Editing Controls
- **Setup:** Single blank Notepad window open and focused.
- **Steps:**
  1. `"Start dictation"` -> confirm Dictation Mode activates.
  2. Dictate `"first sentence here"`, then `"New line"`, then `"second line"`, then `"New paragraph"`, then `"third line extra"`.
  3. `"Delete last word"` -> removes `"extra"`.
  4. `"Delete last sentence"` -> removes the last sentence cleanly.
  5. `"Pause dictation"`, speak `"open chrome"`, confirm it is **not** typed or executed.
  6. `"Resume dictation"`, dictate `"open calculator"`, confirm it is typed **literally** (Calculator does **not** launch).
  7. `"Stop dictation"` (also verify `Escape` exits and `"Cancel dictation"` exits cleanly on a separate run).
- **Result:** [ ] Pass / [ ] Fail | Notes:

#### Scenario E — Voice Playback Controls, Replay & Response Styles
- **Setup:** Audio output unmuted; readable text active or prior assistant response present.
- **Steps:**
  1. Trigger a spoken response, then `"Say that again"` / `"Repeat response"` -> replays the last spoken response.
  2. `"Speak slower"` then `"Speak faster"` -> audible rate changes cleanly.
  3. `"Volume down"` then `"Volume up"` -> audible level changes cleanly.
  4. `"Mute responses"` -> next response is silent; `"Unmute responses"` -> spoken output resumes.
  5. `"Brief mode"` -> concise reply; `"Conversational mode"` -> warmer phrasing; `"Detailed mode"` -> fuller status; `"Set response style to silent"` -> silent mode.
- **Result:** [ ] Pass / [ ] Fail | Notes:

#### Scenario F — Privacy-First Clipboard History & Case Transforms
- **Setup:** Start with default config (`clipboard_history_enabled = false`).
- **Steps:**
  1. Copy `"Hello World"` to clipboard, then say `"Show clipboard history"` -> verify VCA **refuses** and states clipboard history is disabled by default for privacy.
  2. Enable `clipboard_history_enabled` in VCA **Settings** (or `config/local.toml`).
  3. Copy `"alpha one"` and `"beta two"`, then say `"Show clipboard history"` -> verify numbered items appear.
  4. Focus a blank Notepad window and say `"Paste item 2"` -> verifies exact item pastes cleanly.
  5. `"Convert clipboard text to uppercase"`, paste to confirm `"ALPHA ONE"`/`"BETA TWO"`, then `"Convert clipboard text to lowercase"` and confirm lowercase output.
  6. `"Clear clipboard history"`, then `"Show clipboard history"` -> confirms history is empty.
  7. Click **Diagnostics** -> **Copy Diagnostics** and verify **none** of the copied clipboard strings appear anywhere in the diagnostic report.
- **Result:** [ ] Pass / [ ] Fail | Notes:

#### Scenario G — Declarative Routines, History, Retry, Undo & In-App Help
- **Setup:** Uncomment `[routines.coding_workspace]` and/or `[routines.study_mode]` in `config/local.toml` (copied from the sample blocks in [config/default.toml](file:///d:/SIDE%20PROJECTS/VCA/config/default.toml)).
- **Steps:**
  1. `"What can I say"` -> lists full command catalog across all 8 categories.
  2. `"Show routine commands"` / `"Show browser commands"` -> filters catalog accurately.
  3. `"List routines"` -> lists `Coding Workspace` and/or `Study Mode`.
  4. `"Show routine steps for coding workspace"` -> previews allowlisted steps without executing them.
  5. `"Start routine coding workspace"` (and on another run `"Start study mode"`) -> executes allowed steps cleanly and reports result.
  6. `"What happened"` / `"Last action status"` -> reports the most recent attempted action and outcome.
  7. Trigger a harmless failure (e.g., missing target), then `"Retry that"` / `"Try again"` -> retries the failed action safely.
  8. Perform a reversible focus/layout/tab change, then `"Undo last action"` -> reverts cleanly.
- **Result:** [ ] Pass / [ ] Fail | Notes:
