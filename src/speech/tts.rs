use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

const MAX_READ_ALOUD_CHARS: usize = 2_400;
const MIN_SPEECH_RATE: i32 = -5;
const MAX_SPEECH_RATE: i32 = 5;
const MIN_SAPI_RATE: i32 = -10;
const MAX_SAPI_RATE: i32 = 10;
const DEFAULT_SPEECH_VOLUME: u32 = 100;

fn default_speech_volume() -> u32 {
    DEFAULT_SPEECH_VOLUME
}

/// Current local text-to-speech playback lifecycle state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TtsPlaybackState {
    Idle,
    Speaking,
    Paused,
    Unavailable,
}

/// Snapshot reported cleanly to runtime diagnostics and GUI status indicators.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TtsStatusSnapshot {
    pub state: TtsPlaybackState,
    pub active_chars: usize,
    pub last_error: Option<String>,
    pub backend_label: String,
    #[serde(default)]
    pub rate: i32,
    #[serde(default = "default_speech_volume")]
    pub volume: u32,
    #[serde(default)]
    pub muted: bool,
    #[serde(default)]
    pub has_last_spoken: bool,
}

impl Default for TtsStatusSnapshot {
    fn default() -> Self {
        Self {
            state: TtsPlaybackState::Idle,
            active_chars: 0,
            last_error: None,
            backend_label: "local offline TTS".to_string(),
            rate: 0,
            volume: DEFAULT_SPEECH_VOLUME,
            muted: false,
            has_last_spoken: false,
        }
    }
}

/// Metadata describing one locally installed or discovered TTS voice.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TtsVoiceInfo {
    pub engine: String,   // "onecore" | "kokoro" | "sapi"
    pub id: String,       // voice name / id
    pub label: String,    // friendly label for UI dropdown
    pub language: String, // e.g. "en-US" or ""
}

/// Backend interface for local offline speech synthesis so live Windows SAPI 5 and
/// headless unit/integration tests share the exact same playback lifecycle.
pub trait TtsBackend: Send + Sync {
    fn speak(&self, text: &str) -> Result<(), String>;
    fn stop(&self) -> Result<(), String>;
    fn pause(&self) -> Result<(), String>;
    fn resume(&self) -> Result<(), String>;
    fn status(&self) -> TtsStatusSnapshot;
    fn set_rate(&self, _rate: i32) -> Result<(), String> {
        Ok(())
    }
    fn set_volume(&self, _volume: u32) -> Result<(), String> {
        Ok(())
    }
    fn set_muted(&self, _muted: bool) {}
    fn warm_up(&self) {}
    fn set_engine_preference(&self, _engine: Option<&str>) {}
    fn set_voice_preference(&self, _voice: Option<&str>) {}
    fn list_available_voices(&self) -> Vec<TtsVoiceInfo> {
        Vec::new()
    }
    fn active_engine_name(&self) -> &'static str {
        "auto"
    }
}

/// Thread-safe controller managing bounded, offline-only speech synthesis playback.
pub struct LocalTtsController {
    backend: Arc<dyn TtsBackend>,
    last_spoken: Mutex<Option<String>>,
    rate: AtomicI32,
    volume: AtomicU32,
    muted: AtomicBool,
}

impl LocalTtsController {
    /// Creates a platform-native strictly local offline TTS controller.
    ///
    /// Engine selection via `VCA_TTS_ENGINE`:
    /// - default / `""` / `"onecore"` / `"auto"`: fast `WindowsOneCoreBackend` with
    ///   transparent fallback to Windows SAPI 5 COM
    /// - `"kokoro"`: opt-in Kokoro-82M INT8 ONNX (if model files exist under `models_dir`),
    ///   falling back to OneCore and then Windows SAPI 5
    /// - `"sapi"`: Windows SAPI 5 COM directly
    pub fn new_system_with_models_dir(models_dir: &Path) -> Self {
        Self::with_backend(Arc::new(HybridTtsBackend::new(models_dir)))
    }

    /// Creates a platform-native strictly local offline TTS controller using default `"models"`.
    pub fn new_system() -> Self {
        Self::new_system_with_models_dir(Path::new("models"))
    }

    pub fn with_backend(backend: Arc<dyn TtsBackend>) -> Self {
        Self {
            backend,
            last_spoken: Mutex::new(None),
            rate: AtomicI32::new(0),
            volume: AtomicU32::new(DEFAULT_SPEECH_VOLUME),
            muted: AtomicBool::new(false),
        }
    }

    /// Pre-loads the neural TTS model on a low-overhead background thread so the very first
    /// spoken response has zero cold-start delay.
    pub fn warm_up_async(self: &Arc<Self>) {
        let controller = Arc::clone(self);
        let _ = std::thread::Builder::new()
            .name("vca-tts-warmup".to_string())
            .spawn(move || {
                controller.backend.warm_up();
            });
    }

    /// Speaks sanitized, bounded text aloud even if passive feedback is muted.
    /// Stores the spoken text in memory for session `repeat_last` without logging it.
    pub fn speak_bounded(&self, raw_text: &str) -> Result<usize, String> {
        let cleaned = sanitize_for_speech(raw_text);
        if cleaned.is_empty() {
            return Err("nothing readable to speak aloud".to_string());
        }
        let char_count = cleaned.chars().count();
        self.backend.speak(&cleaned)?;
        *self.last_spoken.lock().unwrap() = Some(cleaned);
        Ok(char_count)
    }

    /// Speaks brief status/feedback text aloud unless the controller is muted.
    pub fn speak_feedback(&self, raw_text: &str) -> Result<usize, String> {
        if self.is_muted() {
            return Ok(0);
        }
        self.speak_bounded(raw_text)
    }

    /// Re-speaks the most recently spoken text from this session.
    pub fn repeat_last(&self) -> Result<usize, String> {
        let last = self.last_spoken.lock().unwrap().clone();
        let Some(text) = last else {
            return Err("nothing has been spoken yet to repeat".to_string());
        };
        let char_count = text.chars().count();
        self.backend.speak(&text)?;
        Ok(char_count)
    }

    /// Sets speech rate clamped to the user-facing range `-5..=5`.
    pub fn set_rate(&self, rate: i32) -> Result<i32, String> {
        let clamped = rate.clamp(MIN_SPEECH_RATE, MAX_SPEECH_RATE);
        self.backend.set_rate(clamped)?;
        self.rate.store(clamped, Ordering::Relaxed);
        Ok(clamped)
    }

    /// Adjusts the current speech rate by `delta`, clamped to `-5..=5`.
    pub fn adjust_rate(&self, delta: i32) -> Result<i32, String> {
        let current = self.rate.load(Ordering::Relaxed);
        let target = current
            .saturating_add(delta)
            .clamp(MIN_SPEECH_RATE, MAX_SPEECH_RATE);
        self.set_rate(target)
    }

