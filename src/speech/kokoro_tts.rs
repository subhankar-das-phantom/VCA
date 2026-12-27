//! Local Kokoro-82M INT8 ONNX neural TTS with pure-Rust `misaki-rs` G2P,
//! sentence-by-sentence streaming inference, and low-latency lock-free `cpal` playback.

use crate::speech::audio_output::{
    ActiveOutputStream, AudioPlaybackState, KOKORO_RING_CAPACITY_SAMPLES,
    current_default_output_device_name, resample_cubic,
};
use crate::speech::engine::init_ort_runtime;
use crate::speech::model_manager::resolve_ort_dll_path;
use crate::speech::tts::{TtsBackend, TtsStatusSnapshot, TtsVoiceInfo};
use misaki_rs::{G2P, Language};
use ort::session::Session;
use ort::session::builder::GraphOptimizationLevel;
use ort::value::Tensor;
use std::collections::HashSet;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};

const IDLE_STREAM_CLOSE_TIMEOUT: Duration = Duration::from_millis(250);
const WORKER_IDLE_POLL_INTERVAL: Duration = Duration::from_millis(120);

const KOKORO_SAMPLE_RATE_HZ: u32 = 24_000;
const KOKORO_SUBDIR: &str = "kokoro-v1.0";
const KOKORO_INT8_ONNX: &str = "kokoro-v1.0.int8.onnx";
const KOKORO_FP32_ONNX: &str = "kokoro-v1.0.onnx";
const KOKORO_VOICES_BIN: &str = "voices-v1.0.bin";
const DEFAULT_VOICE: &str = "af_heart";
const FALLBACK_VOICES: &[&str] = &["af_heart", "af_bella", "am_michael"];
const STYLE_DIM: usize = 256;
const MAX_RAW_PHONEME_TOKENS: usize = 508;
const SOFT_PHONEME_CHUNK_CHARS: usize = 400;
const FIRST_STREAM_CHUNK_CHARS: usize = 65;
const MAX_STREAM_CHUNK_CHARS: usize = 180;
const SENTENCE_GAP_MS: u32 = 120;
const SILENCE_TRIM_THRESHOLD: f32 = 0.002;
const SILENCE_PAD_MS: u32 = 20;
const FADE_MS: u32 = 5;
const ORT_INTRA_THREADS: usize = 6;

/// Resolved local disk paths for Kokoro-82M ONNX weights, voice bank, and ORT DLL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KokoroModelPaths {
    pub onnx_path: PathBuf,
    pub voices_path: PathBuf,
    pub ort_dll_path: PathBuf,
}

/// Discovers Kokoro-82M model files under `models_dir`, `<exe_dir>/models`, or `"models"`.
pub fn resolve_kokoro_paths(models_dir: &Path) -> Option<KokoroModelPaths> {
    let mut candidate_dirs: Vec<PathBuf> = vec![models_dir.to_path_buf()];
    if let Ok(exe) = std::env::current_exe()
        && let Some(exe_dir) = exe.parent()
    {
        let exe_models = exe_dir.join("models");
        if !candidate_dirs.contains(&exe_models) {
            candidate_dirs.push(exe_models);
        }
    }
    let rel_models = PathBuf::from("models");
    if !candidate_dirs.contains(&rel_models) {
        candidate_dirs.push(rel_models);
    }

    for base in &candidate_dirs {
        let kokoro_dir = base.join(KOKORO_SUBDIR);
        let onnx_int8 = kokoro_dir.join(KOKORO_INT8_ONNX);
        let onnx_fp32 = kokoro_dir.join(KOKORO_FP32_ONNX);
        let onnx_path = if is_non_empty_file(&onnx_int8) {
            onnx_int8
        } else if is_non_empty_file(&onnx_fp32) {
            onnx_fp32
        } else {
            continue;
        };
        let voices_path = kokoro_dir.join(KOKORO_VOICES_BIN);
        if !is_non_empty_file(&voices_path) {
            continue;
        }
        let Some(ort_dll_path) =
            resolve_ort_dll_path(base).or_else(|| resolve_ort_dll_path(models_dir))
        else {
            continue;
        };
        return Some(KokoroModelPaths {
            onnx_path,
            voices_path,
            ort_dll_path,
        });
    }
    None
}

/// Returns the user-configured voice name (`VCA_TTS_VOICE`) or default `"af_heart"`.
pub fn configured_voice_name() -> String {
    std::env::var("VCA_TTS_VOICE")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_VOICE.to_string())
}

fn kokoro_voice_language(voice_id: &str) -> &'static str {
    let lc = voice_id.to_ascii_lowercase();
    if lc.starts_with("af_") || lc.starts_with("am_") {
        "en-US"
    } else if lc.starts_with("bf_") || lc.starts_with("bm_") {
        "en-GB"
    } else if lc.starts_with("ef_") || lc.starts_with("em_") {
        "es"
    } else if lc.starts_with("ff_") || lc.starts_with("fm_") {
        "fr"
    } else if lc.starts_with("hf_") || lc.starts_with("hm_") {
        "hi"
    } else if lc.starts_with("if_") || lc.starts_with("im_") {
        "it"
    } else if lc.starts_with("jf_") || lc.starts_with("jm_") {
        "ja"
    } else if lc.starts_with("pf_") || lc.starts_with("pm_") {
        "pt-BR"
    } else if lc.starts_with("zf_") || lc.starts_with("zm_") {
        "zh"
    } else {
        ""
    }
}

fn format_kokoro_voice_label(voice_id: &str, language: &str) -> String {
    let Some((prefix, raw_name)) = voice_id.split_once('_') else {
        return if language.is_empty() {
            voice_id.to_string()
        } else {
            format!("{voice_id} ({language})")
        };
    };
    let mut chars = raw_name.chars();
    let nice_name = match chars.next() {
        Some(first) => {
            let mut s = first.to_uppercase().to_string();
            s.push_str(&chars.as_str().replace('_', " "));
            s
        }
        None => voice_id.to_string(),
    };
    let gender = match prefix.chars().nth(1) {
        Some('f' | 'F') => Some("Female"),
        Some('m' | 'M') => Some("Male"),
        _ => None,
    };
    match (language.is_empty(), gender) {
        (false, Some(g)) => format!("{nice_name} ({language}, {g})"),
        (false, None) => format!("{nice_name} ({language})"),
        (true, Some(g)) => format!("{nice_name} ({g})"),
        (true, None) => nice_name,
    }
}

fn collect_npy_voice_ids_from_dir(dir: &Path, ids: &mut Vec<String>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file()
            && path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("npy"))
            && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
            && !stem.trim().is_empty()
        {
            ids.push(stem.trim().to_string());
        }
    }
}

