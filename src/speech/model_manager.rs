use crate::config::SpeechConfig;
use crate::speech::SpeechError;
use flate2::read::GzDecoder;
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use tokio::io::AsyncWriteExt;

pub const ONNXRUNTIME_NUGET_URL: &str = "https://api.nuget.org/v3-flatcontainer/microsoft.ml.onnxruntime/1.28.0/microsoft.ml.onnxruntime.1.28.0.nupkg";
pub const SILERO_VAD_V4_URL: &str =
    "https://github.com/snakers4/silero-vad/raw/v4.0/files/silero_vad.onnx";
pub const SILERO_VAD_V4_SHA256: &str =
    "a35ebf52fd3ce5f1469b2a36158dba761bc47b973ea3382b3186ca15b1f5af28";
pub const MOONSHINE_TINY_ENCODER_INT8_URL: &str = "https://huggingface.co/onnx-community/moonshine-tiny-ONNX/resolve/main/onnx/encoder_model_int8.onnx";
pub const MOONSHINE_TINY_DECODER_INT8_URL: &str = "https://huggingface.co/onnx-community/moonshine-tiny-ONNX/resolve/main/onnx/decoder_model_merged_int8.onnx";
pub const MOONSHINE_TINY_TOKENIZER_URL: &str =
    "https://huggingface.co/onnx-community/moonshine-tiny-ONNX/resolve/main/tokenizer.json";
pub const MOONSHINE_BASE_ENCODER_INT8_URL: &str = "https://huggingface.co/onnx-community/moonshine-base-ONNX/resolve/main/onnx/encoder_model_int8.onnx";
pub const MOONSHINE_BASE_DECODER_INT8_URL: &str = "https://huggingface.co/onnx-community/moonshine-base-ONNX/resolve/main/onnx/decoder_model_merged_int8.onnx";
pub const MOONSHINE_BASE_TOKENIZER_URL: &str =
    "https://huggingface.co/onnx-community/moonshine-base-ONNX/resolve/main/tokenizer.json";
pub const PARAKEET_V3_ENCODER_INT8_URL: &str = "https://huggingface.co/istupakov/parakeet-tdt-0.6b-v3-onnx/resolve/main/encoder-model.int8.onnx";
pub const PARAKEET_V3_DECODER_INT8_URL: &str = "https://huggingface.co/istupakov/parakeet-tdt-0.6b-v3-onnx/resolve/main/decoder_joint-model.int8.onnx";
pub const PARAKEET_V3_PREPROCESSOR_URL: &str =
    "https://huggingface.co/istupakov/parakeet-tdt-0.6b-v3-onnx/resolve/main/nemo128.onnx";
pub const PARAKEET_V3_VOCAB_URL: &str =
    "https://huggingface.co/istupakov/parakeet-tdt-0.6b-v3-onnx/resolve/main/vocab.txt";
pub const PARAKEET_ULTRA_ENCODER_INT8_URL: &str = "https://huggingface.co/Masterx/parakeet-tdt-0.6b-ultra-onnx/resolve/main/encoder-model.int8.onnx";
pub const PARAKEET_ULTRA_DECODER_INT8_URL: &str = "https://huggingface.co/Masterx/parakeet-tdt-0.6b-ultra-onnx/resolve/main/decoder_joint-model.int8.onnx";
pub const PARAKEET_ULTRA_VOCAB_URL: &str =
    "https://huggingface.co/Masterx/parakeet-tdt-0.6b-ultra-onnx/resolve/main/vocab.txt";
pub const TINYASR_EN_MODEL_GZ_URL: &str =
    "https://huggingface.co/TelegramMessenger/TinyASR/resolve/main/models/en.tzf.gz";
pub const TINYASR_SILERO_VAD_GZ_URL: &str =
    "https://huggingface.co/TelegramMessenger/TinyASR/resolve/main/models/silero_vad.onnx.gz";

/// Resolved local paths for ONNX Runtime DLL, Silero VAD v4, and local STT ONNX assets.
#[derive(Debug, Clone)]
pub struct ModelPaths {
    pub ort_dll_path: PathBuf,
    pub vad_path: PathBuf,
    pub moonshine_dir: PathBuf,
    pub encoder_path: PathBuf,
    pub decoder_path: PathBuf,
    pub tokenizer_path: PathBuf,
    pub preprocessor_path: Option<PathBuf>,
}

/// Presence and disk-size report for optional local speech runtime & models.
#[derive(Debug, Clone)]
pub struct ModelStatus {
    pub paths: ModelPaths,
    pub ort_required: bool,
    pub is_tinyasr: bool,
    pub ort_dll_present: bool,
    pub ort_dll_bytes: u64,
    pub vad_present: bool,
    pub vad_bytes: u64,
    pub encoder_present: bool,
    pub encoder_bytes: u64,
    pub decoder_present: bool,
    pub decoder_bytes: u64,
    pub tokenizer_present: bool,
    pub tokenizer_bytes: u64,
    pub preprocessor_present: bool,
    pub preprocessor_bytes: u64,
}

impl ModelStatus {
    pub fn weights_present(&self) -> bool {
        if self.is_tinyasr {
            self.encoder_present
        } else {
            self.encoder_present
                && self.decoder_present
                && self.tokenizer_present
                && (self.paths.preprocessor_path.is_none() || self.preprocessor_present)
        }
    }

    pub fn total_weight_bytes(&self) -> u64 {
        if self.is_tinyasr {
            self.vad_bytes + self.encoder_bytes
        } else {
            self.vad_bytes
                + self.encoder_bytes
                + self.decoder_bytes
                + self.tokenizer_bytes
                + self.preprocessor_bytes
        }
    }

    pub fn all_ready(&self) -> bool {
        (!self.ort_required || self.ort_dll_present) && self.vad_present && self.weights_present()
    }
}