    /// Sets speech volume clamped to `0..=100`.
    pub fn set_volume(&self, volume: u32) -> Result<u32, String> {
        let clamped = volume.clamp(0, 100);
        self.backend.set_volume(clamped)?;
        self.volume.store(clamped, Ordering::Relaxed);
        Ok(clamped)
    }

    /// Adjusts the current speech volume by `delta`, clamped to `0..=100`.
    pub fn adjust_volume(&self, delta: i32) -> Result<u32, String> {
        let current = self.volume.load(Ordering::Relaxed) as i32;
        let target = current.saturating_add(delta).clamp(0, 100) as u32;
        self.set_volume(target)
    }

    pub fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Relaxed);
        self.backend.set_muted(muted);
    }

    pub fn is_muted(&self) -> bool {
        self.muted.load(Ordering::Relaxed)
    }

    pub fn set_engine_preference(&self, engine: Option<&str>) {
        self.backend.set_engine_preference(engine);
    }

    pub fn set_voice_preference(&self, voice: Option<&str>) {
        self.backend.set_voice_preference(voice);
    }

    pub fn list_available_voices(&self) -> Vec<TtsVoiceInfo> {
        self.backend.list_available_voices()
    }

    /// Speaks a short voice sample ignoring `muted` so Settings "Test Voice" always works
    /// even when `ResponseStyle::Silent` is selected.
    pub fn preview_voice(&self, text: &str) -> Result<usize, String> {
        self.speak_bounded(text)
    }

    pub fn clear_last_spoken(&self) {
        *self.last_spoken.lock().unwrap() = None;
    }

    pub fn stop(&self) -> Result<(), String> {
        self.backend.stop()
    }

    pub fn pause(&self) -> Result<(), String> {
        self.backend.pause()
    }

    pub fn resume(&self) -> Result<(), String> {
        self.backend.resume()
    }

    pub fn status(&self) -> TtsStatusSnapshot {
        let mut snap = self.backend.status();
        snap.rate = self.rate.load(Ordering::Relaxed);
        snap.volume = self.volume.load(Ordering::Relaxed);
        snap.muted = self.muted.load(Ordering::Relaxed);
        snap.has_last_spoken = self.last_spoken.lock().unwrap().is_some();
        snap
    }
}

/// Strips non-speech control characters, normalizes whitespace, and bounds spoken text length.
pub fn sanitize_for_speech(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(MAX_READ_ALOUD_CHARS));
    let mut chars_written = 0usize;
    for raw_line in raw.lines() {
        let collapsed = raw_line
            .split_whitespace()
            .filter(|w| !w.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        if collapsed.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push('\n');
            chars_written += 1;
        }
        for ch in collapsed.chars() {
            if chars_written >= MAX_READ_ALOUD_CHARS {
                return out.trim().to_string();
            }
            if ch.is_control() && ch != '\n' {
                continue;
            }
            out.push(ch);
            chars_written += 1;
        }
    }
    out.trim().to_string()
}

pub struct UnavailableTtsBackend {
    reason: Mutex<String>,
    muted: AtomicBool,
}

impl UnavailableTtsBackend {
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: Mutex::new(reason.into()),
            muted: AtomicBool::new(false),
        }
    }
}

impl TtsBackend for UnavailableTtsBackend {
    fn speak(&self, _text: &str) -> Result<(), String> {
        Err(self.reason.lock().unwrap().clone())
    }

    fn stop(&self) -> Result<(), String> {
        Ok(())
    }

    fn pause(&self) -> Result<(), String> {
        Err(self.reason.lock().unwrap().clone())
    }

    fn resume(&self) -> Result<(), String> {
        Err(self.reason.lock().unwrap().clone())
    }

    fn set_rate(&self, _rate: i32) -> Result<(), String> {
        Err(self.reason.lock().unwrap().clone())
    }

    fn set_volume(&self, _volume: u32) -> Result<(), String> {
        Err(self.reason.lock().unwrap().clone())
    }

    fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Relaxed);
    }

    fn status(&self) -> TtsStatusSnapshot {
        let err = self.reason.lock().unwrap().clone();
        TtsStatusSnapshot {
            state: TtsPlaybackState::Unavailable,
            active_chars: 0,
            last_error: Some(err.clone()),
            backend_label: format!("unavailable: {err}"),
            rate: 0,
            volume: DEFAULT_SPEECH_VOLUME,
            muted: self.muted.load(Ordering::Relaxed),
            has_last_spoken: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TtsEngineMode {
    OneCore,
    Kokoro,
    Sapi,
}

fn parse_tts_engine_mode(raw: &str) -> TtsEngineMode {
    match raw.trim().to_ascii_lowercase().as_str() {
        "kokoro" => TtsEngineMode::Kokoro,
        "sapi" => TtsEngineMode::Sapi,
        _ => TtsEngineMode::OneCore,
    }
}

fn configured_tts_engine() -> TtsEngineMode {
    std::env::var("VCA_TTS_ENGINE")
        .ok()
        .map(|s| parse_tts_engine_mode(&s))
        .unwrap_or(TtsEngineMode::OneCore)
}

const TIER_KOKORO: u8 = 0;
const TIER_ONECORE: u8 = 1;
const TIER_SAPI: u8 = 2;

fn resolve_effective_mode(engine_pref: Option<&str>) -> TtsEngineMode {
    match engine_pref.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => parse_tts_engine_mode(raw),
        None => configured_tts_engine(),
    }
}

fn engine_sort_rank(engine: &str) -> u8 {
    match engine.to_ascii_lowercase().as_str() {
        "onecore" => 0,
        "kokoro" => 1,
        "sapi" => 2,
        _ => 3,
    }
}

fn dedupe_and_sort_voices(voices: Vec<TtsVoiceInfo>) -> Vec<TtsVoiceInfo> {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(voices.len());
    for voice in voices {
        let key = (
            voice.engine.to_ascii_lowercase(),
            voice.id.to_ascii_lowercase(),
        );
        if seen.insert(key) {
            out.push(voice);
        }
    }
    out.sort_by(|a, b| {
        engine_sort_rank(&a.engine)
            .cmp(&engine_sort_rank(&b.engine))
            .then_with(|| {
                a.label
                    .to_ascii_lowercase()
                    .cmp(&b.label.to_ascii_lowercase())
            })
            .then_with(|| a.id.to_ascii_lowercase().cmp(&b.id.to_ascii_lowercase()))
    });
    out
}

struct HybridTtsBackend {
    models_dir: PathBuf,
    kokoro: Mutex<Option<Arc<crate::speech::kokoro_tts::KokoroTtsBackend>>>,
    onecore: Mutex<Option<Arc<crate::speech::onecore_tts::WindowsOneCoreBackend>>>,
    sapi: OnceLock<Box<dyn TtsBackend>>,
    engine_pref: Mutex<Option<String>>,
    voice_pref: Mutex<Option<String>>,
    active_tier: AtomicU8,
    warned_kokoro_fallback: AtomicBool,
    warned_onecore_fallback: AtomicBool,
    rate: AtomicI32,
    volume: AtomicU32,
    muted: AtomicBool,
}

impl HybridTtsBackend {
    fn new(models_dir: &Path) -> Self {
        let mode = configured_tts_engine();
        let (kokoro, onecore, initial_tier) = match mode {
            TtsEngineMode::Kokoro => {
                let kokoro = crate::speech::kokoro_tts::resolve_kokoro_paths(models_dir)
                    .map(|p| Arc::new(crate::speech::kokoro_tts::KokoroTtsBackend::new(p)));
                let has_kokoro = kokoro.is_some();
                let onecore = Some(Arc::new(
                    crate::speech::onecore_tts::WindowsOneCoreBackend::new(),
                ));
                let tier = if has_kokoro {
                    TIER_KOKORO
                } else {
                    TIER_ONECORE
                };
                (kokoro, onecore, tier)
            }
            TtsEngineMode::Sapi => (None, None, TIER_SAPI),
            TtsEngineMode::OneCore => (
                None,
                Some(Arc::new(
                    crate::speech::onecore_tts::WindowsOneCoreBackend::new(),
                )),
                TIER_ONECORE,
            ),
        };
        Self {
            models_dir: models_dir.to_path_buf(),
            kokoro: Mutex::new(kokoro),
            onecore: Mutex::new(onecore),
            sapi: OnceLock::new(),
            engine_pref: Mutex::new(None),
            voice_pref: Mutex::new(None),
            active_tier: AtomicU8::new(initial_tier),
            warned_kokoro_fallback: AtomicBool::new(false),
            warned_onecore_fallback: AtomicBool::new(false),
            rate: AtomicI32::new(0),
            volume: AtomicU32::new(DEFAULT_SPEECH_VOLUME),
            muted: AtomicBool::new(false),
        }
    }

    fn current_voice_pref(&self) -> Option<String> {
        self.voice_pref
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn apply_saved_settings(&self, backend: &dyn TtsBackend) {
        let rate = self.rate.load(Ordering::Relaxed);
        if rate != 0 {
            let _ = backend.set_rate(rate);
        }
        let volume = self.volume.load(Ordering::Relaxed);
        if volume != DEFAULT_SPEECH_VOLUME {
            let _ = backend.set_volume(volume);
        }
        backend.set_muted(self.muted.load(Ordering::Relaxed));
        let voice = self.current_voice_pref();
        backend.set_voice_preference(voice.as_deref());
    }

    fn current_kokoro(&self) -> Option<Arc<crate::speech::kokoro_tts::KokoroTtsBackend>> {
        self.kokoro
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn current_onecore(&self) -> Option<Arc<crate::speech::onecore_tts::WindowsOneCoreBackend>> {
        self.onecore
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn ensure_kokoro(&self) -> Option<Arc<crate::speech::kokoro_tts::KokoroTtsBackend>> {
        let mut guard = self.kokoro.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref existing) = *guard {
            return Some(Arc::clone(existing));
        }
        let paths = crate::speech::kokoro_tts::resolve_kokoro_paths(&self.models_dir)?;
        let backend = Arc::new(crate::speech::kokoro_tts::KokoroTtsBackend::new(paths));
        *guard = Some(Arc::clone(&backend));
        drop(guard);
        self.apply_saved_settings(backend.as_ref());
        Some(backend)
    }

    fn ensure_onecore(&self) -> Arc<crate::speech::onecore_tts::WindowsOneCoreBackend> {
        let mut guard = self.onecore.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref existing) = *guard {
            return Arc::clone(existing);
        }
        let backend = Arc::new(crate::speech::onecore_tts::WindowsOneCoreBackend::new());
        *guard = Some(Arc::clone(&backend));
        drop(guard);
        self.apply_saved_settings(backend.as_ref());
        backend
    }

    fn stop_all_initialized(&self) {
        if let Some(kokoro) = self.current_kokoro() {
            let _ = kokoro.stop();
        }
        if let Some(onecore) = self.current_onecore() {
            let _ = onecore.stop();
        }
        if let Some(sapi) = self.sapi.get() {
            let _ = sapi.stop();
        }
    }

    fn sapi_backend(&self) -> &dyn TtsBackend {
        self.sapi
            .get_or_init(|| {
                #[cfg(target_os = "windows")]
                let backend: Box<dyn TtsBackend> =
                    Box::new(windows_sapi::WindowsSapiBackend::new());
                #[cfg(not(target_os = "windows"))]
                let backend: Box<dyn TtsBackend> = Box::new(UnavailableTtsBackend::new(
                    "native Windows SAPI speech synthesis is only available on Windows",
                ));
                self.apply_saved_settings(backend.as_ref());
                backend
            })
            .as_ref()
    }

    fn fallback_from_kokoro(&self, reason: &str) {
        let onecore = self.ensure_onecore();
        self.active_tier.store(TIER_ONECORE, Ordering::Release);
        self.apply_saved_settings(onecore.as_ref());
        if !self.warned_kokoro_fallback.swap(true, Ordering::AcqRel) {
            tracing::warn!(
                reason = %reason,
                "Kokoro-82M ONNX TTS failed; falling back to Windows OneCore/SAPI"
            );
        }
    }

    fn fallback_from_onecore(&self, reason: &str) {
        self.active_tier.store(TIER_SAPI, Ordering::Release);
        if !self.warned_onecore_fallback.swap(true, Ordering::AcqRel) {
            tracing::warn!(
                reason = %reason,
                "Windows OneCore TTS failed; falling back to Windows SAPI 5"
            );
        }
    }
}

impl TtsBackend for HybridTtsBackend {
    fn speak(&self, text: &str) -> Result<(), String> {
        if self.active_tier.load(Ordering::Acquire) == TIER_KOKORO
            && let Some(kokoro) = self.current_kokoro()
        {
            match kokoro.speak(text) {
                Ok(()) => return Ok(()),
                Err(err) => self.fallback_from_kokoro(&err),
            }
        }
        if self.active_tier.load(Ordering::Acquire) == TIER_ONECORE
            && let Some(onecore) = self.current_onecore()
        {
            match onecore.speak(text) {
                Ok(()) => return Ok(()),
                Err(err) => self.fallback_from_onecore(&err),
            }
        }
        self.sapi_backend().speak(text)
    }

    fn stop(&self) -> Result<(), String> {
        match self.active_tier.load(Ordering::Acquire) {
            TIER_KOKORO => {
                if let Some(kokoro) = self.current_kokoro() {
                    return kokoro.stop();
                }
            }
            TIER_ONECORE => {
                if let Some(onecore) = self.current_onecore() {
                    return onecore.stop();
                }
            }
            _ => {}
        }
        self.sapi_backend().stop()
    }

    fn warm_up(&self) {
        match self.active_tier.load(Ordering::Acquire) {
            TIER_KOKORO => {
                if let Some(kokoro) = self.current_kokoro() {
                    kokoro.warm_up();
                }
            }
            TIER_ONECORE => {
                if let Some(onecore) = self.current_onecore() {
                    onecore.warm_up();
                }
            }
            _ => {}
        }
    }

    fn pause(&self) -> Result<(), String> {
        match self.active_tier.load(Ordering::Acquire) {
            TIER_KOKORO => {
                if let Some(kokoro) = self.current_kokoro() {
                    return kokoro.pause();
                }
            }
            TIER_ONECORE => {
                if let Some(onecore) = self.current_onecore() {
                    return onecore.pause();
                }
            }
            _ => {}
        }
        self.sapi_backend().pause()
    }

    fn resume(&self) -> Result<(), String> {
        match self.active_tier.load(Ordering::Acquire) {
            TIER_KOKORO => {
                if let Some(kokoro) = self.current_kokoro() {
                    return kokoro.resume();
                }
            }
            TIER_ONECORE => {
                if let Some(onecore) = self.current_onecore() {
                    return onecore.resume();
                }
            }
            _ => {}
        }
        self.sapi_backend().resume()
    }

    fn set_rate(&self, rate: i32) -> Result<(), String> {
        self.rate.store(rate, Ordering::Relaxed);
        match self.active_tier.load(Ordering::Acquire) {
            TIER_KOKORO => {
                if let Some(kokoro) = self.current_kokoro() {
                    return kokoro.set_rate(rate);
                }
            }
            TIER_ONECORE => {
                if let Some(onecore) = self.current_onecore() {
                    return onecore.set_rate(rate);
                }
            }
            _ => {}
        }
        self.sapi_backend().set_rate(rate)
    }

    fn set_volume(&self, volume: u32) -> Result<(), String> {
        self.volume.store(volume, Ordering::Relaxed);
        match self.active_tier.load(Ordering::Acquire) {
            TIER_KOKORO => {
                if let Some(kokoro) = self.current_kokoro() {
                    return kokoro.set_volume(volume);
                }
            }
            TIER_ONECORE => {
                if let Some(onecore) = self.current_onecore() {
                    return onecore.set_volume(volume);
                }
            }
            _ => {}
        }
        self.sapi_backend().set_volume(volume)
    }

    fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Relaxed);
        if let Some(kokoro) = self.current_kokoro() {
            kokoro.set_muted(muted);
        }
        if let Some(onecore) = self.current_onecore() {
            onecore.set_muted(muted);
        }
        if let Some(sapi) = self.sapi.get() {
            sapi.set_muted(muted);
        }
    }

    fn set_engine_preference(&self, engine: Option<&str>) {
        let normalized = engine
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase);
        {
            let mut guard = self.engine_pref.lock().unwrap_or_else(|e| e.into_inner());
            if *guard == normalized {
                return;
            }
            *guard = normalized.clone();
        }

        // Stop any active playback on the previously selected engine before switching.
        self.stop_all_initialized();
        self.warned_kokoro_fallback.store(false, Ordering::Release);
        self.warned_onecore_fallback.store(false, Ordering::Release);

        let mode = resolve_effective_mode(normalized.as_deref());
        match mode {
            TtsEngineMode::Kokoro => {
                if let Some(kokoro) = self.ensure_kokoro() {
                    self.apply_saved_settings(kokoro.as_ref());
                    self.active_tier.store(TIER_KOKORO, Ordering::Release);
                } else {
                    tracing::warn!(
                        models_dir = %self.models_dir.display(),
                        "Kokoro-82M model files not found; falling back to Windows OneCore/SAPI"
                    );
                    let onecore = self.ensure_onecore();
                    self.apply_saved_settings(onecore.as_ref());
                    self.active_tier.store(TIER_ONECORE, Ordering::Release);
                }
            }
            TtsEngineMode::OneCore => {
                let onecore = self.ensure_onecore();
                self.apply_saved_settings(onecore.as_ref());
                self.active_tier.store(TIER_ONECORE, Ordering::Release);
            }
            TtsEngineMode::Sapi => {
                self.active_tier.store(TIER_SAPI, Ordering::Release);
                if let Some(sapi) = self.sapi.get() {
                    self.apply_saved_settings(sapi.as_ref());
                }
            }
        }
    }

    fn set_voice_preference(&self, voice: Option<&str>) {
        let normalized = voice
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        *self.voice_pref.lock().unwrap_or_else(|e| e.into_inner()) = normalized.clone();
        if let Some(kokoro) = self.current_kokoro() {
            kokoro.set_voice_preference(normalized.as_deref());
        }
        if let Some(onecore) = self.current_onecore() {
            onecore.set_voice_preference(normalized.as_deref());
        }
        if let Some(sapi) = self.sapi.get() {
            sapi.set_voice_preference(normalized.as_deref());
        }
    }

    fn list_available_voices(&self) -> Vec<TtsVoiceInfo> {
        #[cfg_attr(not(target_os = "windows"), allow(unused_mut))]
        let mut voices = crate::speech::onecore_tts::list_voices();
        voices.extend(crate::speech::kokoro_tts::list_available_voices(
            &self.models_dir,
        ));
        #[cfg(target_os = "windows")]
        voices.push(TtsVoiceInfo {
            engine: "sapi".to_string(),
            id: "default".to_string(),
            label: "Windows SAPI 5 (Default)".to_string(),
            language: String::new(),
        });
        dedupe_and_sort_voices(voices)
    }

    fn active_engine_name(&self) -> &'static str {
        match self.active_tier.load(Ordering::Acquire) {
            TIER_KOKORO => "kokoro",
            TIER_ONECORE => "onecore",
            _ => "sapi",
        }
    }

    fn status(&self) -> TtsStatusSnapshot {
        match self.active_tier.load(Ordering::Acquire) {
            TIER_KOKORO => {
                if let Some(kokoro) = self.current_kokoro() {
                    return kokoro.status();
                }
            }
            TIER_ONECORE => {
                if let Some(onecore) = self.current_onecore() {
                    return onecore.status();
                }
            }
            _ => {}
        }
        self.sapi_backend().status()
    }
}