/// Discovers available Kokoro voice embeddings inside `voices-v1.0.bin` or standalone `.npy`
/// files under `models_dir/kokoro-v1.0` (including `<exe_dir>/models` and `"models"`).
pub fn list_available_voices(models_dir: &Path) -> Vec<TtsVoiceInfo> {
    let mut candidate_dirs: Vec<PathBuf> = vec![models_dir.to_path_buf()];
    if let Ok(exe) = std::env::current_exe()
        && let Some(exe_dir) = exe.parent()
    {
        let exe_models = exe_dir.join("models");
        if !candidate_dirs.contains(&exe_models) {
            candidate_dirs.push(exe_models);
        }
    }
    let rel_models = PathBuf::from("models");
    if !candidate_dirs.contains(&rel_models) {
        candidate_dirs.push(rel_models);
    }

    let mut discovered_ids = Vec::new();
    for base in &candidate_dirs {
        let kokoro_dir = base.join(KOKORO_SUBDIR);
        let voices_bin = kokoro_dir.join(KOKORO_VOICES_BIN);
        if is_non_empty_file(&voices_bin)
            && let Ok(file) = File::open(&voices_bin)
            && let Ok(mut archive) = zip::ZipArchive::new(file)
        {
            for i in 0..archive.len() {
                let Ok(entry) = archive.by_index(i) else {
                    continue;
                };
                let Ok(raw_name) = entry.name() else {
                    continue;
                };
                if let Some(stem) = raw_name
                    .rsplit('/')
                    .next()
                    .and_then(|n| n.strip_suffix(".npy"))
                    && !stem.trim().is_empty()
                {
                    discovered_ids.push(stem.trim().to_string());
                }
            }
        }
        collect_npy_voice_ids_from_dir(&kokoro_dir, &mut discovered_ids);
        collect_npy_voice_ids_from_dir(&kokoro_dir.join("voices"), &mut discovered_ids);
    }

    let mut seen = HashSet::new();
    let mut voices = Vec::new();
    for id in discovered_ids {
        if !seen.insert(id.to_ascii_lowercase()) {
            continue;
        }
        let language = kokoro_voice_language(&id).to_string();
        let label = format_kokoro_voice_label(&id, &language);
        voices.push(TtsVoiceInfo {
            engine: "kokoro".to_string(),
            id,
            label,
            language,
        });
    }
    voices.sort_by(|a, b| {
        a.label
            .to_ascii_lowercase()
            .cmp(&b.label.to_ascii_lowercase())
    });
    voices
}

fn is_non_empty_file(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() > 0)
}

/// Loaded Kokoro voice style tensor stored row-major as `[num_slots, 256]`.
#[derive(Debug, Clone)]
pub struct VoiceEmbedding {
    data: Vec<f32>,
    num_slots: usize,
}

impl VoiceEmbedding {
    pub fn from_floats(data: Vec<f32>) -> Result<Self, String> {
        let num_slots = data.len() / STYLE_DIM;
        if num_slots == 0 {
            return Err(format!(
                "voice embedding too small: got {} floats (need at least {STYLE_DIM})",
                data.len()
            ));
        }
        Ok(Self { data, num_slots })
    }

    pub fn num_slots(&self) -> usize {
        self.num_slots
    }

    /// Picks the style vector slice matching the unpadded phoneme token count.
    pub fn style_for_token_count(&self, raw_phoneme_count: usize) -> Vec<f32> {
        let slot = raw_phoneme_count.min(self.num_slots - 1);
        let start = slot * STYLE_DIM;
        self.data[start..start + STYLE_DIM].to_vec()
    }
}

/// Parses a NumPy `.npy` v1.0 / v2.0 / v3.0 buffer containing little-endian `float32` (`<f4`).
pub fn parse_npy_f32(bytes: &[u8]) -> Result<Vec<f32>, String> {
    const MAGIC: &[u8; 6] = b"\x93NUMPY";
    if bytes.len() < 10 || &bytes[..6] != MAGIC {
        return Err("invalid .npy file: missing NUMPY magic header".to_string());
    }
    let major = bytes[6];
    let _minor = bytes[7];
    let (header_len, header_start) = match major {
        1 => {
            let len = u16::from_le_bytes([bytes[8], bytes[9]]) as usize;
            (len, 10usize)
        }
        2 | 3 => {
            if bytes.len() < 12 {
                return Err("truncated .npy v2/v3 header length".to_string());
            }
            let len = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]) as usize;
            (len, 12usize)
        }
        other => {
            return Err(format!("unsupported .npy format version {other}"));
        }
    };

    let header_end = header_start
        .checked_add(header_len)
        .ok_or_else(|| "overflow in .npy header length".to_string())?;
    if header_end > bytes.len() {
        return Err("truncated .npy header payload".to_string());
    }
    let header_text = std::str::from_utf8(&bytes[header_start..header_end])
        .map_err(|e| format!("invalid UTF-8 in .npy header: {e}"))?;

    if !header_text.contains("'<f4'") && !header_text.contains("\"<f4\"") {
        return Err(format!(
            "unsupported .npy dtype (expected little-endian float32 '<f4'): {}",
            header_text.trim()
        ));
    }
    if header_text.contains("'fortran_order': True")
        || header_text.contains("\"fortran_order\": True")
        || header_text.contains("'fortran_order':True")
    {
        return Err("unsupported .npy layout: fortran_order=True is not supported".to_string());
    }

    let payload = &bytes[header_end..];
    if payload.is_empty() || !payload.len().is_multiple_of(4) {
        return Err(format!(
            "invalid .npy float32 payload length: {} bytes",
            payload.len()
        ));
    }

    let mut out = Vec::with_capacity(payload.len() / 4);
    for &chunk in payload.as_chunks::<4>().0 {
        out.push(f32::from_le_bytes(chunk));
    }
    Ok(out)
}

/// Loads a voice style embedding from a `.npz`-style ZIP archive (`voices-v1.0.bin`).
pub fn load_voice_embedding(
    voices_path: &Path,
    requested_voice: Option<&str>,
) -> Result<(String, VoiceEmbedding), String> {
    let file = File::open(voices_path)
        .map_err(|e| format!("failed to open voice bank {}: {e}", voices_path.display()))?;
    let mut archive = zip::ZipArchive::new(file)
        .map_err(|e| format!("invalid voice bank zip {}: {e}", voices_path.display()))?;

    let mut entry_names: Vec<String> = Vec::with_capacity(archive.len());
    for i in 0..archive.len() {
        let entry = archive
            .by_index(i)
            .map_err(|e| format!("failed reading voice bank entry {i}: {e}"))?;
        let name = entry
            .name()
            .map_err(|e| format!("invalid entry name in voice bank: {e}"))?
            .to_string();
        if name.ends_with(".npy") {
            entry_names.push(name);
        }
    }

    if entry_names.is_empty() {
        return Err(format!(
            "voice bank {} contains no .npy voice entries",
            voices_path.display()
        ));
    }

    let mut candidates: Vec<String> = Vec::new();
    if let Some(req) = requested_voice.map(str::trim).filter(|s| !s.is_empty()) {
        candidates.push(req.to_string());
    }
    for fb in FALLBACK_VOICES {
        if !candidates.iter().any(|c| c.eq_ignore_ascii_case(fb)) {
            candidates.push((*fb).to_string());
        }
    }

    let chosen_entry = candidates
        .iter()
        .find_map(|cand| {
            let target = if cand.ends_with(".npy") {
                cand.clone()
            } else {
                format!("{cand}.npy")
            };
            entry_names
                .iter()
                .find(|name| name.eq_ignore_ascii_case(&target))
                .cloned()
        })
        .unwrap_or_else(|| entry_names[0].clone());

    let mut entry = archive
        .by_name(&chosen_entry)
        .map_err(|e| format!("failed to open voice entry '{chosen_entry}': {e}"))?;
    let mut raw_bytes = Vec::new();
    entry
        .read_to_end(&mut raw_bytes)
        .map_err(|e| format!("failed to read voice entry '{chosen_entry}': {e}"))?;

    let floats = parse_npy_f32(&raw_bytes)?;
    let embedding = VoiceEmbedding::from_floats(floats)?;
    let voice_name = chosen_entry
        .strip_suffix(".npy")
        .unwrap_or(&chosen_entry)
        .to_string();
    Ok((voice_name, embedding))
}

