# VCA Models Directory

Local speech-to-text, VAD, and optional Phase 6 small reasoning GGUF models are stored here (or resolved automatically across `<exe_dir>\models\` and `%LOCALAPPDATA%\VCA\models\`). Weights are never committed to git and never silently downloaded during normal startup. In the VCA Desktop GUI, **ACTIVE & AVAILABLE LOCAL MODELS** discovers local Speech ONNX (`parakeet-tdt-0.6b-v3-int8`, `moonshine-base`, `moonshine-tiny`), Ollama (`%OLLAMA_MODELS%` + live API), and `models\llm\*.gguf` files with live **Use / Offload** controls.

## Phase 2 Default Model Assets & Download Sources

Run `vca models download` explicitly to fetch the default MIT-licensed speech models (~32.2 MB total):

| File (`models/` relative) | Upstream Source | Exact Size | License |
|---|---|---|---|
| `silero_vad_v4.onnx` | `https://github.com/snakers4/silero-vad/raw/v4.0/files/silero_vad.onnx` | 1,807,522 bytes (~1.72 MB) | **MIT** |
| `moonshine-tiny/encoder_model.int8.onnx` | `https://huggingface.co/onnx-community/moonshine-tiny-ONNX/resolve/main/onnx/encoder_model_int8.onnx` | 7,919,835 bytes (~7.55 MB) | **MIT** |
| `moonshine-tiny/decoder_model_merged.int8.onnx` | `https://huggingface.co/onnx-community/moonshine-tiny-ONNX/resolve/main/onnx/decoder_model_merged_int8.onnx` | 20,189,512 bytes (~19.25 MB) | **MIT** |
| `moonshine-tiny/tokenizer.json` | `https://huggingface.co/onnx-community/moonshine-tiny-ONNX/resolve/main/tokenizer.json` | 3,761,754 bytes (~3.59 MB) | **MIT** |

## Runtime & Optional Model Audit

| Component / Model | Purpose | Approximate Disk Size | License | Deployment Notes |
|---|---|---|---|---|
| **ONNX Runtime (`onnxruntime.dll`)** | Local CPU execution runtime (`ort 2.0.0-rc.13`) | ~25–35 MB | **MIT** | Prebuilt binary fetched/linked by `ort`; ship Microsoft MIT notice in release bundles. Zero CUDA runtime required. |
| **Silero VAD v4 ONNX** | Local speech endpoint detection (`480` samples / 30 ms @ 16 kHz) | ~1.72 MB | **MIT** | Preloaded once on dedicated speech worker (`1` intra-op thread). |
| **Moonshine Tiny INT8 ONNX** | Default fast local English STT | ~30.4 MB | **MIT** | Variable-length CPU inference (0.1s–64s bounds, no 30s padding); warmed once on worker startup. |
| **Parakeet-TDT 0.6B INT8 ONNX (optional)** | High-accuracy offline dictation | ~600–670 MB | **CC-BY-4.0** (v2) / **NVIDIA Open Model** (v3) | Optional user download; preserve upstream attribution/license terms. |
| **Phase 6 `llama-server.exe` (`ggml-org/llama.cpp`)** | Local loopback HTTP GGUF runtime (`models/llama/`) | ~25 MB zip | **MIT** | CPU AVX2 Windows x64 binary (`b12859`); loopback `127.0.0.1` only. |
| **Phase 6 Qwen3-1.7B `Q4_K_M` GGUF (`unsloth/Qwen3-1.7B-GGUF`)** | Initial small reasoning candidate (`models/llm/`) | 1,107,409,472 bytes (~1.03 GiB) | **Apache-2.0** | Tested first candidate (`5/10` accuracy; ~1.06 GB private RAM). |
| **Phase 6 Qwen3-4B `Q4_K_M` GGUF (`unsloth/Qwen3-4B-GGUF`)** | Larger 4B reasoning candidate (`models/llm/`) | ~2.32 GiB | **Apache-2.0** | Evaluated because 1.7B did not meet target intent accuracy. |
