# VCA v0.1.0 Release Checklist

> Verified on Windows 11 x64 (`x86_64-pc-windows-msvc`, AMD Ryzen 5 4600G, 16 GB DDR4-3200, 4 GB BIOS UMA)

---

## 1. Automated Verification Gates

| Check | Command | Latest Observed Result |
|---|---|---|
| Formatting | `cargo fmt --all -- --check` | Passed (`0` errors) |
| Static lint | `cargo clippy --all-targets -j 2 -- -D warnings` | Passed (`0` warnings) |
| Unit & integration test suite | `cargo test -j 2` | **435 passed, 0 failed, 11 ignored** (`285` `src/lib.rs` covering Cycle 1 preemption/screen/window/clipboard and Cycle 2 `InspectControls`/`ReadSelectedText`/`ExtractedContentSnapshot`/`WriteClipboard`/`VerifyFileSaved`/workflow dependencies & retries/`UserPreferences`; `2` `src/bin/vca_setup.rs`; `147` across 19 integration suites; `1` default-run + `11` opt-in `--ignored` in `tests/windows_integration.rs`) |
| Opt-in sequential Windows live checks | `cargo test -j 2 --test windows_integration -- --ignored --test-threads=1 discovers_installed_windows_apps_without_hardcoded_paths wh_keyboard_ll_hook_lifecycle_installs_and_unhooks_cleanly live_uia_sta_discovers_editable_controls_on_notepad live_unified_uia_notepad_interactive_and_modal_dialog live_cycle1_desktop_inspection_window_layout_and_runtime_cancel --nocapture` | **5 passed, 0 failed** (`2.45s`; live UIA Notepad STA discovery `180.83 ms`, live Cycle 1 desktop inspect/layout/clipboard/cancel `0.72s`) |
| Current release diagnostics & benchmark | `.\target\release\vca.exe status \| Out-String` and `.\target\release\vca.exe bench --iterations 50 \| Out-String` | Passed (`exit 0`, `Speech (VAD+STT): Ready (Parakeet TDT 0.6B v3 (int8))`, `Chrome Bridge: Connected (Chrome extension live)`, `20.6 MB WS / 3.3 MB Private`, `Cycle 2 workflow + alias routing warm p50 = 0.0133 ms`) |
| Release binaries | `cargo build --release -j 2` | Passed (`target\release\vca.exe` = `13,042,688` B [`WINDOWS_GUI`]; `target\release\vca_setup.exe` = `848,896` B [`WINDOWS_GUI`]) |
| Release staging & zip package | `powershell -ExecutionPolicy Bypass -File installer\build_installer_bundle.ps1` | Verified on prior baseline; re-run before redistributing post-Iteration-3 builds |
| Installed outside-repo upgrade | `& .\dist\VCA-0.1.0-win64\vca_setup.exe install --quiet` | Verified on prior baseline; re-run after staging if updating `%LOCALAPPDATA%\Programs\VCA\` |

---

## 2. Deliverable Artifacts

- Main desktop + CLI executable: `target\release\vca.exe` (`dist\VCA-0.1.0-win64\vca.exe`)
- Native Rust Windows installer / uninstaller: `target\release\vca_setup.exe` (`dist\VCA-0.1.0-win64\vca_setup.exe`)
- Portable & installer distribution folder: `dist\VCA-0.1.0-win64\`
- Distribution archive: `dist\VCA-0.1.0-win64.zip`
- Optional Inno Setup script (for environments with `ISCC.exe`): `installer\vca.iss`
- Chrome MV3 unpacked extension: `extension\` (fixed extension ID `appenmknalkpliajihhbmolknikffipc`, pipe `\\.\pipe\vca-chrome-bridge`)

---

## 3. Manual User Prerequisites Remaining After Delivery

1. **Chrome Normal-Profile Extension Load & Optional Incognito DOM Control (one-time browser action — verified live on this host):**
   - Open `chrome://extensions` in Google Chrome, enable **Developer mode**, click **Load unpacked** on `D:\SIDE PROJECTS\VCA\extension` (or `<InstallDir>\extension`), click **Reload** after extension updates, and verify `vca chrome-bridge-test --live` exits `0`.
   - Launching Incognito / InPrivate windows and opening URLs/searches (`"open incognito"`, `"open incognito and go to github.com"`, `"open edge inprivate"`) work immediately via browser launch flags without changing extension permissions. To allow DOM typing/clicking/reading inside incognito tabs, enable **Allow in Incognito** under VCA Browser Bridge **Details** in `chrome://extensions`; otherwise VCA cleanly refuses incognito DOM actions rather than leaking into normal tabs.
   - Registry host manifest at `%LOCALAPPDATA%\VCA\native-messaging\vca-nm-host.json` (`HKCU\SOFTWARE\Google\Chrome\NativeMessagingHosts\com.vca.bridge`) is installed and verified live against Chrome extension `appenmknalkpliajihhbmolknikffipc`.
2. **Optional Windows Live Interactive Ignored Tests:**
   - The 10 ignored tests in `tests/windows_integration.rs` cover interactive Notepad/UIA windows, physical PTT keypresses, live speech wav transcription, live microphone disconnect recovery, and live CDP Chrome navigation (`wh_keyboard_ll_hook_lifecycle_installs_and_unhooks_cleanly` and `discovers_installed_windows_apps_without_hardcoded_paths` were verified individually with `-- --ignored`).
3. **Optional Local LLM Server (Not Required for Deterministic Commands):**
   - Local Ollama (`http://127.0.0.1:11434`) auto-starts when clicking **Use** on an Ollama model or can be started independently (`ollama serve`); deterministic voice/desktop commands work even while Ollama is stopped.
4. **Repository Hygiene:**
   - Workspace changes are committed cleanly on branch `main`; untracked local override `config/local.toml` remains git-ignored as configured.