/// Resolves `onnxruntime.dll` explicitly without falling back to incompatible `System32\onnxruntime.dll`.
pub fn resolve_ort_dll_path(models_dir: &Path) -> Option<PathBuf> {
    if let Ok(env_path) = std::env::var("ORT_DYLIB_PATH") {
        let p = PathBuf::from(env_path);
        if p.is_file() {
            return Some(p);
        }
    }
    let in_models = models_dir.join("onnxruntime.dll");
    if in_models.is_file() {
        return Some(in_models);
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let beside_exe = dir.join("onnxruntime.dll");
        if beside_exe.is_file() {
            return Some(beside_exe);
        }
    }
    None
}

/// Inspects local runtime and model paths without performing any network requests.
pub fn inspect_models(cfg: &SpeechConfig) -> ModelStatus {
    let base = &cfg.models_dir;
    let model_dir = base.join(cfg.speech_model_dir_name());
    let quant_suffix = match cfg.quantization.to_ascii_lowercase().as_str() {
        "fp32" => "".to_string(),
        q => format!(".{q}"),
    };

    let ort_dll_path = resolve_ort_dll_path(base).unwrap_or_else(|| base.join("onnxruntime.dll"));
    let (ort_dll_present, ort_dll_bytes) = file_status(&ort_dll_path);

    if cfg.is_tinyasr() {
        let vad_shared = base.join("silero_vad_v5.onnx");
        let vad_local = model_dir.join("silero_vad.onnx");
        let vad_path = if vad_shared.is_file() || !vad_local.is_file() {
            vad_shared
        } else {
            vad_local
        };
        let model_path = model_dir.join("en.tzf");
        let (vad_present, vad_bytes) = file_status(&vad_path);
        let (encoder_present, encoder_bytes) = file_status(&model_path);

        return ModelStatus {
            paths: ModelPaths {
                ort_dll_path,
                vad_path,
                moonshine_dir: model_dir,
                encoder_path: model_path.clone(),
                decoder_path: model_path.clone(),
                tokenizer_path: model_path,
                preprocessor_path: None,
            },
            ort_required: false,
            is_tinyasr: true,
            ort_dll_present,
            ort_dll_bytes,
            vad_present,
            vad_bytes,
            encoder_present,
            encoder_bytes,
            decoder_present: encoder_present,
            decoder_bytes: 0,
            tokenizer_present: encoder_present,
            tokenizer_bytes: 0,
            preprocessor_present: true,
            preprocessor_bytes: 0,
        };
    }

    let vad_path = base.join("silero_vad_v4.onnx");
    let (encoder_path, decoder_path, tokenizer_path, preprocessor_path) = if cfg.is_parakeet() {
        (
            model_dir.join(format!("encoder-model{quant_suffix}.onnx")),
            model_dir.join(format!("decoder_joint-model{quant_suffix}.onnx")),
            model_dir.join("vocab.txt"),
            Some(model_dir.join("nemo128.onnx")),
        )
    } else {
        (
            model_dir.join(format!("encoder_model{quant_suffix}.onnx")),
            model_dir.join(format!("decoder_model_merged{quant_suffix}.onnx")),
            model_dir.join("tokenizer.json"),
            None,
        )
    };

    let (vad_present, vad_bytes) = file_status(&vad_path);
    let (encoder_present, encoder_bytes) = file_status(&encoder_path);
    let (decoder_present, decoder_bytes) = file_status(&decoder_path);
    let (tokenizer_present, tokenizer_bytes) = file_status(&tokenizer_path);
    let (preprocessor_present, preprocessor_bytes) = preprocessor_path
        .as_deref()
        .map(file_status)
        .unwrap_or((true, 0));

    ModelStatus {
        paths: ModelPaths {
            ort_dll_path,
            vad_path,
            moonshine_dir: model_dir,
            encoder_path,
            decoder_path,
            tokenizer_path,
            preprocessor_path,
        },
        ort_required: true,
        is_tinyasr: false,
        ort_dll_present,
        ort_dll_bytes,
        vad_present,
        vad_bytes,
        encoder_present,
        encoder_bytes,
        decoder_present,
        decoder_bytes,
        tokenizer_present,
        tokenizer_bytes,
        preprocessor_present,
        preprocessor_bytes,
    }
}

/// Integrity verification result containing disk status and lowercase SHA-256 hex digests.
#[derive(Debug, Clone)]
pub struct ModelVerification {
    pub status: ModelStatus,
    pub ort_dll_sha256: String,
    pub vad_sha256: String,
    pub encoder_sha256: String,
    pub decoder_sha256: String,
    pub tokenizer_sha256: String,
}

