# VCA Installation & Setup Guide (Windows 11 x64)

## 1. System Requirements

- **OS:** Windows 11 x64 (per-user installation, Administrator rights not required)
- **RAM:** 8 GB minimum for deterministic desktop + browser voice commands (`16 GB` recommended if running optional local reasoning)
- **Budget / Cloud Dependencies:** Zero mandatory cloud accounts, API keys, or subscriptions

---

## 2. Automated Installer & Upgrade (`vca_setup.exe`)

VCA ships a self-contained native Rust Windows installer and uninstaller (`vca_setup.exe`).

### Package Contents (`dist/VCA-0.1.0-win64/`)

- `vca.exe` — Release executable (`WINDOWS_GUI` subsystem, zero console popup; GUI + System Tray default, plus all CLI subcommands)
- `vca_setup.exe` — Native GUI/CLI installer & uninstaller (`WINDOWS_GUI` subsystem; `uninstall.exe` copied to install dir)
- `config/default.toml` & `config/applications.example.toml`
- `extension/` — Chrome Manifest V3 extension (`manifest.json`, `background.js`, `popup.html`, `popup.js`, `README.md`)
- `models/` — Local ONNX Runtime (`onnxruntime.dll`), Silero VAD (`silero_vad_v4.onnx`), and Moonshine speech weights (`moonshine-base`, `moonshine-tiny`) when present at bundle time (never bundles multi-GB optional LLMs or ~670 MB `parakeet-tdt-0.6b-v3-int8` weights inside the zip installer; copy or point `models_dir` to include Parakeet)
- `README.md` & `docs/LICENSES.md`

### Data & Configuration Locations (No Database Required)

VCA uses clean local TOML and asset files instead of SQLite:
- **User configuration & active model selection:** `%APPDATA%\VCA\config.toml` (installed builds) or `config/local.toml` (when running from repository).
- **Custom project folders:** `%APPDATA%\VCA\applications.toml` (or `config/applications.toml`).
- **Speech ONNX & optional GGUF models:** `<InstallDir>\models\` or `%LOCALAPPDATA%\VCA\models\` (`vca` resolves models across CWD, `<exe_dir>\models`, and `%LOCALAPPDATA%\VCA\models`).
- **Ollama models:** Discovered automatically from running Ollama (`/api/tags`, `/api/ps`) and offline `%OLLAMA_MODELS%\manifests` / `%USERPROFILE%\.ollama\models\manifests`.
- **Logs:** `%LOCALAPPDATA%\VCA\logs\`.

### Install or Upgrade

Double-click `vca_setup.exe`, or run from PowerShell (pipe output through `Out-String` so `WINDOWS_GUI` console output and synchronous completion wait cleanly):

```powershell
.\vca_setup.exe install | Out-String
# Optional flags:
#   --dir <CUSTOM_DIR>     (default: %LOCALAPPDATA%\Programs\VCA)
#   --startup              (register tray auto-start under HKCU Run)
#   --quiet                (no interactive dialogs)
```

What `vca_setup.exe install` performs:
1. Cleanly stops running `%LOCALAPPDATA%\Programs\VCA\vca.exe` processes (`gui` and Chrome `nm-host`) and swaps any temporarily locked binary aside to `*.old.<pid>` backups (cleaning stale backups afterwards) before writing updated binaries to `%LOCALAPPDATA%\Programs\VCA` (or `--dir`).
2. Creates `%APPDATA%\VCA\` for user settings (`config.toml` is seeded only on fresh install and **preserved across upgrades**).
3. Creates `%LOCALAPPDATA%\VCA\logs\` for diagnostics.
4. Registers `com.vca.bridge` Chrome Native Messaging host manifest pointing to the installed `vca.exe` (never silently installs extensions or forces browser permissions).
5. Creates Start Menu shortcuts (`VCA` and `Uninstall VCA`) and registers VCA under Windows *Installed apps* (`HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\VCA`).

### Uninstall

Run from *Windows Settings -> Installed apps*, the Start Menu shortcut `Uninstall VCA`, or PowerShell:

```powershell
"$env:LOCALAPPDATA\Programs\VCA\uninstall.exe" uninstall | Out-String
# Pass --purge-config to also delete %APPDATA%\VCA settings
```

*(Note: An optional Inno Setup script is also provided at `installer/vca.iss` for teams with Inno Setup 6 installed.)*

---

## 3. First-Run & Optional Components

VCA launches immediately and executes deterministic application, folder, and desktop commands out of the box **without** requiring Ollama or an LLM.

### Optional 1: Local Voice Speech Recognition (Silero VAD + Moonshine / Parakeet TDT ONNX)

To enable offline voice transcription (no audio ever leaves the machine):

```powershell
vca models download
```

In the VCA Desktop GUI (**ACTIVE & AVAILABLE LOCAL MODELS**), you can switch live between `moonshine-tiny` (`int8`), `moonshine-base` (`int8`), and high-accuracy `parakeet-tdt-0.6b-v3` (`int8`, placed in `models/parakeet-tdt-0.6b-v3-int8/`).

### Optional 2: Local Reasoning Provider (`Ollama` or `llama.cpp`)

If you want natural-language fallback beyond deterministic commands:
1. Install Ollama (or copy `llama-server.exe` + a GGUF model) manually.
2. Pull a compact model such as `q35-2b-igpu:latest` or `qwen3:4b`.
3. Enable `Local Reasoning` inside **Settings...** (`vca.exe gui`) or `%APPDATA%\VCA\config.toml`.

### Optional 3: Normal-Profile Chrome Extension Bridge & Incognito Control

VCA never silently installs browser extensions or alters Chrome security policies. To enable voice browser automation inside your normal signed-in Chrome profile:

1. Open Chrome and go to `chrome://extensions`.
2. Toggle **Developer mode** ON (top right).
3. Click **Load unpacked** and select `<InstallDir>\extension` (or `D:\SIDE PROJECTS\VCA\extension`). When updating from newer builds, click **Reload** on the extension card.
4. Verify the extension ID is `appenmknalkpliajihhbmolknikffipc`.
5. Run `vca chrome-bridge-test --live | Out-String` (or check **Diagnostics** in the VCA GUI) to verify live tab connectivity.
6. **Incognito / InPrivate:** `"open incognito"`, `"open incognito and go to <url>"`, `"open incognito and search <query>"`, and `"open edge inprivate"` work immediately via browser launch flags (`--incognito` / `-inprivate`). To additionally allow typing, clicking, or reading inside Chrome incognito tabs over the bridge, open **Details** for **VCA Browser Bridge** in `chrome://extensions` and turn ON **Allow in Incognito**; otherwise VCA refuses incognito DOM steps cleanly so incognito commands never leak into normal tabs.