#[cfg(target_os = "windows")]
mod windows_sapi {
    use super::*;
    use std::sync::{OnceLock, mpsc};
    use windows::Win32::Media::Speech::{
        ISpVoice, SPF_ASYNC, SPF_IS_NOT_XML, SPF_PURGEBEFORESPEAK, SPVOICESTATUS, SpVoice,
    };
    use windows::Win32::System::Com::{
        CLSCTX_ALL, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
    };
    use windows::core::PCWSTR;

    enum SapiCommand {
        Speak {
            text: String,
            reply: mpsc::Sender<Result<(), String>>,
        },
        Stop {
            reply: mpsc::Sender<Result<(), String>>,
        },
        Pause {
            reply: mpsc::Sender<Result<(), String>>,
        },
        Resume {
            reply: mpsc::Sender<Result<(), String>>,
        },
        SetRate {
            rate: i32,
            reply: mpsc::Sender<Result<(), String>>,
        },
        SetVolume {
            volume: u32,
            reply: mpsc::Sender<Result<(), String>>,
        },
        QueryStatus {
            reply: mpsc::Sender<TtsStatusSnapshot>,
        },
        Shutdown,
    }

    struct WorkerState {
        voice: Option<ISpVoice>,
        snapshot: TtsStatusSnapshot,
    }