/// Kokoro v1.0 IPA vocabulary (`char -> token_id`), sourced from `kokoro-en-0.1.5` `VOCAB_V10`.
fn kokoro_v10_token_id(ch: char) -> Option<i64> {
    match ch {
        ';' => Some(1),
        ':' => Some(2),
        ',' => Some(3),
        '.' => Some(4),
        '!' => Some(5),
        '?' => Some(6),
        '\u{2014}' => Some(9),
        '\u{2026}' => Some(10),
        '"' => Some(11),
        '(' => Some(12),
        ')' => Some(13),
        '\u{201C}' => Some(14),
        '\u{201D}' => Some(15),
        ' ' => Some(16),
        '\u{0303}' => Some(17),
        '\u{02A3}' => Some(18),
        '\u{02A5}' => Some(19),
        '\u{02A6}' => Some(20),
        '\u{02A8}' => Some(21),
        '\u{1D5D}' => Some(22),
        '\u{AB67}' => Some(23),
        'A' => Some(24),
        'I' => Some(25),
        'O' => Some(31),
        'Q' => Some(33),
        'S' => Some(35),
        'T' => Some(36),
        'W' => Some(39),
        'Y' => Some(41),
        '\u{1D4A}' => Some(42),
        'a' => Some(43),
        'b' => Some(44),
        'c' => Some(45),
        'd' => Some(46),
        'e' => Some(47),
        'f' => Some(48),
        'h' => Some(50),
        'i' => Some(51),
        'j' => Some(52),
        'k' => Some(53),
        'l' => Some(54),
        'm' => Some(55),
        'n' => Some(56),
        'o' => Some(57),
        'p' => Some(58),
        'q' => Some(59),
        'r' => Some(60),
        's' => Some(61),
        't' => Some(62),
        'u' => Some(63),
        'v' => Some(64),
        'w' => Some(65),
        'x' => Some(66),
        'y' => Some(67),
        'z' => Some(68),
        '\u{0251}' => Some(69),
        '\u{0250}' => Some(70),
        '\u{0252}' => Some(71),
        '\u{00E6}' => Some(72),
        '\u{03B2}' => Some(75),
        '\u{0254}' => Some(76),
        '\u{0255}' => Some(77),
        '\u{00E7}' => Some(78),
        '\u{0256}' => Some(80),
        '\u{00F0}' => Some(81),
        '\u{02A4}' => Some(82),
        '\u{0259}' => Some(83),
        '\u{025A}' => Some(85),
        '\u{025B}' => Some(86),
        '\u{025C}' => Some(87),
        '\u{025F}' => Some(90),
        '\u{0261}' => Some(92),
        '\u{0265}' => Some(99),
        '\u{0268}' => Some(101),
        '\u{026A}' => Some(102),
        '\u{029D}' => Some(103),
        '\u{026F}' => Some(110),
        '\u{0270}' => Some(111),
        '\u{014B}' => Some(112),
        '\u{0273}' => Some(113),
        '\u{0272}' => Some(114),
        '\u{0274}' => Some(115),
        '\u{00F8}' => Some(116),
        '\u{0278}' => Some(118),
        '\u{03B8}' => Some(119),
        '\u{0153}' => Some(120),
        '\u{0279}' => Some(123),
        '\u{027E}' => Some(125),
        '\u{027B}' => Some(126),
        '\u{0281}' => Some(128),
        '\u{027D}' => Some(129),
        '\u{0282}' => Some(130),
        '\u{0283}' => Some(131),
        '\u{0288}' => Some(132),
        '\u{02A7}' => Some(133),
        '\u{028A}' => Some(135),
        '\u{028B}' => Some(136),
        '\u{028C}' => Some(138),
        '\u{0263}' => Some(139),
        '\u{0264}' => Some(140),
        '\u{03C7}' => Some(142),
        '\u{028E}' => Some(143),
        '\u{0292}' => Some(147),
        '\u{0294}' => Some(148),
        '\u{02C8}' => Some(156),
        '\u{02CC}' => Some(157),
        '\u{02D0}' => Some(158),
        '\u{02B0}' => Some(162),
        '\u{02B2}' => Some(164),
        '\u{2193}' => Some(169),
        '\u{2192}' => Some(171),
        '\u{2197}' => Some(172),
        '\u{2198}' => Some(173),
        '\u{1D7B}' => Some(177),
        _ => None,
    }
}

/// Tokenizes an IPA phoneme string using Kokoro v1.0 vocab, wrapping with `[0, ..., 0]`
/// and capping raw phoneme tokens at `MAX_RAW_PHONEME_TOKENS` (`508`).
/// Returns `(wrapped_tokens, raw_phoneme_count)`.
pub fn tokenize_phonemes(phonemes: &str) -> (Vec<i64>, usize) {
    let mut ids = Vec::with_capacity(phonemes.len().min(MAX_RAW_PHONEME_TOKENS) + 2);
    ids.push(0);
    let mut raw_count = 0usize;
    for ch in phonemes.chars() {
        if raw_count >= MAX_RAW_PHONEME_TOKENS {
            break;
        }
        if let Some(id) = kokoro_v10_token_id(ch) {
            ids.push(id);
            raw_count += 1;
        }
    }
    ids.push(0);
    (ids, raw_count)
}

/// Splits long phoneme strings cleanly on spaces or punctuation so every chunk stays well
/// under Kokoro's 510-token context limit.
pub fn chunk_phonemes(phonemes: &str, soft_max_chars: usize) -> Vec<String> {
    let trimmed = phonemes.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let soft_limit = soft_max_chars.clamp(16, MAX_RAW_PHONEME_TOKENS);
    if trimmed.chars().count() <= soft_limit {
        return vec![trimmed.to_string()];
    }

    let mut chunks = Vec::new();
    let mut remaining = trimmed;
    while !remaining.is_empty() {
        remaining = remaining.trim_start();
        if remaining.is_empty() {
            break;
        }
        let char_count = remaining.chars().count();
        if char_count <= soft_limit {
            chunks.push(remaining.to_string());
            break;
        }

        let mut split_byte = None;
        let mut last_punct_byte = None;
        let mut last_space_byte = None;
        let mut hard_byte = remaining.len();
        for (idx, (byte_idx, ch)) in remaining.char_indices().enumerate() {
            if idx >= soft_limit {
                hard_byte = byte_idx;
                break;
            }
            if matches!(ch, '.' | '!' | '?' | ';' | ':' | ',' | '\u{2014}') {
                last_punct_byte = Some(byte_idx + ch.len_utf8());
            } else if ch.is_whitespace() {
                last_space_byte = Some(byte_idx);
            }
        }

        if let Some(b) = last_punct_byte.filter(|&b| b > 0) {
            split_byte = Some(b);
        } else if let Some(b) = last_space_byte.filter(|&b| b > 0) {
            split_byte = Some(b);
        }

        let cut = split_byte.unwrap_or(hard_byte);
        let piece = remaining[..cut].trim();
        if !piece.is_empty() {
            chunks.push(piece.to_string());
        }
        remaining = &remaining[cut..];
    }
    chunks
}

