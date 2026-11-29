use crate::config::SpeechConfig;
use crate::speech::SpeechError;
use crate::speech::model_manager::resolve_ort_dll_path;
use crate::speech::vad::TARGET_SAMPLE_RATE_HZ;
use std::path::Path;
use std::sync::OnceLock;
use std::time::Instant;
use transcribe_rs::onnx::Quantization;
use transcribe_rs::onnx::moonshine::{MoonshineModel, MoonshineVariant};
use transcribe_rs::{SpeechModel, TranscribeOptions};

static ORT_INIT_RESULT: OnceLock<Result<(), String>> = OnceLock::new();

/// Ensures ONNX Runtime is loaded explicitly from `ort_dll` (avoiding outdated inbox
/// `System32\onnxruntime.dll`) with a conservative global thread pool for Ryzen 5 4600G.
pub fn init_ort_runtime(ort_dll: &Path, intra_threads: usize) -> Result<(), SpeechError> {
    if !ort_dll.is_file() {
        return Err(SpeechError::ModelsMissing(format!(
            "onnxruntime.dll not found at {} (run `vca models download`)",
            ort_dll.display()
        )));
    }
    let threads = intra_threads.clamp(1, 8);
    let res = ORT_INIT_RESULT.get_or_init(|| {
        let builder = ort::init_from(ort_dll).map_err(|e| {
            format!(
                "failed to load ONNX Runtime from {}: {e}",
                ort_dll.display()
            )
        })?;
        let pool = ort::environment::GlobalThreadPoolOptions::default()
            .with_intra_threads(threads)
            .and_then(|p| p.with_inter_threads(1))
            .and_then(|p| p.with_spin_control(false))
            .map_err(|e| format!("failed to configure ORT thread pool: {e}"))?;
        let _ = builder
            .with_name("vca-ort")
            .with_global_thread_pool(pool)
            .commit();
        Ok(())
    });
    res.clone().map_err(SpeechError::ModelInit)
}

/// Output produced by a local speech-to-text engine.
#[derive(Debug, Clone, PartialEq)]
pub struct TranscriptionOutcome {
    pub text: String,
    pub inference_ms: f64,
    pub audio_duration_ms: f64,
    pub rtf: f64,
    pub was_cold: bool,
}

/// Abstract local transcription engine interface.
pub trait TranscriptionEngine: Send {
    fn model_name(&self) -> &str;
    fn warm_up(&mut self) -> Result<f64, SpeechError>;
    fn transcribe(&mut self, samples_16k: &[f32]) -> Result<TranscriptionOutcome, SpeechError>;
}

/// Moonshine Tiny/Base INT8 ONNX local CPU engine backed by `transcribe-rs`.
pub struct MoonshineOnnxEngine {
    model: MoonshineModel,
    model_label: String,
    language: Option<String>,
    warmed: bool,
}

impl MoonshineOnnxEngine {
    /// Loads Moonshine ONNX weights once from `model_dir`, returning explicit errors if missing.
    pub fn load(model_dir: &Path, cfg: &SpeechConfig) -> Result<Self, SpeechError> {
        let variant = parse_variant(&cfg.moonshine_variant)?;
        let quant = parse_quantization(&cfg.quantization)?;

        let encoder_expected = expected_onnx_name("encoder_model", &quant);
        let decoder_expected = expected_onnx_name("decoder_model_merged", &quant);
        let tokenizer_path = model_dir.join("tokenizer.json");

        if !model_dir.join(&encoder_expected).is_file()
            && !model_dir.join("encoder_model.onnx").is_file()
        {
            return Err(SpeechError::ModelsMissing(format!(
                "missing Moonshine encoder ({encoder_expected}) in {}",
                model_dir.display()
            )));
        }
        if !model_dir.join(&decoder_expected).is_file()
            && !model_dir.join("decoder_model_merged.onnx").is_file()
        {
            return Err(SpeechError::ModelsMissing(format!(
                "missing Moonshine decoder ({decoder_expected}) in {}",
                model_dir.display()
            )));
        }
        if !tokenizer_path.is_file() {
            return Err(SpeechError::ModelsMissing(format!(
                "missing tokenizer.json in {}",
                model_dir.display()
            )));
        }

        let ort_dll = resolve_ort_dll_path(&cfg.models_dir).ok_or_else(|| {
            SpeechError::ModelsMissing(format!(
                "onnxruntime.dll not found in '{}' or executable dir (run `vca models download`)",
                cfg.models_dir.display()
            ))
        })?;
        init_ort_runtime(&ort_dll, cfg.ort_intra_threads)?;

        let model = MoonshineModel::load(model_dir, variant, &quant)
            .map_err(|e| SpeechError::ModelInit(format!("Moonshine load failed: {e}")))?;

        let label = format!("moonshine-{}-{}", cfg.moonshine_variant, cfg.quantization);
        Ok(Self {
            model,
            model_label: label,
            language: (!cfg.language.trim().is_empty()).then(|| cfg.language.clone()),
            warmed: false,
        })
    }
}