    impl WorkerState {
        fn new() -> Self {
            Self {
                voice: None,
                snapshot: TtsStatusSnapshot {
                    state: TtsPlaybackState::Idle,
                    active_chars: 0,
                    last_error: None,
                    backend_label: "Windows SAPI 5 (offline)".to_string(),
                    rate: 0,
                    volume: DEFAULT_SPEECH_VOLUME,
                    muted: false,
                    has_last_spoken: false,
                },
            }
        }

        fn ensure_voice(&mut self) -> Result<&ISpVoice, String> {
            if self.voice.is_none() {
                let voice: ISpVoice = unsafe { CoCreateInstance(&SpVoice, None, CLSCTX_ALL) }
                    .map_err(|err| {
                        let msg = format!("Windows speech engine unavailable: {err}");
                        self.snapshot.state = TtsPlaybackState::Unavailable;
                        self.snapshot.last_error = Some(msg.clone());
                        msg
                    })?;
                self.voice = Some(voice);
            }
            self.voice
                .as_ref()
                .ok_or_else(|| "Windows speech engine uninitialized".to_string())
        }

        fn refresh_running_state(&mut self) {
            let Some(ref voice) = self.voice else {
                return;
            };
            let mut st = SPVOICESTATUS::default();
            if unsafe { voice.GetStatus(&mut st, std::ptr::null_mut()) }.is_ok() {
                if st.hrLastResult.is_err() {
                    self.snapshot.state = TtsPlaybackState::Unavailable;
                    self.snapshot.active_chars = 0;
                    self.snapshot.last_error =
                        Some(format!("audio playback failed ({:?})", st.hrLastResult));
                    return;
                }
                const SPRS_IS_SPEAKING_VAL: u32 = 2;
                if self.snapshot.state == TtsPlaybackState::Speaking
                    && st.dwRunningState != SPRS_IS_SPEAKING_VAL
                {
                    self.snapshot.state = TtsPlaybackState::Idle;
                    self.snapshot.active_chars = 0;
                }
            }
        }
    }

    pub struct WindowsSapiBackend {
        tx: OnceLock<Result<mpsc::Sender<SapiCommand>, String>>,
        cached_snapshot: Arc<Mutex<TtsStatusSnapshot>>,
        handle: Mutex<Option<std::thread::JoinHandle<()>>>,
        muted: AtomicBool,
    }

    impl WindowsSapiBackend {
        pub fn new() -> Self {
            Self {
                tx: OnceLock::new(),
                cached_snapshot: Arc::new(Mutex::new(TtsStatusSnapshot {
                    state: TtsPlaybackState::Idle,
                    active_chars: 0,
                    last_error: None,
                    backend_label: "Windows SAPI 5 (offline)".to_string(),
                    rate: 0,
                    volume: DEFAULT_SPEECH_VOLUME,
                    muted: false,
                    has_last_spoken: false,
                })),
                handle: Mutex::new(None),
                muted: AtomicBool::new(false),
            }
        }

