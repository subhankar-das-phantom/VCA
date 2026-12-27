//! Fast Windows 11 OneCore neural/modern TTS using `Windows.Media.SpeechSynthesis`
//! paired with transient `cpal` playback over a lock-free SPSC ring buffer that
//! immediately releases the WASAPI output stream when idle so multipoint Bluetooth
//! headphones never stay locked.

#[cfg(target_os = "windows")]
use crate::speech::audio_output::{
    ActiveOutputStream, AudioPlaybackState, ONECORE_RING_CAPACITY_SAMPLES,
    current_default_output_device_name, resample_cubic,
};
#[cfg(not(target_os = "windows"))]
use crate::speech::tts::TtsPlaybackState;
use crate::speech::tts::{TtsBackend, TtsStatusSnapshot, TtsVoiceInfo};
use std::io::Cursor;

#[cfg(target_os = "windows")]
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
#[cfg(target_os = "windows")]
use std::sync::{Arc, Mutex, OnceLock, mpsc};
#[cfg(target_os = "windows")]
use std::time::{Duration, Instant};

#[cfg(target_os = "windows")]
const IDLE_STREAM_CLOSE_TIMEOUT: Duration = Duration::from_millis(150);
#[cfg(target_os = "windows")]
const WORKER_POLL_INTERVAL: Duration = Duration::from_millis(50);
const SILENCE_TRIM_THRESHOLD: f32 = 0.002;
const SILENCE_PAD_MS: u32 = 15;
const FADE_MS: u32 = 4;

