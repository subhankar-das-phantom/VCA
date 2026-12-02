# VCA v0.1.0 Release Checklist

> Verified on Windows 11 x64 (`x86_64-pc-windows-msvc`, AMD Ryzen 5 4600G, 16 GB DDR4-3200, 4 GB BIOS UMA)

---

## 1. Automated Verification Gates

| Check | Command | Latest Observed Result |
|---|---|---|
| Formatting | `cargo fmt --all -- --check` | Passed (`0` errors) |
| Static lint | `cargo clippy --all-targets -j 2 -- -D warnings` | Passed (`0` warnings) |
| Unit & integration test suite | `cargo test -j 2` | **414 passed, 0 failed, 10 ignored** (`266` `src/lib.rs` including Parakeet TDT 0.6B v3 ONNX, same-chat AI reuse, parser incognito/new-chat & engine incognito isolation checks, `2` `src/bin/vca_setup.rs`, `145` non-Win-opt-in integration tests across 19 binaries including `10` `chrome_bridge_tests`, `1` default-run `windows_integration` test) |
| Opt-in Windows integration checks verified individually | `cargo test -j 2 --test windows_integration -- --ignored wh_keyboard_ll_hook_lifecycle_installs_and_unhooks_cleanly` and `discovers_installed_windows_apps_without_hardcoded_paths` | Both passed (`1 passed; 0 failed` each) |
| Installed status, Parakeet ONNX warmup, Same-Chat Reuse & Incognito | `& "$env:LOCALAPPDATA\Programs\VCA\vca.exe" status`, `chrome-bridge-test --live`, and live `--json run` ChatGPT/Incognito checks | Passed (`exit 0`, `stt=Ready (Parakeet TDT 0.6B v3 (int8))`, `Chrome Bridge: Connected (Chrome extension live)`, live `"Ask ChatGPT, add 10 to that"` reused active thread `tab_id=137750803` `https://chatgpt.com/c/6b0ff9c6-7fdc-83ee-bbbb-e8aaac5d492c` in `10.1 ms` without reloading or opening a new tab, and `"open incognito and go to github.com"` opened in incognito while keeping the 5 normal Chrome tabs untouched) |
| Release binaries | `cargo build --release` | Passed (`target\release\vca.exe` = `12,678,656` B [`WINDOWS_GUI`]; `target\release\vca_setup.exe` = `848,896` B [`WINDOWS_GUI`]) |
| Release staging & zip package | `powershell -ExecutionPolicy Bypass -File installer\build_installer_bundle.ps1` | Passed (`dist\VCA-0.1.0-win64\`, `dist\VCA-0.1.0-win64\vca_setup.exe`, `dist\VCA-0.1.0-win64.zip` = `79,755,588` B) |
| Installed outside-repo upgrade | `& .\dist\VCA-0.1.0-win64\vca_setup.exe install --quiet` | Passed (`exit 0`; SHA-256 verified match `333B7455...` with `dist\VCA-0.1.0-win64\vca.exe`, cleanly stopped running `%LOCALAPPDATA%\Programs\VCA\vca.exe` processes, preserved `%APPDATA%\VCA\config.toml`) |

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