        fn sender(&self) -> Result<&mpsc::Sender<SapiCommand>, String> {
            let res = self.tx.get_or_init(|| {
                let (cmd_tx, cmd_rx) = mpsc::channel::<SapiCommand>();
                let snap_ref = Arc::clone(&self.cached_snapshot);
                let builder = std::thread::Builder::new().name("vca-tts-sapi".to_string());
                let join = builder
                    .spawn(move || {
                        let com_hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
                        let com_init = com_hr.is_ok();
                        let mut state = WorkerState::new();
                        if let Err(err) = com_hr.ok() {
                            // RPC_E_CHANGED_MODE or COM init failure still gets captured cleanly.
                            let _ = err;
                        }

                        while let Ok(cmd) = cmd_rx.recv() {
                            match cmd {
                                SapiCommand::Speak { text, reply } => {
                                    let res = (|| -> Result<(), String> {
                                        let was_paused =
                                            state.snapshot.state == TtsPlaybackState::Paused;
                                        let char_count = text.chars().count();
                                        let wide: Vec<u16> = text
                                            .encode_utf16()
                                            .chain(std::iter::once(0))
                                            .collect();
                                        let speak_res = {
                                            let voice = state.ensure_voice()?;
                                            if was_paused {
                                                let _ = unsafe { voice.Resume() };
                                            }
                                            let flags =
                                                (SPF_ASYNC.0 | SPF_PURGEBEFORESPEAK.0 | SPF_IS_NOT_XML.0)
                                                    as u32;
                                            unsafe {
                                                voice.Speak(PCWSTR(wide.as_ptr()), flags, None)
                                            }
                                        };
                                        if let Err(err) = speak_res {
                                            let msg = format!(
                                                "audio output unavailable for speech playback: {err}"
                                            );
                                            state.snapshot.state = TtsPlaybackState::Unavailable;
                                            state.snapshot.active_chars = 0;
                                            state.snapshot.last_error = Some(msg.clone());
                                            return Err(msg);
                                        }

                                        std::thread::sleep(std::time::Duration::from_millis(20));
                                        let mut st = SPVOICESTATUS::default();
                                        let status_hr_err = state.voice.as_ref().and_then(|voice| {
                                            if unsafe {
                                                voice.GetStatus(&mut st, std::ptr::null_mut())
                                            }
                                            .is_ok()
                                                && st.hrLastResult.is_err()
                                            {
                                                Some(st.hrLastResult)
                                            } else {
                                                None
                                            }
                                        });
                                        if let Some(hr) = status_hr_err {
                                            let msg = format!(
                                                "audio playback device unavailable (HRESULT {:?})",
                                                hr
                                            );
                                            state.snapshot.state = TtsPlaybackState::Unavailable;
                                            state.snapshot.active_chars = 0;
                                            state.snapshot.last_error = Some(msg.clone());
                                            return Err(msg);
                                        }

                                        state.snapshot.state = TtsPlaybackState::Speaking;
                                        state.snapshot.active_chars = char_count;
                                        state.snapshot.last_error = None;
                                        Ok(())
                                    })();
                                    *snap_ref.lock().unwrap() = state.snapshot.clone();
                                    let _ = reply.send(res);
                                }
                                SapiCommand::Stop { reply } => {
                                    let res = (|| -> Result<(), String> {
                                        if let Some(ref voice) = state.voice {
                                            if state.snapshot.state == TtsPlaybackState::Paused {
                                                let _ = unsafe { voice.Resume() };
                                            }
                                            let flags =
                                                (SPF_ASYNC.0 | SPF_PURGEBEFORESPEAK.0) as u32;
                                            unsafe { voice.Speak(PCWSTR::null(), flags, None) }
                                            .map_err(|err| {
                                                format!("failed to stop speech playback: {err}")
                                            })?;
                                        }
                                        if state.snapshot.state != TtsPlaybackState::Unavailable {
                                            state.snapshot.state = TtsPlaybackState::Idle;
                                        }
                                        state.snapshot.active_chars = 0;
                                        Ok(())
                                    })();
                                    *snap_ref.lock().unwrap() = state.snapshot.clone();
                                    let _ = reply.send(res);
                                }
                                SapiCommand::Pause { reply } => {
                                    let res = (|| -> Result<(), String> {
                                        state.refresh_running_state();
                                        if state.snapshot.state != TtsPlaybackState::Speaking {
                                            return Err(
                                                "nothing is currently being read aloud to pause"
                                                    .to_string(),
                                            );
                                        }
                                        let voice = state.ensure_voice()?;
                                        unsafe { voice.Pause() }.map_err(|err| {
                                            format!("failed to pause reading: {err}")
                                        })?;
                                        state.snapshot.state = TtsPlaybackState::Paused;
                                        Ok(())
                                    })();
                                    *snap_ref.lock().unwrap() = state.snapshot.clone();
                                    let _ = reply.send(res);
                                }
                                SapiCommand::Resume { reply } => {
                                    let res = (|| -> Result<(), String> {
                                        if state.snapshot.state != TtsPlaybackState::Paused {
                                            return Err(
                                                "reading is not currently paused".to_string(),
                                            );
                                        }
                                        let voice = state.ensure_voice()?;
                                        unsafe { voice.Resume() }.map_err(|err| {
                                            format!("failed to resume reading: {err}")
                                        })?;
                                        state.snapshot.state = TtsPlaybackState::Speaking;
                                        Ok(())
                                    })();
                                    *snap_ref.lock().unwrap() = state.snapshot.clone();
                                    let _ = reply.send(res);
                                }
                                SapiCommand::SetRate { rate, reply } => {
                                    let res = (|| -> Result<(), String> {
                                        let clamped = rate.clamp(MIN_SAPI_RATE, MAX_SAPI_RATE);
                                        let voice = state.ensure_voice()?;
                                        unsafe { voice.SetRate(clamped) }.map_err(|err| {
                                            format!("failed to set speech rate: {err}")
                                        })?;
                                        state.snapshot.rate = clamped;
                                        Ok(())
                                    })();
                                    *snap_ref.lock().unwrap() = state.snapshot.clone();
                                    let _ = reply.send(res);
                                }
                                SapiCommand::SetVolume { volume, reply } => {
                                    let res = (|| -> Result<(), String> {
                                        let clamped = volume.clamp(0, 100);
                                        let voice = state.ensure_voice()?;
                                        unsafe { voice.SetVolume(clamped as u16) }.map_err(
                                            |err| format!("failed to set speech volume: {err}"),
                                        )?;
                                        state.snapshot.volume = clamped;
                                        Ok(())
                                    })();
                                    *snap_ref.lock().unwrap() = state.snapshot.clone();
                                    let _ = reply.send(res);
                                }
                                SapiCommand::QueryStatus { reply } => {
                                    state.refresh_running_state();
                                    *snap_ref.lock().unwrap() = state.snapshot.clone();
                                    let _ = reply.send(state.snapshot.clone());
                                }
                                SapiCommand::Shutdown => {
                                    if let Some(voice) = state.voice.take() {
                                        let _ = unsafe { voice.Resume() };
                                        let flags = (SPF_ASYNC.0 | SPF_PURGEBEFORESPEAK.0) as u32;
                                        let _ = unsafe { voice.Speak(PCWSTR::null(), flags, None) };
                                    }
                                    break;
                                }
                            }
                        }

                        drop(state);
                        if com_init {
                            unsafe { CoUninitialize() };
                        }
                    })
                    .map_err(|err| format!("failed to spawn TTS worker thread: {err}"));

                match join {
                    Ok(h) => {
                        *self.handle.lock().unwrap() = Some(h);
                        Ok(cmd_tx)
                    }
                    Err(e) => Err(e),
                }
            });
            res.as_ref().map_err(Clone::clone)
        }
    }

    impl Drop for WindowsSapiBackend {
        fn drop(&mut self) {
            if let Some(Ok(tx)) = self.tx.get() {
                let _ = tx.send(SapiCommand::Shutdown);
            }
            if let Some(h) = self.handle.lock().unwrap().take() {
                let _ = h.join();
            }
        }
    }

    impl TtsBackend for WindowsSapiBackend {
        fn speak(&self, text: &str) -> Result<(), String> {
            let tx = self.sender()?;
            let (reply_tx, reply_rx) = mpsc::channel();
            tx.send(SapiCommand::Speak {
                text: text.to_string(),
                reply: reply_tx,
            })
            .map_err(|_| "TTS worker terminated".to_string())?;
            reply_rx
                .recv_timeout(std::time::Duration::from_secs(3))
                .map_err(|_| "TTS speech request timed out".to_string())?
        }

        fn stop(&self) -> Result<(), String> {
            let Some(Ok(tx)) = self.tx.get() else {
                return Ok(());
            };
            let (reply_tx, reply_rx) = mpsc::channel();
            tx.send(SapiCommand::Stop { reply: reply_tx })
                .map_err(|_| "TTS worker terminated".to_string())?;
            reply_rx
                .recv_timeout(std::time::Duration::from_secs(2))
                .map_err(|_| "TTS stop timed out".to_string())?
        }

        fn pause(&self) -> Result<(), String> {
            let tx = self.sender()?;
            let (reply_tx, reply_rx) = mpsc::channel();
            tx.send(SapiCommand::Pause { reply: reply_tx })
                .map_err(|_| "TTS worker terminated".to_string())?;
            reply_rx
                .recv_timeout(std::time::Duration::from_secs(2))
                .map_err(|_| "TTS pause timed out".to_string())?
        }

        fn resume(&self) -> Result<(), String> {
            let tx = self.sender()?;
            let (reply_tx, reply_rx) = mpsc::channel();
            tx.send(SapiCommand::Resume { reply: reply_tx })
                .map_err(|_| "TTS worker terminated".to_string())?;
            reply_rx
                .recv_timeout(std::time::Duration::from_secs(2))
                .map_err(|_| "TTS resume timed out".to_string())?
        }

        fn set_rate(&self, rate: i32) -> Result<(), String> {
            let tx = self.sender()?;
            let (reply_tx, reply_rx) = mpsc::channel();
            tx.send(SapiCommand::SetRate {
                rate,
                reply: reply_tx,
            })
            .map_err(|_| "TTS worker terminated".to_string())?;
            reply_rx
                .recv_timeout(std::time::Duration::from_secs(2))
                .map_err(|_| "TTS set_rate timed out".to_string())?
        }

