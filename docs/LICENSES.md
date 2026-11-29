# VCA Dependency, Transitive Crate & Model License Report

This report is reproducible directly from `Cargo.lock` and `Cargo.toml` on the target Windows platform.

## 1. Reproducing the Transitive Crate Audit

Run the following command in PowerShell to inspect every direct and transitive crate resolved for Windows `x86_64-pc-windows-msvc`:

```powershell
cargo metadata --format-version 1 --filter-platform x86_64-pc-windows-msvc |
  ConvertFrom-Json |
  Select-Object -ExpandProperty packages |
  Where-Object { $_.name -ne "vca" } |
  Select-Object name, version, license |
  Sort-Object license, name
```

---

## 2. Verified Phase 2 Transitive Dependency Summary (203 Packages)

Verified on `2026-11-29` against `Cargo.lock` (`x86_64-pc-windows-msvc`, `rustc 1.100.1`):

| SPDX License Expression | Package Count | Representative Crates |
|---|---|---|
| `MIT OR Apache-2.0` | 106 | `windows 0.62.2`, `ort 2.0.0-rc.13`, `ort-sys 2.0.0-rc.13`, `rubato 5.1.0`, `ringbuf 0.6.0`, `reqwest 0.13.5`, `flate2 1.1.11`, `serde 1.0.229`, `toml 1.2.3+spec-1.1.0`, `clap 4.6.10` |
| `MIT` | 40 | `transcribe-rs 0.3.12`, `zip 9.7.3`, `tokio 1.54.1`, `tokio-util 0.7.20`, `tracing 0.1.44`, `winreg 0.56.0`, `schannel 0.1.30`, `strsim 0.11.1` |
| `Unicode-3.0` | 18 | `icu_collections`, `icu_locale_core`, `icu_normalizer`, `icu_properties`, `litemap` |
| `Apache-2.0 OR MIT` | 17 | `equivalent`, `fastrand`, `indexmap`, `pin-project-lite`, `utf8parse`, `ndarray` |
| `Apache-2.0` | 5 | `cpal 0.18.2`, `hound 3.5.1`, `dasp_sample`, `base64ct`, `simd-adler32` |
| `MIT/Apache-2.0` / `Apache-2.0 / MIT` | 5 | `realfft`, `rustfft`, `matrixmultiply` |
| `Unlicense OR MIT` | 4 | `aho-corasick 1.1.5`, `memchr 2.8.3` |
| `ISC` | 2 | `libloading 0.9.1`, `cfg_aliases` |
| `CDLA-Permissive-2.0` / `Zlib` / `CC0-1.0 OR MIT-0 OR Apache-2.0` / `0BSD OR Apache-2.0` / `(MIT OR Apache-2.0) AND Unicode-3.0` | 6 | `webpki-root-certs 1.0.12`, `zlib-rs 0.6.9`, `constant_time_eq 0.6.2`, `unicode-ident 1.0.27` |

**Compliance Result:** **0 GPL / AGPL / LGPL / Proprietary crates** in the compiled Windows binary. VCA's own source license (`MIT`) is compatible with all 203 transitive dependencies.

---

## 3. Planned Phase 4–7 Crate Dependencies (Transitive Checks)

| Phase | Crate | Direct License | Key Transitive Check |
|---|---|---|---|
| 4 | `uiautomation` (`0.25.3`) | `Apache-2.0` | Depends on exact `windows 0.62.2` (`MIT OR Apache-2.0`) |
| 5 | `tokio-tungstenite`, `reqwest` (`default-features = false, features = ["native-tls"]`) | `MIT` / `MIT OR Apache-2.0` | Uses Windows Schannel (`schannel 0.1.30`, `MIT`) — zero `aws-lc-rs`, zero NASM/CMake |
| 6 | `llama-cpp-2` (or `llama-server` sidecar) | `MIT OR Apache-2.0` | `llama.cpp` upstream is `MIT`; gated behind optional feature/sidecar |
| 7 | `eframe` / `egui`, `tray-icon` (`default-features = false`) | `MIT OR Apache-2.0` | Turning off `tray-icon` default features avoids Linux `libappindicator` on cross-check |

---

## 4. ONNX Runtime Binary & Model Weight License Audit

Model weights and inference runtimes are **audited independently** from Rust crate licenses:

| Artifact | Purpose | License | Distribution / Deployment Requirement |
|---|---|---|---|
| **ONNX Runtime (`onnxruntime.dll`)** | Local CPU inference engine (`ort`) | **MIT** (Microsoft ONNX Runtime) | Prebuilt binary fetched/cached by `ort` (`download-binaries` or `load-dynamic` pointing to `onnxruntime.dll` placed alongside `vca.exe`). Ship Microsoft ONNX Runtime MIT `LICENSE` / `ThirdPartyNotices.txt` in release packages. Zero CUDA DLLs required. |
| **Silero VAD v4 ONNX** (`~2.2 MB`) | Local voice activity detection | **MIT** | Downloaded once into `models/` (or verified via SHA-256); permissive for commercial and non-commercial use. |
| **Moonshine Tiny / Base INT8 ONNX** (`~40–130 MB`) | Default fast local English STT | **MIT** (Useful Sensors) | Downloaded once into `models/`; fully permissive MIT weights. |
| **Parakeet-TDT 0.6B v2** (`~600–670 MB` INT8) | Optional high-accuracy English STT | **CC-BY-4.0** (NVIDIA) | Optional user download; requires attribution (`CC-BY-4.0`) if redistributed, kept separate from VCA binary. |
| **Parakeet-TDT 0.6B v3** (`~670 MB` INT8) | Optional multilingual STT | **NVIDIA Open Model License** | Optional user download; review upstream NVIDIA Open Model terms before bundling; not bundled in repo. |
| **Whisper GGML** (`tiny.en`/`base.en`) | Optional fallback baseline | **MIT** (OpenAI) | Not bundled in repo; downloaded once if configured. |
| **Phase 6 GGUF Small Models** (e.g. FunctionGemma / Qwen / LFM) | Optional ambiguous intent fallback | **Upstream model licenses** (Gemma Terms / Apache-2.0 / LFM License) | Never bundled in binary; optional user download with explicit per-model license display in settings/docs. |

**Quarantined Items (Explicitly Excluded):**
- `openWakeWord` pre-trained models (`CC BY-NC-SA 4.0` — non-commercial restriction)
- `piper-tts` / `espeak-ng` / `kokoro-tts` G2P (`GPL-3.0-or-later`)
- `PySide6` (`LGPL-3.0`/`GPL`), `nuitka` (`AGPL-3.0`), `Greninja-Personal_Assistant` (unlicensed), `screenpipe` (commercial license)
