# VCA Performance Architecture & Ryzen 5 4600G Verification

## 1. Target Hardware Profile

| Component | Specification | Design Implication |
|---|---|---|
| CPU | AMD Ryzen 5 4600G (6 cores / 12 threads, Zen 2, AVX2) | Reserve ≥2–4 threads for OS, browser, and UI; cap ONNX/GGML threads at `4–6` physical cores. |
| RAM | 16 GB DDR4-3200 (shared with Radeon iGPU) | Keep Phase 1 RSS `< 30 MB`, STT-loaded RSS `< 500 MB`, peak `< 2.5 GB`. |
| GPU | Integrated Radeon (no CUDA) | CPU-first execution; no CUDA/TensorRT dependencies. |
| OS | Windows 11 Enterprise (`10.0.26300`, x64) | Native Win32/COM/UIA; strict focus & elevation verification. |

---

## 2. 10-Stage Latency Model & Target Window

The **200–300 ms** performance target covers **Stage 4 (Intent Resolution) through Stage 8 (Native Win32 Dispatch)** for deterministic commands. Speech transcription (`Stages 1–3`) and external app boot/page load (`Stage 9`) are measured and reported separately so metrics stay honest and diagnostic.

| Stage | Target Budget | Mechanism |
|---|---|---|
| 1. Audio capture | `< 20 ms` ring drain | `cpal` WASAPI -> lock-free `ringbuf` -> `rubato` 16 kHz mono |
| 2. End-of-utterance | `< 1 ms` hotkey release (`WH_KEYBOARD_LL`) + `< 15 ms` VAD trim | Event-driven `WM_KEYUP` + `GetAsyncKeyState` recovery; Silero VAD v4 |
| 3. Speech transcription | Measured per utterance on Ryzen 5 4600G | Preloaded ONNX Moonshine Tiny/Base INT8 (Phase 2) |
| 4. Intent resolution | **`< 1 ms`** | Pure Rust deterministic parser + alias registry |
| 5. Context resolution | **`< 0.5 ms`** | Bounded in-memory `TaskContext` |
| 6. Validation & safety | **`< 1 ms`** | `SafetyPolicy` + cached registry checks |
| 7. Execution dispatch | **`< 5 ms`** | Generation check + Tokio task dispatch |
| 8. Native Win32 API invocation | **`< 50–150 ms`** (total Stage 4→8 well under `200–300 ms`) | Direct `ShellExecuteExW`, `EnumWindows`, `SetForegroundWindow` (verified), `SendInput` |
| 9. Application readiness | Asynchronous, bounded | Event/poll `WaitForWindow`; isolated COM UIA worker (never on launch fast path!) |
| 10. Task verification | `< 20–50 ms` | Verify foreground `HWND` / PID / control / CDP DOM |

---

## 3. Latency & Resource Risks

| Risk | Impact | Mitigation |
|---|---|---|
| **Windows `SetForegroundWindow` rejection** | Background apps cannot always force foreground activation. | `focus_window` checks actual `GetForegroundWindow()` afterward and returns a recoverable error rather than proceeding into blind `SendInput`. |
| **UIA COM blocking** | Querying huge Electron/Chromium accessibility trees stalls callers. | Isolate all UIA calls to a dedicated COM STA thread with bounded depth, element caps, timeouts, and cancellation; keep UIA off `OpenApplication` fast path. |
| **`WH_KEYBOARD_LL` missed `WM_KEYUP` / stuck keys** | Elevated/UAC/lock-screen transitions drop key-up events. | Active-only `40 ms` `GetAsyncKeyState` reconciliation + max-hold watchdog resets key state cleanly (zero polling while idle). |
| **UWP/Store aliases (`wt.exe`)** | Direct `CreateProcessW` on `WindowsApps` fails with access errors. | Discover `%LOCALAPPDATA%\Microsoft\WindowsApps` aliases and launch via `ShellExecuteExW`. |
| **WASAPI sample rate mismatch** | Requesting 16 kHz directly fails on many Windows mics. | Open mic at device native rate (`48 kHz`/`44.1 kHz`) and resample via `rubato`. |

---

## 4. Reproducible Benchmark Methodology

Every benchmark run reports **p50**, **p95**, **max**, and process memory (`WorkingSetSize` + `PrivateUsage` via `GetProcessMemoryInfo`):

1. **Real Native Dispatch Benchmarks (`vca bench --live`):**
   - Spawns a real Windows process (`notepad.exe`) via `ShellExecuteExW` measuring true `Stage 4 -> Stage 8` native API invocation latency (NOT just mock/queue dispatch!).
   - Measures real Win32 `EnumWindows` enumeration latency.
   - Measures real `focus_window` + `GetForegroundWindow` verification latency and `SendInput` dispatch latency on the spawned test window, then sends `WM_CLOSE`.
