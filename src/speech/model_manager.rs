use crate::config::SpeechConfig;
use crate::speech::SpeechError;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use tokio::io::AsyncWriteExt;

pub const ONNXRUNTIME_NUGET_URL: &str = "https://api.nuget.org/v3-flatcontainer/microsoft.ml.onnxruntime/1.28.0/microsoft.ml.onnxruntime.1.28.0.nupkg";
pub const SILERO_VAD_V4_URL: &str =
    "https://github.com/snakers4/silero-vad/raw/v4.0/files/silero_vad.onnx";
pub const MOONSHINE_TINY_ENCODER_INT8_URL: &str = "https://huggingface.co/onnx-community/moonshine-tiny-ONNX/resolve/main/onnx/encoder_model_int8.onnx";
pub const MOONSHINE_TINY_DECODER_INT8_URL: &str = "https://huggingface.co/onnx-community/moonshine-tiny-ONNX/resolve/main/onnx/decoder_model_merged_int8.onnx";
pub const MOONSHINE_TINY_TOKENIZER_URL: &str =
    "https://huggingface.co/onnx-community/moonshine-tiny-ONNX/resolve/main/tokenizer.json";

/// Resolved local paths for ONNX Runtime DLL, Silero VAD v4, and Moonshine ONNX assets.
#[derive(Debug, Clone)]
pub struct ModelPaths {
    pub ort_dll_path: PathBuf,
    pub vad_path: PathBuf,
    pub moonshine_dir: PathBuf,
    pub encoder_path: PathBuf,
    pub decoder_path: PathBuf,
    pub tokenizer_path: PathBuf,
}

/// Presence and disk-size report for optional local speech runtime & models.
#[derive(Debug, Clone)]
pub struct ModelStatus {
    pub paths: ModelPaths,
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
}

impl ModelStatus {
    pub fn all_ready(&self) -> bool {
        self.ort_dll_present
            && self.vad_present
            && self.encoder_present
            && self.decoder_present
            && self.tokenizer_present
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
    let moonshine_dir = base.join(format!("moonshine-{}", cfg.moonshine_variant));
    let quant_suffix = match cfg.quantization.to_ascii_lowercase().as_str() {
        "fp32" => "".to_string(),
        q => format!(".{q}"),
    };

    let ort_dll_path = resolve_ort_dll_path(base).unwrap_or_else(|| base.join("onnxruntime.dll"));
    let vad_path = base.join("silero_vad_v4.onnx");
    let encoder_path = moonshine_dir.join(format!("encoder_model{quant_suffix}.onnx"));
    let decoder_path = moonshine_dir.join(format!("decoder_model_merged{quant_suffix}.onnx"));
    let tokenizer_path = moonshine_dir.join("tokenizer.json");

    let (ort_dll_present, ort_dll_bytes) = file_status(&ort_dll_path);
    let (vad_present, vad_bytes) = file_status(&vad_path);
    let (encoder_present, encoder_bytes) = file_status(&encoder_path);
    let (decoder_present, decoder_bytes) = file_status(&decoder_path);
    let (tokenizer_present, tokenizer_bytes) = file_status(&tokenizer_path);

    ModelStatus {
        paths: ModelPaths {
            ort_dll_path,
            vad_path,
            moonshine_dir,
            encoder_path,
            decoder_path,
            tokenizer_path,
        },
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
    }
}

/// Explicitly downloads optional Microsoft ONNX Runtime (`MIT`, `1.28.0`), Silero VAD v4 (`MIT`),
/// and Moonshine Tiny INT8 ONNX (`MIT`) when requested by the user via `vca models download`.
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

