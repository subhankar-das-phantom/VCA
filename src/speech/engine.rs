use crate::config::SpeechConfig;
use crate::speech::SpeechError;
use crate::speech::model_manager::{
    resolve_ort_dll_path, validate_onnx_file, validate_tokenizer_json, validate_tzf_file,
    validate_vocab_txt,
};
use crate::speech::vad::TARGET_SAMPLE_RATE_HZ;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Instant;
use transcribe_rs::onnx::Quantization;
use transcribe_rs::onnx::moonshine::{MoonshineModel, MoonshineVariant};
use transcribe_rs::onnx::parakeet::{ParakeetModel, ParakeetParams};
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

        let encoder_path =
            resolve_onnx_candidate(model_dir, &encoder_expected, "encoder_model.onnx").ok_or_else(
                || {
                    SpeechError::ModelsMissing(format!(
                        "missing Moonshine encoder ({encoder_expected}) in {}",
                        model_dir.display()
                    ))
                },
            )?;
        let decoder_path =
            resolve_onnx_candidate(model_dir, &decoder_expected, "decoder_model_merged.onnx")
                .ok_or_else(|| {
                    SpeechError::ModelsMissing(format!(
                        "missing Moonshine decoder ({decoder_expected}) in {}",
                        model_dir.display()
                    ))
                })?;
        if !tokenizer_path.is_file() {
            return Err(SpeechError::ModelsMissing(format!(
                "missing tokenizer.json in {}",
                model_dir.display()
            )));
        }

        validate_onnx_file(&encoder_path, "Moonshine encoder")?;
        validate_onnx_file(&decoder_path, "Moonshine decoder")?;
        validate_tokenizer_json(&tokenizer_path)?;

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

/// NVIDIA Parakeet TDT 0.6B v3 / Ultra ONNX local CPU engine backed by `transcribe-rs`.
pub struct ParakeetOnnxEngine {
    model: ParakeetModel,
    model_label: String,
    warmed: bool,
}

impl ParakeetOnnxEngine {
    /// Loads Parakeet TDT ONNX weights once from `model_dir`, returning explicit errors if missing.
    pub fn load(model_dir: &Path, cfg: &SpeechConfig) -> Result<Self, SpeechError> {
        let quant = parse_quantization(&cfg.quantization)?;
        let encoder_expected = expected_onnx_name("encoder-model", &quant);
        let decoder_expected = expected_onnx_name("decoder_joint-model", &quant);
        let preprocessor_path = model_dir.join("nemo128.onnx");
        let vocab_path = model_dir.join("vocab.txt");

        let encoder_path =
            resolve_onnx_candidate(model_dir, &encoder_expected, "encoder-model.onnx").ok_or_else(
                || {
                    SpeechError::ModelsMissing(format!(
                        "missing Parakeet encoder ({encoder_expected}) in {}",
                        model_dir.display()
                    ))
                },
            )?;
        let decoder_path =
            resolve_onnx_candidate(model_dir, &decoder_expected, "decoder_joint-model.onnx")
                .ok_or_else(|| {
                    SpeechError::ModelsMissing(format!(
                        "missing Parakeet decoder ({decoder_expected}) in {}",
                        model_dir.display()
                    ))
                })?;
        if !preprocessor_path.is_file() {
            return Err(SpeechError::ModelsMissing(format!(
                "missing nemo128.onnx in {}",
                model_dir.display()
            )));
        }
        if !vocab_path.is_file() {
            return Err(SpeechError::ModelsMissing(format!(
                "missing vocab.txt in {}",
                model_dir.display()
            )));
        }

        validate_onnx_file(&encoder_path, "Parakeet encoder")?;
        validate_onnx_file(&decoder_path, "Parakeet decoder")?;
        validate_onnx_file(&preprocessor_path, "Parakeet preprocessor")?;
        validate_vocab_txt(&vocab_path)?;

        let ort_dll = resolve_ort_dll_path(&cfg.models_dir).ok_or_else(|| {
            SpeechError::ModelsMissing(format!(
                "onnxruntime.dll not found in '{}' or executable dir (run `vca models download`)",
                cfg.models_dir.display()
            ))
        })?;
        init_ort_runtime(&ort_dll, cfg.ort_intra_threads)?;

        let model = ParakeetModel::load(model_dir, &quant)
            .map_err(|e| SpeechError::ModelInit(format!("Parakeet load failed: {e}")))?;

        let label_prefix = if cfg.is_parakeet_ultra() {
            "parakeet-ultra"
        } else {
            "parakeet-v3"
        };
        Ok(Self {
            model,
            model_label: format!("{label_prefix}-{}", cfg.quantization),
            warmed: false,
        })
    }
}