/// Verifies local speech model & runtime files exist, are non-empty, pass format checks,
/// and (for Silero VAD v4) match the pinned v4.0 SHA-256 digest.
pub fn verify_model_files(cfg: &SpeechConfig) -> Result<ModelVerification, SpeechError> {
    let status = inspect_models(cfg);
    let paths = &status.paths;

    if cfg.is_tinyasr() {
        validate_onnx_file(&paths.vad_path, "Silero VAD v5/v6")?;
        validate_tzf_file(&paths.encoder_path, "TinyASR English")?;

        let vad_sha256 = sha256_file(&paths.vad_path)?;
        let model_sha256 = sha256_file(&paths.encoder_path)?;
        tracing::info!(
            vad_sha256 = %vad_sha256,
            model_sha256 = %model_sha256,
            "verified local pure-Rust TinyASR & Silero VAD v5/v6 files"
        );
        return Ok(ModelVerification {
            status,
            ort_dll_sha256: String::new(),
            vad_sha256,
            encoder_sha256: model_sha256.clone(),
            decoder_sha256: model_sha256.clone(),
            tokenizer_sha256: model_sha256,
        });
    }

    let model_kind = if cfg.is_parakeet_ultra() {
        "Parakeet Ultra"
    } else if cfg.is_parakeet() {
        "Parakeet"
    } else {
        "Moonshine"
    };

    ensure_non_empty_file(&paths.ort_dll_path, "ONNX Runtime DLL")?;
    validate_onnx_file(&paths.vad_path, "Silero VAD v4")?;
    validate_onnx_file(&paths.encoder_path, &format!("{model_kind} encoder"))?;
    validate_onnx_file(&paths.decoder_path, &format!("{model_kind} decoder"))?;
    if let Some(ref pre) = paths.preprocessor_path {
        validate_onnx_file(pre, "Parakeet preprocessor")?;
    }
    if cfg.is_parakeet() {
        validate_vocab_txt(&paths.tokenizer_path)?;
    } else {
        validate_tokenizer_json(&paths.tokenizer_path)?;
    }

    let vad_sha256 = sha256_file(&paths.vad_path)?;
    if vad_sha256 != SILERO_VAD_V4_SHA256 {
        return Err(SpeechError::ModelInit(format!(
            "Silero VAD v4 SHA-256 mismatch at {}: expected {SILERO_VAD_V4_SHA256}, got {vad_sha256}",
            paths.vad_path.display()
        )));
    }

    let ort_dll_sha256 = sha256_file(&paths.ort_dll_path)?;
    let encoder_sha256 = sha256_file(&paths.encoder_path)?;
    let decoder_sha256 = sha256_file(&paths.decoder_path)?;
    let tokenizer_sha256 = sha256_file(&paths.tokenizer_path)?;

    tracing::info!(
        ort_dll_sha256 = %ort_dll_sha256,
        vad_sha256 = %vad_sha256,
        encoder_sha256 = %encoder_sha256,
        decoder_sha256 = %decoder_sha256,
        tokenizer_sha256 = %tokenizer_sha256,
        "verified local speech runtime & model files"
    );

    Ok(ModelVerification {
        status,
        ort_dll_sha256,
        vad_sha256,
        encoder_sha256,
        decoder_sha256,
        tokenizer_sha256,
    })
}