    if !status.ort_dll_present {
        println!(
            "  [fetch] Microsoft ONNX Runtime 1.28.0 win-x64 (MIT) -> {}",
            status.paths.ort_dll_path.display()
        );
        let nupkg_tmp = cfg.models_dir.join("microsoft.ml.onnxruntime.1.28.0.nupkg");
        download_file_atomic(&client, ONNXRUNTIME_NUGET_URL, &nupkg_tmp).await?;
        let dll_dest = status.paths.ort_dll_path.clone();
        let license_dest = cfg.models_dir.join("ONNXRUNTIME_LICENSE.txt");
        let nupkg_clone = nupkg_tmp.clone();
        tokio::task::spawn_blocking(move || {
            extract_ort_from_nupkg(&nupkg_clone, &dll_dest, &license_dest)
        })
        .await
        .map_err(|e| SpeechError::Download(e.to_string()))??;
        let _ = tokio::fs::remove_file(&nupkg_tmp).await;
    } else {
        println!(
            "  [skip] ONNX Runtime already present at {}",
            status.paths.ort_dll_path.display()
        );
    }

    let downloads = [
        (
            SILERO_VAD_V4_URL,
            &status.paths.vad_path,
            "Silero VAD v4 (MIT)",
        ),
        (
            MOONSHINE_TINY_ENCODER_INT8_URL,
            &status.paths.encoder_path,
            "Moonshine Tiny INT8 Encoder (MIT)",
        ),
        (
            MOONSHINE_TINY_DECODER_INT8_URL,
            &status.paths.decoder_path,
            "Moonshine Tiny INT8 Decoder (MIT)",
        ),
        (
            MOONSHINE_TINY_TOKENIZER_URL,
            &status.paths.tokenizer_path,
            "Moonshine Tokenizer (MIT)",
        ),
    ];

    for (url, dest, label) in downloads {
        if file_status(dest).0 {
            println!("  [skip] {label} already present at {}", dest.display());
            continue;
        }
        println!("  [fetch] {label} -> {}", dest.display());
        download_file_atomic(&client, url, dest).await?;
    }

    Ok(inspect_models(cfg))
}

fn extract_ort_from_nupkg(
    nupkg_path: &Path,
    dll_dest: &Path,
    license_dest: &Path,
) -> Result<(), SpeechError> {
    let file = std::fs::File::open(nupkg_path)
        .map_err(|e| SpeechError::Download(format!("open nupkg failed: {e}")))?;
    let mut archive = zip::ZipArchive::new(file)
        .map_err(|e| SpeechError::Download(format!("invalid nupkg zip: {e}")))?;

    let mut extracted_dll = false;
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
            out.write_all(&buf)
                .map_err(|e| SpeechError::Download(e.to_string()))?;
            drop(out);
            std::fs::rename(&tmp, dll_dest).map_err(|e| SpeechError::Download(e.to_string()))?;
            extracted_dll = true;
        } else if name.eq_ignore_ascii_case("LICENSE.txt") {
            let mut buf = Vec::new();
            entry
                .read_to_end(&mut buf)
                .map_err(|e| SpeechError::Download(e.to_string()))?;
            let _ = std::fs::write(license_dest, &buf);
        }
    }

    if !extracted_dll {
        return Err(SpeechError::Download(
            "onnxruntime.dll not found inside NuGet package".to_string(),
        ));
    }
    Ok(())
}

async fn download_file_atomic(
    client: &reqwest::Client,
    url: &str,
    dest: &Path,
) -> Result<(), SpeechError> {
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

    while let Some(bytes) = resp
        .chunk()
        .await
        .map_err(|e| SpeechError::Download(e.to_string()))?
    {
        file.write_all(&bytes)
            .await
            .map_err(|e| SpeechError::Download(e.to_string()))?;
    }
    file.flush()
        .await
        .map_err(|e| SpeechError::Download(e.to_string()))?;
    drop(file);

    tokio::fs::rename(&tmp_path, dest)
        .await
        .map_err(|e| SpeechError::Download(e.to_string()))?;
    Ok(())
}

fn file_status(path: &Path) -> (bool, u64) {
    match std::fs::metadata(path) {
        Ok(m) if m.is_file() && m.len() > 0 => (true, m.len()),
        _ => (false, 0),
    }
}