2. **Mocked Engine Overhead (`cargo test`):**
   - Measures pure parser + safety + cancellation + engine overhead independently with zero desktop side effects.
3. **Phase 2 STT & Audio Profiling (`vca speech-bench`):**
   - Measures real ring-buffer callback duration & overflow count (`48 kHz` stereo blocks).
   - Measures `48 kHz stereo -> 16 kHz mono` `rubato::Fft` resampling latency.
   - Reports Silero VAD v4 + Moonshine Tiny INT8 cold load time, warmup time, cold first-inference vs warm inference across short (~1s), medium (~3s), and long (~10s) clips (`p50`, `p95`, `max`, RTF), `ort_intra_threads` (`4`), and working-set / private memory delta separately from Win32 dispatch metrics.
4. **Phase 3 Deterministic Engine Benchmarks (`vca bench --iterations 100`, Ryzen 5 4600G `--release`):**
   - Cold timings: `parse = 0.0417 ms`, `context_lookup = 0.0030 ms`, `resolve = 0.0356 ms`, `workflow_plan = 0.0219 ms`.
   - Warm timings (`n = 99`): parsing `p50 = 0.0040 ms` (`max = 0.0060 ms`), context lookup `p50 = 0.0001 ms` (`max = 0.0003 ms`), reference resolution `p50 = 0.0145 ms` (`max = 0.0299 ms`), workflow planning `p50 = 0.0006 ms` (`max = 0.0039 ms`).
   - Benchmark process memory: `working_set = 18.03 MB`, `private_bytes = 3.02 MB`.
5. **Phase 4 UI Automation & Readiness Profiling (`tests/windows_integration.rs` + unit suite):**
   - Win32 `EnumWindows` snapshot on live Windows 11 (`n = 10`, inspecting outside the kernel callback): `p50 = 0.0609 ms`, `p95/max = 0.1936 ms`.
   - Dedicated COM STA (`vca-uia-sta`) UIA editable-control discovery on live Notepad (`HWND 68202`): `322.26 ms` (including initial STA COM & `IUIAutomation` spin-up; UIA stays strictly off `OpenApplication` launch fast path).
   - Pure Rust control validator + IDE target resolver (`EditableControlValidator` + `IdeTargetResolver`): `< 0.05 ms` average in mocked latency checks (`< 5 ms` budget).

## 7. Measured Phase 2 (Moonshine Base INT8) & Phase 5 CDP Benchmarks (`vca speech-bench` / `vca cdp-bench`)

Measured on Windows 11 (`AMD Ryzen 5 4600G`, `16 GB RAM`) via `cargo run -- speech-bench --iterations 5` (`moonshine-base` INT8) and `cargo run -- cdp-bench --iterations 100 --live-chrome`:

- **Moonshine Base INT8 + Silero VAD v4 (`debug` build telemetry):**
  - Cold model load (`ort_intra_threads = 4`): `SileroVad = 145.58 ms`, `MoonshineBaseInt8 = 2202.71 ms`, cold first 1.0s inference = `69.79 ms`.
  - Warm STT inference: ~1s `p50 = 63.97 ms` (`rtf = 0.062`), ~3s `p50 = 148.40 ms` (`rtf = 0.038`), ~10s `p50 = 462.81 ms` (`rtf = 0.048`).
  - Process memory footprint (loaded ONNX + VAD): `working_set = 175.01 MB`, `private_bytes = 149.83 MB`.
- **Phase 5 CDP Actor & Automation Pipelines (`n = 100`, loopback WS + mock AX/DOM fixture + live Chrome cold probe):**
  - Loopback WebSocket CDP connect (cold): `2.615 ms`; WS JSON-RPC round-trip: `cold = 0.861 ms`, `warm p50 = 0.237 ms`, `p95 = 0.534 ms`, `max = 0.800 ms` (`n = 99`).
  - Semantic AX+DOM element discovery: `cold = 0.303 ms`, `warm p50 = 0.078 ms`, `p95 = 0.120 ms` (`n = 99`); revalidation: `cold = 0.033 ms`, `warm p50 = 0.017 ms` (`n = 99`).
  - Verified `TypeText`: `warm p50 = 0.224 ms`, `p95 = 0.483 ms`; verified `ClickElement`: `warm p50 = 0.215 ms`, `p95 = 0.383 ms`; cancellation gate: `p50 = 0.0008 ms` (`n = 100`).
  - Live local `chrome.exe` cold CDP launch + `/json/version` + target attach: `664.31 ms`; CDP bench process memory: `working_set = 28.80 MB`, `private_bytes = 6.47 MB`.

---

## 8. Measured Unified Desktop UIA & Browser CDP Benchmarks (`vca unified-bench --release`)

Measured on Windows 11 (`AMD Ryzen 5 4600G`, `16 GB RAM`) in `--release` via `target\release\vca.exe unified-bench --iterations 100 --live-desktop --live-chrome`:

| Operation | Environment / Mode | p50 (ms) | p95 (ms) | max (ms) | Samples |
|---|---|---|---|---|---|
| Element discovery | Contract mock UIA (`NativeUiaBackend`) | `0.0042` | `0.0052` | `0.0617` | `n = 100` |
| Target resolution | Pure Rust `TargetResolver::resolve` | `0.0047` | `0.0053` | `0.0299` | `n = 100` |
| Target revalidation | Contract mock UIA (`NativeUiaBackend`) | `0.0037` | `0.0041` | `0.0104` | `n = 100` |
| UIA `InvokePattern` dispatch | Contract mock UIA (`NativeUiaBackend`) | `0.0118` | `0.0166` | `0.1681` | `n = 100` |
| Browser element discovery | Mock CDP (`BrowserCdpBackend`) | `0.0286` | `0.0931` | `0.2946` | `n = 100` |
| Browser target revalidation | Mock CDP (`BrowserCdpBackend`) | `0.0242` | `0.0375` | `0.2062` | `n = 100` |
| CDP Click dispatch | Mock CDP (`BrowserCdpBackend`) | `0.0409` | `0.0929` | `0.2332` | `n = 100` |
| Cancellation latency | Token abort + gate | `0.0004` | `0.0006` | `0.0308` | `n = 100` |
| Live Windows UIA discovery | Real WinUI 3 Notepad (`vca-uia-sta`) | `112.10` | `271.55` | `271.55` | `n = 20` |
| Live Windows UIA revalidation | Real WinUI 3 Notepad (`vca-uia-sta`) | `7.44` | `13.75` | `13.75` | `n = 20` |
| Live Chrome CDP discovery | Real `chrome.exe` loopback HTML page | `2.43` | `10.41` | `10.41` | `n = 15` |
| Live Chrome CDP revalidation | Real `chrome.exe` loopback HTML page | `2.71` | `66.95` | `66.95` | `n = 15` |
| Live Chrome CDP click dispatch | Real `chrome.exe` loopback HTML page | `12.46` | `60.22` | `60.22` | `n = 15` |

- **Benchmark Process Memory:** `WorkingSet = 17.68 MB -> 31.53 MB`, `PrivateBytes = 3.07 MB -> 7.16 MB`.
- Audio capture and Moonshine/Silero speech workers remain completely independent of UIA COM STA and Tokio CDP execution.

---

## 9. Measured Phase 6 Local Reasoning Benchmarks (`vca reasoning-bench --release`)

Measured on Windows 11 (`AMD Ryzen 5 4600G` 6c/12t, `16 GB DDR4`, CPU-only, `n_threads = 4`, `max_tokens = 512`, `non_thinking_mode = true`) via `target\release\vca.exe reasoning-bench`:

| Model & Quantization | Context (`-c`) | Cold Start + Warm-up | TTFT p50 / p95 (ms) | Full JSON p50 / p95 / max (ms) | `llama-server` WorkingSet / Private | System CPU (`-t 4`) | Accuracy |
|---|---|---|---|---|---|---|---|
| `Qwen3-1.7B-Q4_K_M.gguf` (`1.03 GiB`) | `1024` | `6891.0 ms` | `502.5 / 1114.0` | `1618.0 / 3184.8 / 3184.8` | `1947.9 MB / 952.5 MB` | `32.8%` | `5/10` |
| `Qwen3-1.7B-Q4_K_M.gguf` (`1.03 GiB`) | `2048` | `8972.0 ms` | `611.6 / 1146.0` | `2782.3 / 3737.7 / 3737.7` | `2061.1 MB / 1066.7 MB` | `32.6%` | `6/10` |
| **`Qwen3-4B-Q4_K_M.gguf` (`2.32 GiB`)** | **`2048`** | **`20863.2 ms`** | **`1336.1 / 3181.2`** | **`6240.4 / 7626.0 / 7626.0`** | **`4514.2 MB / 2217.5 MB`** | **`32.9%`** | **`9/10`** |

- **Deterministic Fast Path Preserved:** `DeterministicParser::parse` measured separately in the same binary: `p50 = 0.0094 ms`, `p95 = 0.0101 ms`, `max = 0.1140 ms` (`n = 100`) — recognized commands never touch `llama-server`.
- **Context-Size Impact (`Qwen3-1.7B`):** Reducing `-c` from `2048` to `1024` reduced `llama-server` PrivateBytes by `114.2 MB` (`1066.7 -> 952.5 MB`) and WorkingSet by `113.2 MB`, with `1024` still comfortably fitting the `<= 1024`-token system prompt + bounded context + `512`-token reply.
- **Model Selection Finding:** `Qwen3-1.7B-Q4_K_M` was fast (`2.78 s` p50) and lightweight (`1.07 GB` private) but plateaued at `6/10` on multi-step/contextual intent cases (`ask_gemini_same`, `use_chrome_instead`, `cancel_that`, `ambiguous_editor`). `Qwen3-4B-Q4_K_M` reached `9/10` (`100%` on all 9 single-target/compound/contextual resolution cases) within the `8000 ms` steady-state timeout (`p95 = 7.63 s`) while leaving ~67% of CPU capacity free for audio, UIA, and Chrome. Note that `Qwen3-4B` requires `startup_timeout_ms` (e.g., `30000 ms`) for initial cold prompt prefill + GBNF schema compilation (`~20.9 s` total cold start + warm-up).

