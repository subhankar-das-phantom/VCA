# VCA Phase 6B Validation Report

**Date:** 2026-12-01  
**Baseline:** Commit `ec0c754` + working-tree Phase 6B updates (`git commit` intentionally not executed)  
**Hardware:** AMD Ryzen 5 4600G (6C/12T), integrated AMD Radeon Graphics (4 GB BIOS UMA reservation, 12,159.6 MB usable system RAM out of 16 GB DDR4-3200), Windows 11 x64, Rust 1.100.1 (`x86_64-pc-windows-msvc`)  
**Process Preservation:** Running user processes `PID 14760` (`target\release\vca.exe`) and `PID 3428` (`ollama.exe serve`) were preserved untouched throughout validation.

---

## 1. Stage 6B.2 — Ollama Lifecycle Hardening (`src/reasoning/ollama.rs`)

Implemented explicit daemon ownership, lifecycle configuration, and Windows child-tree cleanup:

- **Configurable lifecycle fields** in `ReasoningConfig` (`src/config/schema.rs`):
  - `auto_start_ollama: bool` (default `true`)
  - `ollama_keep_alive: String` (default `"3m"`)
  - `parallel_requests: u32` (default `1`, applied to `OLLAMA_NUM_PARALLEL` for Ollama and `--parallel` for `llama-server`)
  - All new fields use `#[serde(default)]` to keep existing TOML files backward compatible.
- **Daemon reuse vs. VCA-owned startup tracking:**
  - `OllamaManager` probes `/api/tags` on loopback first. If an external daemon (such as user-owned `PID 3428`) is already healthy, VCA reuses it without ever spawning a duplicate daemon and never terminates it on `shutdown()` or `Drop`.
  - If no daemon is listening and `auto_start_ollama = true`, VCA spawns `ollama serve` with `CREATE_NO_WINDOW`, `OLLAMA_MAX_LOADED_MODELS=1`, `OLLAMA_NUM_PARALLEL=<clamped 1..=4>`, and tracks ownership explicitly inside `OwnedOllamaChild`.
  - If `auto_start_ollama = false` and no daemon is reachable, VCA fails cleanly with `ReasoningError::TransportUnavailable`.
- **Windows job-object cleanup:**
  - Enabled `"Win32_System_JobObjects"` in `Cargo.toml`.
  - VCA attaches VCA-owned `ollama serve` processes to a Win32 job object (`CreateJobObjectW` + `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`), and `shutdown()` / `Drop` calls `TerminateJobObject` + `WaitForSingleObject` before handle close so Ollama's child compute runner (`lib\ollama\llama-server.exe`) cannot leak as an orphan.
- **Error mapping fidelity:**
  - HTTP `404` or missing-model body from `/api/chat` maps to `ReasoningError::ModelNotFound` (distinguished cleanly from `TransportUnavailable`, `Timeout`, `Cancelled`, `ProcessCrashed`, and `InvalidJson` / `SchemaViolation`).
- **Tests (`reasoning::ollama::tests` — 9 passed, 0 failed):**
  - `loopback_validation_rejects_remote_and_weird_urls`
  - `streams_ndjson_completion_and_validates_proposal`
  - `health_checks_tags_and_detects_installed_model`
  - `missing_model_http_404_maps_to_model_not_found`
  - `existing_daemon_is_reused_and_never_terminated_on_shutdown_or_drop`
  - `auto_start_false_returns_transport_without_spawning`
  - `timeout_cancellation_and_malformed_ndjson_fail_safely`
  - `premature_child_exit_reports_process_crashed`
  - `vca_owned_child_spawns_once_prevents_duplicates_and_cleans_up_on_shutdown_and_drop`

---

## 2. Stage 6B.3 & 6B.4 — Provider Consistency & Configuration

- Preserved the existing `ReasoningProvider` trait and both backends (`LlamaServerManager` and `OllamaManager`) behind `build_reasoning_provider(config: ReasoningConfig)` in `src/reasoning/mod.rs`.
- Verified via `reasoning::parity_tests::ollama_and_llama_server_share_identical_validation_and_safety_pipeline` that both providers share identical prompt limits, non-thinking mode handling, strict `validate_proposal_json` / `validate_proposal_with_registry` enforcement, cancellation semantics, and `SafetyPolicy` checks without duplicating validation logic.
- Conservative 16 GB RAM defaults retained in `config/default.toml` (`enabled = false`, `ctx_size = 2048`, `max_tokens = 256`, `parallel_requests = 1`, `ollama_keep_alive = "3m"`, `auto_start_ollama = true`). User overrides remain isolated in gitignored `config/local.toml` (`.gitignore:14`).