        fn set_volume(&self, volume: u32) -> Result<(), String> {
            let tx = self.sender()?;
            let (reply_tx, reply_rx) = mpsc::channel();
            tx.send(SapiCommand::SetVolume {
                volume,
                reply: reply_tx,
            })
            .map_err(|_| "TTS worker terminated".to_string())?;
            reply_rx
                .recv_timeout(std::time::Duration::from_secs(2))
                .map_err(|_| "TTS set_volume timed out".to_string())?
        }

        fn set_muted(&self, muted: bool) {
            self.muted.store(muted, Ordering::Relaxed);
            self.cached_snapshot.lock().unwrap().muted = muted;
        }

        fn active_engine_name(&self) -> &'static str {
            "sapi"
        }

        fn status(&self) -> TtsStatusSnapshot {
            let mut snap = if let Some(Ok(tx)) = self.tx.get() {
                let (reply_tx, reply_rx) = mpsc::channel();
                if tx
                    .send(SapiCommand::QueryStatus { reply: reply_tx })
                    .is_ok()
                    && let Ok(snap) = reply_rx.recv_timeout(std::time::Duration::from_millis(250))
                {
                    snap
                } else {
                    self.cached_snapshot.lock().unwrap().clone()
                }
            } else {
                self.cached_snapshot.lock().unwrap().clone()
            };
            snap.muted = self.muted.load(Ordering::Relaxed);
            snap
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct MockTtsBackend {
        spoken: Mutex<Vec<String>>,
        state: Mutex<TtsPlaybackState>,
        fail_audio: Mutex<Option<String>>,
        rate: Mutex<i32>,
        volume: Mutex<u32>,
        muted: Mutex<bool>,
    }

    impl MockTtsBackend {
        fn new() -> Self {
            Self {
                spoken: Mutex::new(Vec::new()),
                state: Mutex::new(TtsPlaybackState::Idle),
                fail_audio: Mutex::new(None),
                rate: Mutex::new(0),
                volume: Mutex::new(DEFAULT_SPEECH_VOLUME),
                muted: Mutex::new(false),
            }
        }
    }

    impl TtsBackend for MockTtsBackend {
        fn speak(&self, text: &str) -> Result<(), String> {
            if let Some(err) = self.fail_audio.lock().unwrap().clone() {
                *self.state.lock().unwrap() = TtsPlaybackState::Unavailable;
                return Err(err);
            }
            self.spoken.lock().unwrap().push(text.to_string());
            *self.state.lock().unwrap() = TtsPlaybackState::Speaking;
            Ok(())
        }

        fn stop(&self) -> Result<(), String> {
            *self.state.lock().unwrap() = TtsPlaybackState::Idle;
            Ok(())
        }

        fn pause(&self) -> Result<(), String> {
            let mut st = self.state.lock().unwrap();
            if *st != TtsPlaybackState::Speaking {
                return Err("nothing speaking".to_string());
            }
            *st = TtsPlaybackState::Paused;
            Ok(())
        }

        fn resume(&self) -> Result<(), String> {
            let mut st = self.state.lock().unwrap();
            if *st != TtsPlaybackState::Paused {
                return Err("not paused".to_string());
            }
            *st = TtsPlaybackState::Speaking;
            Ok(())
        }

        fn set_rate(&self, rate: i32) -> Result<(), String> {
            *self.rate.lock().unwrap() = rate;
            Ok(())
        }

        fn set_volume(&self, volume: u32) -> Result<(), String> {
            *self.volume.lock().unwrap() = volume;
            Ok(())
        }

        fn set_muted(&self, muted: bool) {
            *self.muted.lock().unwrap() = muted;
        }

        fn status(&self) -> TtsStatusSnapshot {
            let st = *self.state.lock().unwrap();
            TtsStatusSnapshot {
                state: st,
                active_chars: if st == TtsPlaybackState::Speaking {
                    self.spoken
                        .lock()
                        .unwrap()
                        .last()
                        .map_or(0, |s| s.chars().count())
                } else {
                    0
                },
                last_error: self.fail_audio.lock().unwrap().clone(),
                backend_label: "mock TTS".to_string(),
                rate: *self.rate.lock().unwrap(),
                volume: *self.volume.lock().unwrap(),
                muted: *self.muted.lock().unwrap(),
                has_last_spoken: false,
            }
        }
    }

    #[test]
    fn sanitize_for_speech_preserves_lines_and_bounds_length() {
        let long = "Word ".repeat(800);
        let sanitized = sanitize_for_speech(&format!("Line 1\r\nLine 2\u{0007}\n{long}"));
        assert!(sanitized.starts_with("Line 1\nLine 2"));
        assert!(!sanitized.contains('\u{0007}'));
        assert!(sanitized.chars().count() <= MAX_READ_ALOUD_CHARS);
    }

    #[test]
    fn tts_controller_lifecycle_speak_pause_resume_stop_and_unavailable_audio() {
        let backend = Arc::new(MockTtsBackend::new());
        let tts = LocalTtsController::with_backend(Arc::clone(&backend) as Arc<dyn TtsBackend>);

        let count = tts
            .speak_bounded("VCA is my personal desktop assistant.")
            .unwrap();
        assert!(count > 10);
        assert_eq!(tts.status().state, TtsPlaybackState::Speaking);

        tts.pause().unwrap();
        assert_eq!(tts.status().state, TtsPlaybackState::Paused);

        tts.resume().unwrap();
        assert_eq!(tts.status().state, TtsPlaybackState::Speaking);

        tts.stop().unwrap();
        assert_eq!(tts.status().state, TtsPlaybackState::Idle);

        *backend.fail_audio.lock().unwrap() = Some("no audio output device".to_string());
        let err = tts.speak_bounded("Hello").unwrap_err();
        assert!(err.contains("no audio"));
        assert_eq!(tts.status().state, TtsPlaybackState::Unavailable);
    }

    #[test]
    fn tts_controller_rate_and_volume_clamping() {
        let backend = Arc::new(MockTtsBackend::new());
        let tts = LocalTtsController::with_backend(Arc::clone(&backend) as Arc<dyn TtsBackend>);

        assert_eq!(tts.status().rate, 0);
        assert_eq!(tts.status().volume, 100);

        assert_eq!(tts.set_rate(99).unwrap(), 5);
        assert_eq!(*backend.rate.lock().unwrap(), 5);
        assert_eq!(tts.status().rate, 5);

        assert_eq!(tts.set_rate(-99).unwrap(), -5);
        assert_eq!(*backend.rate.lock().unwrap(), -5);
        assert_eq!(tts.adjust_rate(2).unwrap(), -3);
        assert_eq!(tts.adjust_rate(i32::MAX).unwrap(), 5);
        assert_eq!(tts.adjust_rate(i32::MIN).unwrap(), -5);

        assert_eq!(tts.set_volume(250).unwrap(), 100);
        assert_eq!(*backend.volume.lock().unwrap(), 100);
        assert_eq!(tts.adjust_volume(-35).unwrap(), 65);
        assert_eq!(*backend.volume.lock().unwrap(), 65);
        assert_eq!(tts.status().volume, 65);
        assert_eq!(tts.adjust_volume(-200).unwrap(), 0);
        assert_eq!(tts.adjust_volume(i32::MAX).unwrap(), 100);
        assert_eq!(tts.adjust_volume(i32::MIN).unwrap(), 0);
    }

    #[test]
    fn tts_controller_repeat_last_and_clear() {
        let backend = Arc::new(MockTtsBackend::new());
        let tts = LocalTtsController::with_backend(Arc::clone(&backend) as Arc<dyn TtsBackend>);

        assert!(!tts.status().has_last_spoken);
        let empty_err = tts.repeat_last().unwrap_err();
        assert!(empty_err.contains("nothing"));

        let count = tts.speak_bounded("Hello   world.").unwrap();
        assert_eq!(count, "Hello world.".chars().count());
        assert!(tts.status().has_last_spoken);

        let repeated = tts.repeat_last().unwrap();
        assert_eq!(repeated, count);
        let spoken = backend.spoken.lock().unwrap();
        assert_eq!(spoken.as_slice(), &["Hello world.", "Hello world."]);
        drop(spoken);

        tts.clear_last_spoken();
        assert!(!tts.status().has_last_spoken);
        assert!(tts.repeat_last().is_err());
    }

    #[test]
    fn tts_controller_muted_skips_feedback_but_allows_explicit_speak() {
        let backend = Arc::new(MockTtsBackend::new());
        let tts = LocalTtsController::with_backend(Arc::clone(&backend) as Arc<dyn TtsBackend>);

        assert!(!tts.is_muted());
        tts.set_muted(true);
        assert!(tts.is_muted());
        assert!(*backend.muted.lock().unwrap());
        assert!(tts.status().muted);

        let skipped = tts.speak_feedback("Done.").unwrap();
        assert_eq!(skipped, 0);
        assert!(backend.spoken.lock().unwrap().is_empty());
        assert!(!tts.status().has_last_spoken);

        let explicit = tts.speak_bounded("Read this explicitly.").unwrap();
        assert!(explicit > 0);
        assert!(tts.status().has_last_spoken);
        assert_eq!(backend.spoken.lock().unwrap().len(), 1);

        tts.set_muted(false);
        assert!(!tts.is_muted());
        assert!(!*backend.muted.lock().unwrap());
        let unmuted = tts.speak_feedback("Now speaking feedback.").unwrap();
        assert!(unmuted > 0);
        assert_eq!(backend.spoken.lock().unwrap().len(), 2);
    }

    #[test]
    fn parse_tts_engine_mode_defaults_to_onecore_and_supports_overrides() {
        assert_eq!(parse_tts_engine_mode(""), TtsEngineMode::OneCore);
        assert_eq!(parse_tts_engine_mode("onecore"), TtsEngineMode::OneCore);
        assert_eq!(parse_tts_engine_mode("AUTO"), TtsEngineMode::OneCore);
        assert_eq!(parse_tts_engine_mode("unknown"), TtsEngineMode::OneCore);
        assert_eq!(parse_tts_engine_mode("kokoro"), TtsEngineMode::Kokoro);
        assert_eq!(parse_tts_engine_mode("  KoKoRo "), TtsEngineMode::Kokoro);
        assert_eq!(parse_tts_engine_mode("sapi"), TtsEngineMode::Sapi);
        assert_eq!(parse_tts_engine_mode("SAPI"), TtsEngineMode::Sapi);
    }

    #[test]
    fn unavailable_tts_backend_rejects_rate_and_volume_changes() {
        let tts =
            LocalTtsController::with_backend(Arc::new(UnavailableTtsBackend::new("no audio")));

        assert!(tts.set_rate(3).is_err());
        assert_eq!(tts.status().rate, 0);
        assert!(tts.set_volume(40).is_err());
        assert_eq!(tts.status().volume, 100);

        tts.set_muted(true);
        assert!(tts.status().muted);
        assert_eq!(tts.speak_feedback("ignored").unwrap(), 0);
    }

    #[test]
    fn preview_voice_speaks_even_when_muted_and_dedupe_sorts_voices() {
        let backend = Arc::new(MockTtsBackend::new());
        let tts = LocalTtsController::with_backend(Arc::clone(&backend) as Arc<dyn TtsBackend>);

        tts.set_muted(true);
        let chars = tts.preview_voice("Testing voice sample.").unwrap();
        assert_eq!(chars, "Testing voice sample.".chars().count());
        assert_eq!(backend.spoken.lock().unwrap().len(), 1);
        assert!(tts.list_available_voices().is_empty());

        let deduped = dedupe_and_sort_voices(vec![
            TtsVoiceInfo {
                engine: "sapi".to_string(),
                id: "default".to_string(),
                label: "Windows SAPI 5 (Default)".to_string(),
                language: String::new(),
            },
            TtsVoiceInfo {
                engine: "onecore".to_string(),
                id: "Microsoft Zira".to_string(),
                label: "Microsoft Zira (en-US)".to_string(),
                language: "en-US".to_string(),
            },
            TtsVoiceInfo {
                engine: "onecore".to_string(),
                id: "microsoft zira".to_string(),
                label: "Microsoft Zira Duplicate".to_string(),
                language: "en-US".to_string(),
            },
            TtsVoiceInfo {
                engine: "kokoro".to_string(),
                id: "af_heart".to_string(),
                label: "Heart (en-US, Female)".to_string(),
                language: "en-US".to_string(),
            },
        ]);
        assert_eq!(deduped.len(), 3);
        assert_eq!(deduped[0].engine, "onecore");
        assert_eq!(deduped[1].engine, "kokoro");
        assert_eq!(deduped[2].engine, "sapi");
    }

    #[test]
    fn hybrid_tts_switches_engine_and_falls_back_when_kokoro_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let hybrid = HybridTtsBackend::new(tmp.path());
        hybrid.set_engine_preference(Some("sapi"));
        assert_eq!(hybrid.active_engine_name(), "sapi");

        hybrid.set_engine_preference(Some("onecore"));
        assert_eq!(hybrid.active_engine_name(), "onecore");

        // Uses Kokoro when local model files exist, otherwise falls back transparently to OneCore.
        hybrid.set_engine_preference(Some("kokoro"));
        let expected_after_kokoro =
            if crate::speech::kokoro_tts::resolve_kokoro_paths(tmp.path()).is_some() {
                "kokoro"
            } else {
                "onecore"
            };
        assert_eq!(hybrid.active_engine_name(), expected_after_kokoro);

        hybrid.set_voice_preference(Some("Microsoft Mark"));
        hybrid.set_voice_preference(None);
    }
}