/// Maps VCA speech rate `-5..=5` to Kokoro speed factor in `0.65..=1.45` (`rate == 0 -> 1.05`).
pub fn rate_to_speed(rate: i32) -> f32 {
    let clamped = rate.clamp(-5, 5);
    (1.05 + clamped as f32 * 0.08).clamp(0.65, 1.45)
}

/// Splits text into streaming sentence chunks capped around `MAX_STREAM_CHUNK_CHARS` (~180 chars)
/// so the first sentence starts playing quickly while subsequent sentences synthesize in parallel.
pub fn split_sentences_for_streaming(text: &str) -> Vec<String> {
    let mut chunks = Vec::new();
    for raw_line in text.lines() {
        let normalized = raw_line
            .split_whitespace()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        if normalized.is_empty() {
            continue;
        }

        let mut start = 0usize;
        let chars: Vec<(usize, char)> = normalized.char_indices().collect();
        for i in 0..chars.len() {
            let (byte_idx, ch) = chars[i];
            let is_boundary = matches!(ch, '.' | '!' | '?')
                && chars
                    .get(i + 1)
                    .is_some_and(|(_, next)| next.is_whitespace());
            if is_boundary {
                let end = byte_idx + ch.len_utf8();
                let sentence = normalized[start..end].trim();
                if !sentence.is_empty() {
                    push_bounded_sentence_chunks(sentence, MAX_STREAM_CHUNK_CHARS, &mut chunks);
                }
                start = end;
            }
        }
        let tail = normalized[start..].trim();
        if !tail.is_empty() {
            push_bounded_sentence_chunks(tail, MAX_STREAM_CHUNK_CHARS, &mut chunks);
        }
    }
    chunks
}

fn push_bounded_sentence_chunks(sentence: &str, max_chars: usize, out: &mut Vec<String>) {
    let mut remaining = sentence.trim();
    while !remaining.is_empty() {
        // Keep the very first spoken chunk compact (~65 chars) so time-to-first-audio is fast
        // while subsequent chunks synthesize seamlessly behind playback.
        let limit = if out.is_empty() {
            max_chars.min(FIRST_STREAM_CHUNK_CHARS)
        } else {
            max_chars
        };
        if remaining.chars().count() <= limit {
            out.push(remaining.to_string());
            break;
        }
        let mut last_punct = None;
        let mut last_space = None;
        let mut hard_cut = remaining.len();
        for (idx, (byte_idx, ch)) in remaining.char_indices().enumerate() {
            if idx >= limit {
                hard_cut = byte_idx;
                break;
            }
            if matches!(ch, ',' | ';' | ':' | '\u{2014}') {
                last_punct = Some(byte_idx + ch.len_utf8());
            } else if ch.is_whitespace() {
                last_space = Some(byte_idx);
            }
        }
        let cut = last_punct
            .filter(|&b| b > 0)
            .or_else(|| last_space.filter(|&b| b > 0))
            .unwrap_or(hard_cut);
        let piece = remaining[..cut].trim();
        if !piece.is_empty() {
            out.push(piece.to_string());
        }
        remaining = remaining[cut..].trim_start();
    }
}

/// Trims leading/trailing near-silence (keeping a 20 ms pad), clamps samples to `[-1.0, 1.0]`,
/// and applies a gentle 5 ms fade-in/fade-out to avoid playback clicks.
fn trim_and_fade_pcm(samples: &[f32], sample_rate: u32) -> Vec<f32> {
    let Some(first_active) = samples
        .iter()
        .position(|s| s.is_finite() && s.abs() >= SILENCE_TRIM_THRESHOLD)
    else {
        return Vec::new();
    };
    let last_active = samples
        .iter()
        .rposition(|s| s.is_finite() && s.abs() >= SILENCE_TRIM_THRESHOLD)
        .unwrap_or(first_active);

    let pad = (sample_rate as usize * SILENCE_PAD_MS as usize) / 1000;
    let start = first_active.saturating_sub(pad);
    let end = (last_active + 1 + pad).min(samples.len());
    let mut out: Vec<f32> = samples[start..end]
        .iter()
        .map(|&s| {
            if s.is_finite() {
                s.clamp(-1.0, 1.0)
            } else {
                0.0
            }
        })
        .collect();

    let fade_len = ((sample_rate as usize * FADE_MS as usize) / 1000).min(out.len() / 2);
    if fade_len > 0 {
        for i in 0..fade_len {
            let gain = i as f32 / fade_len as f32;
            out[i] *= gain;
            let tail_idx = out.len() - 1 - i;
            out[tail_idx] *= gain;
        }
    }
    out
}

/// Synchronous Kokoro-82M ONNX synthesizer paired with a `misaki-rs` G2P frontend.
pub struct KokoroEngine {
    session: Session,
    token_input_name: String,
    style_input_name: String,
    speed_input_name: String,
    audio_output_name: Option<String>,
    voice_name: String,
    voice: VoiceEmbedding,
    g2p: G2P,
}

impl KokoroEngine {
    pub fn load(paths: &KokoroModelPaths, requested_voice: Option<&str>) -> Result<Self, String> {
        init_ort_runtime(&paths.ort_dll_path, ORT_INTRA_THREADS)
            .map_err(|e| format!("ONNX Runtime init failed for Kokoro: {e}"))?;

        let (voice_name, voice) = load_voice_embedding(&paths.voices_path, requested_voice)?;
        let lang = if voice_name.starts_with("bf_") || voice_name.starts_with("bm_") {
            Language::EnglishGB
        } else {
            Language::EnglishUS
        };
        let g2p = G2P::new(lang);

        let mut builder = Session::builder()
            .map_err(|e| format!("failed to create ORT session builder: {e}"))?
            .with_optimization_level(GraphOptimizationLevel::Level3)
            .map_err(|e| format!("failed to set ORT optimization level: {e}"))?
            .with_intra_threads(ORT_INTRA_THREADS)
            .map_err(|e| format!("failed to set ORT intra threads: {e}"))?;
        let session = builder.commit_from_file(&paths.onnx_path).map_err(|e| {
            format!(
                "failed to load Kokoro ONNX {}: {e}",
                paths.onnx_path.display()
            )
        })?;

        let input_names: Vec<String> = session
            .inputs()
            .iter()
            .map(|o| o.name().to_string())
            .collect();
        if input_names.len() < 3 {
            return Err(format!(
                "Kokoro ONNX expected at least 3 inputs, found {:?}",
                input_names
            ));
        }

        let token_input_name = input_names
            .iter()
            .find(|n| n.eq_ignore_ascii_case("tokens") || n.eq_ignore_ascii_case("input_ids"))
            .cloned()
            .unwrap_or_else(|| input_names[0].clone());
        let style_input_name = input_names
            .iter()
            .find(|n| n.eq_ignore_ascii_case("style"))
            .cloned()
            .unwrap_or_else(|| input_names[1].clone());
        let speed_input_name = input_names
            .iter()
            .find(|n| n.eq_ignore_ascii_case("speed"))
            .cloned()
            .unwrap_or_else(|| input_names[2].clone());

        let audio_output_name = session
            .outputs()
            .iter()
            .find(|o| {
                o.name().eq_ignore_ascii_case("audio") || o.name().eq_ignore_ascii_case("waveform")
            })
            .map(|o| o.name().to_string());

        Ok(Self {
            session,
            token_input_name,
            style_input_name,
            speed_input_name,
            audio_output_name,
            voice_name,
            voice,
            g2p,
        })
    }