/// Explicitly downloads optional local speech models (TinyASR Apache-2.0, Parakeet Ultra/v3 CC-BY-4.0,
/// or Moonshine INT8 MIT + ONNX Runtime / Silero VAD) when requested by the user via `vca models download`.
/// Never called automatically during normal application startup.
pub async fn download_default_models(cfg: &SpeechConfig) -> Result<ModelStatus, SpeechError> {
    let status = inspect_models(cfg);
    tokio::fs::create_dir_all(&cfg.models_dir)
        .await
        .map_err(|e| SpeechError::Download(e.to_string()))?;
    tokio::fs::create_dir_all(&status.paths.moonshine_dir)
        .await
        .map_err(|e| SpeechError::Download(e.to_string()))?;

    let client = reqwest::Client::builder()
        .user_agent("vca-model-manager/0.1")
        .build()
        .map_err(|e| SpeechError::Download(e.to_string()))?;

    if cfg.is_tinyasr() {
        let gz_assets = [
            (
                TINYASR_SILERO_VAD_GZ_URL,
                &status.paths.vad_path,
                "Silero VAD v5/v6 (MIT, pure-Rust TinyASR)",
            ),
            (
                TINYASR_EN_MODEL_GZ_URL,
                &status.paths.encoder_path,
                "Telegram TinyASR English v11 INT4 (Apache-2.0)",
            ),
        ];

        for (url, dest, label) in gz_assets {
            if file_status(dest).0 {
                let digest = sha256_file(dest)?;
                println!(
                    "  [skip] {label} already present at {} (sha256={digest})",
                    dest.display()
                );
                continue;
            }
            println!("  [fetch] {label} -> {}", dest.display());
            let (bytes, digest) = download_gzipped_file_atomic(&client, url, dest).await?;
            println!("  [ok]    {label} ({bytes} unpacked bytes, sha256={digest})");
            tracing::info!(label = %label, bytes, sha256 = %digest, "downloaded and unpacked gzipped asset");
        }

        let cfg_clone = cfg.clone();
        let verified = tokio::task::spawn_blocking(move || verify_model_files(&cfg_clone))
            .await
            .map_err(|e| SpeechError::Download(e.to_string()))??;
        return Ok(verified.status);
    }

    if !status.ort_dll_present {
        println!(
            "  [fetch] Microsoft ONNX Runtime 1.28.0 win-x64 (MIT) -> {}",
            status.paths.ort_dll_path.display()
        );
        let nupkg_tmp = cfg.models_dir.join("microsoft.ml.onnxruntime.1.28.0.nupkg");
        let (nupkg_bytes, nupkg_sha256) =
            download_file_atomic(&client, ONNXRUNTIME_NUGET_URL, &nupkg_tmp, None).await?;
        tracing::info!(
            bytes = nupkg_bytes,
            sha256 = %nupkg_sha256,
            "downloaded Microsoft ONNX Runtime NuGet package"
        );
        let dll_dest = status.paths.ort_dll_path.clone();
        let license_dest = cfg.models_dir.join("ONNXRUNTIME_LICENSE.txt");
        let nupkg_clone = nupkg_tmp.clone();
        let dll_sha256 = tokio::task::spawn_blocking(move || {
            extract_ort_from_nupkg(&nupkg_clone, &dll_dest, &license_dest)
        })
        .await
        .map_err(|e| SpeechError::Download(e.to_string()))??;
        let _ = tokio::fs::remove_file(&nupkg_tmp).await;
        println!("  [ok]    ONNX Runtime DLL (sha256={dll_sha256})");
    } else {
        let dll_sha256 = sha256_file(&status.paths.ort_dll_path)?;
        println!(
            "  [skip] ONNX Runtime already present at {} (sha256={dll_sha256})",
            status.paths.ort_dll_path.display()
        );
    }

    let mut downloads: Vec<(&str, &PathBuf, String, Option<&str>)> = Vec::new();
    downloads.push((
        SILERO_VAD_V4_URL,
        &status.paths.vad_path,
        "Silero VAD v4 (MIT)".to_string(),
        Some(SILERO_VAD_V4_SHA256),
    ));

    if cfg.is_parakeet_ultra() {
        downloads.push((
            PARAKEET_ULTRA_ENCODER_INT8_URL,
            &status.paths.encoder_path,
            "Moondream Parakeet Ultra 0.6B INT8 Encoder (CC-BY-4.0)".to_string(),
            None,
        ));
        downloads.push((
            PARAKEET_ULTRA_DECODER_INT8_URL,
            &status.paths.decoder_path,
            "Moondream Parakeet Ultra 0.6B INT8 Decoder (CC-BY-4.0)".to_string(),
            None,
        ));
        downloads.push((
            PARAKEET_ULTRA_VOCAB_URL,
            &status.paths.tokenizer_path,
            "Moondream Parakeet Ultra 0.6B Vocab (CC-BY-4.0)".to_string(),
            None,
        ));
        if let Some(ref pre) = status.paths.preprocessor_path {
            downloads.push((
                PARAKEET_V3_PREPROCESSOR_URL,
                pre,
                "Parakeet NeMo128 Preprocessor (CC-BY-4.0)".to_string(),
                None,
            ));
        }
    } else if cfg.is_parakeet() {
        downloads.push((
            PARAKEET_V3_ENCODER_INT8_URL,
            &status.paths.encoder_path,
            "Parakeet TDT 0.6B v3 INT8 Encoder (CC-BY-4.0)".to_string(),
            None,
        ));
        downloads.push((
            PARAKEET_V3_DECODER_INT8_URL,
            &status.paths.decoder_path,
            "Parakeet TDT 0.6B v3 INT8 Decoder (CC-BY-4.0)".to_string(),
            None,
        ));
        downloads.push((
            PARAKEET_V3_VOCAB_URL,
            &status.paths.tokenizer_path,
            "Parakeet TDT 0.6B v3 Vocab (CC-BY-4.0)".to_string(),
            None,
        ));
        if let Some(ref pre) = status.paths.preprocessor_path {
            downloads.push((
                PARAKEET_V3_PREPROCESSOR_URL,
                pre,
                "Parakeet NeMo128 Preprocessor (CC-BY-4.0)".to_string(),
                None,
            ));
        }
    } else {
        let (encoder_url, decoder_url, tokenizer_url, variant_label) = match cfg
            .moonshine_variant
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "tiny" => (
                MOONSHINE_TINY_ENCODER_INT8_URL,
                MOONSHINE_TINY_DECODER_INT8_URL,
                MOONSHINE_TINY_TOKENIZER_URL,
                "Tiny",
            ),
            "base" => (
                MOONSHINE_BASE_ENCODER_INT8_URL,
                MOONSHINE_BASE_DECODER_INT8_URL,
                MOONSHINE_BASE_TOKENIZER_URL,
                "Base",
            ),
            other => {
                return Err(SpeechError::ModelInit(format!(
                    "unsupported speech variant '{other}' for download (expected 'parakeet-ultra', 'parakeet-v3', 'tinyasr-en', 'base', or 'tiny')"
                )));
            }
        };
        downloads.push((
            encoder_url,
            &status.paths.encoder_path,
            format!("Moonshine {variant_label} INT8 Encoder (MIT)"),
            None,
        ));
        downloads.push((
            decoder_url,
            &status.paths.decoder_path,
            format!("Moonshine {variant_label} INT8 Decoder (MIT)"),
            None,
        ));
        downloads.push((
            tokenizer_url,
            &status.paths.tokenizer_path,
            format!("Moonshine {variant_label} Tokenizer (MIT)"),
            None,
        ));
    }

    for (url, dest, label, expected_sha256) in downloads {
        if file_status(dest).0 {
            let digest = sha256_file(dest)?;
            if let Some(expected) = expected_sha256
                && digest != expected
            {
                return Err(SpeechError::Download(format!(
                    "{label} at {} failed SHA-256 check: expected {expected}, got {digest}",
                    dest.display()
                )));
            }
            println!(
                "  [skip] {label} already present at {} (sha256={digest})",
                dest.display()
            );
            continue;
        }
        println!("  [fetch] {label} -> {}", dest.display());
        let (bytes, digest) = download_file_atomic(&client, url, dest, expected_sha256).await?;
        println!("  [ok]    {label} ({bytes} bytes, sha256={digest})");
        tracing::info!(label = %label, bytes, sha256 = %digest, "downloaded and verified asset");
    }

    let cfg_clone = cfg.clone();
    let verified = tokio::task::spawn_blocking(move || verify_model_files(&cfg_clone))
        .await
        .map_err(|e| SpeechError::Download(e.to_string()))??;
    Ok(verified.status)
}