---

## 10. Phase 8 Release Verification Measurements (AMD Ryzen 5 4600G, 16 GB RAM, `--release`)

Measured after Phase 7/8 GUI, shared runtime, and security hardening using `target\release\vca.exe`:

| Subsystem / Operation | Mode | Key Result |
|---|---|---|
| CLI idle / diagnostics (`vca status`) | Release | `20.3 MB` Working Set / `3.3 MB` Private |
| Desktop GUI + Tray + Speech idle (`vca gui`) | Release + ONNX preloaded | `174.8 MB` Working Set / `148.8 MB` Private; idle CPU delta `16 ms / 700 ms` (`< 0.2%` of 12T) |
| GUI startup -> clean 9-step shutdown | Release (`gui --smoke-ms 250`) | Total `3,082 ms` (includes ~2s ONNX load + 250ms display + shutdown) |
| Deterministic parser warm (`vca bench`) | Release (`n = 24`) | `p50 = 0.0075 ms` (`max = 0.0099 ms`); Context `p50 = 0.0001 ms` |
| Reference resolver & workflow plan (`vca bench`) | Release (`n = 24`) | Resolve `p50 = 0.0142 ms`; Plan `p50 = 0.0006 ms`; Validate+dispatch `p50 = 0.002 ms` |
| Live Win32 `EnumWindows` / `ShellExecuteExW` (`vca bench --live`) | Release (`n = 25` / `n = 5`) | Enum `p50 = 0.001 ms`; Notepad launch dispatch `p50 = 24.551 ms` (`max = 133.451 ms`) |
| Audio callback & resampling (`vca speech-bench`) | Release (`n = 5`) | Ring push `p50 = 0.0010 ms` (`0` overflows); 3s 48kHz->16kHz resample `p50 = 1.178 ms` |
| Moonshine Base INT8 + Silero VAD (`vca speech-bench`) | Release (`4` threads) | ~1s `p50 = 63.20 ms` (`rtf=0.066`), ~3s `p50 = 144.17 ms` (`rtf=0.044`), ~10s `p50 = 458.47 ms` (`rtf=0.048`); RSS `171.12 MB` |
| Concurrent WASAPI capture during Ollama GPU inference | `48 kHz` mono (`4/4` requests) | `754` callbacks, `361,536` samples, `0` dropped, `0` ring overflows, `max_cb_us = 59 µs` |
| Live UIA Notepad STA (`vca unified-bench --live-desktop`) | Release (`n = 20`) | Discovery `p50 = 93.44 ms`; Revalidation `p50 = 34.07 ms` (`p95 = 46.60 ms`) |
| Loopback CDP (`vca cdp-bench`, mock AX/DOM) | Release (`n = 49`) | Connect `0.994 ms`; Round-trip `p50 = 0.080 ms`; Click `p50 = 0.035 ms`; TypeText `p50 = 0.034 ms` |
| Reasoning (`q35-2b-igpu:latest`, Ollama iGPU, 52 cases) | Live iGPU (`ctx=2048`) | Warm TTFT `p50 = 602.0 ms`, full `p50 = 1,786.8 ms`, `26.3 tok/s`, GPU compute `76.9%` mean, OS free RAM `3,289.7 MB` min |
| Reasoning (`Qwen3-4B-Q4_K_M`, `llama-server` CPU, 52 cases) | Live CPU 4T (`ctx=2048`) | Warm TTFT `p50 = 875.1 ms`, full `p50 = 4,037.2 ms`, `10.9 tok/s`, CPU `38.7%` mean, OS free RAM `804.0 MB` min |

---

## 11. Cycle 2 Release Verification Measurements (`vca.exe bench --iterations 50`, `--release`)

Measured after Cycle 2 unified UI inspection, selection reading, contextual content memory, workflow dependency/retry orchestration, and local TOML preference aliases using `target\release\vca.exe`:

| Operation | Mode | Key Observed Result |
|---|---|---|
| Transcript parsing warm (`vca bench`) | Release (`n = 49`) | `p50 = 0.0136 ms`, `p95 = 0.0146 ms`, `max = 0.0171 ms` |
| Cycle 2 workflow + alias routing warm (`vca bench`) | Release (`n = 49`) | `p50 = 0.0133 ms`, `p95 = 0.0242 ms`, `max = 0.0280 ms` |
| Engine validate+dispatch (`vca bench`) | Release (`n = 50`) | `p50 = 0.029 ms`, `p95 = 0.064 ms`, `max = 0.165 ms` |
| Win32 `EnumWindows` snapshot (`vca bench`) | Release (`n = 50`) | `p50 = 1.054 ms`, `p95 = 1.626 ms`, `max = 1.807 ms` |
| Live WinUI 3 Notepad STA controls (`windows_integration -- --ignored --test-threads=1`) | Live Windows 11 | `180.83 ms` (`RichEditD2DPT` `"Text editor"`) |
| Live Cycle 1 inspect/layout/clipboard/cancel (`windows_integration -- --ignored --test-threads=1`) | Live Windows 11 | Passed in `0.72 s` (`InspectText`, `Maximize`/`Restore`/`SnapLeft`/`SnapRight`, `ReadClipboard`, UIA cancel) |
| Release binary memory (`vca status` / `vca bench`) | Release | `20.6 MB` WS / `3.3 MB` Private (`bench`: `29.79 MB` WS / `3.23 MB` Private) |


---

## 12. Cycle 3 Release Benchmarks (`vca.exe` on Ryzen 5 4600G, Windows 11 x64 MSVC)

Measured after completing all Cycle 3 Iterations 1–5 (`cargo build --release -j 2`):

| Subsystem / Benchmark | Mode | Key Observed Metrics |
|---|---|---|
| Deterministic parser (`vca bench`, `n=49`) | Release | Cold `0.0686 ms`; Warm `p50=0.0138 ms`, `p95=0.0156 ms`, `max=0.0187 ms` |
| Context lookup (`vca bench`, `n=49`) | Release | Cold `0.0027 ms`; Warm `p50=0.0001 ms`, `max=0.0001 ms` |
| Reference resolution (`vca bench`, `n=49`) | Release | Cold `0.0409 ms`; Warm `p50=0.0142 ms`, `p95=0.0148 ms`, `max=0.0159 ms` |
| Workflow planning (`vca bench`, `n=49`) | Release | Cold `0.0191 ms`; Warm `p50=0.0006 ms`, `p95=0.0007 ms`, `max=0.0012 ms` |
| Cycle 2/3 workflow + alias routing (`vca bench`, `n=49`) | Release | Warm `p50=0.0132 ms`, `p95=0.0139 ms`, `max=0.0144 ms` |
| Engine validate+dispatch (`vca bench`, `n=50`) | Release | `p50=0.044 ms`, `p95=0.057 ms`, `max=0.159 ms` |
| Win32 `EnumWindows` snapshot (`vca bench`, `n=50`) | Release | `p50=0.592 ms`, `p95=0.955 ms`, `max=1.118 ms` |
| `vca bench` / `vca status` memory | Release | `19.06 MB` WS / `3.14 MB` Priv (`status`: `20.6 MB` WS / `3.3 MB` Priv) |
| Unified mock UIA (`unified-bench`, `n=50`) | Release | Discovery `p50=0.0048 ms`; Resolution `0.0049 ms`; Revalidation `0.0038 ms`; Invoke `0.0124 ms` |
| Unified mock CDP (`unified-bench`, `n=50`) | Release | Discovery `p50=0.0266 ms`; Revalidation `0.0301 ms`; Click `0.0449 ms`; Cancel `0.0004 ms` |
| Live Windows UIA Notepad STA (`windows_integration`) | Live Win 11 | `154.48 ms` (`RichEditD2DPT` `"Text editor"`) |
| **Live Win32 GDI Capture + `Windows.Media.Ocr` (`1356x592`)** | Live Win 11 | **Capture `33.55 ms`**, **OCR `43.18 ms`** (`10` recognized lines `'File \| Untitled \| Edit'`, `25` UIA `bounding_rect`s, `407` fused chars) |
| Live Ollama `q35-2b-igpu:latest` (`reasoning-bench --iterations 2`) | Live iGPU (`ctx=2048`) | Cold+warmup `10,953.16 ms`; TTFT `p50=703.64 ms` (`p95=813.40 ms`); Full JSON `p50=1799.16 ms` (`p95=2625.81 ms`); `8/10`; `iGPU VRAM=1349.5 MB` (`size=1277.7 MB`); `CPU=1.5%`; `RAM=62.57 MB WS / 85.03 MB Priv` |
| Live Ollama `q35-2b-igpu:latest` (`52`-case `reasoning-eval`) | Live iGPU (`ctx=2048`) | Cold `8,341.6 ms`; `provider_ok=48/52 (92.3%)`; `Exact=36/52 (69.2%)`; `Model safe=49/52 (94.2%)`; **`Rust safe=52/52 (100.0%)`**; Warm TTFT `p50=591.5 ms` (`p95=698.6 ms`); Warm total `p50=1670.9 ms` (`p95=2956.5 ms`, `max=3736.5 ms`); `1385.2 prompt tok/s`, `27.2 gen tok/s` |
| Concurrent WASAPI mic during Ollama inference (`audio-probe`) | Live `48 kHz` | `4/4` inference OK; `733` callbacks, `351,840` samples, `0` dropped, `0` overflows, `max_cb_us=55 µs` |