    pub fn voice_name(&self) -> &str {
        &self.voice_name
    }

    /// Switches the loaded voice embedding and G2P English dialect cleanly.
    pub fn set_voice(
        &mut self,
        voices_path: &Path,
        requested_voice: &str,
    ) -> Result<String, String> {
        let (voice_name, voice) = load_voice_embedding(voices_path, Some(requested_voice))?;
        let new_lang = if voice_name.starts_with("bf_") || voice_name.starts_with("bm_") {
            Language::EnglishGB
        } else {
            Language::EnglishUS
        };
        let old_gb = self.voice_name.starts_with("bf_") || self.voice_name.starts_with("bm_");
        let new_gb = matches!(new_lang, Language::EnglishGB);
        if old_gb != new_gb {
            self.g2p = G2P::new(new_lang);
        }
        self.voice_name = voice_name.clone();
        self.voice = voice;
        Ok(voice_name)
    }

    /// Synthesizes one sentence chunk into trimmed, faded 24 kHz mono `f32` PCM.
    pub fn synthesize_sentence(&mut self, text: &str, speed: f32) -> Result<Vec<f32>, String> {
        let normalized = text
            .split_whitespace()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        if normalized.is_empty() {
            return Ok(Vec::new());
        }

        let (phonemes, _tokens) = self
            .g2p
            .g2p(&normalized)
            .map_err(|e| format!("misaki G2P failed: {e}"))?;
        let phone_chunks = chunk_phonemes(&phonemes, SOFT_PHONEME_CHUNK_CHARS);
        if phone_chunks.is_empty() {
            return Ok(Vec::new());
        }

        let mut combined = Vec::new();
        for chunk in phone_chunks {
            let (token_ids, raw_count) = tokenize_phonemes(&chunk);
            if raw_count == 0 {
                continue;
            }
            let style = self.voice.style_for_token_count(raw_count);
            let tokens_tensor = Tensor::from_array(([1usize, token_ids.len()], token_ids))
                .map_err(|e| format!("failed to build tokens tensor: {e}"))?;
            let style_tensor = Tensor::from_array(([1usize, STYLE_DIM], style))
                .map_err(|e| format!("failed to build style tensor: {e}"))?;
            let speed_tensor = Tensor::from_array(([1usize], vec![speed.clamp(0.5, 2.0)]))
                .map_err(|e| format!("failed to build speed tensor: {e}"))?;

            let outputs = self
                .session
                .run(ort::inputs![
                    self.token_input_name.as_str() => tokens_tensor,
                    self.style_input_name.as_str() => style_tensor,
                    self.speed_input_name.as_str() => speed_tensor,
                ])
                .map_err(|e| format!("Kokoro ONNX inference failed: {e}"))?;

            let output_val = match self.audio_output_name.as_deref() {
                Some(name) => outputs.get(name).unwrap_or(&outputs[0]),
                None => &outputs[0],
            };
            let (_shape, audio_slice) = output_val
                .try_extract_tensor::<f32>()
                .map_err(|e| format!("failed to extract Kokoro audio tensor: {e}"))?;

            let cleaned = trim_and_fade_pcm(audio_slice, KOKORO_SAMPLE_RATE_HZ);
            if !cleaned.is_empty() {
                combined.extend_from_slice(&cleaned);
            }
        }
        Ok(combined)
    }
}

enum KokoroCmd {
    Speak {
        text: String,
        generation: u64,
        speed: f32,
    },
    SelectVoice {
        requested: String,
    },
    Stop,
    Shutdown,
}