fn extract_ort_from_nupkg(
    nupkg_path: &Path,
    dll_dest: &Path,
    license_dest: &Path,
) -> Result<String, SpeechError> {
    let file = std::fs::File::open(nupkg_path)
        .map_err(|e| SpeechError::Download(format!("open nupkg failed: {e}")))?;
    let mut archive = zip::ZipArchive::new(file)
        .map_err(|e| SpeechError::Download(format!("invalid nupkg zip: {e}")))?;

    let mut extracted_dll_sha256: Option<String> = None;
    for i in 0..archive.len() {
        let mut entry = archive
            .by_index(i)
            .map_err(|e| SpeechError::Download(e.to_string()))?;
        let name = entry
            .name()
            .map_err(|e| SpeechError::Download(e.to_string()))?
            .to_string();
        if name.eq_ignore_ascii_case("runtimes/win-x64/native/onnxruntime.dll") {
            let tmp = dll_dest.with_extension("dll.part");
            let mut out =
                std::fs::File::create(&tmp).map_err(|e| SpeechError::Download(e.to_string()))?;
            let mut buf = Vec::new();
            entry
                .read_to_end(&mut buf)
                .map_err(|e| SpeechError::Download(e.to_string()))?;
            if buf.is_empty() {
                let _ = std::fs::remove_file(&tmp);
                return Err(SpeechError::Download(
                    "extracted onnxruntime.dll inside NuGet package is empty".to_string(),
                ));
            }
            out.write_all(&buf)
                .map_err(|e| SpeechError::Download(e.to_string()))?;
            drop(out);
            std::fs::rename(&tmp, dll_dest).map_err(|e| SpeechError::Download(e.to_string()))?;
            extracted_dll_sha256 = Some(sha256_bytes(&buf));
        } else if name.eq_ignore_ascii_case("LICENSE.txt") {
            let mut buf = Vec::new();
            entry
                .read_to_end(&mut buf)
                .map_err(|e| SpeechError::Download(e.to_string()))?;
            let _ = std::fs::write(license_dest, &buf);
        }
    }

    extracted_dll_sha256.ok_or_else(|| {
        SpeechError::Download("onnxruntime.dll not found inside NuGet package".to_string())
    })
}

async fn download_file_atomic(
    client: &reqwest::Client,
    url: &str,
    dest: &Path,
    expected_sha256: Option<&str>,
) -> Result<(u64, String), SpeechError> {
    let mut resp = client
        .get(url)
        .send()
        .await
        .map_err(|e| SpeechError::Download(format!("GET {url} failed: {e}")))?;
    if !resp.status().is_success() {
        return Err(SpeechError::Download(format!(
            "HTTP {} fetching {url}",
            resp.status()
        )));
    }

    let tmp_path = dest.with_extension("part");
    let mut file = tokio::fs::File::create(&tmp_path)
        .await
        .map_err(|e| SpeechError::Download(e.to_string()))?;
    let mut hasher = Sha256::new();
    let mut total_bytes: u64 = 0;

    while let Some(bytes) = resp
        .chunk()
        .await
        .map_err(|e| SpeechError::Download(e.to_string()))?
    {
        if bytes.is_empty() {
            continue;
        }
        total_bytes = total_bytes
            .checked_add(bytes.len() as u64)
            .ok_or_else(|| SpeechError::Download("downloaded file size overflow".to_string()))?;
        hasher.update(&bytes);
        file.write_all(&bytes)
            .await
            .map_err(|e| SpeechError::Download(e.to_string()))?;
    }
    file.flush()
        .await
        .map_err(|e| SpeechError::Download(e.to_string()))?;
    drop(file);

    if total_bytes == 0 {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return Err(SpeechError::Download(format!(
            "downloaded 0 bytes from {url}"
        )));
    }

    let digest = hasher.finalize_hex();
    if let Some(expected) = expected_sha256
        && digest != expected
    {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return Err(SpeechError::Download(format!(
            "SHA-256 mismatch for {url}: expected {expected}, got {digest}"
        )));
    }

    tokio::fs::rename(&tmp_path, dest)
        .await
        .map_err(|e| SpeechError::Download(e.to_string()))?;
    Ok((total_bytes, digest))
}

async fn download_gzipped_file_atomic(
    client: &reqwest::Client,
    url: &str,
    dest: &Path,
) -> Result<(u64, String), SpeechError> {
    let gz_tmp = dest.with_extension("gz.part");
    let _ = download_file_atomic(client, url, &gz_tmp, None).await?;
    let gz_clone = gz_tmp.clone();
    let dest_owned = dest.to_path_buf();
    let unpacked = tokio::task::spawn_blocking(move || gunzip_file_atomic(&gz_clone, &dest_owned))
        .await
        .map_err(|e| SpeechError::Download(e.to_string()))?;
    let _ = tokio::fs::remove_file(&gz_tmp).await;
    unpacked
}

fn gunzip_file_atomic(gz_path: &Path, dest: &Path) -> Result<(u64, String), SpeechError> {
    let gz_file = std::fs::File::open(gz_path)
        .map_err(|e| SpeechError::Download(format!("open gzip archive failed: {e}")))?;
    let mut decoder = GzDecoder::new(BufReader::new(gz_file));
    let out_tmp = dest.with_extension("unpack.part");
    let mut out_file = std::fs::File::create(&out_tmp)
        .map_err(|e| SpeechError::Download(format!("create unpacked file failed: {e}")))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total_bytes: u64 = 0;

    loop {
        let n = decoder.read(&mut buf).map_err(|e| {
            let _ = std::fs::remove_file(&out_tmp);
            SpeechError::Download(format!("gzip decompression failed: {e}"))
        })?;
        if n == 0 {
            break;
        }
        total_bytes = total_bytes
            .checked_add(n as u64)
            .ok_or_else(|| SpeechError::Download("unpacked file size overflow".to_string()))?;
        hasher.update(&buf[..n]);
        out_file.write_all(&buf[..n]).map_err(|e| {
            let _ = std::fs::remove_file(&out_tmp);
            SpeechError::Download(format!("write unpacked file failed: {e}"))
        })?;
    }
    out_file.flush().map_err(|e| {
        let _ = std::fs::remove_file(&out_tmp);
        SpeechError::Download(e.to_string())
    })?;
    drop(out_file);

    if total_bytes == 0 {
        let _ = std::fs::remove_file(&out_tmp);
        return Err(SpeechError::Download(format!(
            "unpacked 0 bytes from {}",
            gz_path.display()
        )));
    }

    let digest = hasher.finalize_hex();
    std::fs::rename(&out_tmp, dest).map_err(|e| {
        let _ = std::fs::remove_file(&out_tmp);
        SpeechError::Download(e.to_string())
    })?;
    Ok((total_bytes, digest))
}