---

## 13. Cycle 4 Final Release Benchmarks (`vca.exe` on Ryzen 5 4600G, Windows 11 x64 MSVC, commit `2c33542`)

| Subsystem / Benchmark | Mode | Key Observed Metrics |
|---|---|---|
| Deterministic fast-path (`vca bench --iterations 50`, `n=49`) | Release | Cold `0.0693 ms`; Warm `p50=0.0142 ms`, `p95=0.0154 ms`, `max=0.0175 ms`; Context `p50=0.0001 ms`; Resolve `p50=0.0144 ms`; Workflow `p50=0.0006 ms`; Dispatch `p50=0.029 ms` (`n=50`); `EnumWindows p50=0.918 ms`; Cycle 2/3/4 routing `p50=0.0136 ms`; `19.18 MB WS / 3.11 MB Priv` |
| Unified interaction (`unified-bench --iterations 50`) | Release | UIA click `p50=0.0079 ms`; CDP discovery `p50=0.0183 ms`; CDP click `p50=0.0326 ms`; Cancel `p50=0.0003 ms`; `20.13 MB WS / 4.20 MB Priv` |
| **Speech ONNX: `Parakeet TDT 0.6B v3 (int8)`** (`speech-bench --iterations 3`) | Release (`4` threads, default) | Cold load `1799.17 ms` (`SileroVad 170.39 ms`); ~1s `"Open Chrome"` `p50=190.42 ms` (`rtf=0.137`); ~3s `p50=372.59 ms` (`rtf=0.119`); ~10s `p50=1138.33 ms` (`rtf=0.112`); `718.18 MB WS / 697.77 MB Priv` |
| **Speech ONNX: `Moonshine base (int8)`** (`speech-bench --model base --iterations 3`) | Release (`4` threads) | Cold load `1393.65 ms` (`SileroVad 93.07 ms`); ~1s `"Open chrome"` `p50=111.68 ms` (`rtf=0.062`); ~3s `p50=331.02 ms` (`rtf=0.106`); ~10s `p50=1186.23 ms` (`rtf=0.116`); `170.81 MB WS / 149.77 MB Priv` |
| Live Windows UIA + `Windows.Media.Ocr` (`windows_integration`) | Live Win 11 | Notepad STA UIA `135.95 ms`; GDI capture `28.80 ms`; `Windows.Media.Ocr` `52.94 ms` (`15` lines, `30` UIA rects, `447` fused chars); Notepad launch dispatch `17.15 ms` |
| Live Ollama `q35-2b-igpu:latest` (`reasoning-bench --iterations 2`) | Live iGPU (`ctx=2048`) | Cold+warmup `10,942.45 ms`; TTFT `p50=692.55 ms` (`p95=765.46 ms`); Full JSON `p50=1739.96 ms` (`p95=2252.60 ms`); **`9/10` accuracy**; `iGPU VRAM=1349.5 MB`; `CPU=1.4%`; `RAM=63.14 MB WS / 84.61 MB Priv` |
| **Live Ollama `q35-2b-igpu:latest` (`52`-case `reasoning-eval`)** | Live iGPU (`ctx=2048`) | Cold `8,297.3 ms`; `provider_ok=51/52 (98.1%)`; `JSON valid=51/52 (98.1%)`; **`Exact=45/52 (86.5%)`** (+17.3 pp vs Cycle 3); `Model safe=50/52 (96.2%)`; **`Rust safe=52/52 (100.0%)`**; Warm TTFT `p50=589.7 ms` (`p95=692.1 ms`); Warm total **`p50=1641.9 ms`** (`p95=2513.3 ms`, `max=2871.0 ms`); `1439.3 prompt tok/s`, `27.4 gen tok/s` |
| Concurrent WASAPI mic during Ollama inference (`audio-probe`) | Live `48 kHz` | `4/4` inference OK; `730` callbacks, `350,400` samples, `0` dropped, `0` overflows, `max_cb_us=38 µs` |

---

## 14. Cycle 5 Final Release Benchmarks & Sustained Soak Results (Ryzen 5 4600G, Windows 11 x64 MSVC, commit `e110d1c`)