/// Thread-safe streaming Kokoro-82M ONNX TTS backend driving lock-free `cpal` playback.
pub struct KokoroTtsBackend {
    paths: KokoroModelPaths,
    voice_name: Arc<Mutex<String>>,
    requested_voice: Mutex<Option<String>>,
    state: Arc<AudioPlaybackState>,
    rate: AtomicI32,
    muted: AtomicBool,
    shutdown: Arc<AtomicBool>,
    worker_tx: OnceLock<Result<mpsc::Sender<KokoroCmd>, String>>,
    worker_handle: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl KokoroTtsBackend {
    pub fn new(paths: KokoroModelPaths) -> Self {
        let initial_voice = configured_voice_name();
        Self {
            paths,
            voice_name: Arc::new(Mutex::new(initial_voice)),
            requested_voice: Mutex::new(None),
            state: Arc::new(AudioPlaybackState::new()),
            rate: AtomicI32::new(0),
            muted: AtomicBool::new(false),
            shutdown: Arc::new(AtomicBool::new(false)),
            worker_tx: OnceLock::new(),
            worker_handle: Mutex::new(None),
        }
    }

    pub fn backend_label(&self) -> String {
        let voice = self.voice_name.lock().unwrap_or_else(|e| e.into_inner());
        format!("Kokoro-82M ONNX ({voice})")
    }

    pub fn set_voice_preference(&self, voice: Option<&str>) {
        let normalized = voice
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let effective = {
            let mut guard = self
                .requested_voice
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if *guard == normalized {
                return;
            }
            *guard = normalized.clone();
            normalized.unwrap_or_else(configured_voice_name)
        };
        if let Some(Ok(tx)) = self.worker_tx.get() {
            let _ = tx.send(KokoroCmd::SelectVoice {
                requested: effective,
            });
        } else {
            *self.voice_name.lock().unwrap_or_else(|e| e.into_inner()) = effective;
        }
    }

    fn ensure_worker(&self) -> Result<&mpsc::Sender<KokoroCmd>, String> {
        let res = self.worker_tx.get_or_init(|| {
            let paths = self.paths.clone();
            let req_voice = self
                .requested_voice
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
                .unwrap_or_else(configured_voice_name);
            let state = Arc::clone(&self.state);
            let shutdown = Arc::clone(&self.shutdown);
            let voice_name_ref = Arc::clone(&self.voice_name);
            let (cmd_tx, cmd_rx) = mpsc::channel::<KokoroCmd>();
            let (init_tx, init_rx) = mpsc::channel::<Result<String, String>>();

            let handle = std::thread::Builder::new()
                .name("vca-tts-kokoro".to_string())
                .spawn(move || {
                    state.set_worker_thread(std::thread::current());
                    let mut engine = match KokoroEngine::load(&paths, Some(&req_voice)) {
                        Ok(mut eng) => {
                            // Prime ONNX Runtime CPU kernels with a tiny silent utterance so the
                            // first real spoken response has zero JIT warm-up lag.
                            let _ = eng.synthesize_sentence("Hi.", 1.05);
                            let _ = init_tx.send(Ok(eng.voice_name().to_string()));
                            eng
                        }
                        Err(err) => {
                            state.set_last_error(err.clone());
                            let _ = init_tx.send(Err(err));
                            state.clear_worker_thread();
                            return;
                        }
                    };

                    let mut output_stream: Option<ActiveOutputStream> = None;
                    let mut idle_since: Option<Instant> = None;
                    let mut last_stream_generation: u64 = 0;

                    loop {
                        let recv_res = if output_stream.is_some() {
                            cmd_rx.recv_timeout(WORKER_IDLE_POLL_INTERVAL)
                        } else {
                            cmd_rx
                                .recv()
                                .map_err(|_| mpsc::RecvTimeoutError::Disconnected)
                        };

                        match recv_res {
                            Ok(KokoroCmd::Shutdown)
                            | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                            Ok(KokoroCmd::Stop) => {
                                // Release the output device immediately on explicit stop.
                                if let Some(active) = output_stream.take() {
                                    active.close();
                                }
                                idle_since = None;
                                continue;
                            }
                            Ok(KokoroCmd::SelectVoice { requested }) => {
                                match engine.set_voice(&paths.voices_path, &requested) {
                                    Ok(resolved) => {
                                        *voice_name_ref
                                            .lock()
                                            .unwrap_or_else(|e| e.into_inner()) = resolved;
                                    }
                                    Err(err) => {
                                        tracing::warn!(
                                            voice = %requested,
                                            error = %err,
                                            "Kokoro voice switch failed; keeping active voice"
                                        );
                                    }
                                }
                                continue;
                            }
                            Ok(KokoroCmd::Speak {
                                text,
                                generation,
                                speed,
                            }) => {
                                if state.generation.load(Ordering::Acquire) != generation {
                                    continue;
                                }
                                let sentences = split_sentences_for_streaming(&text);
                                if sentences.is_empty() {
                                    state.synthesizing.store(false, Ordering::Release);
                                    state.active_chars.store(0, Ordering::Release);
                                    continue;
                                }

                                let active_out_name = current_default_output_device_name();
                                let needs_reopen = output_stream.as_ref().is_none_or(|cur| {
                                    cur.generation() != generation
                                        || state.stream_errored.load(Ordering::Acquire)
                                        || active_out_name
                                            .as_deref()
                                            .is_some_and(|live| cur.device_name() != live)
                                });
                                if needs_reopen {
                                    state.stream_errored.store(false, Ordering::Release);
                                    if let Some(old) = output_stream.take() {
                                        old.close();
                                    }
                                    match ActiveOutputStream::open(
                                        Arc::clone(&state),
                                        generation,
                                        KOKORO_RING_CAPACITY_SAMPLES,
                                        "Kokoro",
                                    ) {
                                        Ok(s) => {
                                            state.clear_last_error();
                                            output_stream = Some(s);
                                        }
                                        Err(err) => {
                                            tracing::warn!(error = %err, "Kokoro audio output open failed");
                                            state.set_last_error(err);
                                            state.synthesizing.store(false, Ordering::Release);
                                            state.playing.store(false, Ordering::Release);
                                            state.active_chars.store(0, Ordering::Release);
                                            continue;
                                        }
                                    }
                                }

                                last_stream_generation = generation;
                                idle_since = None;

                                if let Some(ref mut stream) = output_stream {
                                    let dst_rate = stream.sample_rate();
                                    let gap_samples =
                                        (dst_rate as usize * SENTENCE_GAP_MS as usize) / 1000;
                                    let gap = vec![0.0f32; gap_samples];

                                    for (idx, sentence) in sentences.iter().enumerate() {
                                        if shutdown.load(Ordering::Acquire)
                                            || state.generation.load(Ordering::Acquire)
                                                != generation
                                        {
                                            break;
                                        }
                                        match engine.synthesize_sentence(sentence, speed) {
                                            Ok(pcm_24k) => {
                                                if pcm_24k.is_empty() {
                                                    continue;
                                                }
                                                if state.generation.load(Ordering::Acquire)
                                                    != generation
                                                {
                                                    break;
                                                }
                                                let resampled = resample_cubic(
                                                    &pcm_24k,
                                                    KOKORO_SAMPLE_RATE_HZ,
                                                    dst_rate,
                                                );
                                                if !stream.enqueue_samples(
                                                    &state,
                                                    generation,
                                                    &resampled,
                                                    &shutdown,
                                                ) {
                                                    break;
                                                }
                                                if idx + 1 < sentences.len()
                                                    && !gap.is_empty()
                                                    && !stream.enqueue_samples(
                                                        &state,
                                                        generation,
                                                        &gap,
                                                        &shutdown,
                                                    )
                                                {
                                                    break;
                                                }
                                            }
                                            Err(err) => {
                                                tracing::warn!(error = %err, "Kokoro synthesis failed for sentence");
                                                state.set_last_error(err);
                                                break;
                                            }
                                        }
                                    }
                                }

                                if state.generation.load(Ordering::Acquire) == generation {
                                    state.synthesizing.store(false, Ordering::Release);
                                }
                            }
                            Err(mpsc::RecvTimeoutError::Timeout) => {}
                        }

                        if let Some(ref active) = output_stream {
                            let cur_gen = state.generation.load(Ordering::Acquire);
                            let synthesizing = state.synthesizing.load(Ordering::Acquire);
                            let playing = state.playing.load(Ordering::Acquire);
                            let paused = state.paused.load(Ordering::Acquire);
                            let queue_empty = active.is_queue_empty();

                            if cur_gen != last_stream_generation && queue_empty && !synthesizing {
                                if let Some(old) = output_stream.take() {
                                    old.close();
                                }
                                idle_since = None;
                            } else if !playing && !synthesizing && !paused && queue_empty {
                                let start = *idle_since.get_or_insert_with(Instant::now);
                                if start.elapsed() >= IDLE_STREAM_CLOSE_TIMEOUT {
                                    if let Some(old) = output_stream.take() {
                                        old.close();
                                    }
                                    idle_since = None;
                                }
                            } else {
                                idle_since = None;
                            }
                        }
                    }

                    // Drop stream explicitly on worker thread before exiting.
                    if let Some(active) = output_stream.take() {
                        active.close();
                    }
                    state.clear_worker_thread();
                })
                .map_err(|e| format!("failed to spawn Kokoro TTS worker thread: {e}"))?;

            *self.worker_handle.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle);
            match init_rx.recv() {
                Ok(Ok(resolved_voice)) => {
                    *self.voice_name.lock().unwrap_or_else(|e| e.into_inner()) = resolved_voice;
                    Ok(cmd_tx)
                }
                Ok(Err(err)) => {
                    if let Some(h) = self
                        .worker_handle
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .take()
                    {
                        let _ = h.join();
                    }
                    Err(err)
                }
                Err(_) => {
                    if let Some(h) = self
                        .worker_handle
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .take()
                    {
                        let _ = h.join();
                    }
                    Err("Kokoro TTS worker exited during initialization".to_string())
                }
            }
        });

        res.as_ref().map_err(Clone::clone)
    }
}