fn ensure_non_empty_file(path: &Path, label: &str) -> Result<u64, SpeechError> {
    let meta = std::fs::metadata(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            SpeechError::ModelsMissing(format!("missing {label} at {}", path.display()))
        } else {
            SpeechError::ModelInit(format!(
                "failed to inspect {label} at {}: {e}",
                path.display()
            ))
        }
    })?;
    if !meta.is_file() {
        return Err(SpeechError::ModelsMissing(format!(
            "missing {label} at {}",
            path.display()
        )));
    }
    if meta.len() == 0 {
        return Err(SpeechError::ModelInit(format!(
            "empty {label} file at {} (0 bytes)",
            path.display()
        )));
    }
    Ok(meta.len())
}

/// Validates that `path` exists, is non-empty, and starts with a valid ONNX `ModelProto` protobuf header.
pub(crate) fn validate_onnx_file(path: &Path, label: &str) -> Result<(), SpeechError> {
    let file_len = ensure_non_empty_file(path, label)?;
    let mut file = std::fs::File::open(path)
        .map_err(|e| SpeechError::ModelInit(format!("failed to open {label}: {e}")))?;
    let mut head = [0u8; 64];
    let n = file
        .read(&mut head)
        .map_err(|e| SpeechError::ModelInit(format!("failed to read {label}: {e}")))?;
    let buf = &head[..n];

    let Some((tag, tag_len)) = read_protobuf_varint(buf) else {
        return Err(SpeechError::ModelInit(format!(
            "corrupt {label} ONNX file at {}: invalid protobuf tag",
            path.display()
        )));
    };
    let field_num = tag >> 3;
    let wire_type = tag & 0x07;

    let valid_top_level_field = match (field_num, wire_type) {
        (1 | 6, 0) => read_protobuf_varint(&buf[tag_len..]).is_some(),
        (2 | 3 | 4 | 5 | 7 | 8 | 14 | 20 | 25, 2) => {
            if let Some((payload_len, len_bytes)) = read_protobuf_varint(&buf[tag_len..]) {
                payload_len > 0
                    && (tag_len as u64)
                        .saturating_add(len_bytes as u64)
                        .saturating_add(payload_len)
                        <= file_len
            } else {
                false
            }
        }
        _ => false,
    };

    if !valid_top_level_field {
        return Err(SpeechError::ModelInit(format!(
            "corrupt {label} ONNX file at {}: invalid ONNX ModelProto header",
            path.display()
        )));
    }
    Ok(())
}

/// Validates that `tokenizer.json` exists, is non-empty, and parses cleanly as a JSON object.
pub(crate) fn validate_tokenizer_json(path: &Path) -> Result<(), SpeechError> {
    ensure_non_empty_file(path, "tokenizer.json")?;
    let file = std::fs::File::open(path).map_err(|e| {
        SpeechError::ModelInit(format!(
            "failed to open tokenizer.json at {}: {e}",
            path.display()
        ))
    })?;
    let val: serde_json::Value = serde_json::from_reader(BufReader::new(file)).map_err(|e| {
        SpeechError::ModelInit(format!("corrupt tokenizer.json at {}: {e}", path.display()))
    })?;
    if !val.is_object() {
        return Err(SpeechError::ModelInit(format!(
            "corrupt tokenizer.json at {}: expected top-level JSON object",
            path.display()
        )));
    }
    Ok(())
}

/// Validates that a TinyASR `.tzf` model file exists, is non-empty, and starts with a `TZF1`..`TZF8` header.
pub(crate) fn validate_tzf_file(path: &Path, label: &str) -> Result<(), SpeechError> {
    let file_len = ensure_non_empty_file(path, label)?;
    if file_len < 4 {
        return Err(SpeechError::ModelInit(format!(
            "corrupt {label} TZF file at {}: too short ({file_len} bytes)",
            path.display()
        )));
    }
    let mut file = std::fs::File::open(path)
        .map_err(|e| SpeechError::ModelInit(format!("failed to open {label}: {e}")))?;
    let mut magic = [0u8; 4];
    file.read_exact(&mut magic)
        .map_err(|e| SpeechError::ModelInit(format!("failed to read {label} header: {e}")))?;
    let valid = matches!(
        &magic,
        b"TZF1" | b"TZF2" | b"TZF3" | b"TZF4" | b"TZF5" | b"TZF6" | b"TZF7" | b"TZF8"
    );
    if !valid {
        return Err(SpeechError::ModelInit(format!(
            "corrupt {label} TZF file at {}: expected TZF1..TZF8 magic header",
            path.display()
        )));
    }
    Ok(())
}

/// Validates that Parakeet `vocab.txt` exists, is valid UTF-8, and contains `<blk>`.
pub(crate) fn validate_vocab_txt(path: &Path) -> Result<(), SpeechError> {
    ensure_non_empty_file(path, "Parakeet vocab.txt")?;
    let content = std::fs::read_to_string(path).map_err(|e| {
        SpeechError::ModelInit(format!(
            "corrupt Parakeet vocab.txt at {}: {e}",
            path.display()
        ))
    })?;
    if !content.contains("<blk>") {
        return Err(SpeechError::ModelInit(format!(
            "corrupt Parakeet vocab.txt at {}: missing <blk> blank token",
            path.display()
        )));
    }
    Ok(())
}

fn read_protobuf_varint(buf: &[u8]) -> Option<(u64, usize)> {
    let mut value = 0u64;
    for (idx, &byte) in buf.iter().take(10).enumerate() {
        value |= u64::from(byte & 0x7f) << (idx * 7);
        if byte & 0x80 == 0 {
            return Some((value, idx + 1));
        }
    }
    None
}

