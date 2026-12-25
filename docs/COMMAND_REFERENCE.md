# VCA Built-In Command Reference

*Single-source-of-truth reference synchronized directly with `crate::intent::parser::built_in_command_catalog()` in [src/intent/parser.rs](file:///d:/SIDE%20PROJECTS/VCA/src/intent/parser.rs).*

> **Tip:** Ask VCA directly at any time with `"What can I say"`, `"Show commands"`, `"List commands"`, `"Command reference"`, or filter by category with `"Show <category> commands"` / `"Show help for <topic>"`.

---

## Supported Voice Help Filter Aliases

| Category | Accepted Filter Words |
|---|---|
| Browser | `browser` |
| Windows | `window`, `windows`, `desktop` |
| Selection | `selection` |
| Dictation | `dictation` |
| Voice | `voice`, `speech`, `tts`, `audio` |
| Clipboard | `clipboard` |
| Routines | `routine`, `routines`, `workspace` |
| History & Control | `history`, `undo`, `retry`, `help`, `control` |

---

## Browser

| Spoken Phrase / Pattern | Description |
|---|---|
| `Next tab / Previous tab` | Cycle to the next or previous browser tab. |
| `Switch to tab 3` | Switch directly to a numbered browser tab (1-based). |
| `Show open tabs` | List open browser tabs with numbered options. |
| `Close tab` | Close the active browser tab. |
| `Reopen last closed tab` | Restore the most recently closed browser tab. |
| `Go to the top / Go to the bottom` | Scroll to the top or bottom of the current page. |
| `Scroll a little / Scroll further / Stop scrolling` | Adjust page scroll distance or halt continuous scrolling. |
| `Read the next section` | Advance to the next section of the active page or document. |

## Windows

| Spoken Phrase / Pattern | Description |
|---|---|
| `Minimize all / Show desktop` | Minimize all open windows to reveal the desktop. |
| `Next window / Previous window` | Cycle focus between open desktop windows. |
| `Move window to the left/right/next monitor` | Move the active or named window to another display. |
| `Restore the previous workspace` | Restore the last saved window layout snapshot. |

## Selection

| Spoken Phrase / Pattern | Description |
|---|---|
| `Select 2 / Option two / Switch to 3 / Open the first one` | Choose an item from the active numbered list. |
| `Show options again / Cancel selection` | Repeat or dismiss the active numbered selection list. |

## Dictation

| Spoken Phrase / Pattern | Description |
|---|---|
| `Start dictation / Stop dictation / Cancel dictation` | Enter, finish, or cancel literal dictation mode. |
| `Pause dictation / Resume dictation` | Temporarily pause or resume accepting dictated text. |
| `New line / New paragraph` | Insert a line break or paragraph break while dictating. |
| `Delete last word / Delete last sentence` | Remove the most recently dictated word or sentence. |

> **Safety Note:** While in Dictation Mode, `Escape` (configured via `[hotkeys] finish_dictation` in [config/default.toml](file:///d:/SIDE%20PROJECTS/VCA/config/default.toml)) always exits dictation reliably. Dictated phrases are typed literally without invoking action parsing or local LLM reasoning.

## Voice

| Spoken Phrase / Pattern | Description |
|---|---|
| `Say that again / Repeat response` | Replay the last spoken assistant response. |
| `Speak slower / Speak faster` | Adjust text-to-speech playback speed. |
| `Volume up / Volume down` | Adjust assistant voice volume. |
| `Mute responses / Unmute responses` | Silence or re-enable spoken responses. |
| `Brief mode / Conversational mode / Detailed mode` | Switch assistant response verbosity style. |

> **Additional Parser Alias:** `"Set response style to silent"` / `"Response style silent"` switches response verbosity to `Silent`. `"Silent mode"` mutes spoken voice responses.

## Clipboard

| Spoken Phrase / Pattern | Description |
|---|---|
| `Show clipboard history` | List recent in-memory clipboard items (when enabled). |
| `Paste item 2` | Paste a numbered entry from clipboard history. |
| `Clear clipboard history` | Erase all entries from in-memory clipboard history. |
| `Convert clipboard text to uppercase / lowercase` | Transform the current clipboard text casing. |

> **Privacy Default:** Clipboard history is **disabled by default** (`clipboard_history_enabled = false` in `[general]` / user preferences). Enable it explicitly in VCA Settings or `config/local.toml` before using history listing or numbered paste commands.

## Routines

| Spoken Phrase / Pattern | Description |
|---|---|
| `List routines` | Show all configured multi-step routines. |
| `Show routine steps for <name>` | Preview the allowlisted steps in a routine before running it. |
| `Start routine <name> / Start <name> workspace` | Execute a configured routine. |

> **Schema & Safety:** Routines are declarative and validated against an allowlist (`open_app`, `focus_app`, `open_folder`, `navigate`, `window_layout`, `note` — max 12 steps, no shell/script execution). See the commented sample `[routines.coding_workspace]` and `[routines.study_mode]` blocks in [config/default.toml](file:///d:/SIDE%20PROJECTS/VCA/config/default.toml).

## History & Control

| Spoken Phrase / Pattern | Description |
|---|---|
| `What happened / Last action status` | Summarize the most recent attempted action and outcome. |
| `Retry that / Try again` | Retry the most recent failed action safely. |
| `Undo last action` | Revert the last reversible focus, layout, or tab change. |
| `What can I say / Show <category> commands` | Show this command catalog or filter by category. |

---

## Maintenance & Verification

- Total entries currently synchronized from `BUILT_IN_COMMAND_CATALOG`: **34** across **8** categories.
- When adding or modifying built-in commands, update `BUILT_IN_COMMAND_CATALOG` in [src/intent/parser.rs](file:///d:/SIDE%20PROJECTS/VCA/src/intent/parser.rs) first, then keep this file aligned.
- Automated verification totals for the next-generation release pass (`2026-12-26`, branch `main`, base `e56090b`):
  - `cargo fmt --all -- --check`: PASS (`exit 0`); `node --check extension\background.js`: PASS (`exit 0`); `cargo clippy --all-targets -j 2 -- -D warnings`: PASS (`0 warnings`).
  - `cargo test -j 2 -- --test-threads=1`: **531 passed; 0 failed; 17 ignored** across **29 targets** (`vca` lib `348/0/0`, `vca` bin `1/0/0`, `vca_setup` `3/0/0`, `nextgen_assistant_tests` `12/0/0`, `phase3_integration_tests` `18/0/0`, `phase4_integration_tests` `18/0/0`, `speech_tests` `11/0/0`, `windows_integration` `1/0/17`, `Doc-tests vca` `0/0/0`, all other targets green).
  - Release build (`target/release_check`, built with running PID `13612` untouched): `vca.exe` = **14,391,808 bytes** (`26-12-2026 01:13:51`), `vca_setup.exe` = **852,992 bytes** (`26-12-2026 01:12:29`).