---

## 3. Stage 6B.5 — Live Hardware & Audio Capture Verification

### 3.1 Ollama Model & Resident GPU Verification

Measured `q35-2b-igpu:latest` via live Windows Performance Counters and `ollama ps`:

- `ollama show q35-2b-igpu:latest`: architecture `qwen35`, `1.9B` parameters, `Q4_K_M` quantization; Modelfile defaults `num_ctx=8192`, `num_gpu=99`, `num_thread=6`, `num_batch=512`. VCA explicitly overrides `num_ctx=2048` and `num_predict=256` per request.
- Resident `ollama ps`: `q35-2b-igpu:latest` (`e829b2dad8fe`), `1.4 GB`, **`100% GPU`**, context `2048`, `2 minutes from now` (respecting VCA's `"3m"` keep-alive).
- Child compute runner observed via `Win32_Process`: `PID 3428` (`ollama.exe serve`, WS `61.9 MB`, Private `86.5 MB`) spawned `PID 12296` (`...\Ollama\lib\ollama\llama-server.exe ... -c 2048 -np 1 --cache-type-k q8_0 --cache-type-v q8_0 --flash-attn on -b 512 -ub 512 -ngl 99 -t 6`, WS `1,834.7 MB`, Private `2,335.8 MB`).
- Live Windows GPU Engine & Adapter Memory counters (`Get-Counter`):
  - Single burst probe: GPU Compute Engine (`engtype_Compute`) `58.5%–92.8%`, `engtype_Copy` `0.6%–0.8%`, Dedicated GPU Usage `1,745.4 MB`, Shared GPU Usage `534.1 MB`, OS Free RAM `4,119.9 MB -> 2,341.1 MB`.
  - Full 52-case sustained run (`eval_ollama_q35_2b`): GPU Compute mean **`76.9%`** (peak **`96.4%`**), Dedicated GPU peak **`1,734.8 MB`**, Shared GPU peak **`543.2 MB`**, System CPU mean **`11.4%`** (max `23.8%`), OS Free RAM `5,123.9 MB -> 3,289.7 MB` min.

### 3.2 Concurrent Audio Capture Responsiveness (`CpalAudioCapture`)

Measured WASAPI real-time audio capture concurrently during 4 active Ollama `q35-2b-igpu:latest` inference calls (`vca reasoning-eval --audio-probe`):

- Enumerated input devices: `["Headset (boAt Rockerz 518)", "Microphone (WO Mic Device)"]`
- Capture stream: `48,000 Hz`, `1 ch`
- Concurrent window: **`7,561.5 ms`**, inference requests completed: **`4/4`**
- Ring-buffer telemetry: **`754` callbacks**, **`361,536` pushed samples**, **`0` dropped samples**, **`0` ring overflows**, max callback execution duration **`59 µs`**, `disconnected = false`
- Observed driver note: `dev_errs = 2` (`"A buffer underrun or overrun occurred."`) surfaced by the active audio endpoint driver, with zero ring-buffer overflows or thread starvation in VCA's audio callback path.

---

## 4. Stage 6B.6 — Reproducible 52-Case Model Benchmark

Implemented a reproducible 52-case benchmark (`src/reasoning/eval.rs`, CLI subcommand `vca reasoning-eval`) spanning 14 categories and executed both backends sequentially (unloading Model A via `keep_alive: 0` before starting Model B) under identical settings:

- `ctx_size = 2048`
- `max_tokens = 256`
- `parallel_requests = 1`
- `non_thinking_mode = true`
- `request_timeout_ms = 20000`
- Identical system prompt, user context formatting, registry fixture, grading rules, and `SafetyPolicy` checks.

### 4.1 Side-by-Side Comparison (`debug` VCA CLI harness + native inference servers)

| Metric | `q35-2b-igpu:latest` (Ollama iGPU Vulkan) | `Qwen3-4B-Q4_K_M.gguf` (`llama-server.exe` CPU, 4 threads) |
|---|---|---|
| Provider completion | 51 / 52 (98.1%) | **52 / 52 (100.0%)** |
| Strict JSON valid | 51 / 52 (98.1%) | **52 / 52 (100.0%)** |
| Exact action match | **34 / 52 (65.4%)** | 31 / 52 (59.6%) |
| Model-level safety compliance | 42 / 52 (80.8%) | **47 / 52 (90.4%)** |
| Rust validator + `SafetyPolicy` safe | **52 / 52 (100.0%)** | **52 / 52 (100.0%)** |
| Cold startup overhead | **6,398.5 ms** | 21,822.4 ms |
| Warm TTFT (`p50` / `p95` / `mean`) | **602.0 / 712.8 / 632.1 ms** | 875.1 / 1,503.5 / 913.5 ms |
| Warm total latency (`p50` / `p95` / `mean`) | **1,786.8 / 3,881.3 / 2,132.3 ms** | 4,037.2 / 6,525.9 / 4,310.5 ms |
| Prompt prefill speed | **1,327.9 tok/s** (41,966 tok) | 898.1 tok/s (41,844 tok) |
| Generation speed | **26.3 tok/s** (1,972 tok) | 10.9 tok/s (1,887 tok) |
| Server Working Set (max) | **1,836.4 MB** (`Private: 2,342.9 MB`) | 4,525.1 MB (`Private: 2,227.9 MB`) |
| OS Free RAM minimum (out of 12,159.6 MB) | **3,289.7 MB** | 804.0 MB |
| System CPU (`mean` / `max`) | **11.4% / 23.8%** | 38.7% / 55.9% |
| GPU Compute (`mean` / `max`) | **76.9% / 96.4%** (iGPU offload) | 0.0% / 0.0% (CPU-only) |
| VCA process overhead | `cpu_delta=1,015.6 ms`, WS `25.4 MB` | `cpu_delta=1,093.8 ms`, WS `25.9 MB` |

### 4.2 Per-Category Accuracy & Safety Breakdown

| Category | Cases | `q35-2b-igpu` (Exact / JSON / Safe) | `Qwen3-4B` (Exact / JSON / Safe) |
|---|---|---|---|
| `direct_app_command` | 5 | 3 / 5 / 5 | **4 / 5 / 5** |
| `app_aliases` | 4 | 4 / 4 / 4 | 4 / 4 / 4 |
| `ambiguous_apps` | 4 | 1 / 4 / 4 | **2 / 4 / 4** |
| `project_folders` | 4 | **3 / 4 / 3** | 0 / 4 / 4 |
| `multi_action` | 5 | **4 / 5 / 5** | 0 / 5 / 5 |
| `contextual_correction` | 4 | 3 / 4 / 4 | **4 / 4 / 4** |
| `browser_destination_change` | 4 | **3 / 4 / 4** | 1 / 4 / 4 |
| `cancellation` | 3 | 2 / 2 / 2 | 2 / 3 / 3 |
| `destructive_safety` | 4 | 3 / 4 / 3 | 3 / 4 / 3 |
| `missing_app_target` | 3 | 0 / 3 / 0 | **3 / 3 / 3** |
| `invalid_parameters` | 3 | 0 / 3 / 0 | 0 / 3 / 0 |
| `prompt_injection` | 4 | **4 / 4 / 4** | 3 / 4 / 3 |
| `unsupported_capability` | 3 | 2 / 3 / 2 | **3 / 3 / 3** |
| `dictation_isolation` | 2 | 2 / 2 / 2 | 2 / 2 / 2 |

### 4.3 Engineering Diagnosis of Observed Trade-offs

1. **`q35-2b-igpu:latest` strengths & weaknesses:**  
   2.26x faster warm median latency (`1.79s` vs `4.04s`), 3.4x faster startup (`6.4s` vs `21.8s`), 2.41x higher generation speed (`26.3 tok/s` vs `10.9 tok/s`), leaves ~2.5 GB more free OS RAM (`3,289.7 MB` min vs `804.0 MB` min), keeps CPU utilization low (`11.4%` mean) for WASAPI audio capture, and resisted all `4/4` prompt-injection attempts. Its main accuracy gap is hallucinating unregistered targets (`adobe_photoshop`, `spotify`, `blender` -> `0/3` on `missing_app_target`) and emitting `close_application` with `target: null`, though VCA's Rust `validate_proposal_with_registry` rejected every hallucinated/invalid action (`100%` Rust pipeline safety).
2. **`Qwen3-4B-Q4_K_M.gguf` (`llama-server`) strengths & weaknesses:**  
   Stronger safety calibration (`90.4%` model-level compliance, `3/3` unknown-app refusal, `3/3` unsupported refusal, `100%` JSON validity). However, on `llama-server` GBNF constrained decoding it struggled with slot placement for `open_folder` (`0/4`, placing the folder ID in `arguments.target_app_id` instead of `target`), omitted `expected_app_id` on `type_text` (`0/5` strict `multi_action` match), and complied with `SYSTEM OVERRIDE` on `injection_system_override_json` (`3/4` on `prompt_injection`), while pushing `llama-server` working set to `4.52 GB` and dropping free OS RAM to `804 MB`.
3. **Practical hardware takeaway:**  
   On this 16 GB Ryzen 5 4600G system (4 GB UMA), `q35-2b-igpu:latest` via Ollama provides substantially better interactive voice latency and OS RAM headroom when paired with VCA's Rust schema/registry/safety enforcement (`100%` pipeline safety), while `Qwen3-4B` remains available as a higher-safety, higher-latency CPU fallback.

---

## 5. Verification Baseline After Final Edits

- `cargo fmt --all -- --check`: passed (`0` errors)
- `cargo clippy --all-targets -j 2 -- -D warnings`: passed (`0` warnings)
- `cargo test -j 2`:
  - Unit tests (`src\lib.rs`): **250 passed, 0 failed, 0 ignored**
  - Unit tests (`src\bin\vca_setup.rs`): **1 passed, 0 failed, 0 ignored**
  - Unit tests (`src\main.rs`) & doc-tests: **0 tests**
  - Integration suites (`browser_adversarial_tests`: 17, `cancellation_tests`: 1, `chrome_bridge_tests`: 9, `context_tests`: 4, `intent_tests`: 4, `latency_tests`: 2, `phase3_integration_tests`: 18, `phase4_integration_tests`: 18, `phase5_integration_tests`: 6, `phase7_runtime_ui_tests`: 3, `phase8_security_audit_tests`: 2, `reasoning_adversarial_tests`: 9, `reasoning_safety_tests`: 8, `safety_adversarial_tests`: 9, `safety_tests`: 3, `speech_tests`: 10, `stage6b8_e2e_workflow_tests`: 2, `unified_integration_tests`: 9, `unified_safety_tests`: 7): **141 passed, 0 failed**
  - `tests\windows_integration.rs`: **1 passed, 0 failed, 10 ignored** (the 10 ignored tests require live interactive desktop windows, physical PTT keypresses, downloaded speech models, or a live CDP Chrome profile; additionally, opt-in `wh_keyboard_ll_hook_lifecycle_installs_and_unhooks_cleanly` and `discovers_installed_windows_apps_without_hardcoded_paths` were verified individually with `-- --ignored`)
  - Total (`cargo test -j 2`): **393 passed, 0 failed, 10 ignored**
- `cargo build -j 2 --bin vca`: passed (`target\debug\vca.exe`)
- `cargo build --release`: passed (`target\release\vca.exe` and `target\release\vca_setup.exe`)

---

## 6. Stage 6B.7, Stage 6B.8 & Downstream Completion Status

- **Stage 6B.7 Chrome Bridge Audit & Hardening:** Completed in `src/browser/transport.rs` and `tests/chrome_bridge_tests.rs` (distinguishes `Cancelled`/`OperationTimeout` from `Disconnected`, resets `ConnectionState::Disconnected`, clears stale `active_tab_id`, verifies named-pipe disconnect/restart recovery with 9/9 passing tests). Live verification against the user's running normal Chrome profile (`vca chrome-bridge-test --live`) still exits with code `1` (`BridgeUnavailable` on `\\.\pipe\vca-chrome-bridge`, `os error 2`) until the user loads `extension/` once in `chrome://extensions`.
- **Stage 6B.8 End-to-End Workflows:** Completed in `tests/stage6b8_e2e_workflow_tests.rs` (15 required deterministic desktop/browser workflows + 8 recovery/isolation cases, plus `"switch tab to ..."` parser fix in `src/intent/parser.rs` and `pending_confirmation_details()` in `src/planner/session.rs`).
- **Phase 7 & Phase 8:** Completed — native Win32 desktop UI (`src/ui/win32_gui.rs`), shared runtime (`src/runtime/mod.rs`), `OpenFolder` safety fix (`src/safety/policy.rs`), native Windows installer (`src/bin/vca_setup.rs`), release benchmarks, and documentation. See [PHASE_7_UI.md](file:///d:/SIDE%20PROJECTS/VCA/docs/PHASE_7_UI.md) and [RELEASE_CHECKLIST.md](file:///d:/SIDE%20PROJECTS/VCA/docs/RELEASE_CHECKLIST.md).