fn file_status(path: &Path) -> (bool, u64) {
    match std::fs::metadata(path) {
        Ok(m) if m.is_file() && m.len() > 0 => (true, m.len()),
        _ => (false, 0),
    }
}

/// Computes the lowercase hex FIPS 180-4 SHA-256 digest of the file at `path`.
pub fn sha256_file(path: &Path) -> Result<String, SpeechError> {
    let mut file = std::fs::File::open(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            SpeechError::ModelsMissing(format!("file not found for SHA-256: {}", path.display()))
        } else {
            SpeechError::ModelInit(format!(
                "failed to open {} for SHA-256: {e}",
                path.display()
            ))
        }
    })?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).map_err(|e| {
            SpeechError::ModelInit(format!(
                "failed to read {} for SHA-256: {e}",
                path.display()
            ))
        })?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize_hex())
}

/// Computes the lowercase hex FIPS 180-4 SHA-256 digest of an in-memory byte slice.
pub fn sha256_bytes(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hasher.finalize_hex()
}

/// Pure-Rust FIPS 180-4 SHA-256 streaming hasher (zero external dependencies).
struct Sha256 {
    state: [u32; 8],
    buffer: [u8; 64],
    buffer_len: usize,
    total_bytes: u64,
}

impl Sha256 {
    const INIT: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    fn new() -> Self {
        Self {
            state: Self::INIT,
            buffer: [0u8; 64],
            buffer_len: 0,
            total_bytes: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_bytes = self
            .total_bytes
            .checked_add(data.len() as u64)
            .expect("SHA-256 byte counter overflow");

        if self.buffer_len > 0 {
            let take = (64 - self.buffer_len).min(data.len());
            self.buffer[self.buffer_len..self.buffer_len + take].copy_from_slice(&data[..take]);
            self.buffer_len += take;
            data = &data[take..];
            if self.buffer_len == 64 {
                let block = self.buffer;
                Self::compress(&mut self.state, &block);
                self.buffer_len = 0;
            }
        }

        while data.len() >= 64 {
            let (block, rest) = data.split_at(64);
            let block_arr: &[u8; 64] = block.try_into().expect("64-byte slice");
            Self::compress(&mut self.state, block_arr);
            data = rest;
        }

        if !data.is_empty() {
            self.buffer[..data.len()].copy_from_slice(data);
            self.buffer_len = data.len();
        }
    }

    fn finalize_hex(mut self) -> String {
        let bit_len = (u128::from(self.total_bytes) * 8) as u64;
        self.buffer[self.buffer_len] = 0x80;
        self.buffer_len += 1;

        if self.buffer_len > 56 {
            self.buffer[self.buffer_len..64].fill(0);
            let block = self.buffer;
            Self::compress(&mut self.state, &block);
            self.buffer_len = 0;
        }

        self.buffer[self.buffer_len..56].fill(0);
        self.buffer[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buffer;
        Self::compress(&mut self.state, &block);

        let mut out = String::with_capacity(64);
        for word in self.state {
            use std::fmt::Write as _;
            let _ = write!(&mut out, "{word:08x}");
        }
        out
    }

    fn compress(state: &mut [u32; 8], block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for (i, chunk) in block.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*chunk);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;

        for (&wt, &kt) in w.iter().zip(Self::K.iter()) {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(kt)
                .wrapping_add(wt);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
        state[5] = state[5].wrapping_add(f);
        state[6] = state[6].wrapping_add(g);
        state[7] = state[7].wrapping_add(h);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_minimal_valid_models(dir: &Path, cfg: &SpeechConfig) {
        let status = inspect_models(cfg);
        std::fs::create_dir_all(&status.paths.moonshine_dir).unwrap();
        std::fs::write(&status.paths.ort_dll_path, b"MZ-dummy-ort").unwrap();
        // Minimal valid protobuf header for encoder/decoder ONNX placeholders
        std::fs::write(
            &status.paths.encoder_path,
            [0x08, 0x07, 0x12, 0x02, 0x08, 0x01],
        )
        .unwrap();
        std::fs::write(
            &status.paths.decoder_path,
            [0x08, 0x09, 0x12, 0x02, 0x08, 0x01],
        )
        .unwrap();
        std::fs::write(&status.paths.tokenizer_path, br#"{"version":"1.0"}"#).unwrap();
        // Deliberately invalid Silero VAD bytes unless overridden
        std::fs::write(&status.paths.vad_path, [0x08, 0x08, 0x12, 0x02, 0x08, 0x01]).unwrap();
        let _ = dir;
    }

    #[test]
    fn sha256_matches_fips_180_4_test_vectors() {
        assert_eq!(
            sha256_bytes(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_bytes(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_bytes(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );

        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("vector.bin");
        let payload = vec![b'a'; 1_000_000];
        std::fs::write(&path, &payload).unwrap();
        assert_eq!(
            sha256_file(&path).unwrap(),
            "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
        );
    }

    #[test]
    fn verify_model_files_rejects_corrupt_tokenizer_and_corrupt_or_empty_onnx() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = SpeechConfig {
            models_dir: tmp.path().to_path_buf(),
            ..Default::default()
        };
        write_minimal_valid_models(tmp.path(), &cfg);
        let status = inspect_models(&cfg);

        // 1. Corrupt Silero VAD v4 (valid protobuf header but wrong SHA-256)
        let err_vad = verify_model_files(&cfg).unwrap_err();
        assert!(
            matches!(err_vad, SpeechError::ModelInit(ref msg) if msg.contains("SHA-256 mismatch")),
            "expected SHA-256 mismatch error, got {err_vad:?}"
        );

        // 2. Empty ONNX encoder file -> ModelInit via verify_model_files
        std::fs::write(&status.paths.encoder_path, []).unwrap();
        let err_empty = verify_model_files(&cfg).unwrap_err();
        assert!(matches!(err_empty, SpeechError::ModelInit(ref msg) if msg.contains("empty")));

        // 3. Corrupt non-protobuf ONNX bytes -> ModelInit via verify_model_files
        std::fs::write(&status.paths.encoder_path, b"<html>404 Not Found</html>").unwrap();
        let err_corrupt_onnx = verify_model_files(&cfg).unwrap_err();
        assert!(matches!(
            err_corrupt_onnx,
            SpeechError::ModelInit(ref msg) if msg.contains("corrupt")
        ));

        // 4. Corrupt tokenizer.json -> ModelInit via verify_model_files
        write_minimal_valid_models(tmp.path(), &cfg);
        std::fs::write(&status.paths.tokenizer_path, b"{not valid json").unwrap();
        let err_tok = verify_model_files(&cfg).unwrap_err();
        assert!(matches!(
            err_tok,
            SpeechError::ModelInit(ref msg) if msg.contains("corrupt tokenizer.json")
        ));
    }

    #[test]
    fn parakeet_v3_inspect_and_verify_check_preprocessor_and_vocab() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = SpeechConfig {
            models_dir: tmp.path().to_path_buf(),
            moonshine_variant: "parakeet-v3".to_string(),
            quantization: "int8".to_string(),
            ..Default::default()
        };
        assert!(cfg.is_parakeet());
        let status = inspect_models(&cfg);
        assert_eq!(
            status.paths.moonshine_dir,
            tmp.path().join("parakeet-tdt-0.6b-v3-int8")
        );
        assert!(status.paths.preprocessor_path.is_some());
        assert!(!status.all_ready());

        std::fs::create_dir_all(&status.paths.moonshine_dir).unwrap();
        std::fs::write(&status.paths.ort_dll_path, b"MZ-dummy-ort").unwrap();
        std::fs::write(&status.paths.vad_path, [0x08, 0x08, 0x12, 0x02, 0x08, 0x01]).unwrap();
        std::fs::write(
            &status.paths.encoder_path,
            [0x08, 0x07, 0x12, 0x02, 0x08, 0x01],
        )
        .unwrap();
        std::fs::write(
            &status.paths.decoder_path,
            [0x08, 0x09, 0x12, 0x02, 0x08, 0x01],
        )
        .unwrap();
        std::fs::write(status.paths.tokenizer_path.as_path(), b"a 0\nb 1\n").unwrap();

        // Missing nemo128.onnx preprocessor fails cleanly.
        let err_pre = verify_model_files(&cfg).unwrap_err();
        assert!(matches!(err_pre, SpeechError::ModelsMissing(_)));

        // Present valid-header nemo128.onnx, invalid vocab without <blk> -> ModelInit.
        std::fs::write(
            status.paths.preprocessor_path.as_ref().unwrap(),
            [0x08, 0x07, 0x12, 0x02, 0x08, 0x01],
        )
        .unwrap();
        assert!(inspect_models(&cfg).all_ready());
        let err_vocab = verify_model_files(&cfg).unwrap_err();
        assert!(
            matches!(err_vocab, SpeechError::ModelInit(ref msg) if msg.contains("missing <blk>")),
            "expected missing <blk> error, got {err_vocab:?}"
        );
    }

    #[test]
    fn parakeet_ultra_and_tinyasr_en_inspect_and_verify() {
        let tmp = tempfile::tempdir().unwrap();

        // 1. Parakeet Ultra resolves to its dedicated directory and shares Parakeet validation.
        let ultra_cfg = SpeechConfig {
            models_dir: tmp.path().to_path_buf(),
            moonshine_variant: "parakeet-ultra".to_string(),
            quantization: "int8".to_string(),
            ..Default::default()
        };
        assert!(ultra_cfg.is_parakeet());
        assert!(ultra_cfg.is_parakeet_ultra());
        assert!(!ultra_cfg.is_tinyasr());
        let ultra_status = inspect_models(&ultra_cfg);
        assert_eq!(
            ultra_status.paths.moonshine_dir,
            tmp.path().join("parakeet-tdt-0.6b-v3-ultra-int8")
        );
        assert!(ultra_status.ort_required);
        assert!(!ultra_status.all_ready());

        // 2. TinyASR English does NOT require onnxruntime.dll and checks TZF header + Silero VAD v5/v6.
        let tiny_cfg = SpeechConfig {
            models_dir: tmp.path().to_path_buf(),
            moonshine_variant: "tinyasr-en".to_string(),
            ..Default::default()
        };
        assert!(tiny_cfg.is_tinyasr());
        assert!(!tiny_cfg.is_parakeet());
        assert!(!tiny_cfg.requires_ort());
        let tiny_status = inspect_models(&tiny_cfg);
        assert!(!tiny_status.ort_required);
        assert!(!tiny_status.all_ready());

        std::fs::create_dir_all(&tiny_status.paths.moonshine_dir).unwrap();
        std::fs::write(
            &tiny_status.paths.vad_path,
            [0x08, 0x08, 0x12, 0x02, 0x08, 0x01],
        )
        .unwrap();
        std::fs::write(&tiny_status.paths.encoder_path, b"not-a-tzf-file").unwrap();
        assert!(inspect_models(&tiny_cfg).all_ready());

        let err_bad_magic = verify_model_files(&tiny_cfg).unwrap_err();
        assert!(
            matches!(err_bad_magic, SpeechError::ModelInit(ref msg) if msg.contains("TZF1..TZF8")),
            "expected TZF magic error, got {err_bad_magic:?}"
        );

        std::fs::write(&tiny_status.paths.encoder_path, b"TZF8dummy-payload").unwrap();
        let verified = verify_model_files(&tiny_cfg).unwrap();
        assert!(verified.status.all_ready());
        assert_eq!(verified.ort_dll_sha256, "");
    }
}