/// Returns the user-configured voice name (`VCA_TTS_VOICE`), if set and non-empty.
pub fn configured_voice_name() -> Option<String> {
    std::env::var("VCA_TTS_VOICE")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Maps VCA speech rate `-5..=5` to WinRT `SpeechSynthesizerOptions::SpeakingRate` (`0.6..=1.5`).
pub fn rate_to_speaking_rate(rate: i32) -> f64 {
    let clamped = rate.clamp(-5, 5);
    (1.0 + clamped as f64 * 0.08).clamp(0.6, 1.5)
}

/// Scores an installed OneCore voice for automatic selection.
///
/// Preference order:
/// 1. Exact/substring match for `VCA_TTS_VOICE` (if provided)
/// 2. `Microsoft Mark`
/// 3. `Microsoft Heera`
/// 4. `Microsoft Zira`
/// 5. Any English voice (favoring `en-US`, `en-IN`, `en-GB`)
/// 6. Any other installed voice
pub fn voice_preference_score(display_name: &str, language: &str, requested: Option<&str>) -> i32 {
    let name_lc = display_name.trim().to_ascii_lowercase();
    let lang_lc = language.trim().to_ascii_lowercase();

    if let Some(req) = requested.map(str::trim).filter(|s| !s.is_empty()) {
        let req_lc = req.to_ascii_lowercase();
        if name_lc == req_lc {
            return 1_000;
        }
        if name_lc.contains(&req_lc) {
            return 800;
        }
    }

    if name_lc.contains("microsoft mark") {
        500
    } else if name_lc.contains("microsoft heera") {
        400
    } else if name_lc.contains("microsoft zira") {
        300
    } else if lang_lc.starts_with("en-us") {
        120
    } else if lang_lc.starts_with("en-in") {
        115
    } else if lang_lc.starts_with("en-gb") {
        110
    } else if lang_lc.starts_with("en-") || lang_lc == "en" {
        100
    } else {
        10
    }
}

/// Decodes a WAV byte buffer (8/16/24/32-bit PCM or 32-bit float, mono or multi-channel)
/// into mono `f32` samples in `[-1.0, 1.0]` plus the source sample rate in Hz.
pub fn decode_wav_to_mono_f32(wav_bytes: &[u8]) -> Result<(Vec<f32>, u32), String> {
    let mut reader = hound::WavReader::new(Cursor::new(wav_bytes))
        .map_err(|e| format!("failed to parse OneCore WAV stream: {e}"))?;
    let spec = reader.spec();
    let channels = spec.channels.max(1) as usize;
    let sample_rate = spec.sample_rate;
    if sample_rate == 0 {
        return Err("OneCore WAV stream reported invalid 0 Hz sample rate".to_string());
    }

    let interleaved: Vec<f32> = match spec.sample_format {
        hound::SampleFormat::Float => reader
            .samples::<f32>()
            .map(|res| res.map_err(|e| format!("WAV float sample decode error: {e}")))
            .collect::<Result<Vec<f32>, String>>()?,
        hound::SampleFormat::Int => {
            let max_abs = match spec.bits_per_sample {
                8 => i8::MAX as f32,
                16 => i16::MAX as f32,
                24 => ((1i32 << 23) - 1) as f32,
                32 => i32::MAX as f32,
                other => {
                    return Err(format!("unsupported WAV integer bit depth: {other}"));
                }
            };
            reader
                .samples::<i32>()
                .map(|res| {
                    res.map(|s| {
                        let normalized = if spec.bits_per_sample == 8 {
                            // WAV 8-bit PCM can be signed via hound; clamp safely.
                            s as f32 / max_abs
                        } else {
                            s as f32 / max_abs
                        };
                        normalized.clamp(-1.0, 1.0)
                    })
                    .map_err(|e| format!("WAV PCM sample decode error: {e}"))
                })
                .collect::<Result<Vec<f32>, String>>()?
        }
    };

    if channels == 1 {
        let cleaned = interleaved
            .into_iter()
            .map(|s| {
                if s.is_finite() {
                    s.clamp(-1.0, 1.0)
                } else {
                    0.0
                }
            })
            .collect();
        return Ok((cleaned, sample_rate));
    }

    let mut mono = Vec::with_capacity(interleaved.len() / channels);
    let inv_ch = 1.0 / channels as f32;
    for frame in interleaved.chunks_exact(channels) {
        let mut sum = 0.0f32;
        for &s in frame {
            if s.is_finite() {
                sum += s;
            }
        }
        mono.push((sum * inv_ch).clamp(-1.0, 1.0));
    }
    Ok((mono, sample_rate))
}

/// Trims leading/trailing near-silence (keeping a short pad), clamps samples, and applies
/// gentle fade-in/fade-out edges to prevent clicks.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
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

#[cfg(target_os = "windows")]
mod imp {
    use super::*;
    use windows::Media::SpeechSynthesis::SpeechSynthesizer;
    use windows::Storage::Streams::{DataReader, IRandomAccessStream};
    use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize};
    use windows::core::{GUID, HRESULT, HSTRING, IInspectable, IInspectable_Vtbl, Interface};

    // ISpeechSynthesizer IID from Windows.Media.SpeechSynthesis.
    const IID_ISPEECH_SYNTHESIZER: GUID = GUID::from_u128(0xce9f7c76_97f4_4ced_ad68_d51c458e45c6);
    // IAsyncInfo IID from Windows.Foundation.
    const IID_IASYNC_INFO: GUID = GUID::from_u128(0x00000036_0000_0000_c000_000000000046);
    const ASYNC_STATUS_STARTED: i32 = 0;
    const ASYNC_STATUS_COMPLETED: i32 = 1;
    const ASYNC_STATUS_CANCELED: i32 = 2;
    const E_NOINTERFACE_HR: HRESULT = HRESULT(0x80004002u32 as i32);
    const SYNTH_TIMEOUT: Duration = Duration::from_secs(10);

    // Calling `ISpeechSynthesizer::SynthesizeTextToStreamAsync` directly avoids requiring
    // the unrelated `Media_Core` crate feature in `windows = "0.62.2"`.
    #[repr(C)]
    struct RawISpeechSynthesizerVtbl {
        base: IInspectable_Vtbl,
        synthesize_text_to_stream_async: unsafe extern "system" fn(
            *mut core::ffi::c_void,
            *mut core::ffi::c_void,
            *mut *mut core::ffi::c_void,
        ) -> HRESULT,
    }

    #[repr(C)]
    struct RawIAsyncInfoVtbl {
        base: IInspectable_Vtbl,
        id: unsafe extern "system" fn(*mut core::ffi::c_void, *mut u32) -> HRESULT,
        status: unsafe extern "system" fn(*mut core::ffi::c_void, *mut i32) -> HRESULT,
        error_code: unsafe extern "system" fn(*mut core::ffi::c_void, *mut HRESULT) -> HRESULT,
        cancel: unsafe extern "system" fn(*mut core::ffi::c_void) -> HRESULT,
        close: unsafe extern "system" fn(*mut core::ffi::c_void) -> HRESULT,
    }

    #[repr(C)]
    struct RawIAsyncOperationObjectVtbl {
        base: IInspectable_Vtbl,
        set_completed:
            unsafe extern "system" fn(*mut core::ffi::c_void, *mut core::ffi::c_void) -> HRESULT,
        completed: unsafe extern "system" fn(
            *mut core::ffi::c_void,
            *mut *mut core::ffi::c_void,
        ) -> HRESULT,
        get_results: unsafe extern "system" fn(
            *mut core::ffi::c_void,
            *mut *mut core::ffi::c_void,
        ) -> HRESULT,
    }

    unsafe fn qi_inspectable(
        obj: &IInspectable,
        iid: &GUID,
    ) -> windows::core::Result<IInspectable> {
        let raw = Interface::as_raw(obj);
        let vtbl = unsafe { *(raw as *const *const IInspectable_Vtbl) };
        let mut out: *mut core::ffi::c_void = core::ptr::null_mut();
        let hr = unsafe { ((*vtbl).base.QueryInterface)(raw, iid, &mut out) };
        hr.ok()?;
        if out.is_null() {
            return Err(windows::core::Error::from_hresult(E_NOINTERFACE_HR));
        }
        Ok(unsafe { IInspectable::from_raw(out) })
    }

    fn select_best_voice(synth: &SpeechSynthesizer, requested_override: Option<&str>) -> String {
        let env_voice = configured_voice_name();
        let requested = requested_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or(env_voice.as_deref());
        if let Ok(voices) = SpeechSynthesizer::AllVoices() {
            let count = voices.Size().unwrap_or(0);
            let mut best: Option<(
                i32,
                String,
                windows::Media::SpeechSynthesis::VoiceInformation,
            )> = None;
            for i in 0..count {
                let Ok(voice) = voices.GetAt(i) else {
                    continue;
                };
                let name = voice
                    .DisplayName()
                    .map(|h| h.to_string_lossy())
                    .unwrap_or_default();
                let lang = voice
                    .Language()
                    .map(|h| h.to_string_lossy())
                    .unwrap_or_default();
                let score = voice_preference_score(&name, &lang, requested);
                if best
                    .as_ref()
                    .is_none_or(|(best_score, _, _)| score > *best_score)
                {
                    best = Some((score, name, voice));
                }
            }
            if let Some((_, best_name, best_voice)) = best
                && synth.SetVoice(&best_voice).is_ok()
            {
                return best_name;
            }
        }

        if let Ok(default_voice) = SpeechSynthesizer::DefaultVoice() {
            let name = default_voice
                .DisplayName()
                .map(|h| h.to_string_lossy())
                .unwrap_or_else(|_| "Default".to_string());
            let _ = synth.SetVoice(&default_voice);
            return name;
        }

        synth
            .Voice()
            .and_then(|v| v.DisplayName())
            .map(|h| h.to_string_lossy())
            .unwrap_or_else(|_| "Default".to_string())
    }

    pub(super) fn synthesize_text_to_wav(
        synth: &SpeechSynthesizer,
        text: &str,
        rate: i32,
        should_cancel: impl Fn() -> bool,
    ) -> Result<Vec<u8>, String> {
        let options = synth
            .Options()
            .map_err(|e| format!("OneCore Options() failed: {e}"))?;
        options
            .SetSpeakingRate(rate_to_speaking_rate(rate))
            .map_err(|e| format!("OneCore SetSpeakingRate failed: {e}"))?;

        let synth_insp = synth
            .cast::<IInspectable>()
            .map_err(|e| format!("OneCore cast to IInspectable failed: {e}"))?;
        let synth_iface = unsafe { qi_inspectable(&synth_insp, &IID_ISPEECH_SYNTHESIZER) }
            .map_err(|e| format!("OneCore QueryInterface(ISpeechSynthesizer) failed: {e}"))?;

        let htext = HSTRING::from(text);
        let op_insp = unsafe {
            let raw = Interface::as_raw(&synth_iface);
            let vtbl = *(raw as *const *const RawISpeechSynthesizerVtbl);
            let mut op_raw: *mut core::ffi::c_void = core::ptr::null_mut();
            let hr = ((*vtbl).synthesize_text_to_stream_async)(
                raw,
                core::mem::transmute_copy(&htext),
                &mut op_raw,
            );
            hr.ok()
                .map_err(|e| format!("OneCore SynthesizeTextToStreamAsync failed: {e}"))?;
            if op_raw.is_null() {
                return Err("OneCore SynthesizeTextToStreamAsync returned null".to_string());
            }
            IInspectable::from_raw(op_raw)
        };

        let info_insp = unsafe { qi_inspectable(&op_insp, &IID_IASYNC_INFO) }
            .map_err(|e| format!("OneCore QueryInterface(IAsyncInfo) failed: {e}"))?;
        let deadline = Instant::now() + SYNTH_TIMEOUT;

        loop {
            if should_cancel() {
                unsafe {
                    let raw = Interface::as_raw(&info_insp);
                    let vtbl = *(raw as *const *const RawIAsyncInfoVtbl);
                    let _ = ((*vtbl).cancel)(raw);
                }
                return Err("OneCore synthesis cancelled".to_string());
            }

            let mut status = -1i32;
            unsafe {
                let raw = Interface::as_raw(&info_insp);
                let vtbl = *(raw as *const *const RawIAsyncInfoVtbl);
                ((*vtbl).status)(raw, &mut status)
                    .ok()
                    .map_err(|e| format!("OneCore async status failed: {e}"))?;
            }

            match status {
                ASYNC_STATUS_STARTED => {
                    if Instant::now() >= deadline {
                        unsafe {
                            let raw = Interface::as_raw(&info_insp);
                            let vtbl = *(raw as *const *const RawIAsyncInfoVtbl);
                            let _ = ((*vtbl).cancel)(raw);
                        }
                        return Err("OneCore synthesis timed out".to_string());
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
                ASYNC_STATUS_COMPLETED => break,
                ASYNC_STATUS_CANCELED => {
                    return Err("OneCore synthesis was canceled".to_string());
                }
                _ => {
                    let mut err_hr = HRESULT(0);
                    unsafe {
                        let raw = Interface::as_raw(&info_insp);
                        let vtbl = *(raw as *const *const RawIAsyncInfoVtbl);
                        let _ = ((*vtbl).error_code)(raw, &mut err_hr);
                    }
                    return Err(format!(
                        "OneCore synthesis failed (status={status}, hresult={err_hr:?})"
                    ));
                }
            }
        }

        let stream_insp = unsafe {
            let raw = Interface::as_raw(&op_insp);
            let vtbl = *(raw as *const *const RawIAsyncOperationObjectVtbl);
            let mut stream_raw: *mut core::ffi::c_void = core::ptr::null_mut();
            ((*vtbl).get_results)(raw, &mut stream_raw)
                .ok()
                .map_err(|e| format!("OneCore GetResults failed: {e}"))?;
            if stream_raw.is_null() {
                return Err("OneCore GetResults returned null stream".to_string());
            }
            IInspectable::from_raw(stream_raw)
        };

        let stream = stream_insp
            .cast::<IRandomAccessStream>()
            .map_err(|e| format!("OneCore stream cast to IRandomAccessStream failed: {e}"))?;
        let size_u64 = stream
            .Size()
            .map_err(|e| format!("OneCore stream Size() failed: {e}"))?;
        if size_u64 == 0 {
            return Ok(Vec::new());
        }
        let size = u32::try_from(size_u64)
            .map_err(|_| format!("OneCore WAV stream too large: {size_u64} bytes"))?;

        let input_stream = stream
            .GetInputStreamAt(0)
            .map_err(|e| format!("OneCore GetInputStreamAt(0) failed: {e}"))?;
        let reader = DataReader::CreateDataReader(&input_stream)
            .map_err(|e| format!("OneCore DataReader::CreateDataReader failed: {e}"))?;
        let loaded = reader
            .LoadAsync(size)
            .map_err(|e| format!("OneCore DataReader::LoadAsync failed: {e}"))?
            .join()
            .map_err(|e| format!("OneCore DataReader load failed: {e}"))?;

        let mut buf = vec![0u8; loaded as usize];
        if !buf.is_empty() {
            reader
                .ReadBytes(&mut buf)
                .map_err(|e| format!("OneCore DataReader::ReadBytes failed: {e}"))?;
        }
        let _ = reader.Close();
        Ok(buf)
    }

    /// Queries installed Windows OneCore speech voices cleanly for UI voice pickers.
    pub fn list_voices() -> Vec<TtsVoiceInfo> {
        let ro_hr = unsafe { RoInitialize(RO_INIT_MULTITHREADED) };
        let ro_init = ro_hr.is_ok();
        let mut out = Vec::new();
        if let Ok(voices) = SpeechSynthesizer::AllVoices() {
            let count = voices.Size().unwrap_or(0);
            for i in 0..count {
                let Ok(voice) = voices.GetAt(i) else {
                    continue;
                };
                let name = voice
                    .DisplayName()
                    .map(|h| h.to_string_lossy().trim().to_string())
                    .unwrap_or_default();
                if name.is_empty() {
                    continue;
                }
                let language = voice
                    .Language()
                    .map(|h| h.to_string_lossy().trim().to_string())
                    .unwrap_or_default();
                let label = if language.is_empty() {
                    name.clone()
                } else {
                    format!("{name} ({language})")
                };
                out.push(TtsVoiceInfo {
                    engine: "onecore".to_string(),
                    id: name,
                    label,
                    language,
                });
            }
        }
        if ro_init {
            unsafe { RoUninitialize() };
        }
        out.sort_by(|a, b| {
            a.label
                .to_ascii_lowercase()
                .cmp(&b.label.to_ascii_lowercase())
        });
        out.dedup_by(|a, b| a.id.eq_ignore_ascii_case(&b.id));
        out
    }

    enum OneCoreCmd {
        Speak {
            text: String,
            generation: u64,
            rate: i32,
        },
        SelectVoice {
            requested: Option<String>,
        },
        Stop,
        Shutdown,
    }

    /// Windows 11 OneCore TTS backend (`Windows.Media.SpeechSynthesis`) with transient `cpal`
    /// playback over a lock-free SPSC ring buffer that closes immediately when idle or stopped.
    pub struct WindowsOneCoreBackend {
        voice_name: Arc<Mutex<String>>,
        requested_voice: Mutex<Option<String>>,
        state: Arc<AudioPlaybackState>,
        rate: AtomicI32,
        muted: AtomicBool,
        shutdown: Arc<AtomicBool>,
        worker_tx: OnceLock<Result<mpsc::Sender<OneCoreCmd>, String>>,
        worker_handle: Mutex<Option<std::thread::JoinHandle<()>>>,
    }

    impl Default for WindowsOneCoreBackend {
        fn default() -> Self {
            Self::new()
        }
    }

    impl WindowsOneCoreBackend {
        pub fn new() -> Self {
            Self {
                voice_name: Arc::new(Mutex::new("Default".to_string())),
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
            format!("Windows OneCore ({voice})")
        }

        pub fn set_voice_preference(&self, voice: Option<&str>) {
            let normalized = voice
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            {
                let mut guard = self
                    .requested_voice
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if *guard == normalized {
                    return;
                }
                *guard = normalized.clone();
            }
            if let Some(Ok(tx)) = self.worker_tx.get() {
                let _ = tx.send(OneCoreCmd::SelectVoice {
                    requested: normalized,
                });
            }
        }

        fn ensure_worker(&self) -> Result<&mpsc::Sender<OneCoreCmd>, String> {
            let res = self.worker_tx.get_or_init(|| {
                let state = Arc::clone(&self.state);
                let shutdown = Arc::clone(&self.shutdown);
                let voice_name_ref = Arc::clone(&self.voice_name);
                let initial_requested = self
                    .requested_voice
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                let (cmd_tx, cmd_rx) = mpsc::channel::<OneCoreCmd>();
                let (init_tx, init_rx) = mpsc::channel::<Result<String, String>>();

                let handle = std::thread::Builder::new()
                    .name("vca-tts-onecore".to_string())
                    .spawn(move || {
                        state.set_worker_thread(std::thread::current());
                        let ro_hr = unsafe { RoInitialize(RO_INIT_MULTITHREADED) };
                        let ro_init = ro_hr.is_ok();

                        let synth = match SpeechSynthesizer::new() {
                            Ok(s) => s,
                            Err(err) => {
                                let msg =
                                    format!("Windows OneCore SpeechSynthesizer init failed: {err}");
                                state.set_last_error(msg.clone());
                                let _ = init_tx.send(Err(msg));
                                state.clear_worker_thread();
                                if ro_init {
                                    unsafe { RoUninitialize() };
                                }
                                return;
                            }
                        };
                        let resolved_voice =
                            select_best_voice(&synth, initial_requested.as_deref());
                        let _ = init_tx.send(Ok(resolved_voice));

                        let mut output_stream: Option<ActiveOutputStream> = None;
                        let mut idle_since: Option<Instant> = None;
                        let mut last_stream_generation: u64 = 0;

                        loop {
                            let recv_res = if output_stream.is_some() {
                                cmd_rx.recv_timeout(WORKER_POLL_INTERVAL)
                            } else {
                                cmd_rx
                                    .recv()
                                    .map_err(|_| mpsc::RecvTimeoutError::Disconnected)
                            };

                            match recv_res {
                                Ok(OneCoreCmd::Shutdown)
                                | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                                Ok(OneCoreCmd::Stop) => {
                                    // Release the output device immediately on explicit stop.
                                    if let Some(active) = output_stream.take() {
                                        active.close();
                                    }
                                    idle_since = None;
                                    continue;
                                }
                                Ok(OneCoreCmd::SelectVoice { requested }) => {
                                    let resolved =
                                        select_best_voice(&synth, requested.as_deref());
                                    *voice_name_ref.lock().unwrap_or_else(|e| e.into_inner()) =
                                        resolved;
                                    continue;
                                }
                                Ok(OneCoreCmd::Speak {
                                    text,
                                    generation,
                                    rate,
                                }) => {
                                    if state.generation.load(Ordering::Acquire) != generation {
                                        continue;
                                    }

                                    let wav_res = synthesize_text_to_wav(&synth, &text, rate, || {
                                        shutdown.load(Ordering::Acquire)
                                            || state.generation.load(Ordering::Acquire)
                                                != generation
                                    });
                                    let wav_bytes = match wav_res {
                                        Ok(bytes) => bytes,
                                        Err(err) => {
                                            if state.generation.load(Ordering::Acquire)
                                                == generation
                                            {
                                                tracing::warn!(error = %err, "OneCore TTS synthesis failed");
                                                state.set_last_error(err);
                                                state.synthesizing.store(false, Ordering::Release);
                                                state.playing.store(false, Ordering::Release);
                                                state.active_chars.store(0, Ordering::Release);
                                            }
                                            continue;
                                        }
                                    };

                                    if state.generation.load(Ordering::Acquire) != generation {
                                        continue;
                                    }

                                    let (pcm, src_rate) = match decode_wav_to_mono_f32(&wav_bytes) {
                                        Ok(pair) => pair,
                                        Err(err) => {
                                            tracing::warn!(error = %err, "OneCore WAV decode failed");
                                            state.set_last_error(err);
                                            state.synthesizing.store(false, Ordering::Release);
                                            state.playing.store(false, Ordering::Release);
                                            state.active_chars.store(0, Ordering::Release);
                                            continue;
                                        }
                                    };
                                    let cleaned = trim_and_fade_pcm(&pcm, src_rate);
                                    if cleaned.is_empty() {
                                        if state.generation.load(Ordering::Acquire) == generation {
                                            state.synthesizing.store(false, Ordering::Release);
                                            state.playing.store(false, Ordering::Release);
                                            state.active_chars.store(0, Ordering::Release);
                                        }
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
                                            ONECORE_RING_CAPACITY_SAMPLES,
                                            "OneCore",
                                        ) {
                                            Ok(s) => {
                                                state.clear_last_error();
                                                output_stream = Some(s);
                                            }
                                            Err(err) => {
                                                tracing::warn!(error = %err, "OneCore audio output open failed");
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
                                        let resampled =
                                            resample_cubic(&cleaned, src_rate, dst_rate);
                                        let _ = stream.enqueue_samples(
                                            &state,
                                            generation,
                                            &resampled,
                                            &shutdown,
                                        );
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

                                if cur_gen != last_stream_generation
                                    && queue_empty
                                    && !synthesizing
                                {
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

                        if let Some(active) = output_stream.take() {
                            active.close();
                        }
                        state.clear_worker_thread();
                        drop(synth);
                        if ro_init {
                            unsafe { RoUninitialize() };
                        }
                    })
                    .map_err(|e| format!("failed to spawn OneCore TTS worker thread: {e}"))?;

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
                        Err("OneCore TTS worker exited during initialization".to_string())
                    }
                }
            });

            res.as_ref().map_err(Clone::clone)
        }
    }

    impl Drop for WindowsOneCoreBackend {
        fn drop(&mut self) {
            self.shutdown.store(true, Ordering::Release);
            self.state.request_stop();
            if let Some(Ok(tx)) = self.worker_tx.get() {
                let _ = tx.send(OneCoreCmd::Shutdown);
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

    impl TtsBackend for WindowsOneCoreBackend {
        fn warm_up(&self) {
            let _ = self.ensure_worker();
        }

        fn speak(&self, text: &str) -> Result<(), String> {
            let tx = self.ensure_worker()?;
            let generation = self.state.begin_speak(text.chars().count());
            let rate = self.rate.load(Ordering::Relaxed);
            tx.send(OneCoreCmd::Speak {
                text: text.to_string(),
                generation,
                rate,
            })
            .map_err(|_| "OneCore TTS worker terminated".to_string())
        }

        fn stop(&self) -> Result<(), String> {
            self.state.request_stop();
            if let Some(Ok(tx)) = self.worker_tx.get() {
                let _ = tx.send(OneCoreCmd::Stop);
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
            WindowsOneCoreBackend::set_voice_preference(self, voice);
        }

        fn list_available_voices(&self) -> Vec<TtsVoiceInfo> {
            list_voices()
        }

        fn active_engine_name(&self) -> &'static str {
            "onecore"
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
    pub(super) fn live_synthesize_probe(
        text: &str,
    ) -> Result<(String, Vec<f32>, u32, f64), String> {
        let ro_hr = unsafe { RoInitialize(RO_INIT_MULTITHREADED) };
        let ro_init = ro_hr.is_ok();
        let res = (|| {
            let synth = SpeechSynthesizer::new()
                .map_err(|e| format!("SpeechSynthesizer::new failed: {e}"))?;
            let voice_name = select_best_voice(&synth, None);
            let t0 = Instant::now();
            let wav = synthesize_text_to_wav(&synth, text, 0, || false)?;
            let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
            let (pcm, sr) = decode_wav_to_mono_f32(&wav)?;
            Ok((voice_name, pcm, sr, elapsed_ms))
        })();
        if ro_init {
            unsafe { RoUninitialize() };
        }
        res
    }
}

#[cfg(not(target_os = "windows"))]
mod imp {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};

    pub fn list_voices() -> Vec<TtsVoiceInfo> {
        Vec::new()
    }

    pub struct WindowsOneCoreBackend {
        rate: AtomicI32,
        volume: AtomicU32,
        muted: AtomicBool,
    }

    impl Default for WindowsOneCoreBackend {
        fn default() -> Self {
            Self::new()
        }
    }

    impl WindowsOneCoreBackend {
        pub fn new() -> Self {
            Self {
                rate: AtomicI32::new(0),
                volume: AtomicU32::new(100),
                muted: AtomicBool::new(false),
            }
        }

        pub fn backend_label(&self) -> String {
            "Windows OneCore (unavailable)".to_string()
        }

        pub fn set_voice_preference(&self, _voice: Option<&str>) {}
    }

    impl TtsBackend for WindowsOneCoreBackend {
        fn speak(&self, _text: &str) -> Result<(), String> {
            Err("Windows OneCore speech synthesis is only available on Windows".to_string())
        }

        fn stop(&self) -> Result<(), String> {
            Ok(())
        }

        fn pause(&self) -> Result<(), String> {
            Err("Windows OneCore speech synthesis is only available on Windows".to_string())
        }

        fn resume(&self) -> Result<(), String> {
            Err("Windows OneCore speech synthesis is only available on Windows".to_string())
        }

        fn set_rate(&self, rate: i32) -> Result<(), String> {
            self.rate.store(rate.clamp(-5, 5), Ordering::Relaxed);
            Ok(())
        }

        fn set_volume(&self, volume: u32) -> Result<(), String> {
            self.volume.store(volume.clamp(0, 100), Ordering::Relaxed);
            Ok(())
        }

        fn set_muted(&self, muted: bool) {
            self.muted.store(muted, Ordering::Relaxed);
        }

        fn set_voice_preference(&self, _voice: Option<&str>) {}

        fn list_available_voices(&self) -> Vec<TtsVoiceInfo> {
            Vec::new()
        }

        fn active_engine_name(&self) -> &'static str {
            "onecore"
        }

        fn status(&self) -> TtsStatusSnapshot {
            TtsStatusSnapshot {
                state: TtsPlaybackState::Unavailable,
                active_chars: 0,
                last_error: Some(
                    "Windows OneCore speech synthesis is only available on Windows".to_string(),
                ),
                backend_label: self.backend_label(),
                rate: self.rate.load(Ordering::Relaxed),
                volume: self.volume.load(Ordering::Relaxed),
                muted: self.muted.load(Ordering::Relaxed),
                has_last_spoken: false,
            }
        }
    }
}

pub use imp::{WindowsOneCoreBackend, list_voices};

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_pcm16_wav(samples: &[i16], channels: u16, sample_rate: u32) -> Vec<u8> {
        let mut cursor = Cursor::new(Vec::new());
        let spec = hound::WavSpec {
            channels,
            sample_rate,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        {
            let mut writer = hound::WavWriter::new(&mut cursor, spec).unwrap();
            for &s in samples {
                writer.write_sample(s).unwrap();
            }
            writer.finalize().unwrap();
        }
        cursor.into_inner()
    }

    fn encode_f32_wav(samples: &[f32], channels: u16, sample_rate: u32) -> Vec<u8> {
        let mut cursor = Cursor::new(Vec::new());
        let spec = hound::WavSpec {
            channels,
            sample_rate,
            bits_per_sample: 32,
            sample_format: hound::SampleFormat::Float,
        };
        {
            let mut writer = hound::WavWriter::new(&mut cursor, spec).unwrap();
            for &s in samples {
                writer.write_sample(s).unwrap();
            }
            writer.finalize().unwrap();
        }
        cursor.into_inner()
    }

    #[test]
    fn rate_to_speaking_rate_clamps_bounds() {
        assert!((rate_to_speaking_rate(0) - 1.0).abs() < 1e-6);
        assert!((rate_to_speaking_rate(-5) - 0.6).abs() < 1e-6);
        assert!((rate_to_speaking_rate(-99) - 0.6).abs() < 1e-6);
        assert!((rate_to_speaking_rate(5) - 1.4).abs() < 1e-6);
        assert!((rate_to_speaking_rate(99) - 1.4).abs() < 1e-6);
    }

    #[test]
    fn voice_preference_score_orders_mark_heera_zira_and_env_override() {
        let mark = voice_preference_score("Microsoft Mark", "en-US", None);
        let heera = voice_preference_score("Microsoft Heera", "en-IN", None);
        let zira = voice_preference_score("Microsoft Zira", "en-US", None);
        let other_en_us = voice_preference_score("Microsoft David", "en-US", None);
        let other_en_gb = voice_preference_score("Microsoft George", "en-GB", None);
        let non_en = voice_preference_score("Microsoft Hortense", "fr-FR", None);

        assert!(mark > heera);
        assert!(heera > zira);
        assert!(zira > other_en_us);
        assert!(other_en_us > other_en_gb);
        assert!(other_en_gb > non_en);

        let exact_override =
            voice_preference_score("Microsoft Heera", "en-IN", Some("Microsoft Heera"));
        let partial_override =
            voice_preference_score("Microsoft Zira Desktop", "en-US", Some("zira"));
        assert!(exact_override > partial_override);
        assert!(partial_override > mark);
    }

    #[test]
    fn decode_wav_to_mono_f32_handles_pcm16_mono_stereo_and_float32() {
        let mono_pcm = encode_pcm16_wav(&[0, 16384, -16384, i16::MAX], 1, 22_050);
        let (decoded, sr) = decode_wav_to_mono_f32(&mono_pcm).unwrap();
        assert_eq!(sr, 22_050);
        assert_eq!(decoded.len(), 4);
        assert!(decoded[0].abs() < 1e-4);
        assert!((decoded[1] - 0.5).abs() < 1e-3);
        assert!((decoded[2] + 0.5).abs() < 1e-3);
        assert!((decoded[3] - 1.0).abs() < 1e-4);

        let stereo_pcm = encode_pcm16_wav(&[i16::MAX, 0, -i16::MAX, i16::MAX], 2, 16_000);
        let (decoded_st, sr_st) = decode_wav_to_mono_f32(&stereo_pcm).unwrap();
        assert_eq!(sr_st, 16_000);
        assert_eq!(decoded_st.len(), 2);
        assert!((decoded_st[0] - 0.5).abs() < 1e-3);
        assert!(decoded_st[1].abs() < 1e-3);

        let float_stereo = encode_f32_wav(&[0.8, 0.2, -0.4, -0.6], 2, 24_000);
        let (decoded_f, sr_f) = decode_wav_to_mono_f32(&float_stereo).unwrap();
        assert_eq!(sr_f, 24_000);
        assert_eq!(decoded_f.len(), 2);
        assert!((decoded_f[0] - 0.5).abs() < 1e-5);
        assert!((decoded_f[1] + 0.5).abs() < 1e-5);
    }

    #[test]
    fn decode_wav_to_mono_f32_rejects_corrupt_bytes() {
        assert!(decode_wav_to_mono_f32(b"not a wav").is_err());
        assert!(decode_wav_to_mono_f32(&[]).is_err());
    }

    #[test]
    fn trim_and_fade_pcm_trims_silence_and_handles_empty() {
        assert!(trim_and_fade_pcm(&[], 16_000).is_empty());
        assert!(trim_and_fade_pcm(&[0.0; 1000], 16_000).is_empty());

        let mut buf = vec![0.0f32; 4_000];
        for sample in &mut buf[1_500..2_500] {
            *sample = 0.5;
        }
        let trimmed = trim_and_fade_pcm(&buf, 16_000);
        assert!(trimmed.len() < buf.len());
        assert!(trimmed.len() >= 1_000);
        assert!(trimmed[0].abs() < 1e-3);
        assert!(trimmed[trimmed.len() - 1].abs() < 1e-3);
    }

    #[cfg(target_os = "windows")]
    #[test]
    #[ignore = "Requires Windows 11 OneCore speech voices"]
    fn live_onecore_synthesizes_wav_audio() {
        let (voice, pcm, sr, ms) =
            imp::live_synthesize_probe("Hello from Windows OneCore. Zero pauses after full stops.")
                .expect("OneCore synthesis must succeed");
        let peak = pcm.iter().fold(0.0f32, |m, &s| m.max(s.abs()));
        let dur_s = pcm.len() as f64 / sr as f64;
        println!(
            "[LIVE ONECORE] voice={voice} synth={ms:.1}ms sr={sr}Hz audio={dur_s:.2}s peak={peak:.3}"
        );
        assert!(pcm.len() > sr as usize / 2);
        assert!(peak > 0.05);
    }
}
