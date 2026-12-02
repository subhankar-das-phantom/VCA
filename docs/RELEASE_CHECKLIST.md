# VCA v0.1.0 Release Checklist

> Verified on Windows 11 x64 (`x86_64-pc-windows-msvc`, AMD Ryzen 5 4600G, 16 GB DDR4-3200, 4 GB BIOS UMA)

---

## 1. Automated Verification Gates

| Check | Command | Latest Observed Result |
|---|---|---|
| Formatting | `cargo fmt --all -- --check` | Passed (`0` errors) |
| Static lint | `cargo clippy --all-targets -j 2 -- -D warnings` | Passed (`0` warnings) |
| Unit & integration test suite | `cargo test -j 2` | **409 passed, 0 failed, 10 ignored** (`261` `src/lib.rs` including Parakeet TDT 0.6B v3 ONNX checks, `2` `src/bin/vca_setup.rs`, `145` non-Win-opt-in integration tests across 19 binaries including `10` `chrome_bridge_tests`, `1` default-run `windows_integration` test) |
| Opt-in Windows integration checks verified individually | `cargo test -j 2 --test windows_integration -- --ignored wh_keyboard_ll_hook_lifecycle_installs_and_unhooks_cleanly` and `discovers_installed_windows_apps_without_hardcoded_paths` | Both passed (`1 passed; 0 failed` each) |
| Installed status, Parakeet ONNX warmup & Extension bridge | `& "$env:LOCALAPPDATA\Programs\VCA\vca.exe" status`, `chrome-bridge-test --live`, and live `--json run` ChatGPT/ReadPage checks | Passed (`exit 0`, `stt=Ready (Parakeet TDT 0.6B v3 (int8))`, `Chrome Bridge: Connected (Chrome extension live)`, `128` elements on active tab `137750803`, live `"Ask ChatGPT, what day is today?"` typed into single composer and submitted via Send -> `"Today’s Date"`, standalone `"read page"` read `3009` quarantined chars in `103.8 ms`) |
| Release binaries | `cargo build --release` | Passed (`target\release\vca.exe` = `12,580,864` B [`WINDOWS_GUI`]; `target\release\vca_setup.exe` = `848,896` B [`WINDOWS_GUI`]) |
| Release staging & zip package | `powershell -ExecutionPolicy Bypass -File installer\build_installer_bundle.ps1` | Passed (`dist\VCA-0.1.0-win64\`, `dist\VCA-0.1.0-win64\vca_setup.exe`, `dist\VCA-0.1.0-win64.zip` = `79,722,651` B) |
| Installed outside-repo upgrade | `.\target\release\vca_setup.exe install --quiet` | Passed (`exit 0`; cleanly stopped running `%LOCALAPPDATA%\Programs\VCA\vca.exe` processes, swept stale `.old.*` backups, installed updated `vca.exe` + `uninstall.exe`, preserved `%APPDATA%\VCA\config.toml`) |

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

1. **Chrome Normal-Profile Extension Load (one-time browser action — verified on this host):**
   - Open `chrome://extensions` in Google Chrome, enable **Developer mode**, click **Load unpacked** on `D:\SIDE PROJECTS\VCA\extension` (or `<InstallDir>\extension`), and verify `vca chrome-bridge-test --live` exits `0`.
   - Registry host manifest at `%LOCALAPPDATA%\VCA\native-messaging\vca-nm-host.json` (`HKCU\SOFTWARE\Google\Chrome\NativeMessagingHosts\com.vca.bridge`) is installed and verified live against Chrome extension `appenmknalkpliajihhbmolknikffipc`.
2. **Optional Windows Live Interactive Ignored Tests:**
   - The 10 ignored tests in `tests/windows_integration.rs` cover interactive Notepad/UIA windows, physical PTT keypresses, live speech wav transcription, live microphone disconnect recovery, and live CDP Chrome navigation (`wh_keyboard_ll_hook_lifecycle_installs_and_unhooks_cleanly` and `discovers_installed_windows_apps_without_hardcoded_paths` were verified individually with `-- --ignored`).
3. **Optional Local LLM Server (Not Required for Deterministic Commands):**
   - Local Ollama (`http://127.0.0.1:11434`) auto-starts when clicking **Use** on an Ollama model or can be started independently (`ollama serve`); deterministic voice/desktop commands work even while Ollama is stopped.
4. **Repository Hygiene:**
   - Workspace changes are committed cleanly on branch `main`; untracked local override `config/local.toml` remains git-ignored as configured.