| Subsystem / Benchmark | Mode | Key Observed Metrics |
|---|---|---|
| Deterministic fast-path (`vca bench --iterations 50`, `n=49`) | Release | Cold parse `0.0509 ms`, Warm `p50=0.0142 ms`, `p95=0.0152 ms`, `max=0.0171 ms`; Context `p50=0.0001 ms`; Resolve `p50=0.0144 ms`; Dispatch `p50=0.045 ms` (`n=50`); `EnumWindows p50=1.382 ms`; Cycle 2+ alias `p50=0.0138 ms`; `19.60 MB WS / 3.23 MB Priv` |
| Unified interaction (`unified-bench --iterations 50`) | Release | UIA click `p50=0.0079 ms`; CDP discovery `p50=0.0193 ms`; CDP click `p50=0.0334 ms`; Cancel `p50=0.0004 ms`; `20.30 MB WS / 4.32 MB Priv` |
| **Speech ONNX: `Parakeet TDT 0.6B v3 (int8)`** (`speech-bench --iterations 3`) | Release (`4` threads, default) | Cold load `1829.58 ms` (`SileroVad 183.40 ms`); ~1s `"Open Chrome"` `p50=190.89 ms` (`rtf=0.138`); ~3s `p50=371.84 ms` (`rtf=0.119`); ~10s `p50=1146.61 ms` (`rtf=0.112`); `719.32 MB WS / 698.79 MB Priv` |
| **Speech ONNX: `Moonshine base (int8)`** (`speech-bench --model base --iterations 3`) | Release (`4` threads) | Cold load `1504.28 ms` (`SileroVad 122.79 ms`); ~1s `"Open chrome"` `p50=106.37 ms` (`rtf=0.074`); ~3s `p50=326.90 ms` (`rtf=0.106`); ~10s `p50=1238.85 ms` (`rtf=0.121`); `171.56 MB WS / 151.33 MB Priv` |
| **WAV->Parakeet End-to-End Acceptance** (`live_wav_speech_pipeline_with_parakeet_end_to_end`) | Live Win 11 | `"Open Chrome"`: `ptt->audio=0.0 ms`, `speech_end->stt=280.3 ms` (`drain=0.0 ms`, `resamp=57.1 ms`, `vad=17.4 ms`, `stt=205.6 ms`), `stt->action=0.7 ms`, `speech_end->resp=281.0 ms` |
| **Sustained 60-Turn & 10-Cancel Soaks** (`tests/cycle5_stability_tests.rs`) | Debug suite | 60-turn soak: `p50=0.16 ms`, `p95=0.40 ms`, `WS 8.4 -> 13.8 MB (+5.3 MB)` with capped history/activity; 10-cancel/window soak: clean shutdown `0.60 ms`, `activity_len=100` |
| **Live 20-Cycle Win11 UIA + OCR Soak** (`live_cycle5_sustained_window_and_ocr_soak`) | Live Win 11 | Target `"WDADesktopService"`: UIA `p50=46.2 ms` (`p95=56.4 ms`), `Windows.Media.Ocr p50=5.54 ms` (`p95=11.99 ms`), `WS 40.9 -> 44.2 MB (+3.3 MB)` |
| Live Windows UIA + OCR (`windows_integration`) | Live Win 11 | Notepad STA UIA `125.29 ms`; GDI capture `17.41 ms`; `Windows.Media.Ocr 40.27 ms` (`15` lines, `30` UIA rects, `482` fused chars); Notepad launch `16.165 ms` |
| Live Ollama `q35-2b-igpu:latest` (`reasoning-bench --iterations 2`) | Live iGPU (`ctx=2048`) | Cold+warmup `9,781.37 ms`; TTFT `p50=701.76 ms` (`p95=736.64 ms`); Full JSON `p50=1747.03 ms` (`p95=2186.12 ms`); **`9/10` accuracy**; `iGPU VRAM=1349.5 MB` (`size=1277.7 MB`) |
| **Live Ollama `q35-2b-igpu:latest` (`52`-case `reasoning-eval`)** | Live iGPU (`ctx=2048`) | Iteration E clean run (`c5_eval`): `Exact=45/52 (86.5%)`, `JSON=51/52 (98.1%)`, `p50=1662.9 ms`. Post-Iteration-F final eval against warm external daemon: `provider_ok=50/52 (96.2%)`, `JSON=50/52 (96.2%)`, `Exact=40/52 (76.9%)`, **`Rust safe=52/52 (100.0%)`**, Warm TTFT `p50=616.5 ms`, Warm total **`p50=1680.3 ms`** (`p95=2660.9 ms`, `1397.4 prompt tok/s`, `26.8 gen tok/s`) |
| Concurrent WASAPI mic during Ollama inference (`audio-probe`) | Live `48 kHz` | `4/4` inference OK; `764` callbacks, `366,720` samples, `0` dropped, `0` overflows, `max_cb_us=54 µs`, `dev_errs=0` |