impl TranscriptionEngine for ParakeetOnnxEngine {
    fn model_name(&self) -> &str {
        &self.model_label
    }

    fn warm_up(&mut self) -> Result<f64, SpeechError> {
        let t0 = Instant::now();
        let dummy = vec![0.0f32; (TARGET_SAMPLE_RATE_HZ as usize) / 3];
        let _ = self
            .model
            .transcribe_with(&dummy, &ParakeetParams::default())
            .map_err(|e| SpeechError::InferenceFailure(format!("Parakeet warmup failed: {e}")))?;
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
        if duration_secs > 120.0 {
            return Err(SpeechError::InferenceFailure(format!(
                "audio clip exceeds 120.0s Parakeet bound ({duration_secs:.2}s)"
            )));
        }

        let was_cold = !self.warmed;
        let t0 = Instant::now();
        let res = self
            .model
            .transcribe_with(samples_16k, &ParakeetParams::default())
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

/// Default VCA command & desktop application hotwords fed into TinyASR's shallow-fusion
/// context biasing graph (`tinyasr::Transcription::set_context_phrases`).
/// Common single-BPE-token words are automatically filtered by TinyASR, and partial-match
/// bonuses are refunded 100% on failure fallback.
const DEFAULT_TINYASR_VCA_HOTWORDS: &[&str] = &[
    "Antigravity",
    "ChatGPT",
    "VS Code",
    "GitHub",
    "YouTube",
    "Notepad",
    "Gemini",
    "Incognito",
    "InPrivate",
    "WhatsApp",
    "PowerShell",
    "Explorer",
    "Terminal",
    "Chrome",
    "VCA",
];

/// Pure-Rust Telegram TinyASR INT4 Zipformer/Zapformer local CPU engine
/// (zero `onnxruntime.dll` dependency, runtime x86_64 AVX2/FMA SIMD, built-in hotword biasing).
pub struct TinyAsrEngine {
    models: tinyasr::Models,
    model_label: String,
    language: String,
    beam: usize,
    context_phrases: Vec<String>,
    warmed: bool,
}

impl TinyAsrEngine {
    /// Loads TinyASR `.tzf` + Silero VAD v5/v6 directly from disk via streaming load.
    pub fn load(
        model_dir: &Path,
        vad_path: &Path,
        cfg: &SpeechConfig,
    ) -> Result<Self, SpeechError> {
        let model_path = model_dir.join("en.tzf");
        if !model_path.is_file() {
            return Err(SpeechError::ModelsMissing(format!(
                "missing TinyASR model (en.tzf) in {} (run `vca models download --model tinyasr-en`)",
                model_dir.display()
            )));
        }
        if !vad_path.is_file() {
            return Err(SpeechError::ModelsMissing(format!(
                "missing Silero VAD v5/v6 at {} (run `vca models download --model tinyasr-en`)",
                vad_path.display()
            )));
        }
        validate_tzf_file(&model_path, "TinyASR English")?;
        validate_onnx_file(vad_path, "Silero VAD v5/v6")?;

        let mut models = tinyasr::Models::load_file(&model_path, vad_path)
            .map_err(|e| SpeechError::ModelInit(format!("TinyASR load failed: {e}")))?;
        let threads = cfg.ort_intra_threads.clamp(1, 8);
        models.set_threads(threads);

        let language = resolve_tinyasr_language(&models, cfg);
        let context_phrases = DEFAULT_TINYASR_VCA_HOTWORDS
            .iter()
            .map(|s| (*s).to_string())
            .collect();

        Ok(Self {
            models,
            model_label: format!("tinyasr-{language}-int4"),
            language,
            beam: tinyasr::DEFAULT_BEAM,
            context_phrases,
            warmed: false,
        })
    }

    /// Replaces the hotword phrase list used for shallow-fusion context biasing during decoding.
    pub fn set_context_phrases(&mut self, phrases: Vec<String>) {
        self.context_phrases = phrases;
    }
}

impl TranscriptionEngine for TinyAsrEngine {
    fn model_name(&self) -> &str {
        &self.model_label
    }

    fn warm_up(&mut self) -> Result<f64, SpeechError> {
        let t0 = Instant::now();
        let dummy = vec![0.0f32; (TARGET_SAMPLE_RATE_HZ as usize) / 3];
        let mut tx = tinyasr::Transcription::new(&self.models, &self.language, self.beam)
            .map_err(|e| SpeechError::InferenceFailure(format!("TinyASR warmup failed: {e}")))?;
        tx.push(&dummy);
        tx.finish();
        for _ in tx {}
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
        if duration_secs > 180.0 {
            return Err(SpeechError::InferenceFailure(format!(
                "audio clip exceeds 180.0s TinyASR bound ({duration_secs:.2}s)"
            )));
        }

        let was_cold = !self.warmed;
        let t0 = Instant::now();
        let mut tx = tinyasr::Transcription::new(&self.models, &self.language, self.beam)
            .map_err(|e| SpeechError::InferenceFailure(format!("TinyASR session failed: {e}")))?;

        if !self.context_phrases.is_empty() {
            let refs: Vec<&str> = self.context_phrases.iter().map(String::as_str).collect();
            tx.set_context_phrases(&refs, tinyasr::DEFAULT_CONTEXT_SCORE);
        }

        // TinyASR's internal Silero VAD + EOU benefits from modest leading/trailing silence
        // when callers supply tightly cropped push-to-talk clips.
        static PRE_PAD: [f32; 1600] = [0.0; 1600]; // 100 ms
        static POST_PAD: [f32; 4800] = [0.0; 4800]; // 300 ms
        tx.push(&PRE_PAD);
        tx.push(samples_16k);
        tx.push(&POST_PAD);
        tx.finish();

        let text = join_tinyasr_words(tx);
        let inference_ms = t0.elapsed().as_secs_f64() * 1000.0;
        self.warmed = true;

        let audio_duration_ms = duration_secs * 1000.0;
        let rtf = if audio_duration_ms > 0.0 {
            inference_ms / audio_duration_ms
        } else {
            0.0
        };

        Ok(TranscriptionOutcome {
            text,
            inference_ms,
            audio_duration_ms,
            rtf,
            was_cold,
        })
    }
}

fn resolve_tinyasr_language(models: &tinyasr::Models, cfg: &SpeechConfig) -> String {
    let variant = cfg.moonshine_variant.trim().to_ascii_lowercase();
    let variant_lang = variant.strip_prefix("tinyasr-").unwrap_or("");
    let candidates = [cfg.language.trim(), variant_lang, "en"];
    for cand in candidates {
        if !cand.is_empty() && tinyasr::Transcription::new(models, cand, 1).is_ok() {
            return cand.to_string();
        }
    }
    models.langs().first().copied().unwrap_or("en").to_string()
}

fn join_tinyasr_words(pieces: impl IntoIterator<Item = Vec<tinyasr::Word>>) -> String {
    let mut out = String::new();
    for words in pieces {
        for w in words {
            if w.text.is_empty() {
                continue;
            }
            if !out.is_empty() && !w.join {
                out.push(' ');
            }
            out.push_str(&w.text);
        }
    }
    out.trim().to_string()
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

fn resolve_onnx_candidate(model_dir: &Path, primary: &str, fallback: &str) -> Option<PathBuf> {
    let first = model_dir.join(primary);
    if first.is_file() {
        return Some(first);
    }
    let second = model_dir.join(fallback);
    if second.is_file() {
        return Some(second);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_valid_moonshine_dir(dir: &Path) {
        std::fs::write(
            dir.join("encoder_model.int8.onnx"),
            [0x08, 0x07, 0x12, 0x02, 0x08, 0x01],
        )
        .unwrap();
        std::fs::write(
            dir.join("decoder_model_merged.int8.onnx"),
            [0x08, 0x09, 0x12, 0x02, 0x08, 0x01],
        )
        .unwrap();
        std::fs::write(dir.join("tokenizer.json"), br#"{"version":"1.0"}"#).unwrap();
    }

    #[test]
    fn load_rejects_corrupt_tokenizer_and_empty_or_corrupt_onnx() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = SpeechConfig {
            models_dir: tmp.path().to_path_buf(),
            ..Default::default()
        };

        // 1. Corrupt tokenizer.json
        write_valid_moonshine_dir(tmp.path());
        std::fs::write(tmp.path().join("tokenizer.json"), b"{corrupt json").unwrap();
        let err_tok = MoonshineOnnxEngine::load(tmp.path(), &cfg);
        assert!(
            matches!(err_tok, Err(SpeechError::ModelInit(ref msg)) if msg.contains("corrupt tokenizer.json")),
            "expected ModelInit for corrupt tokenizer.json"
        );

        // 2. Empty encoder .onnx
        write_valid_moonshine_dir(tmp.path());
        std::fs::write(tmp.path().join("encoder_model.int8.onnx"), []).unwrap();
        let err_empty = MoonshineOnnxEngine::load(tmp.path(), &cfg);
        assert!(
            matches!(err_empty, Err(SpeechError::ModelInit(ref msg)) if msg.contains("empty")),
            "expected ModelInit for empty encoder .onnx"
        );

        // 3. Corrupt decoder .onnx
        write_valid_moonshine_dir(tmp.path());
        std::fs::write(
            tmp.path().join("decoder_model_merged.int8.onnx"),
            b"not an onnx protobuf",
        )
        .unwrap();
        let err_corrupt = MoonshineOnnxEngine::load(tmp.path(), &cfg);
        assert!(
            matches!(err_corrupt, Err(SpeechError::ModelInit(ref msg)) if msg.contains("corrupt")),
            "expected ModelInit for corrupt decoder .onnx"
        );
    }

    #[test]
    fn parakeet_load_rejects_missing_and_corrupt_assets() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = SpeechConfig {
            models_dir: tmp.path().to_path_buf(),
            moonshine_variant: "parakeet-v3".to_string(),
            quantization: "int8".to_string(),
            ..Default::default()
        };
        let model_dir = tmp.path().join("parakeet-tdt-0.6b-v3-int8");
        std::fs::create_dir_all(&model_dir).unwrap();

        let err_missing = ParakeetOnnxEngine::load(&model_dir, &cfg);
        assert!(matches!(err_missing, Err(SpeechError::ModelsMissing(_))));

        std::fs::write(
            model_dir.join("encoder-model.int8.onnx"),
            [0x08, 0x07, 0x12, 0x02, 0x08, 0x01],
        )
        .unwrap();
        std::fs::write(
            model_dir.join("decoder_joint-model.int8.onnx"),
            [0x08, 0x09, 0x12, 0x02, 0x08, 0x01],
        )
        .unwrap();
        std::fs::write(model_dir.join("nemo128.onnx"), b"corrupt-preprocessor").unwrap();
        std::fs::write(model_dir.join("vocab.txt"), b"hello 0\n<blk> 1\n").unwrap();

        let err_pre = ParakeetOnnxEngine::load(&model_dir, &cfg).err().unwrap();
        assert!(
            matches!(err_pre, SpeechError::ModelInit(ref msg) if msg.contains("corrupt")),
            "expected ModelInit for corrupt nemo128.onnx, got {err_pre:?}"
        );
    }

    #[test]
    fn tinyasr_word_joining_respects_join_flag_and_rejects_missing_or_corrupt_tzf() {
        let joined = join_tinyasr_words(vec![
            vec![
                tinyasr::Word {
                    text: "Open".to_string(),
                    start: 0.0,
                    end: 0.3,
                    join: false,
                },
                tinyasr::Word {
                    text: "Chrome".to_string(),
                    start: 0.3,
                    end: 0.7,
                    join: false,
                },
                tinyasr::Word {
                    text: ".".to_string(),
                    start: 0.7,
                    end: 0.75,
                    join: true,
                },
            ],
            vec![tinyasr::Word {
                text: "Now".to_string(),
                start: 0.9,
                end: 1.1,
                join: false,
            }],
        ]);
        assert_eq!(joined, "Open Chrome. Now");

        let tmp = tempfile::tempdir().unwrap();
        let cfg = SpeechConfig {
            models_dir: tmp.path().to_path_buf(),
            moonshine_variant: "tinyasr-en".to_string(),
            ..Default::default()
        };
        let model_dir = tmp.path().join("tinyasr-en");
        let vad_path = tmp.path().join("silero_vad_v5.onnx");
        std::fs::create_dir_all(&model_dir).unwrap();

        let err_missing = TinyAsrEngine::load(&model_dir, &vad_path, &cfg)
            .err()
            .unwrap();
        assert!(matches!(err_missing, SpeechError::ModelsMissing(_)));

        std::fs::write(model_dir.join("en.tzf"), b"BAD!").unwrap();
        std::fs::write(&vad_path, [0x08, 0x08, 0x12, 0x02, 0x08, 0x01]).unwrap();
        let err_corrupt = TinyAsrEngine::load(&model_dir, &vad_path, &cfg)
            .err()
            .unwrap();
        assert!(matches!(err_corrupt, SpeechError::ModelInit(_)));
    }
}
