# Vendored Upstream: Telegram `tinyasr`

- **Models (Hugging Face):** https://huggingface.co/TelegramMessenger/TinyASR (published by Telegram)
- **Runtime Repository:** https://github.com/dkaraush/tinyasr
- **Pinned Commit:** `8fe38ebb62eb4a3e20956a19eebe41331d333bcf` (`2027-01-02`, library version `11` / TZF8)
- **License:** Apache-2.0 (see `LICENSE`)
- **Why chosen for VCA:** On AMD Ryzen 5 4600G (`--release`, 4 threads), Telegram's `en.tzf` v11 INT4 runs **~5–5.7× faster** than Parakeet (`33.5 / 75.6 / 224.8 ms` vs `191.1 / 374.5 / 1,137.0 ms`), uses **~11× less private RAM** (`62.8 MB` vs `697.8 MB`), cold-loads **~9× faster** (`202.5 ms` vs `1,741.6 ms`), requires **zero `onnxruntime.dll`**, and adds built-in hotword context biasing (`set_context_phrases`).
- **Why vendored:** The upstream git repository commits ~1.5–2 GB of `.tzf.gz` model archives inside `models/`, and `crates.io`'s `tinyasr 0.1.0` predates library v11 (`en.tzf.gz` + embedded `.tpnc` + AVX2 Zapformer kernels). Vendoring only the 24 pure-Rust source files (~940 KB, zero dependencies) keeps VCA builds fast, offline, and reproducible until a v11+ release is published on `crates.io`.