impl Drop for KokoroTtsBackend {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        self.state.request_stop();
        if let Some(Ok(tx)) = self.worker_tx.get() {
            let _ = tx.send(KokoroCmd::Shutdown);
        }
        if let Some(handle) = self
            .worker_handle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = handle.join();
        }
    }
}

impl TtsBackend for KokoroTtsBackend {
    fn warm_up(&self) {
        let _ = self.ensure_worker();
    }

    fn speak(&self, text: &str) -> Result<(), String> {
        let tx = self.ensure_worker()?;
        let generation = self.state.begin_speak(text.chars().count());
        let speed = rate_to_speed(self.rate.load(Ordering::Relaxed));
        tx.send(KokoroCmd::Speak {
            text: text.to_string(),
            generation,
            speed,
        })
        .map_err(|_| "Kokoro TTS worker terminated".to_string())
    }

    fn stop(&self) -> Result<(), String> {
        self.state.request_stop();
        if let Some(Ok(tx)) = self.worker_tx.get() {
            let _ = tx.send(KokoroCmd::Stop);
        }
        Ok(())
    }

    fn pause(&self) -> Result<(), String> {
        let is_active = self.state.playing.load(Ordering::Acquire)
            || self.state.synthesizing.load(Ordering::Acquire);
        if !is_active {
            return Err("nothing is currently being read aloud to pause".to_string());
        }
        self.state.paused.store(true, Ordering::Release);
        Ok(())
    }

    fn resume(&self) -> Result<(), String> {
        if !self.state.paused.load(Ordering::Acquire) {
            return Err("reading is not currently paused".to_string());
        }
        self.state.paused.store(false, Ordering::Release);
        Ok(())
    }

    fn set_rate(&self, rate: i32) -> Result<(), String> {
        self.rate.store(rate.clamp(-5, 5), Ordering::Relaxed);
        Ok(())
    }

    fn set_volume(&self, volume: u32) -> Result<(), String> {
        self.state
            .volume_pct
            .store(volume.clamp(0, 100), Ordering::Relaxed);
        Ok(())
    }

    fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Relaxed);
    }

    fn set_voice_preference(&self, voice: Option<&str>) {
        KokoroTtsBackend::set_voice_preference(self, voice);
    }

    fn list_available_voices(&self) -> Vec<TtsVoiceInfo> {
        self.paths
            .voices_path
            .parent()
            .and_then(Path::parent)
            .map(list_available_voices)
            .unwrap_or_default()
    }

    fn active_engine_name(&self) -> &'static str {
        "kokoro"
    }

    fn status(&self) -> TtsStatusSnapshot {
        self.state.status_snapshot(
            self.backend_label(),
            self.rate.load(Ordering::Relaxed),
            self.muted.load(Ordering::Relaxed),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn build_npy_bytes(version: u8, descr: &str, fortran_order: bool, floats: &[f32]) -> Vec<u8> {
        let fo = if fortran_order { "True" } else { "False" };
        let mut header = format!(
            "{{'descr': '{descr}', 'fortran_order': {fo}, 'shape': ({},), }}",
            floats.len()
        );
        let prefix_len = if version == 1 { 10 } else { 12 };
        let pad = (64 - ((prefix_len + header.len() + 1) % 64)) % 64;
        header.extend(std::iter::repeat_n(' ', pad));
        header.push('\n');

        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"\x93NUMPY");
        bytes.push(version);
        bytes.push(0);
        if version == 1 {
            bytes.extend_from_slice(&(header.len() as u16).to_le_bytes());
        } else {
            bytes.extend_from_slice(&(header.len() as u32).to_le_bytes());
        }
        bytes.extend_from_slice(header.as_bytes());
        for &f in floats {
            bytes.extend_from_slice(&f.to_le_bytes());
        }
        bytes
    }

    #[test]
    fn parse_npy_f32_reads_v1_and_v2_headers_and_rejects_corrupt() {
        let sample = [0.25_f32, -0.5, 1.0, 3.5];

        let v1 = build_npy_bytes(1, "<f4", false, &sample);
        assert_eq!(parse_npy_f32(&v1).unwrap(), sample);

        let v2 = build_npy_bytes(2, "<f4", false, &sample);
        assert_eq!(parse_npy_f32(&v2).unwrap(), sample);

        assert!(parse_npy_f32(b"not a numpy file").is_err());

        let wrong_dtype = build_npy_bytes(1, "<f8", false, &sample);
        assert!(parse_npy_f32(&wrong_dtype).is_err());

        let fortran = build_npy_bytes(1, "<f4", true, &sample);
        assert!(parse_npy_f32(&fortran).is_err());

        let mut truncated = v1.clone();
        truncated.pop();
        assert!(parse_npy_f32(&truncated).is_err());
    }

    #[test]
    fn load_voice_from_npz_zip_selects_requested_and_falls_back() {
        let tmp = tempfile::tempdir().unwrap();
        let zip_path = tmp.path().join("voices-v1.0.bin");

        let heart_vec: Vec<f32> = (0..(STYLE_DIM * 2)).map(|i| i as f32).collect();
        let custom_vec: Vec<f32> = (0..STYLE_DIM).map(|i| 1000.0 + i as f32).collect();
        let heart_npy = build_npy_bytes(1, "<f4", false, &heart_vec);
        let custom_npy = build_npy_bytes(2, "<f4", false, &custom_vec);

        {
            let file = File::create(&zip_path).unwrap();
            let mut writer = zip::ZipWriter::new(file);
            let opts = zip::write::SimpleFileOptions::default();
            writer.start_file("af_heart.npy", opts).unwrap();
            writer.write_all(&heart_npy).unwrap();
            writer.start_file("bm_george.npy", opts).unwrap();
            writer.write_all(&custom_npy).unwrap();
            writer.finish().unwrap();
        }

        let (name, emb) = load_voice_embedding(&zip_path, Some("bm_george")).unwrap();
        assert_eq!(name, "bm_george");
        assert_eq!(emb.num_slots(), 1);
        assert_eq!(emb.style_for_token_count(999)[0], 1000.0);

        let (fb_name, fb_emb) = load_voice_embedding(&zip_path, Some("missing_voice")).unwrap();
        assert_eq!(fb_name, "af_heart");
        assert_eq!(fb_emb.num_slots(), 2);
        assert_eq!(fb_emb.style_for_token_count(0)[0], 0.0);
        assert_eq!(fb_emb.style_for_token_count(1)[0], STYLE_DIM as f32);
        assert_eq!(fb_emb.style_for_token_count(99)[0], STYLE_DIM as f32);
    }

    #[test]
    fn tokenize_phonemes_wraps_bos_eos_and_skips_unknowns() {
        let (tokens, raw_count) = tokenize_phonemes("h\u{0259}l\u{02C8}o\u{028A}~?");
        assert_eq!(tokens.first(), Some(&0));
        assert_eq!(tokens.last(), Some(&0));
        // '~' is unknown and must be skipped.
        assert_eq!(raw_count, 7);
        assert_eq!(tokens.len(), raw_count + 2);
        assert_eq!(tokens, vec![0, 50, 83, 54, 156, 57, 135, 6, 0]);
    }

    #[test]
    fn split_sentences_for_streaming_handles_short_long_and_multiline_text() {
        assert_eq!(
            split_sentences_for_streaming("Hello world."),
            vec!["Hello world."]
        );

        let multi = "First sentence. Second sentence!\n\nThird question? Fourth line";
        assert_eq!(
            split_sentences_for_streaming(multi),
            vec![
                "First sentence.",
                "Second sentence!",
                "Third question?",
                "Fourth line",
            ]
        );

        let long_clause = "alpha ".repeat(80);
        let chunks = split_sentences_for_streaming(&long_clause);
        assert!(chunks.len() >= 2);
        assert!(
            chunks
                .iter()
                .all(|c| c.chars().count() <= MAX_STREAM_CHUNK_CHARS)
        );
    }

    #[test]
    fn list_available_voices_discovers_zip_and_standalone_npy() {
        let tmp = tempfile::tempdir().unwrap();
        let kokoro_dir = tmp.path().join(KOKORO_SUBDIR);
        let voices_dir = kokoro_dir.join("voices");
        std::fs::create_dir_all(&voices_dir).unwrap();
        let zip_path = kokoro_dir.join(KOKORO_VOICES_BIN);

        {
            let file = File::create(&zip_path).unwrap();
            let mut writer = zip::ZipWriter::new(file);
            let opts = zip::write::SimpleFileOptions::default();
            writer.start_file("af_heart.npy", opts).unwrap();
            writer.write_all(b"dummy").unwrap();
            writer.start_file("bm_george.npy", opts).unwrap();
            writer.write_all(b"dummy").unwrap();
            writer.finish().unwrap();
        }
        std::fs::write(voices_dir.join("af_bella.npy"), b"dummy").unwrap();

        let voices = list_available_voices(tmp.path());
        assert!(
            voices
                .iter()
                .any(|v| v.id == "af_heart" && v.language == "en-US")
        );
        assert!(
            voices
                .iter()
                .any(|v| v.id == "bm_george" && v.language == "en-GB")
        );
        assert!(
            voices
                .iter()
                .any(|v| v.id == "af_bella" && v.engine == "kokoro")
        );
    }

    #[test]
    fn resample_cubic_scales_24k_to_48k_cleanly() {
        let src: Vec<f32> = (0..240).map(|i| i as f32 / 240.0).collect();
        let dst = resample_cubic(&src, 24_000, 48_000);
        assert_eq!(dst.len(), 480);
        assert!((dst[0] - src[0]).abs() < 1e-5);
        assert!((dst[1] - 0.5 * (src[0] + src[1])).abs() < 1e-4);
        assert!((dst[dst.len() - 1] - src[src.len() - 1]).abs() < 1e-3);
        assert_eq!(resample_cubic(&src, 24_000, 24_000), src);
        assert!(resample_cubic(&[], 24_000, 48_000).is_empty());
    }

    #[test]
    fn rate_to_speed_clamps_bounds() {
        assert!((rate_to_speed(0) - 1.05).abs() < 1e-5);
        assert!((rate_to_speed(-5) - 0.65).abs() < 1e-5);
        assert!((rate_to_speed(-99) - 0.65).abs() < 1e-5);
        assert!((rate_to_speed(5) - 1.45).abs() < 1e-5);
        assert!((rate_to_speed(99) - 1.45).abs() < 1e-5);
    }

    #[test]
    fn misaki_g2p_produces_kokoro_tokens_for_english_sentence() {
        let g2p = G2P::new(Language::EnglishUS);
        let (phonemes, _tokens) = g2p.g2p("Hello world, this is a test.").unwrap();
        assert!(!phonemes.trim().is_empty());
        let (ids, raw_count) = tokenize_phonemes(&phonemes);
        assert!(
            raw_count >= 10,
            "expected >= 10 phoneme tokens, got {raw_count} ({phonemes:?})"
        );
        assert_eq!(ids.first(), Some(&0));
        assert_eq!(ids.last(), Some(&0));
        assert!(ids.len() <= MAX_RAW_PHONEME_TOKENS + 2);
    }

    #[test]
    #[ignore = "Requires downloaded models/kokoro-v1.0/kokoro-v1.0.int8.onnx and voices-v1.0.bin"]
    fn live_kokoro_int8_synthesizes_real_audio_samples() {
        let paths = resolve_kokoro_paths(Path::new("models"))
            .expect("models/kokoro-v1.0/kokoro-v1.0.int8.onnx and voices-v1.0.bin must exist");
        let t_load = std::time::Instant::now();
        let mut engine = KokoroEngine::load(&paths, Some("af_heart"))
            .expect("KokoroEngine::load must succeed on downloaded INT8 model");
        let load_ms = t_load.elapsed().as_secs_f64() * 1000.0;

        let t_cold = std::time::Instant::now();
        let pcm_cold = engine
            .synthesize_sentence("Hello, VCA is now speaking with Kokoro neural voice.", 1.05)
            .expect("cold sentence synthesis must succeed");
        let cold_ms = t_cold.elapsed().as_secs_f64() * 1000.0;
        let cold_dur_s = pcm_cold.len() as f64 / KOKORO_SAMPLE_RATE_HZ as f64;
        let cold_peak = pcm_cold.iter().fold(0.0f32, |m, &s| m.max(s.abs()));

        let t_warm = std::time::Instant::now();
        let pcm_warm = engine
            .synthesize_sentence("You are currently in Antigravity IDE.", 1.05)
            .expect("warm sentence synthesis must succeed");
        let warm_ms = t_warm.elapsed().as_secs_f64() * 1000.0;
        let warm_dur_s = pcm_warm.len() as f64 / KOKORO_SAMPLE_RATE_HZ as f64;
        let warm_peak = pcm_warm.iter().fold(0.0f32, |m, &s| m.max(s.abs()));

        println!(
            "[LIVE KOKORO] voice={} load={:.1}ms | cold={:.1}ms audio={:.2}s rtf={:.2} peak={:.3} | warm={:.1}ms audio={:.2}s rtf={:.2} peak={:.3}",
            engine.voice_name(),
            load_ms,
            cold_ms,
            cold_dur_s,
            (cold_ms / 1000.0) / cold_dur_s.max(0.01),
            cold_peak,
            warm_ms,
            warm_dur_s,
            (warm_ms / 1000.0) / warm_dur_s.max(0.01),
            warm_peak,
        );

        assert!(
            pcm_cold.len() > 12_000,
            "cold audio too short: {}",
            pcm_cold.len()
        );
        assert!(cold_peak > 0.05, "cold audio peak too quiet: {cold_peak}");
        assert!(
            pcm_warm.len() > 10_000,
            "warm audio too short: {}",
            pcm_warm.len()
        );
        assert!(warm_peak > 0.05, "warm audio peak too quiet: {warm_peak}");
    }
}