impl TranscriptionEngine for MoonshineOnnxEngine {
    fn model_name(&self) -> &str {
        &self.model_label
    }

    fn warm_up(&mut self) -> Result<f64, SpeechError> {
        let t0 = Instant::now();
        // 200ms zero buffer satisfies Moonshine's >= 0.1s constraint and warms ORT kernels.
        let dummy = vec![0.0f32; (TARGET_SAMPLE_RATE_HZ as usize) / 5];
        let opts = TranscribeOptions {
            language: self.language.clone(),
            ..Default::default()
        };
        let _ = self
            .model
            .transcribe(&dummy, &opts)
            .map_err(|e| SpeechError::InferenceFailure(format!("warmup failed: {e}")))?;
        self.warmed = true;
        Ok(t0.elapsed().as_secs_f64() * 1000.0)
    }

    fn transcribe(&mut self, samples_16k: &[f32]) -> Result<TranscriptionOutcome, SpeechError> {
        let duration_secs = samples_16k.len() as f64 / f64::from(TARGET_SAMPLE_RATE_HZ);
        if duration_secs < 0.1 {
            return Err(SpeechError::InferenceFailure(format!(
                "audio clip too short ({duration_secs:.3}s < 0.1s)"
            )));
        }
        if duration_secs > 64.0 {
            return Err(SpeechError::InferenceFailure(format!(
                "audio clip exceeds 64.0s Moonshine bound ({duration_secs:.2}s)"
            )));
        }

        let was_cold = !self.warmed;
        let t0 = Instant::now();
        let opts = TranscribeOptions {
            language: self.language.clone(),
            ..Default::default()
        };
        let res = self
            .model
            .transcribe(samples_16k, &opts)
            .map_err(|e| SpeechError::InferenceFailure(e.to_string()))?;
        let inference_ms = t0.elapsed().as_secs_f64() * 1000.0;
        self.warmed = true;

        let audio_duration_ms = duration_secs * 1000.0;
        let rtf = if audio_duration_ms > 0.0 {
            inference_ms / audio_duration_ms
        } else {
            0.0
        };

        Ok(TranscriptionOutcome {
            text: res.text.trim().to_string(),
            inference_ms,
            audio_duration_ms,
            rtf,
            was_cold,
        })
    }
}

fn parse_variant(raw: &str) -> Result<MoonshineVariant, SpeechError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "tiny" => Ok(MoonshineVariant::Tiny),
        "base" => Ok(MoonshineVariant::Base),
        other => Err(SpeechError::ModelInit(format!(
            "unsupported Moonshine variant '{other}' (expected 'tiny' or 'base')"
        ))),
    }
}

fn parse_quantization(raw: &str) -> Result<Quantization, SpeechError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "int8" => Ok(Quantization::Int8),
        "fp32" => Ok(Quantization::FP32),
        "fp16" => Ok(Quantization::FP16),
        "int4" => Ok(Quantization::Int4),
        other => Err(SpeechError::ModelInit(format!(
            "unsupported quantization '{other}'"
        ))),
    }
}

fn expected_onnx_name(stem: &str, q: &Quantization) -> String {
    match q {
        Quantization::Int8 => format!("{stem}.int8.onnx"),
        Quantization::FP16 => format!("{stem}.fp16.onnx"),
        Quantization::Int4 => format!("{stem}.int4.onnx"),
        Quantization::FP32 => format!("{stem}.onnx"),
    }
}