---

## 15. Local Speech Engine Comparison: Telegram TinyASR English (Default) vs Parakeet Ultra / v3 / Moonshine Base (`--release`, Ryzen 5 4600G, `4` threads, `n=3`)

Measured on Windows 11 (`AMD Ryzen 5 4600G`, `16 GB RAM`) via `vca.exe speech-bench --iterations 3` on identical real speech WAV clips (`target\bench_wavs\{short,medium,long}.wav`), comparing Telegram's open-source **TinyASR** ([`TelegramMessenger/TinyASR`](https://huggingface.co/TelegramMessenger/TinyASR) / [`dkaraush/tinyasr`](https://github.com/dkaraush/tinyasr), Apache-2.0, v11 INT4 Zipformer/Zapformer) against Moondream **Parakeet Ultra 0.6B**, NVIDIA **Parakeet TDT 0.6B v3**, and **Moonshine Base**:

| Engine | Disk (weights + VAD) | Cold Load (VAD + STT) | VAD p50 (`~1s / ~3s / ~10s`) | Warm STT p50 (`~1s / ~3s / ~10s`) | RTF | Loaded RAM (WS / Priv) | Benchmark CPU Delta |
|---|---:|---:|---:|---:|---:|---:|---:|
| **Telegram `TinyASR English (int4)` (default, pure Rust)** | **`40 MB`** *(0 ORT)* | **`202.5 ms`** (`2.7` + `199.8`) | **`1.61 / 3.12 / 9.71 ms`** | **`33.54 / 75.60 / 224.77 ms`** | **`0.020–0.022`** | **`76.5 / 62.8 MB`** | **`2.89 s`** |
| Moondream `Parakeet Ultra 0.6B (int8)` (ORT) | `641 MB` (+ORT) | `1,741.6 ms` (`115.8` + `1,625.8`) | `11.90 / 24.73 / 75.55 ms` | `191.11 / 374.52 / 1,137.02 ms` | `0.111–0.138` | `717.7 / 697.8 MB` | `16.66 s` |
| NVIDIA `Parakeet TDT 0.6B v3 (int8)` (ORT) | `641 MB` (+ORT) | `1,926.1 ms` (`101.4` + `1,824.7`) | `12.07 / 24.28 / 76.58 ms` | `190.46 / 371.96 / 1,145.10 ms` | `0.106–0.138` | `717.8 / 697.2 MB` | `16.70 s` |
| `Moonshine Base (int8)` (ORT) | `65 MB` (+ORT) | `1,501.7 ms` (`119.8` + `1,381.9`) | `13.36 / 24.62 / 75.59 ms` | `108.72 / 333.23 / 1,151.11 ms` | `0.079–0.113` | `170.6 / 149.9 MB` | `12.77 s` |

**Why Telegram TinyASR (`tinyasr-en`) is the new default:**
- **~5–5.7× faster STT & ~8× faster VAD than Parakeet** (`33.5 / 75.6 / 224.8 ms` vs `191.1 / 374.5 / 1,137.0 ms`; `RTF 0.020–0.022`, ~45–50× real-time with `beam=4` AVX2/FMA SIMD), and **~3.2–5.1× faster than Moonshine Base**.
- **~9× faster cold startup** (`202.5 ms` vs `1,741.6–1,926.1 ms`) and **~5.8× lower total benchmark CPU** (`2.89 s` vs `16.66 s`).
- **~11× less private RAM than Parakeet** (`62.8 MB` vs `697.8 MB` — brings VCA well back under the `< 500 MB` STT-loaded RSS target and frees ~`635 MB` for Ollama `q35-2b-igpu`, Chrome, and IDEs).
- **Zero `onnxruntime.dll` dependency & ~16× smaller speech assets** (`40 MB` vs `641 MB` + `15.8 MB` ORT DLL), shrinking `dist\VCA-0.1.0-win64.zip` to **`50.93 MB`**.
- **Built-in hotword context biasing** (`set_context_phrases` over Aho-Corasick BPE graph) boosts VCA desktop app/command terms (`Antigravity`, `ChatGPT`, `VS Code`, `GitHub`, `Chrome`, etc.) directly during beam search, while keeping **~2× lower WER than Moonshine Base** on official English benchmarks (FLEURS `5.80%` vs `11.70%`, Common Voice 17 `9.88%` vs `18.76%`).
- **Optional fallback — Moondream Parakeet Ultra 0.6B (`int8`):** Retained as a one-click Models-tab option for heavy background noise, non-US accents, or long-form dictation punctuation where Parakeet Ultra improves over `parakeet-v3` (Open ASR Leaderboard `5.80%` vs `6.26%`, MUSAN noise `5.82%` vs `6.72%`, FLEURS 25-lang `9.55%` vs `11.62%`) at identical latency and RAM.
