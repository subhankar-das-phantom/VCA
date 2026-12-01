# VCA v0.1.0 Release Checklist

> Verified on Windows 11 x64 (`x86_64-pc-windows-msvc`, AMD Ryzen 5 4600G, 16 GB DDR4-3200, 4 GB BIOS UMA)

---

## 1. Automated Verification Gates

| Check | Command | Latest Observed Result |
|---|---|---|
| Formatting | `cargo fmt --all -- --check` | Passed (`0` errors) |
| Static lint | `cargo clippy --all-targets -j 2 -- -D warnings` | Passed (`0` warnings) |
| Unit & integration test suite | `cargo test -j 2` | **395 passed, 0 failed, 10 ignored** (`250` `src/lib.rs`, `1` `src/bin/vca_setup.rs`, `143` non-Win-opt-in integration tests across 19 binaries, `1` default-run `windows_integration` test) |
| Opt-in Windows integration checks verified individually | `cargo test -j 2 --test windows_integration -- --ignored wh_keyboard_ll_hook_lifecycle_installs_and_unhooks_cleanly` and `discovers_installed_windows_apps_without_hardcoded_paths` | Both passed (`1 passed; 0 failed` each) |
| Debug CLI/GUI binary & smoke | `cargo build -j 2 --bin vca`, `target\debug\vca.exe status`, `target\debug\vca.exe gui --smoke-ms 250` | Passed (`exit 0`, `stt=Ready (Moonshine base int8)`, `Reasoning: Ready (ollama: q35-2b-igpu:latest)`, `Discovered Models: 9 local`) |
| Release binaries | `cargo build --release` | Pending rebuild after closing running `target\release\vca.exe` (PID `16664`); prior release build produced `vca.exe` & `vca_setup.exe` |
| Release staging & zip package | `powershell -ExecutionPolicy Bypass -File installer\build_installer_bundle.ps1` | Pending refresh after `cargo build --release` once running `vca.exe` exits |
| Installed outside-repo smoke & diagnostics | `.\target\release\vca_setup.exe install --quiet` & `%LOCALAPPDATA%\Programs\VCA\vca.exe gui --smoke-ms 250` | Pending refresh after release rebuild |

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

1. **Chrome Normal-Profile Extension Load (one-time browser action):**
   - Open `chrome://extensions` in Google Chrome.
   - Enable **Developer mode**.
   - Click **Load unpacked** and select `D:\SIDE PROJECTS\VCA\extension` (or `<InstallDir>\extension` after running `vca_setup.exe install`).
   - Run `vca chrome-bridge-test --live` to verify live Native Messaging connectivity (`Registry` host manifest at `%LOCALAPPDATA%\VCA\native-messaging\vca-nm-host.json` is already prepared, and `vca_setup.exe install` updates it for the installed location).
   - Currently on this host without the unpacked extension loaded in Chrome, `vca chrome-bridge-test --live` exits with code `1` (`BridgeUnavailable` on `\\.\pipe\vca-chrome-bridge`, `os error 2`).
2. **Optional Windows Live Interactive Ignored Tests:**
   - The 10 ignored tests in `tests/windows_integration.rs` cover interactive Notepad/UIA windows, physical PTT keypresses, live speech wav transcription, live microphone disconnect recovery, and live CDP Chrome navigation (`wh_keyboard_ll_hook_lifecycle_installs_and_unhooks_cleanly` and `discovers_installed_windows_apps_without_hardcoded_paths` were verified individually with `-- --ignored`).
3. **Optional Local LLM Server (Not Required for Deterministic Commands):**
   - Local Ollama (`http://127.0.0.1:11434`) was not running during final release checks (`vca status` reports Ollama unreachable when stopped; deterministic voice/desktop commands continue operating independently).
4. **Repository Hygiene:**
   - Changes remain uncommitted on branch `main` (never committed or pushed automatically); `config/local.toml` and `Vca Context Handoff.md` remain preserved in the workspace.
