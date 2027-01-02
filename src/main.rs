#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

use anyhow::Result;
use clap::{Parser, Subcommand};
use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::sync::Arc;
use vca::automation::application::ApplicationRegistry;
use vca::automation::platform::PlatformAutomation;
use vca::browser::client::CdpClient;
use vca::browser::discovery::BrowserElementDiscovery;
use vca::browser::interaction::BrowserInteractor;
use vca::browser::{
    BrowserController, BrowserElementHint, BrowserKind, BrowserTargetIdentity, MockCdpTransport,
};
use vca::config::{VcaConfig, load_applications_config, load_vca_config};
use vca::diagnostics::{compute_stats_ms, init_tracing, sample_process_cpu, sample_process_memory};
use vca::execution::action::{ActionKind, TaskId};
use vca::planner::VcaSession;
use vca::reasoning::{ReasoningBackend, ReasoningProvider, build_reasoning_provider};

#[derive(Debug, Parser)]
#[command(
    name = "vca",
    version,
    about = "VCA — Native Rust Voice Controlled Actions"
)]
struct Cli {
    #[arg(long)]
    config: Option<PathBuf>,

    #[arg(long)]
    apps_config: Option<PathBuf>,

    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Launch the native Windows desktop GUI and system tray (default when no subcommand is given).
    Gui {
        /// Start hidden in the system tray.
        #[arg(long)]
        minimized: bool,
        /// Automated smoke test mode: initialize Win32 window/tray and cleanly exit after N ms.
        #[arg(long, hide = true)]
        smoke_ms: Option<u64>,
    },
    /// Inspect full system diagnostics (audio, STT, reasoning, Chrome bridge, apps, runtime version).
    Status,
    /// Run comprehensive read-only system health audit (OS/arch, speech, audio, reasoning, Chrome, config, permissions).
    Doctor,
    /// Report compile-time platform backend capabilities.
    Capabilities,
    /// Discover and list registered applications and project folders.
    ListApps,
    /// Enumerate currently visible top-level OS windows.
    ListWindows,
    /// Execute a single typed/spoken command through the deterministic engine.
    Run {
        /// Command utterance, e.g. "Open Chrome"
        utterance: String,
    },
    /// Run an interactive command session supporting corrections, dictation mode, and cancellation.
    Interactive,
    /// Listen briefly for global push-to-talk / cancel hotkeys to verify Windows WH_KEYBOARD_LL hooks.
    HotkeyTest {
        #[arg(long, default_value_t = 15)]
        seconds: u64,
    },
    /// Benchmark deterministic intent resolution, safety validation, and native Win32 dispatch latency.
    Bench {
        #[arg(long, default_value_t = 25)]
        iterations: usize,
        #[arg(long, alias = "include-live-launch")]
        live: bool,
    },
    /// List available CPAL/WASAPI audio input devices and default stream formats.
    AudioDevices,
    /// Inspect or explicitly download optional Silero VAD v4 and Moonshine Tiny INT8 ONNX models.
    Models {
        #[command(subcommand)]
        action: ModelCommands,
    },
    /// Transcribe a local WAV file through the VAD + Moonshine pipeline (optionally execute).
    TranscribeWav {
        path: PathBuf,
        #[arg(long)]
        execute: bool,
    },
    /// Benchmark resampling, ring buffer, Silero VAD, and configured local STT (Parakeet Ultra/v3, TinyASR, Moonshine) latency/memory.
    SpeechBench {
        #[arg(long)]
        short_wav: Option<PathBuf>,
        #[arg(long)]
        medium_wav: Option<PathBuf>,
        #[arg(long)]
        long_wav: Option<PathBuf>,
        #[arg(long, default_value_t = 5)]
        iterations: usize,
        #[arg(long)]
        model: Option<String>,
    },
    /// Benchmark Phase 5 CDP connection, navigation, AX/DOM element discovery, typing, clicking & memory.
    CdpBench {
        #[arg(long, default_value_t = 100)]
        iterations: usize,
        #[arg(long)]
        live_chrome: bool,
    },
    /// Benchmark the Unified Desktop UIA + Browser CDP Interaction Architecture (Section 13).
    UnifiedBench {
        #[arg(long, default_value_t = 100)]
        iterations: usize,
        #[arg(long)]
        live_desktop: bool,
        #[arg(long)]
        live_chrome: bool,
    },
    /// Start the live global push-to-talk voice agent loop.
    Listen,
    /// Install Chrome Native Messaging host manifest and register HKCU registry key.
    InstallNmHost {
        #[arg(long)]
        exe_path: Option<PathBuf>,
        #[arg(long)]
        extension_id: Option<String>,
    },
    /// Run Chrome Native Messaging stdio <-> local named pipe bridge host.
    NmHost {
        #[arg(long)]
        pipe: Option<String>,
    },
    /// Inspect local Phase 6 reasoning configuration, llama-server binary, and GGUF model status.
    ReasoningStatus,
    /// Benchmark Phase 6 local reasoning model cold start, warm-up, first-token/full latency, memory, CPU, and accuracy.
    ReasoningBench {
        #[arg(long, default_value_t = 5)]
        iterations: usize,
        #[arg(long)]
        model: Option<PathBuf>,
        #[arg(long)]
        threads: Option<u32>,
        #[arg(long)]
        ctx_size: Option<u32>,
        #[arg(long)]
        timeout_ms: Option<u64>,
    },
    /// Runs the reproducible 52-case reasoning evaluation & optional audio capture responsiveness probe.
    ReasoningEval {
        /// Backend override (`ollama` or `llama-server`). Defaults to active config.
        #[arg(long)]
        backend: Option<String>,
        /// Ollama model tag override (e.g. `q35-2b-igpu:latest`).
        #[arg(long)]
        ollama_model: Option<String>,
        /// GGUF model path override for `llama-server`.
        #[arg(long)]
        model: Option<PathBuf>,
        /// Context window size (tokens).
        #[arg(long)]
        ctx_size: Option<u32>,
        /// Maximum completion tokens per request.
        #[arg(long)]
        max_tokens: Option<u32>,
        /// CPU threads override for llama-server.
        #[arg(long)]
        threads: Option<u32>,
        /// Request timeout override in milliseconds.
        #[arg(long)]
        timeout_ms: Option<u64>,
        /// Also measure concurrent WASAPI audio capture responsiveness while running inference.
        #[arg(long)]
        audio_probe: bool,
        /// Optional path to write full JSON evaluation report.
        #[arg(long)]
        json_out: Option<PathBuf>,
    },
    /// Verify Phase 6 Chrome Extension + Native Messaging bridge against a running Chrome profile.
    ChromeBridgeTest {
        #[arg(long)]
        live: bool,
        #[arg(long)]
        pipe: Option<String>,
    },
    /// Inspect or clear local persistent user preferences (`preferences.toml`).
    Preferences {
        #[command(subcommand)]
        action: PreferencesCommands,
    },
    /// Inspect local privacy boundaries, retained context/extracted text guarantees, and inference endpoints.
    Privacy,
}

#[derive(Debug, Subcommand)]
enum PreferencesCommands {
    /// Show the resolved path and current contents of persistent user preferences.
    Status,
    /// Clear persistent preferences (`preferences.toml`) locally.
    Clear,
}

#[derive(Debug, Subcommand)]
enum ModelCommands {
    /// Show presence and sizes of local optional speech model weights.
    Status {
        /// Optional speech variant override (`parakeet-ultra`, `parakeet-v3`, `tinyasr-en`, `base`, `tiny`).
        #[arg(long)]
        model: Option<String>,
    },
    /// Explicitly download optional local speech weights (`parakeet-ultra`, `parakeet-v3`, `tinyasr-en`, `base`, `tiny`).
    Download {
        /// Optional speech variant override (defaults to active config `speech.moonshine_variant`).
        #[arg(long)]
        model: Option<String>,
    },
}

#[cfg(target_os = "windows")]
fn attach_parent_console_if_needed() {
    use windows::Win32::System::Console::{
        ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_OUTPUT_HANDLE,
    };
    if std::env::args().any(|a| a.starts_with("chrome-extension://") || a == "nm-host") {
        return;
    }
    unsafe {
        let stdout = GetStdHandle(STD_OUTPUT_HANDLE).unwrap_or_default();
        if stdout.is_invalid() || stdout.0.is_null() {
            let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
}

#[tokio::main(worker_threads = 4)]
async fn main() -> Result<()> {
    #[cfg(target_os = "windows")]
    attach_parent_console_if_needed();

    // Chrome launches Native Messaging hosts with `chrome-extension://<id>/` in argv without
    // subcommand flags; enter stdio bridge immediately without writing banners to stdout.
    if std::env::args().any(|a| a.starts_with("chrome-extension://")) {
        vca::native_messaging::run_native_messaging_host_stdio(None)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;
        return Ok(());
    }

    let cli = Cli::parse();
    let config = load_vca_config(cli.config.as_deref())?;
    init_tracing(&config.diagnostics.log_level);

    let apps_cfg = load_applications_config(cli.apps_config.as_deref())?;
    let discovered = discover_os_apps(&apps_cfg.applications);
    let registry = ApplicationRegistry::from_config(&apps_cfg, &discovered);

    #[cfg(target_os = "windows")]
    let platform = Arc::new(vca::automation::NativePlatform::new());

    let command = cli.command.unwrap_or(Commands::Gui {
        minimized: config.general.start_minimized,
        smoke_ms: None,
    });

    match command {
        Commands::Gui {
            minimized,
            smoke_ms,
        } => {
            #[cfg(target_os = "windows")]
            {
                use vca::ui::{UiLaunchOptions, run_desktop_gui};

                let (rt_handle, _events_rx, join_handle) =
                    start_shared_runtime(Arc::clone(&platform), config.clone(), registry).await?;
                let snap = rt_handle.snapshot();
                println!(
                    "Starting VCA Desktop GUI v{} (mic={}, stt={}, apps={})",
                    snap.diagnostics.version,
                    snap.diagnostics.mic_status,
                    snap.diagnostics.stt_status,
                    snap.diagnostics.registered_apps_count
                );
                run_desktop_gui(
                    rt_handle.clone(),
                    config.clone(),
                    UiLaunchOptions {
                        start_minimized: minimized || config.general.start_minimized,
                        headless_smoke_ms: smoke_ms,
                        show_first_run_if_incomplete: true,
                    },
                )?;
                rt_handle.request_shutdown().await;
                let _ = tokio::time::timeout(std::time::Duration::from_secs(3), join_handle).await;
            }
            #[cfg(not(target_os = "windows"))]
            {
                let _ = (minimized, smoke_ms);
                anyhow::bail!("Native Win32 GUI is only supported on Windows.");
            }
        }

        Commands::Doctor => {
            run_vca_doctor(&config, &registry, cli.config.as_deref(), cli.json).await?;
        }

        Commands::Status => {
            let mut diag =
                vca::runtime::collect_first_run_diagnostics(&config, &registry, None, true).await;
            let mem = sample_process_memory();
            let cpu = sample_process_cpu();
            if cli.json {
                let payload = serde_json::json!({
                    "version": diag.version,
                    "diagnostics": diag,
                    "memory": mem,
                    "cpu": cpu,
                });
                println!("{}", serde_json::to_string_pretty(&payload)?);
            } else {
                println!(
                    "=== VCA System & First-Run Diagnostics (v{}) ===",
                    diag.version
                );
                println!("Audio devices     : {:?}", diag.audio_devices);
                println!("Microphone        : {}", diag.mic_status);
                println!("Speech (VAD+STT)  : {}", diag.stt_status);
                println!(
                    "Reasoning         : {} (enabled={}, backend={})",
                    diag.reasoning_status, diag.reasoning_enabled, diag.reasoning_backend
                );
                println!("Chrome Bridge     : {}", diag.chrome_bridge_status);
                println!("Discovered Models : {} local", diag.models.len());
                for m in &diag.models {
                    println!("  - {} [{}] {}", m.display_name, m.size_label, m.detail);
                }
                println!(
                    "App Registry      : {} apps, {} project folders",
                    diag.registered_apps_count, diag.registered_folders_count
                );
                println!(
                    "Process Memory    : {:.1} MB WS / {:.1} MB Private",
                    mem.working_set_mb, mem.private_bytes_mb
                );
                if !diag.stt_ready || !diag.chrome_bridge_connected {
                    println!("\nOptional setup steps:");
                    if !diag.stt_ready {
                        println!("  - Download speech ONNX models: vca models download");
                    }
                    if !diag.chrome_bridge_connected {
                        println!(
                            "  - Chrome extension: open chrome://extensions -> Developer mode -> Load unpacked 'extension\\'"
                        );
                    }
                    println!(
                        "  - Deterministic app & folder commands work immediately without configuring an LLM."
                    );
                }
            }
            let _ = &mut diag;
        }

        Commands::Capabilities => {
            let caps = platform.capabilities();
            println!("{caps:#?}");
        }

        Commands::ListApps => {
            println!("=== Registered Applications ===");
            for app in registry.apps() {
                let exe = app
                    .executable
                    .as_ref()
                    .map_or_else(|| "<not found>".to_string(), |p| p.display().to_string());
                let src = app.discovery_source.as_deref().unwrap_or("none");
                println!(
                    "  {:12} | {:20} | {} [source: {}]",
                    app.id, app.display_name, exe, src
                );
            }
            println!("\n=== Registered Project Folders ===");
            if registry.folders().count() == 0 {
                println!(
                    "  (none configured — copy config/applications.example.toml to config/applications.toml)"
                );
            } else {
                for folder in registry.folders() {
                    println!(
                        "  {:16} | {:20} | {}",
                        folder.id,
                        folder.display_name,
                        folder.path.display()
                    );
                }
            }
        }

        Commands::ListWindows => {
            let windows = platform.enumerate_windows()?;
            for w in windows {
                if w.title.trim().is_empty() {
                    continue;
                }
                println!(
                    "hwnd={:<10} pid={:<6} elev={:<5} proc={:<24} title={}",
                    w.hwnd, w.pid, w.is_elevated, w.process_name, w.title
                );
            }
        }

        Commands::Run { utterance } => {
            let browser = Arc::new(BrowserController::new(
                5_000,
                config.general.window_wait_timeout_ms.max(4_000),
            ));
            let mut session = VcaSession::new_with_browser(
                Arc::clone(&platform),
                config.clone(),
                registry,
                browser,
            );
            let _ = session.load_user_preferences(None);
            attach_optional_reasoning(&mut session, &config);
            let res = session.handle_utterance(&utterance).await;
            if cli.json {
                match res {
                    Ok(report) => {
                        let summaries: Vec<_> = report
                            .outcomes
                            .iter()
                            .map(|o| {
                                serde_json::json!({
                                    "action_id": o.record.id.0,
                                    "lifecycle": o.record.lifecycle,
                                    "message": o.message,
                                    "latencies": o.latencies,
                                })
                            })
                            .collect();
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&serde_json::json!({
                                "task_id": report.task_id.0,
                                "generation": report.generation,
                                "cancelled": report.cancelled,
                                "blocked_reason": report.blocked_reason,
                                "confirmation_prompt": report.confirmation_prompt,
                                "outcomes": summaries,
                            }))?
                        );
                    }
                    Err(err) => {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&serde_json::json!({
                                "error": err,
                            }))?
                        );
                    }
                }
            } else {
                print_report(res);
            }
        }

        Commands::Interactive => {
            let browser = Arc::new(BrowserController::new(
                5_000,
                config.general.window_wait_timeout_ms.max(4_000),
            ));
            let mut session = VcaSession::new_with_browser(
                Arc::clone(&platform),
                config.clone(),
                registry,
                browser,
            );
            let _ = session.load_user_preferences(None);
            attach_optional_reasoning(&mut session, &config);
            println!("VCA Phase 6 Interactive Shell (type 'quit' to exit)");
            let stdin = io::stdin();
            loop {
                print!("[{}] > ", session.state_machine.state());
                io::stdout().flush()?;
                let mut line = String::new();
                if stdin.lock().read_line(&mut line)? == 0 {
                    break;
                }
                let trimmed = line.trim();
                if trimmed.eq_ignore_ascii_case("quit") || trimmed.eq_ignore_ascii_case("exit") {
                    break;
                }
                if trimmed.is_empty() {
                    continue;
                }
                print_report(session.handle_utterance(trimmed).await);
            }
        }

        Commands::HotkeyTest { seconds } => {
            #[cfg(target_os = "windows")]
            {
                use vca::automation::windows::hotkey::{HotkeySignal, WindowsHotkeyListener};
                let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
                let _listener = WindowsHotkeyListener::start(&config.hotkeys, tx)?;
                println!(
                    "Listening for PTT '{}' and Cancel '{}' for {}s...",
                    config.hotkeys.push_to_talk, config.hotkeys.cancel, seconds
                );
                let deadline =
                    tokio::time::Instant::now() + std::time::Duration::from_secs(seconds);
                loop {
                    tokio::select! {
                        _ = tokio::time::sleep_until(deadline) => break,
                        sig = rx.recv() => {
                            match sig {
                                Some(HotkeySignal::PushToTalkPressed) => println!("  [HOTKEY] PTT Pressed"),
                                Some(HotkeySignal::PushToTalkReleased) => println!("  [HOTKEY] PTT Released"),
                                Some(HotkeySignal::CancelPressed) => println!("  [HOTKEY] Cancel Pressed"),
                                Some(HotkeySignal::FinishDictationPressed) => println!("  [HOTKEY] Finish Dictation Pressed"),
                                None => break,
                            }
                        }
                    }
                }
            }
        }

        Commands::Bench { iterations, live } => {
            run_benchmark(platform, config, registry, iterations, live).await;
        }

        Commands::AudioDevices => {
            use vca::audio::capture::{AudioCaptureBackend, CpalAudioCapture};
            let cap = CpalAudioCapture::new();
            let devices = cap.list_input_devices()?;
            if devices.is_empty() {
                println!("No audio input devices detected.");
            } else {
                for d in devices {
                    println!(
                        "  {} | rate={} Hz | ch={} | default={}",
                        d.name, d.default_sample_rate, d.default_channels, d.is_default
                    );
                }
            }
        }

        Commands::Models { action } => match action {
            ModelCommands::Status { model } => {
                let mut speech_cfg = config.speech.clone();
                if let Some(m) = model
                    && !m.trim().is_empty()
                {
                    speech_cfg.moonshine_variant = m.trim().to_string();
                }
                let st = vca::speech::inspect_models(&speech_cfg);
                println!(
                    "Speech model: {} | Models dir: {}",
                    speech_cfg.model_display_name(),
                    speech_cfg.models_dir.display()
                );
                if st.is_tinyasr {
                    println!("  ONNX Runtime DLL: not required (pure-Rust TinyASR)");
                    println!(
                        "  Silero VAD v5/v6: {} ({} bytes) [{}]",
                        st.vad_present,
                        st.vad_bytes,
                        st.paths.vad_path.display()
                    );
                    println!(
                        "  TinyASR Model   : {} ({} bytes) [{}]",
                        st.encoder_present,
                        st.encoder_bytes,
                        st.paths.encoder_path.display()
                    );
                } else {
                    println!(
                        "  ONNX Runtime DLL: {} ({} bytes) [{}]",
                        st.ort_dll_present,
                        st.ort_dll_bytes,
                        st.paths.ort_dll_path.display()
                    );
                    println!(
                        "  Silero VAD v4   : {} ({} bytes) [{}]",
                        st.vad_present,
                        st.vad_bytes,
                        st.paths.vad_path.display()
                    );
                    println!(
                        "  Encoder         : {} ({} bytes) [{}]",
                        st.encoder_present,
                        st.encoder_bytes,
                        st.paths.encoder_path.display()
                    );
                    println!(
                        "  Decoder         : {} ({} bytes) [{}]",
                        st.decoder_present,
                        st.decoder_bytes,
                        st.paths.decoder_path.display()
                    );
                    println!(
                        "  Tokenizer/Vocab : {} ({} bytes) [{}]",
                        st.tokenizer_present,
                        st.tokenizer_bytes,
                        st.paths.tokenizer_path.display()
                    );
                    if let Some(ref pre) = st.paths.preprocessor_path {
                        println!(
                            "  Preprocessor    : {} ({} bytes) [{}]",
                            st.preprocessor_present,
                            st.preprocessor_bytes,
                            pre.display()
                        );
                    }
                }
                println!("All models ready: {}", st.all_ready());
            }
            ModelCommands::Download { model } => {
                let mut speech_cfg = config.speech.clone();
                if let Some(m) = model
                    && !m.trim().is_empty()
                {
                    speech_cfg.moonshine_variant = m.trim().to_string();
                }
                println!(
                    "Downloading optional local speech model '{}'...",
                    speech_cfg.model_display_name()
                );
                let st = vca::speech::download_default_models(&speech_cfg).await?;
                println!("Download complete. All models ready: {}", st.all_ready());
            }
        },

        Commands::TranscribeWav { path, execute } => {
            let (samples, spec) = read_wav_f32(&path)?;
            let worker = vca::speech::SpeechPipelineWorker::spawn_default(
                config.audio.clone(),
                config.speech.clone(),
            );
            let init = worker.init_stats();
            if !init.models_loaded {
                anyhow::bail!(
                    "{}",
                    init.load_error.as_deref().unwrap_or("models not loaded")
                );
            }
            println!(
                "Loaded & warmed models (load={:.2} ms, warmup={:.2} ms)",
                init.model_load_ms, init.warmup_ms
            );

            let browser = Arc::new(BrowserController::new(
                5_000,
                config.general.window_wait_timeout_ms.max(4_000),
            ));
            let mut session = VcaSession::new_with_browser(
                Arc::clone(&platform),
                config.clone(),
                registry,
                browser,
            );
            let _ = session.load_user_preferences(None);
            attach_optional_reasoning(&mut session, &config);
            let token = session.cancellation.begin_task(None);
            let outcome = worker.process_audio(samples, spec, token).await?;
            match outcome {
                vca::speech::SpeechJobOutcome::Transcript {
                    outcome,
                    resample_ms,
                    vad_ms,
                    trimmed_samples,
                    speech_frames,
                    total_frames,
                } => {
                    println!("Transcript: \"{}\"", outcome.text);
                    println!(
                        "Metrics: resample={:.2} ms, vad={:.2} ms ({}/{} frames, {} trimmed samples), stt={:.2} ms, audio={:.1} ms, rtf={:.3}, cold={}",
                        resample_ms,
                        vad_ms,
                        speech_frames,
                        total_frames,
                        trimmed_samples,
                        outcome.inference_ms,
                        outcome.audio_duration_ms,
                        outcome.rtf,
                        outcome.was_cold
                    );
                    if execute {
                        let mut session = session;
                        print_report(session.handle_utterance(&outcome.text).await);
                    }
                }
                vca::speech::SpeechJobOutcome::NoSpeech {
                    reason,
                    resample_ms,
                    vad_ms,
                } => {
                    println!(
                        "No speech detected: {reason} (resample={resample_ms:.2} ms, vad={vad_ms:.2} ms)"
                    );
                }
                vca::speech::SpeechJobOutcome::Cancelled { reason } => {
                    println!("Cancelled: {reason}");
                }
            }
        }

        Commands::SpeechBench {
            short_wav,
            medium_wav,
            long_wav,
            iterations,
            model,
        } => {
            run_speech_benchmark(
                &config,
                short_wav.as_deref(),
                medium_wav.as_deref(),
                long_wav.as_deref(),
                iterations,
                model.as_deref(),
            )
            .await?;
        }

        Commands::CdpBench {
            iterations,
            live_chrome,
        } => {
            run_cdp_benchmark(iterations, live_chrome, &registry).await?;
        }

        Commands::UnifiedBench {
            iterations,
            live_desktop,
            live_chrome,
        } => {
            run_unified_benchmark(platform, iterations, live_desktop, live_chrome, &registry)
                .await?;
        }

        Commands::Listen => {
            #[cfg(target_os = "windows")]
            {
                use vca::runtime::{RuntimeCommand, RuntimeEvent, RuntimePhase};

                let (rt_handle, mut events_rx, join_handle) =
                    start_shared_runtime(Arc::clone(&platform), config.clone(), registry).await?;
                println!(
                    "VCA listening! Hold '{}' to speak, '{}' to cancel, '{}' in DictationMode (Ctrl+C to exit).",
                    config.hotkeys.push_to_talk,
                    config.hotkeys.cancel,
                    config.hotkeys.finish_dictation
                );

                let mut last_voice_turn_seq: u64 = 0;

                loop {
                    tokio::select! {
                        _ = tokio::signal::ctrl_c() => {
                            println!("Shutting down VCA...");
                            rt_handle.request_shutdown().await;
                            break;
                        }
                        ev_opt = events_rx.recv() => {
                            let Some(ev) = ev_opt else {
                                break;
                            };
                            match ev {
                                RuntimeEvent::StateUpdated(phase) => {
                                    let snap = rt_handle.snapshot();
                                    println!("[{}] {}", phase.label(), snap.current_step);
                                    if snap.voice_telemetry.turn_seq > last_voice_turn_seq
                                        && let Some(ref turn) = snap.voice_telemetry.last_turn
                                    {
                                        last_voice_turn_seq = snap.voice_telemetry.turn_seq;
                                        println!(
                                            "  [VOICE TELEMETRY #{}] {} | no_speech={} missed={} err={} cancel={}",
                                            last_voice_turn_seq,
                                            turn.format_compact(),
                                            snap.voice_telemetry.no_speech_count,
                                            snap.voice_telemetry.missed_activation_count,
                                            snap.voice_telemetry.recognition_error_count,
                                            snap.voice_telemetry.cancelled_count
                                        );
                                    }
                                    if matches!(phase, RuntimePhase::Cancelled)
                                        && let Some(cancel_ms) = snap.voice_telemetry.last_cancel_latency_ms
                                    {
                                        println!("  [CANCEL TELEMETRY] cancel_latency={cancel_ms:.2}ms");
                                    }
                                }
                                RuntimeEvent::ConfirmationRequired(conf) => {
                                    println!(
                                        "[CONFIRMATION REQUIRED] {} (target={}, reason={}) — type 'yes' to approve or 'no' to cancel:",
                                        conf.proposed_action, conf.target_app, conf.reason
                                    );
                                    let snap = rt_handle.snapshot();
                                    if snap.voice_telemetry.turn_seq > last_voice_turn_seq
                                        && let Some(ref turn) = snap.voice_telemetry.last_turn
                                    {
                                        last_voice_turn_seq = snap.voice_telemetry.turn_seq;
                                        println!("  [VOICE TELEMETRY #{}] {}", last_voice_turn_seq, turn.format_compact());
                                    }
                                    let mut line = String::new();
                                    let _ = io::stdin().read_line(&mut line);
                                    let approved = matches!(
                                        line.trim().to_ascii_lowercase().as_str(),
                                        "y" | "yes" | "confirm" | "approve"
                                    );
                                    let _ = rt_handle
                                        .send(RuntimeCommand::RespondConfirmation {
                                            workflow_id: conf.workflow_id,
                                            generation: conf.generation,
                                            approved,
                                        })
                                        .await;
                                }
                                RuntimeEvent::ErrorReported { source, message } => {
                                    eprintln!("[ERROR:{source}] {message}");
                                    let snap = rt_handle.snapshot();
                                    if snap.voice_telemetry.turn_seq > last_voice_turn_seq
                                        && let Some(ref turn) = snap.voice_telemetry.last_turn
                                    {
                                        last_voice_turn_seq = snap.voice_telemetry.turn_seq;
                                        println!("  [VOICE TELEMETRY #{}] {}", last_voice_turn_seq, turn.format_compact());
                                    }
                                }
                                RuntimeEvent::ShutdownCompleted => break,
                                RuntimeEvent::DiagnosticsUpdated | RuntimeEvent::ConfigReloaded => {}
                            }
                        }
                    }
                }
                let _ = tokio::time::timeout(std::time::Duration::from_secs(3), join_handle).await;
            }
        }

        Commands::InstallNmHost {
            exe_path,
            extension_id,
        } => {
            let manifest_path = vca::native_messaging::install_native_messaging_host(
                exe_path,
                extension_id.as_deref(),
            )
            .map_err(|e| anyhow::anyhow!(e))?;
            println!(
                "Installed VCA Chrome Native Messaging host manifest: {}",
                manifest_path.display()
            );
            println!(
                "Registered HKCU\\SOFTWARE\\Google\\Chrome\\NativeMessagingHosts\\{}",
                vca::native_messaging::VCA_NATIVE_HOST_NAME
            );
            println!(
                "Expected Extension ID: {}",
                extension_id
                    .as_deref()
                    .unwrap_or(vca::native_messaging::VCA_EXTENSION_ID)
            );
        }

        Commands::NmHost { pipe } => {
            vca::native_messaging::run_native_messaging_host_stdio(pipe.as_deref())
                .await
                .map_err(|e| anyhow::anyhow!(e))?;
        }

        Commands::ReasoningStatus => {
            let provider = build_reasoning_provider(config.reasoning.clone());
            let health = provider.health().await;
            println!("Reasoning enabled in config: {}", config.reasoning.enabled);
            println!("Backend: {:?}", config.reasoning.backend);
            match config.reasoning.backend {
                ReasoningBackend::Ollama => {
                    println!(
                        "Ollama endpoint: {}, model: {}",
                        config.reasoning.ollama_endpoint, config.reasoning.ollama_model
                    );
                }
                ReasoningBackend::LlamaServer => {
                    println!("Model path: {:?}", config.reasoning.model_path);
                }
            }
            println!(
                "n_threads={}, ctx_size={}, max_tokens={}, timeout_ms={}, non_thinking={}",
                config.reasoning.n_threads,
                config.reasoning.ctx_size,
                config.reasoning.max_tokens,
                config.reasoning.request_timeout_ms,
                config.reasoning.non_thinking_mode
            );
            println!("Health: {health:#?}");
        }

        Commands::ReasoningBench {
            iterations,
            model,
            threads,
            ctx_size,
            timeout_ms,
        } => {
            run_reasoning_benchmark(
                &config, &registry, iterations, model, threads, ctx_size, timeout_ms,
            )
            .await?;
        }

        Commands::ReasoningEval {
            backend,
            ollama_model,
            model,
            ctx_size,
            max_tokens,
            threads,
            timeout_ms,
            audio_probe,
            json_out,
        } => {
            run_reasoning_eval_cli(
                &config,
                backend,
                ollama_model,
                model,
                ctx_size,
                max_tokens,
                threads,
                timeout_ms,
                audio_probe,
                json_out,
            )
            .await?;
        }

        Commands::ChromeBridgeTest { live, pipe } => {
            run_chrome_bridge_test(live, pipe.as_deref()).await?;
        }

        Commands::Preferences { action } => {
            let path = vca::config::resolve_user_preferences_path(None);
            match action {
                PreferencesCommands::Status => {
                    let loaded = vca::config::load_or_recover_preferences_from(&path);
                    println!("Preferences path   : {}", path.display());
                    println!(
                        "Preferred browser  : {:?}",
                        loaded.preferences.preferred_browser
                    );
                    println!(
                        "Preferred STT model: {:?}",
                        loaded.preferences.preferred_speech_model
                    );
                    println!(
                        "Local TTS enabled  : {}",
                        loaded.preferences.local_tts_enabled
                    );
                    println!(
                        "Command aliases    : {}",
                        loaded.preferences.command_aliases.len()
                    );
                    if let Some(backup) = loaded.recovered_corrupt_backup {
                        println!("Corrupt backup     : {}", backup.display());
                    }
                }
                PreferencesCommands::Clear => {
                    let removed = vca::config::clear_preferences_at(&path)?;
                    if removed {
                        println!("Cleared local preferences at {}", path.display());
                    } else {
                        println!("No local preferences file found at {}", path.display());
                    }
                }
            }
        }

        Commands::Privacy => {
            let pref_path = vca::config::resolve_user_preferences_path(None);
            let prefs = vca::config::load_or_recover_preferences_from(&pref_path);
            let payload = serde_json::json!({
                "local_only_default": true,
                "hidden_cloud_fallback": false,
                "telemetry_enabled": false,
                "background_screen_recording": false,
                "silent_clipboard_monitoring": false,
                "reasoning_endpoint_loopback": redact_private_path_text(&config.reasoning.ollama_endpoint),
                "incognito_context_retained": false,
                "max_extracted_chars_per_turn": 4000,
                "max_ollama_context_tokens": vca::reasoning::MAX_SYSTEM_PROMPT_TOKENS_ESTIMATE,
                "preferences_path": redact_path_display(&pref_path),
                "aliases_count": prefs.preferences.command_aliases.len(),
                "preferred_browser": prefs.preferences.preferred_browser,
                "preferred_speech_model": prefs.preferences.preferred_speech_model,
            });
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&payload)?);
            } else {
                println!("=== VCA Privacy & Local Control Summary ===");
                println!("Processing mode     : Local-only (0 hidden cloud APIs, 0 telemetry)");
                println!(
                    "Screen capture      : Explicit single-shot on command only (no background recording)"
                );
                println!("Clipboard access    : Explicit command only (no silent monitoring)");
                println!(
                    "Incognito pages     : Isolated & ephemeral (never retained in TaskContext)"
                );
                println!(
                    "Ollama payload cap  : Bounded context (<= {} system tokens, local '{}')",
                    vca::reasoning::MAX_SYSTEM_PROMPT_TOKENS_ESTIMATE,
                    redact_private_path_text(&config.reasoning.ollama_endpoint)
                );
                println!(
                    "Saved preferences   : {} (aliases={}, preferred_browser={:?})",
                    redact_path_display(&pref_path),
                    prefs.preferences.command_aliases.len(),
                    prefs.preferences.preferred_browser
                );
                println!(
                    "Interactive controls: 'Clear context', 'Clear conversation', Win32 Clear Task / Clear Chat, `vca preferences clear`"
                );
            }
        }
    }

    Ok(())
}

fn attach_optional_reasoning<P: PlatformAutomation>(
    session: &mut VcaSession<P>,
    config: &VcaConfig,
) {
    if config.reasoning.enabled {
        let provider: Arc<dyn ReasoningProvider> =
            build_reasoning_provider(config.reasoning.clone());
        session.set_reasoning_provider(Some(provider));
    }
}

#[cfg(target_os = "windows")]
fn discover_os_apps(
    apps: &std::collections::BTreeMap<String, vca::config::AppConfigEntry>,
) -> std::collections::BTreeMap<String, (PathBuf, String)> {
    vca::automation::windows::discovery::discover_applications(apps)
}

#[cfg(not(target_os = "windows"))]
fn discover_os_apps(
    _apps: &std::collections::BTreeMap<String, vca::config::AppConfigEntry>,
) -> std::collections::BTreeMap<String, (PathBuf, String)> {
    Default::default()
}

fn print_report(res: Result<vca::execution::TaskReport, String>) {
    match res {
        Ok(report) => {
            if report.cancelled {
                println!(
                    "Task #{} (gen {}) CANCELLED",
                    report.task_id.0, report.generation
                );
            }
            for o in &report.outcomes {
                println!(
                    "  [{}] {:?} -> {} (dispatch={:.3} ms, total={:.3} ms)",
                    o.record.id.0,
                    o.record.lifecycle,
                    o.message,
                    o.latencies.intent_to_native_dispatch_ms.unwrap_or(0.0),
                    o.latencies.end_to_end_ms
                );
            }
            if let Some(reason) = report.blocked_reason {
                println!("  SAFETY BLOCKED: {reason}");
            }
            if let Some(prompt) = report.confirmation_prompt {
                println!("  CONFIRMATION REQUIRED: {prompt}");
            }
        }
        Err(err) => eprintln!("Error: {err}"),
    }
}

async fn run_benchmark<P: PlatformAutomation>(
    platform: Arc<P>,
    config: vca::config::VcaConfig,
    registry: ApplicationRegistry,
    iterations: usize,
    live: bool,
) {
    let mut session = VcaSession::new(platform, config, registry);
    let mut route_samples = Vec::with_capacity(iterations);
    let mut enum_samples = Vec::with_capacity(iterations);

    // Measure Phase 3 deterministic pipeline (cold first-run + warm p50/p95/max).
    let bench_iterations = iterations.max(20);
    let mut parse_samples = Vec::with_capacity(bench_iterations);
    let mut context_samples = Vec::with_capacity(bench_iterations);
    let mut resolve_samples = Vec::with_capacity(bench_iterations);
    let mut plan_samples = Vec::with_capacity(bench_iterations);

    session.context.active_app = Some("chrome".to_string());
    session.context.active_browser = Some("chrome".to_string());
    session.context.active_query = Some("React documentation".to_string());
    session.context.push_recent_app("chrome");
    let bench_cancel = vca::execution::cancellation::CancellationController::new();

    for i in 0..bench_iterations {
        let t_parse = std::time::Instant::now();
        let parsed_cmd = vca::intent::DeterministicParser::parse(
            "Hello, can you open Chrome and search for React documentation?",
            false,
            &session.context,
            &session.registry,
            &session.config.general.default_browser,
        );
        let parsed_ref = vca::intent::DeterministicParser::parse(
            "Search the same thing on ChatGPT.",
            false,
            &session.context,
            &session.registry,
            &session.config.general.default_browser,
        );
        parse_samples.push(t_parse.elapsed().as_secs_f64() * 1000.0 / 2.0);

        let t_ctx = std::time::Instant::now();
        let _ = session.context.last_query();
        let _ = session.context.last_app();
        let _ = session.context.ambiguous_recent_apps(4);
        context_samples.push(t_ctx.elapsed().as_secs_f64() * 1000.0);

        let t_res = std::time::Instant::now();
        let resolved = vca::resolver::ReferenceResolver::resolve_intent(
            &parsed_ref,
            &session.context,
            &session.registry,
            &session.config.general.default_browser,
        );
        resolve_samples.push(t_res.elapsed().as_secs_f64() * 1000.0);

        let actions = match parsed_cmd {
            vca::intent::ParsedIntent::Actions { actions, .. } => actions,
            _ => Vec::new(),
        };
        let _ = resolved;
        let t_plan = std::time::Instant::now();
        let (plan, _tok) = session.workflows.begin_workflow(
            "Open Chrome and search for React documentation",
            actions,
            false,
            &bench_cancel,
        );
        let _ = plan.id;
        plan_samples.push(t_plan.elapsed().as_secs_f64() * 1000.0);
        let _ = i;
    }

    println!(
        "Phase 3 cold timings: parse={:.4} ms, context_lookup={:.4} ms, resolve={:.4} ms, workflow_plan={:.4} ms",
        parse_samples[0], context_samples[0], resolve_samples[0], plan_samples[0]
    );
    if let Some(st) = compute_stats_ms(&parse_samples[1..]) {
        println!(
            "Transcript parsing warm (p50={:.4} ms, p95={:.4} ms, max={:.4} ms, n={})",
            st.p50_ms, st.p95_ms, st.max_ms, st.count
        );
    }
    if let Some(st) = compute_stats_ms(&context_samples[1..]) {
        println!(
            "Context lookup warm (p50={:.4} ms, p95={:.4} ms, max={:.4} ms, n={})",
            st.p50_ms, st.p95_ms, st.max_ms, st.count
        );
    }
    if let Some(st) = compute_stats_ms(&resolve_samples[1..]) {
        println!(
            "Reference resolution warm (p50={:.4} ms, p95={:.4} ms, max={:.4} ms, n={})",
            st.p50_ms, st.p95_ms, st.max_ms, st.count
        );
    }
    if let Some(st) = compute_stats_ms(&plan_samples[1..]) {
        println!(
            "Workflow planning warm (p50={:.4} ms, p95={:.4} ms, max={:.4} ms, n={})",
            st.p50_ms, st.p95_ms, st.max_ms, st.count
        );
    }
    session.context.reset();
    session.workflows.clear_resumable();

    for i in 0..iterations {
        let t0 = std::time::Instant::now();
        let token = session.cancellation.begin_task(None);
        let outcome = session
            .engine
            .execute_single(
                TaskId(i as u64 + 1),
                ActionKind::EnterDictation {
                    target_app_id: Some("notepad".to_string()),
                },
                &session.registry,
                &session.cancellation,
                &token,
            )
            .await;
        route_samples.push(t0.elapsed().as_secs_f64() * 1000.0);
        let _ = outcome;

        let tw = std::time::Instant::now();
        let _ = session.engine.platform().enumerate_windows();
        enum_samples.push(tw.elapsed().as_secs_f64() * 1000.0);
    }

    if let Some(stats) = compute_stats_ms(&route_samples) {
        println!(
            "Engine validate+dispatch (p50={:.3} ms, p95={:.3} ms, max={:.3} ms, n={})",
            stats.p50_ms, stats.p95_ms, stats.max_ms, stats.count
        );
    }
    if let Some(stats) = compute_stats_ms(&enum_samples) {
        println!(
            "Win32 EnumWindows snapshot (p50={:.3} ms, p95={:.3} ms, max={:.3} ms, n={})",
            stats.p50_ms, stats.p95_ms, stats.max_ms, stats.count
        );
    }

    // Cycle 2 deterministic workflow benchmark: UI control inspection, window snap, selection,
    // extracted content follow-ups & UserPreferences single-hop alias resolution.
    let mut cycle2_samples = Vec::with_capacity(bench_iterations);
    let mut alias_prefs = vca::config::UserPreferences::default();
    let _ = alias_prefs.set_alias("standup notes", "Open Notepad and maximize it");
    let mut bench_ctx = vca::conversation::TaskContext::default();
    bench_ctx.last_extracted_content = Some(vca::conversation::ExtractedContentSnapshot {
        source_label: "page 'Rust Book'".to_string(),
        summary: "Ownership prevents data races at compile time".to_string(),
        important_points: vec!["Ownership prevents data races at compile time".to_string()],
        extracted_commands: Vec::new(),
        sanitized_body: "Ownership prevents data races at compile time.".to_string(),
        has_injection_signals: false,
    });
    for _ in 0..bench_iterations {
        let tc2 = std::time::Instant::now();
        let expanded = alias_prefs
            .expand_alias_once("standup notes")
            .unwrap_or("standup notes");
        let _p1 = vca::intent::DeterministicParser::parse(
            expanded,
            false,
            &bench_ctx,
            &session.registry,
            &session.config.general.default_browser,
        );
        let _p2 = vca::intent::DeterministicParser::parse(
            "Tell me what buttons are available in this window",
            false,
            &bench_ctx,
            &session.registry,
            &session.config.general.default_browser,
        );
        let _p3 = vca::intent::DeterministicParser::parse(
            "Open Notepad and snap it to the right",
            false,
            &bench_ctx,
            &session.registry,
            &session.config.general.default_browser,
        );
        let p_copy = vca::intent::DeterministicParser::parse(
            "Copy the important points",
            false,
            &bench_ctx,
            &session.registry,
            &session.config.general.default_browser,
        );
        let _r_copy = vca::resolver::ReferenceResolver::resolve_intent(
            &p_copy,
            &bench_ctx,
            &session.registry,
            &session.config.general.default_browser,
        );
        cycle2_samples.push(tc2.elapsed().as_secs_f64() * 1000.0 / 4.0);
    }
    if let Some(stats) = compute_stats_ms(&cycle2_samples[1..]) {
        println!(
            "Cycle 2 workflow + alias routing warm (p50={:.4} ms, p95={:.4} ms, max={:.4} ms, n={})",
            stats.p50_ms, stats.p95_ms, stats.max_ms, stats.count
        );
    }

    if live {
        let live_runs = iterations.clamp(1, 5);
        let mut launch_dispatch_ms = Vec::with_capacity(live_runs);
        let mut app_ready_ms = Vec::with_capacity(live_runs);
        let mut focus_verify_ms = Vec::with_capacity(live_runs);
        let mut send_input_ms = Vec::with_capacity(live_runs);
        let mut focus_rejected = 0usize;

        for _ in 0..live_runs {
            if let Ok(rep) = session.handle_utterance("Open Notepad").await
                && let Some(ms) = rep
                    .outcomes
                    .first()
                    .and_then(|o| o.latencies.intent_to_native_dispatch_ms)
            {
                launch_dispatch_ms.push(ms);
            }

            if let Ok(wait_rep) = session
                .handle_utterance("Wait until Notepad is ready")
                .await
                && let Some(ms) = wait_rep
                    .outcomes
                    .first()
                    .and_then(|o| o.latencies.app_readiness_ms)
            {
                app_ready_ms.push(ms);
            }

            if let Ok(focus_rep) = session.handle_utterance("Focus Notepad").await
                && let Some(first) = focus_rep.outcomes.first()
            {
                if first.is_completed() {
                    if let Some(ms) = first.latencies.intent_to_native_dispatch_ms {
                        focus_verify_ms.push(ms);
                    }
                    let _ = session.handle_utterance("Type the prompt").await;
                    if let Ok(type_rep) = session.handle_utterance("vca bench").await
                        && let Some(tf) = type_rep.outcomes.first()
                        && tf.is_completed()
                        && let Some(ms) = tf.latencies.intent_to_native_dispatch_ms
                    {
                        send_input_ms.push(ms);
                    }
                    let _ = session.handle_utterance("Finish dictation").await;
                    let _ = session.handle_utterance("Press Ctrl+A").await;
                    let _ = session.handle_utterance("Press Backspace").await;
                } else {
                    focus_rejected += 1;
                }
            }
            let _ = session.handle_utterance("Close Notepad").await;
            tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        }

        if let Some(stats) = compute_stats_ms(&launch_dispatch_ms) {
            println!(
                "Live Win32 ShellExecuteExW launch dispatch (p50={:.3} ms, p95={:.3} ms, max={:.3} ms, n={})",
                stats.p50_ms, stats.p95_ms, stats.max_ms, stats.count
            );
        }
        if let Some(stats) = compute_stats_ms(&app_ready_ms) {
            println!(
                "External Notepad WaitForWindow readiness (p50={:.3} ms, p95={:.3} ms, max={:.3} ms, n={})",
                stats.p50_ms, stats.p95_ms, stats.max_ms, stats.count
            );
        }
        if let Some(stats) = compute_stats_ms(&focus_verify_ms) {
            println!(
                "Live Win32 FocusWindow+Verify (p50={:.3} ms, p95={:.3} ms, max={:.3} ms, n={})",
                stats.p50_ms, stats.p95_ms, stats.max_ms, stats.count
            );
        }
        if let Some(stats) = compute_stats_ms(&send_input_ms) {
            println!(
                "Live Win32 SendInput verified TypeText (p50={:.3} ms, p95={:.3} ms, max={:.3} ms, n={})",
                stats.p50_ms, stats.p95_ms, stats.max_ms, stats.count
            );
        }
        if focus_rejected > 0 {
            println!(
                "Note: FocusWindow verification cleanly blocked {focus_rejected}/{live_runs} foreground activations (expected in non-interactive headless desktop session)"
            );
        }
    }

    let mem = sample_process_memory();
    println!(
        "Process Memory: working_set={:.2} MB, private_bytes={:.2} MB",
        mem.working_set_mb, mem.private_bytes_mb
    );
}

fn read_wav_f32(path: &std::path::Path) -> Result<(Vec<f32>, vca::audio::AudioFormatSpec)> {
    let mut reader = hound::WavReader::open(path)?;
    let spec = reader.spec();
    let samples = match (spec.sample_format, spec.bits_per_sample) {
        (hound::SampleFormat::Float, 32) => reader
            .samples::<f32>()
            .collect::<std::result::Result<Vec<_>, _>>()?,
        (hound::SampleFormat::Int, 16) => reader
            .samples::<i16>()
            .map(|r| r.map(|s| f32::from(s) / 32768.0))
            .collect::<std::result::Result<Vec<_>, _>>()?,
        (hound::SampleFormat::Int, 32) => reader
            .samples::<i32>()
            .map(|r| r.map(|s| (s as f64 / 2_147_483_648.0) as f32))
            .collect::<std::result::Result<Vec<_>, _>>()?,
        other => anyhow::bail!("unsupported WAV format: {other:?}"),
    };
    Ok((
        samples,
        vca::audio::AudioFormatSpec {
            sample_rate: spec.sample_rate,
            channels: spec.channels,
        },
    ))
}

async fn run_speech_benchmark(
    config: &vca::config::VcaConfig,
    short_wav: Option<&std::path::Path>,
    medium_wav: Option<&std::path::Path>,
    long_wav: Option<&std::path::Path>,
    iterations: usize,
    model_override: Option<&str>,
) -> Result<()> {
    use vca::audio::resampler::{AudioFormatSpec, MonoResampler};
    use vca::audio::ring_buffer::BoundedAudioRing;
    use vca::speech::{
        SileroVadBackend, SpeechVad, TinyAsrEngine, TinyAsrSileroVad, TranscriptionEngine,
        VadTrimConfig, inspect_models, trim_with_vad,
    };

    // 1. Ring-buffer & callback microbenchmark (48kHz stereo 10ms block)
    let (mut prod, mut cons, metrics) = BoundedAudioRing::with_capacity(48_000 * 2 * 4);
    let block = vec![0.01f32; 960];
    let mut cb_us = Vec::with_capacity(iterations.max(20));
    for _ in 0..iterations.max(20) {
        let t0 = std::time::Instant::now();
        prod.push_nonblocking(&block);
        let us = t0.elapsed().as_micros() as u64;
        metrics.record_callback_duration_us(us);
        cb_us.push(us as f64 / 1000.0);
        let mut sink = Vec::new();
        let _ = cons.drain_all(&mut sink);
    }
    if let Some(st) = compute_stats_ms(&cb_us) {
        println!(
            "Ring-buffer callback push (p50={:.4} ms, p95={:.4} ms, max={:.4} ms, overflows={})",
            st.p50_ms,
            st.p95_ms,
            st.max_ms,
            metrics.snapshot().overflow_events
        );
    }

    // 2. 48kHz stereo -> 16kHz mono resampling benchmark (3s clip)
    let synth_3s_48k = vec![0.02f32; 48_000 * 2 * 3];
    let mut resamp_ms = Vec::with_capacity(iterations);
    for _ in 0..iterations {
        let t0 = std::time::Instant::now();
        let mut resampler = MonoResampler::new(48_000, 16_000)?;
        let out = resampler.process_interleaved(&synth_3s_48k, 2)?;
        assert!(!out.is_empty());
        resamp_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    if let Some(st) = compute_stats_ms(&resamp_ms) {
        println!(
            "Resample 3s 48kHz stereo->16kHz mono (p50={:.3} ms, p95={:.3} ms, max={:.3} ms, n={})",
            st.p50_ms, st.p95_ms, st.max_ms, st.count
        );
    }

    let mut speech_cfg = config.speech.clone();
    if let Some(m) = model_override {
        let trimmed = m.trim();
        if !trimmed.is_empty() {
            speech_cfg.moonshine_variant = trimmed.to_string();
        }
    }
    let status = inspect_models(&speech_cfg);
    if !status.all_ready() {
        println!(
            "Speech model '{}' not installed yet (run `vca models download --model {}` to benchmark).",
            speech_cfg.model_display_name(),
            speech_cfg.canonical_variant_id()
        );
        return Ok(());
    }

    let mem_before = sample_process_memory();
    let cpu_before = sample_process_cpu();
    let t_vad_load = std::time::Instant::now();
    let mut vad: Box<dyn SpeechVad> = if speech_cfg.is_tinyasr() {
        Box::new(TinyAsrSileroVad::load(
            &status.paths.vad_path,
            speech_cfg.vad_threshold,
        )?)
    } else {
        Box::new(SileroVadBackend::load_with_threads(
            &status.paths.vad_path,
            speech_cfg.vad_threshold,
            speech_cfg.ort_intra_threads,
        )?)
    };
    let vad_load_ms = t_vad_load.elapsed().as_secs_f64() * 1000.0;

    let t_stt_load = std::time::Instant::now();
    let mut engine: Box<dyn TranscriptionEngine> = if speech_cfg.is_tinyasr() {
        Box::new(TinyAsrEngine::load(
            &status.paths.moonshine_dir,
            &status.paths.vad_path,
            &speech_cfg,
        )?)
    } else if speech_cfg.is_parakeet() {
        Box::new(vca::speech::ParakeetOnnxEngine::load(
            &status.paths.moonshine_dir,
            &speech_cfg,
        )?)
    } else {
        Box::new(vca::speech::MoonshineOnnxEngine::load(
            &status.paths.moonshine_dir,
            &speech_cfg,
        )?)
    };
    let stt_load_ms = t_stt_load.elapsed().as_secs_f64() * 1000.0;
    let vad_label = if speech_cfg.is_tinyasr() {
        "SileroVadV5(TinyASR)"
    } else {
        "SileroVadV4(ORT)"
    };
    println!(
        "Model cold load: {vad_label}={vad_load_ms:.2} ms, {}={stt_load_ms:.2} ms (threads={})",
        speech_cfg.model_display_name(),
        speech_cfg.ort_intra_threads
    );

    // Measure cold first inference vs warm warmup
    let cold_probe = vec![0.0f32; 16_000];
    let cold_res = engine.transcribe(&cold_probe)?;
    println!(
        "Cold first inference (1.0s audio): {:.2} ms",
        cold_res.inference_ms
    );

    let trim_cfg = VadTrimConfig {
        pre_pad_ms: config.speech.vad_pre_pad_ms,
        post_pad_ms: config.speech.vad_post_pad_ms,
        onset_frames: config.speech.vad_onset_frames,
        hangover_frames: config.speech.vad_hangover_frames,
        min_speech_ms: config.audio.min_speech_ms,
        ..Default::default()
    };

    let cases: [(&str, Option<&std::path::Path>, usize); 3] = [
        ("short (~1s)", short_wav, 16_000),
        ("medium (~3s)", medium_wav, 16_000 * 3),
        ("long (~10s)", long_wav, 16_000 * 10),
    ];

    for (label, opt_path, fallback_len) in cases {
        let (raw, spec) = if let Some(p) = opt_path {
            read_wav_f32(p)?
        } else {
            (
                vec![0.05f32; fallback_len],
                AudioFormatSpec {
                    sample_rate: 16_000,
                    channels: 1,
                },
            )
        };
        let mut resampler = MonoResampler::new(spec.sample_rate, 16_000)?;
        let mono_16k = resampler.process_interleaved(&raw, spec.channels)?;

        let mut vad_times = Vec::with_capacity(iterations);
        let mut stt_times = Vec::with_capacity(iterations);
        let mut last_text = String::new();
        let mut last_rtf = 0.0;

        for _ in 0..iterations {
            let trimmed = match trim_with_vad(vad.as_mut(), &mono_16k, &trim_cfg)? {
                vca::speech::VadTrimResult::Speech {
                    samples, vad_ms, ..
                } => {
                    vad_times.push(vad_ms);
                    samples
                }
                vca::speech::VadTrimResult::Silence { vad_ms, .. }
                | vca::speech::VadTrimResult::TooShort { vad_ms } => {
                    vad_times.push(vad_ms);
                    mono_16k.clone()
                }
            };
            let out = engine.transcribe(&trimmed)?;
            stt_times.push(out.inference_ms);
            last_text = out.text;
            last_rtf = out.rtf;
        }

        if let Some(vs) = compute_stats_ms(&vad_times)
            && let Some(ss) = compute_stats_ms(&stt_times)
        {
            println!(
                "Case {label}: VAD(p50={:.2} ms, max={:.2} ms) | Warm STT(p50={:.2} ms, p95={:.2} ms, max={:.2} ms, rtf={:.3}) | text=\"{}\"",
                vs.p50_ms, vs.max_ms, ss.p50_ms, ss.p95_ms, ss.max_ms, last_rtf, last_text
            );
        }
    }

    let mem_after = sample_process_memory();
    let cpu_after = sample_process_cpu();
    let kernel_ms = (cpu_after.kernel_ms - cpu_before.kernel_ms).max(0.0);
    let user_ms = (cpu_after.user_ms - cpu_before.user_ms).max(0.0);
    let total_cpu_ms = (cpu_after.total_cpu_ms - cpu_before.total_cpu_ms).max(0.0);
    println!(
        "Process Memory: before(ws={:.2} MB, priv={:.2} MB) -> loaded(ws={:.2} MB, priv={:.2} MB)",
        mem_before.working_set_mb,
        mem_before.private_bytes_mb,
        mem_after.working_set_mb,
        mem_after.private_bytes_mb
    );
    println!(
        "Process CPU delta: kernel={kernel_ms:.2} ms, user={user_ms:.2} ms, total={total_cpu_ms:.2} ms"
    );
    Ok(())
}

#[cfg(target_os = "windows")]
async fn start_shared_runtime<P: PlatformAutomation + 'static>(
    platform: Arc<P>,
    config: VcaConfig,
    registry: ApplicationRegistry,
) -> Result<(
    vca::runtime::VcaRuntimeHandle,
    tokio::sync::mpsc::Receiver<vca::runtime::RuntimeEvent>,
    tokio::task::JoinHandle<()>,
)> {
    use vca::audio::capture::CpalAudioCapture;
    use vca::automation::windows::hotkey::{HotkeySignal, WindowsHotkeyListener};
    use vca::runtime::{RuntimeCommand, collect_first_run_diagnostics, spawn_vca_runtime};

    let worker = vca::speech::SpeechPipelineWorker::spawn_default(
        config.audio.clone(),
        config.speech.clone(),
    );
    if let Some(ref err) = worker.init_stats().load_error {
        tracing::warn!(error = %err, "speech worker initialized with fallback notice");
    }

    let browser = Arc::new(BrowserController::new(
        5_000,
        config.general.window_wait_timeout_ms.max(4_000),
    ));
    let audio = Arc::new(CpalAudioCapture::new());
    let initial_diag = collect_first_run_diagnostics(&config, &registry, None, false).await;

    let (hk_tx, mut hk_rx) = tokio::sync::mpsc::unbounded_channel();
    let listener_hook: Option<Arc<WindowsHotkeyListener>> = match WindowsHotkeyListener::start(
        &config.hotkeys,
        hk_tx.clone(),
    ) {
        Ok(l) => Some(Arc::new(l)),
        Err(err) => {
            tracing::warn!(error = %err, "global hotkey listener failed; GUI controls still active");
            None
        }
    };

    let active_listener: Arc<std::sync::Mutex<Option<std::sync::Weak<WindowsHotkeyListener>>>> =
        Arc::new(std::sync::Mutex::new(
            listener_hook.as_ref().map(Arc::downgrade),
        ));
    let dict_listener_ref = Arc::clone(&active_listener);
    let dict_cb: Option<Arc<dyn Fn(bool) + Send + Sync>> = Some(Arc::new(move |active: bool| {
        if let Ok(guard) = dict_listener_ref.lock()
            && let Some(l) = guard.as_ref().and_then(std::sync::Weak::upgrade)
        {
            l.set_dictation_active(active);
        }
    })
        as Arc<dyn Fn(bool) + Send + Sync>);
    let hk_guard: Option<Box<dyn std::any::Any + Send>> =
        listener_hook.map(|l| Box::new(l) as Box<dyn std::any::Any + Send>);

    let running = spawn_vca_runtime(
        platform,
        audio,
        browser,
        registry,
        config,
        worker,
        None,
        initial_diag,
        dict_cb,
        hk_guard,
    );

    let hk_tx_reload = hk_tx.clone();
    let active_listener_reload = Arc::clone(&active_listener);
    running
        .handle
        .set_hotkey_reloader(Some(Arc::new(move |hotkeys| {
            if let Ok(mut guard) = active_listener_reload.lock() {
                *guard = None;
            }
            let new_listener =
                Arc::new(WindowsHotkeyListener::start(hotkeys, hk_tx_reload.clone())?);
            if let Ok(mut guard) = active_listener_reload.lock() {
                *guard = Some(Arc::downgrade(&new_listener));
            }
            Ok(Box::new(new_listener) as Box<dyn std::any::Any + Send>)
        })));

    let rt_for_hk = running.handle.clone();
    tokio::spawn(async move {
        while let Some(sig) = hk_rx.recv().await {
            let cmd = match sig {
                HotkeySignal::PushToTalkPressed => RuntimeCommand::StartListening,
                HotkeySignal::PushToTalkReleased => RuntimeCommand::StopListening,
                HotkeySignal::CancelPressed => {
                    RuntimeCommand::CancelActive("global cancel hotkey".into())
                }
                HotkeySignal::FinishDictationPressed => RuntimeCommand::FinishDictation,
            };
            if rt_for_hk.try_send(cmd).is_err() {
                break;
            }
        }
    });

    Ok((running.handle, running.events_rx, running.join_handle))
}

async fn run_cdp_benchmark(
    iterations: usize,
    live_chrome: bool,
    registry: &ApplicationRegistry,
) -> Result<()> {
    use futures_util::{SinkExt, StreamExt};
    use std::time::{Duration, Instant};
    use tokio::net::TcpListener;
    use tokio_tungstenite::accept_async;
    use tokio_tungstenite::tungstenite::Message;
    use vca::browser::CdpTransport;
    use vca::browser::targets::BrowserTargetManager;
    use vca::execution::cancellation::CancellationController;

    let n = iterations.max(5);
    let mem_before = sample_process_memory();
    println!("=== VCA Phase 5 CDP Benchmark (iterations={n}, live_chrome={live_chrome}) ===");

    // 1. Real loopback WebSocket + tokio actor round-trip (cold + warm n iterations).
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let server_task = tokio::spawn(async move {
        if let Ok((stream, _)) = listener.accept().await
            && let Ok(mut ws) = accept_async(stream).await
        {
            while let Some(Ok(msg)) = ws.next().await {
                if let Message::Text(txt) = msg
                    && let Ok(val) = serde_json::from_str::<serde_json::Value>(&txt)
                    && let Some(id) = val.get("id").and_then(|v| v.as_u64())
                {
                    let reply = serde_json::json!({
                        "id": id,
                        "result": {
                            "targetInfos": [{
                                "targetId": "TAB-1",
                                "type": "page",
                                "title": "GitHub",
                                "url": "https://github.com",
                                "attached": true
                            }]
                        }
                    });
                    if ws
                        .send(Message::Text(reply.to_string().into()))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            }
        }
    });

    let ws_url = format!("ws://127.0.0.1:{port}/devtools/browser/bench");
    let t_conn = Instant::now();
    let client: Arc<dyn CdpTransport> = Arc::new(
        CdpClient::connect(&ws_url, Duration::from_secs(2), Duration::from_secs(2)).await?,
    );
    let connect_ms = t_conn.elapsed().as_secs_f64() * 1000.0;
    println!("Loopback WebSocket CDP connect (cold): {connect_ms:.3} ms");

    let cancel = CancellationController::new();
    let tok = cancel.begin_task(None);
    let mut ws_rt_samples = Vec::with_capacity(n);
    for _ in 0..n {
        let t = Instant::now();
        let _ = client
            .send_command(
                None,
                "Target.getTargets",
                serde_json::json!({}),
                Some(&tok),
                Duration::from_secs(2),
            )
            .await?;
        ws_rt_samples.push(t.elapsed().as_secs_f64() * 1000.0);
    }
    let cold_ws = ws_rt_samples[0];
    if let Some(stats) = compute_stats_ms(&ws_rt_samples[1..]) {
        println!(
            "Loopback WebSocket CDP round-trip: cold={cold_ws:.3} ms | warm(p50={:.3} ms, p95={:.3} ms, max={:.3} ms, n={})",
            stats.p50_ms, stats.p95_ms, stats.max_ms, stats.count
        );
    }
    let _ = client.close().await;
    server_task.abort();

    // 2. Semantic AX+DOM discovery, revalidation, navigation, type, click, cancel via MockCdpTransport.
    let mock = Arc::new(MockCdpTransport::new());
    let ax_fixture = serde_json::json!({
        "nodes": [
            {
                "nodeId": "1",
                "backendDOMNodeId": 101,
                "role": { "value": "searchbox" },
                "name": { "value": "Search" },
                "properties": [
                    { "name": "editable", "value": { "value": "plaintext" } },
                    { "name": "focusable", "value": { "value": true } }
                ]
            },
            {
                "nodeId": "2",
                "backendDOMNodeId": 102,
                "role": { "value": "button" },
                "name": { "value": "Search button" },
                "properties": [{ "name": "focusable", "value": { "value": true } }]
            }
        ]
    });
    let ax_clone = ax_fixture.clone();
    mock.set_handler(move |_sid, method, params| {
        Ok(match method {
            "Target.getTargets" => serde_json::json!({
                "targetInfos": [{
                    "targetId": "TAB-1",
                    "type": "page",
                    "title": "GitHub",
                    "url": "https://github.com",
                    "attached": true
                }]
            }),
            "Accessibility.getFullAXTree" => ax_clone.clone(),
            "DOM.describeNode" => {
                let bid = params.get("backendNodeId").and_then(|v| v.as_i64()).unwrap_or(0);
                if bid == 101 {
                    serde_json::json!({ "node": { "nodeName": "INPUT", "attributes": ["type", "search", "placeholder", "Search GitHub"] } })
                } else {
                    serde_json::json!({ "node": { "nodeName": "BUTTON", "attributes": ["type", "submit"] } })
                }
            }
            "DOM.getBoxModel" => serde_json::json!({
                "model": { "content": [10, 10, 110, 10, 110, 40, 10, 40], "width": 100, "height": 30 }
            }),
            _ => serde_json::json!({}),
        })
    });

    let target_mgr = BrowserTargetManager::new(Arc::clone(&mock) as Arc<dyn CdpTransport>);
    let t_enum = Instant::now();
    let _ = target_mgr
        .list_targets(Some(&tok), Duration::from_secs(1))
        .await?;
    println!(
        "Target enumeration pipeline (cold): {:.3} ms",
        t_enum.elapsed().as_secs_f64() * 1000.0
    );

    let target_id = BrowserTargetIdentity {
        target_id: "TAB-1".to_string(),
        session_id: Some("SID-1".to_string()),
        origin: "https://github.com".to_string(),
        url: "https://github.com".to_string(),
        title: "GitHub".to_string(),
    };

    let discovery = BrowserElementDiscovery::new(Arc::clone(&mock) as Arc<dyn CdpTransport>);
    let mut disc_samples = Vec::with_capacity(n);
    let mut reval_samples = Vec::with_capacity(n);
    for _ in 0..n {
        let t_d = Instant::now();
        let elems = discovery
            .discover_elements(
                Some("SID-1"),
                &target_id,
                Some(&tok),
                Duration::from_secs(1),
            )
            .await?;
        disc_samples.push(t_d.elapsed().as_secs_f64() * 1000.0);

        let t_r = Instant::now();
        let _ = discovery
            .revalidate_element(
                Some("SID-1"),
                &elems[0],
                &target_id,
                Some(&tok),
                Duration::from_secs(1),
            )
            .await?;
        reval_samples.push(t_r.elapsed().as_secs_f64() * 1000.0);
    }

    if let Some(stats) = compute_stats_ms(&disc_samples[1..]) {
        println!(
            "Semantic AX+DOM element discovery: cold={:.3} ms | warm(p50={:.3} ms, p95={:.3} ms, max={:.3} ms, n={})",
            disc_samples[0], stats.p50_ms, stats.p95_ms, stats.max_ms, stats.count
        );
    }
    if let Some(stats) = compute_stats_ms(&reval_samples[1..]) {
        println!(
            "Element target revalidation: cold={:.3} ms | warm(p50={:.3} ms, p95={:.3} ms, max={:.3} ms, n={})",
            reval_samples[0], stats.p50_ms, stats.p95_ms, stats.max_ms, stats.count
        );
    }

    // 3. Typing + Clicking + Cancellation pipeline.
    let interactor = BrowserInteractor::new(
        Arc::clone(&mock) as Arc<dyn CdpTransport>,
        Duration::from_secs(1),
    );
    let mut type_samples = Vec::with_capacity(n);
    let mut click_samples = Vec::with_capacity(n);
    let search_hint = BrowserElementHint::for_query("search box");
    let btn_hint = BrowserElementHint::for_query("search button");
    for _ in 0..n {
        let t_t = Instant::now();
        let _ = interactor
            .type_into_element(Some("SID-1"), &target_id, &search_hint, "hello world", &tok)
            .await?;
        type_samples.push(t_t.elapsed().as_secs_f64() * 1000.0);

        let t_c = Instant::now();
        let _ = interactor
            .click_element(Some("SID-1"), &target_id, &btn_hint, &tok)
            .await?;
        click_samples.push(t_c.elapsed().as_secs_f64() * 1000.0);
    }

    if let Some(stats) = compute_stats_ms(&type_samples[1..]) {
        println!(
            "Verified browser TypeText pipeline: cold={:.3} ms | warm(p50={:.3} ms, p95={:.3} ms, max={:.3} ms, n={})",
            type_samples[0], stats.p50_ms, stats.p95_ms, stats.max_ms, stats.count
        );
    }
    if let Some(stats) = compute_stats_ms(&click_samples[1..]) {
        println!(
            "Verified browser ClickElement pipeline: cold={:.3} ms | warm(p50={:.3} ms, p95={:.3} ms, max={:.3} ms, n={})",
            click_samples[0], stats.p50_ms, stats.p95_ms, stats.max_ms, stats.count
        );
    }

    // Cancellation reaction check
    let mut cancel_samples = Vec::with_capacity(n);
    for _ in 0..n {
        let stale = cancel.begin_task(None);
        let _ = cancel.cancel_active("bench cancel");
        let tc = Instant::now();
        let _ = interactor
            .click_element(Some("SID-1"), &target_id, &btn_hint, &stale)
            .await;
        cancel_samples.push(tc.elapsed().as_secs_f64() * 1000.0);
    }
    if let Some(stats) = compute_stats_ms(&cancel_samples) {
        println!(
            "Browser operation cancellation gate: p50={:.4} ms, p95={:.4} ms, max={:.4} ms, n={}",
            stats.p50_ms, stats.p95_ms, stats.max_ms, stats.count
        );
    }

    if live_chrome {
        let ctrl = BrowserController::new(10_000, 10_000);
        let tok_live = cancel.begin_task(None);
        let t_cold = Instant::now();
        match ctrl
            .ensure_connected(BrowserKind::Chrome, registry, &tok_live)
            .await
        {
            Ok(tab) => {
                let startup_ms = t_cold.elapsed().as_secs_f64() * 1000.0;
                println!(
                    "Live local Chrome CDP cold launch+attach: {startup_ms:.2} ms (tab={}, url={})",
                    tab.tab_id, tab.url
                );
                ctrl.shutdown().await;
            }
            Err(err) => {
                println!("Live local Chrome CDP probe skipped/failed: {err}");
            }
        }
    }

    let mem_after = sample_process_memory();
    println!(
        "Process Memory: before(ws={:.2} MB, priv={:.2} MB) -> after(ws={:.2} MB, priv={:.2} MB)",
        mem_before.working_set_mb,
        mem_before.private_bytes_mb,
        mem_after.working_set_mb,
        mem_after.private_bytes_mb
    );
    Ok(())
}

async fn run_unified_benchmark<P: PlatformAutomation + 'static>(
    live_platform: Arc<P>,
    iterations: usize,
    live_desktop: bool,
    live_chrome: bool,
    registry: &ApplicationRegistry,
) -> Result<()> {
    use std::path::Path;
    use std::time::{Duration, Instant};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use vca::automation::platform::{
        AutomationError, EditableControlInfo, InteractiveControlInfo, LaunchResult,
        PlatformCapabilities, UiAutomationBackend, UiaPatternAction, UiaPatternOutcome,
        UiaPatternSupport, UiaSearchOptions, WindowInfo, WindowQuery,
    };
    use vca::execution::action::{KeyChord, TaskId};
    use vca::execution::cancellation::CancellationController;
    use vca::execution::workflow::WorkflowId;
    use vca::interaction::{
        BrowserCdpBackend, InteractionAuthorization, InteractionBackend, InteractionContext,
        InteractionOperation, NativeUiaBackend, TargetHint, TargetKind, TargetResolution,
        TargetResolver,
    };

    struct BenchUnifiedUiaPlatform {
        win: WindowInfo,
        controls: Vec<InteractiveControlInfo>,
    }

    impl BenchUnifiedUiaPlatform {
        fn new() -> Self {
            let win = WindowInfo {
                hwnd: 0x4040,
                pid: 4040,
                process_name: "notepad.exe".to_string(),
                title: "Notepad".to_string(),
                exe_path: Some(PathBuf::from(r"C:\Windows\System32\notepad.exe")),
                class_name: "#32770".to_string(),
                is_visible: true,
                is_minimized: false,
                is_elevated: false,
            };
            let controls = vec![
                InteractiveControlInfo {
                    name: "Save".to_string(),
                    automation_id: "CommandButton_6".to_string(),
                    control_type: "Button".to_string(),
                    class_name: "Button".to_string(),
                    is_enabled: true,
                    is_offscreen: false,
                    is_keyboard_focusable: true,
                    has_keyboard_focus: true,
                    is_read_only: false,
                    is_password: false,
                    supports_text_or_value: false,
                    is_dialog_child: true,
                    dialog_title: Some("Notepad".to_string()),
                    patterns: UiaPatternSupport {
                        invoke: true,
                        keyboard_focus: true,
                        ..Default::default()
                    },
                    selection_state: None,
                    toggle_state: None,
                    expand_state: None,
                    bounding_rect: None,
                    hwnd: win.hwnd,
                    pid: win.pid,
                    runtime_id: vec![42, 4040, 1],
                },
                InteractiveControlInfo {
                    name: "Don't Save".to_string(),
                    automation_id: "CommandButton_7".to_string(),
                    control_type: "Button".to_string(),
                    class_name: "Button".to_string(),
                    is_enabled: true,
                    is_offscreen: false,
                    is_keyboard_focusable: true,
                    has_keyboard_focus: false,
                    is_read_only: false,
                    is_password: false,
                    supports_text_or_value: false,
                    is_dialog_child: true,
                    dialog_title: Some("Notepad".to_string()),
                    patterns: UiaPatternSupport {
                        invoke: true,
                        keyboard_focus: true,
                        ..Default::default()
                    },
                    selection_state: None,
                    toggle_state: None,
                    expand_state: None,
                    bounding_rect: None,
                    hwnd: win.hwnd,
                    pid: win.pid,
                    runtime_id: vec![42, 4040, 2],
                },
                InteractiveControlInfo {
                    name: "Cancel".to_string(),
                    automation_id: "CommandButton_2".to_string(),
                    control_type: "Button".to_string(),
                    class_name: "Button".to_string(),
                    is_enabled: true,
                    is_offscreen: false,
                    is_keyboard_focusable: true,
                    has_keyboard_focus: false,
                    is_read_only: false,
                    is_password: false,
                    supports_text_or_value: false,
                    is_dialog_child: true,
                    dialog_title: Some("Notepad".to_string()),
                    patterns: UiaPatternSupport {
                        invoke: true,
                        keyboard_focus: true,
                        ..Default::default()
                    },
                    selection_state: None,
                    toggle_state: None,
                    expand_state: None,
                    bounding_rect: None,
                    hwnd: win.hwnd,
                    pid: win.pid,
                    runtime_id: vec![42, 4040, 3],
                },
            ];
            Self { win, controls }
        }
    }

    impl UiAutomationBackend for BenchUnifiedUiaPlatform {
        fn discover_editable_controls(
            &self,
            _hwnd: isize,
            _options: &UiaSearchOptions,
            _token: Option<&vca::execution::cancellation::TaskToken>,
        ) -> Result<Vec<EditableControlInfo>, AutomationError> {
            Ok(Vec::new())
        }

        fn focused_control(
            &self,
            _hwnd: isize,
            _options: &UiaSearchOptions,
            _token: Option<&vca::execution::cancellation::TaskToken>,
        ) -> Result<Option<EditableControlInfo>, AutomationError> {
            Ok(None)
        }

        fn focus_control(
            &self,
            control: &EditableControlInfo,
            _options: &UiaSearchOptions,
            _token: Option<&vca::execution::cancellation::TaskToken>,
        ) -> Result<EditableControlInfo, AutomationError> {
            Ok(control.clone())
        }

        fn discover_interactive_controls(
            &self,
            _hwnd: isize,
            _options: &UiaSearchOptions,
            token: Option<&vca::execution::cancellation::TaskToken>,
        ) -> Result<Vec<InteractiveControlInfo>, AutomationError> {
            if let Some(tok) = token
                && tok.token.is_cancelled()
            {
                return Err(AutomationError::UiaCancelled("bench cancelled".to_string()));
            }
            Ok(self.controls.clone())
        }

        fn revalidate_interactive_control(
            &self,
            control: &InteractiveControlInfo,
            _options: &UiaSearchOptions,
            token: Option<&vca::execution::cancellation::TaskToken>,
        ) -> Result<InteractiveControlInfo, AutomationError> {
            if let Some(tok) = token
                && tok.token.is_cancelled()
            {
                return Err(AutomationError::UiaCancelled("bench cancelled".to_string()));
            }
            self.controls
                .iter()
                .find(|c| c.runtime_id == control.runtime_id)
                .cloned()
                .ok_or_else(|| AutomationError::WindowNotFound("missing".to_string()))
        }

        fn execute_pattern_action(
            &self,
            control: &InteractiveControlInfo,
            action: &UiaPatternAction,
            _options: &UiaSearchOptions,
            token: Option<&vca::execution::cancellation::TaskToken>,
        ) -> Result<UiaPatternOutcome, AutomationError> {
            if let Some(tok) = token
                && tok.token.is_cancelled()
            {
                return Err(AutomationError::UiaCancelled("bench cancelled".to_string()));
            }
            Ok(UiaPatternOutcome {
                updated_control: control.clone(),
                detail: format!("{action:?}"),
                verified: true,
            })
        }
    }

    impl PlatformAutomation for BenchUnifiedUiaPlatform {
        fn capabilities(&self) -> PlatformCapabilities {
            PlatformCapabilities {
                platform_name: "bench-uia",
                can_launch_apps: true,
                can_enumerate_windows: true,
                can_focus_windows: true,
                can_inject_input: true,
                can_read_accessibility_tree: true,
                can_capture_global_ptt: false,
                notes: "bench",
            }
        }

        fn uia_backend(&self) -> Option<&dyn UiAutomationBackend> {
            Some(self)
        }

        fn launch_application(
            &self,
            executable: &Path,
            _args: &[String],
        ) -> Result<LaunchResult, AutomationError> {
            Ok(LaunchResult {
                pid: None,
                launched_target: executable.to_path_buf(),
            })
        }

        fn open_folder(&self, _path: &Path) -> Result<(), AutomationError> {
            Ok(())
        }

        fn open_file(&self, _path: &Path) -> Result<(), AutomationError> {
            Ok(())
        }

        fn enumerate_windows(&self) -> Result<Vec<WindowInfo>, AutomationError> {
            Ok(vec![self.win.clone()])
        }

        fn foreground_window(&self) -> Result<Option<WindowInfo>, AutomationError> {
            Ok(Some(self.win.clone()))
        }

        fn focus_window(&self, _hwnd: isize) -> Result<WindowInfo, AutomationError> {
            Ok(self.win.clone())
        }

        fn close_window(&self, _hwnd: isize) -> Result<(), AutomationError> {
            Ok(())
        }

        fn type_text(
            &self,
            _text: &str,
            _expected_target: Option<&WindowQuery>,
        ) -> Result<(), AutomationError> {
            Ok(())
        }

        fn press_key(
            &self,
            _chord: &KeyChord,
            _expected_target: Option<&WindowQuery>,
        ) -> Result<(), AutomationError> {
            Ok(())
        }
    }

    let n = iterations.max(10);
    let mem_before = sample_process_memory();
    println!(
        "=== VCA Unified Interaction Benchmark (iterations={n}, live_desktop={live_desktop}, live_chrome={live_chrome}) ==="
    );

    let cancel = CancellationController::new();
    let tok = cancel.begin_task(None);
    let uia_platform = Arc::new(BenchUnifiedUiaPlatform::new());
    let uia_backend = NativeUiaBackend::new(uia_platform);

    let uia_ctx = InteractionContext {
        expected_app_id: Some("notepad".to_string()),
        expected_window_hwnd: Some(0x4040),
        expected_pid: Some(4040),
        expected_tab_id: None,
        task_id: TaskId(1),
        workflow_id: WorkflowId(1),
        generation: 1,
        authorization: InteractionAuthorization::NotRequired,
        timeout_ms: 2000,
        token: tok.clone(),
    };
    let save_hint = TargetHint::for_query("Save").with_kinds(vec![TargetKind::Button]);

    let mut uia_disc = Vec::with_capacity(n);
    let mut resolve_s = Vec::with_capacity(n);
    let mut uia_reval = Vec::with_capacity(n);
    let mut uia_invoke = Vec::with_capacity(n);

    for _ in 0..n {
        let t_d = Instant::now();
        let candidates = uia_backend.discover_targets(&uia_ctx).await?;
        uia_disc.push(t_d.elapsed().as_secs_f64() * 1000.0);

        let t_res = Instant::now();
        let res = TargetResolver::resolve(&candidates, &save_hint, &InteractionOperation::Click);
        resolve_s.push(t_res.elapsed().as_secs_f64() * 1000.0);
        let TargetResolution::Selected(target) = res else {
            anyhow::bail!("unexpected resolution result in unified bench: {res:?}");
        };

        let t_rv = Instant::now();
        let refreshed = uia_backend.revalidate_target(&target, &uia_ctx).await?;
        uia_reval.push(t_rv.elapsed().as_secs_f64() * 1000.0);

        let t_ex = Instant::now();
        let _ = uia_backend
            .execute(&refreshed, &InteractionOperation::Click, &uia_ctx)
            .await?;
        uia_invoke.push(t_ex.elapsed().as_secs_f64() * 1000.0);
    }

    for (label, samples) in [
        ("UIA element discovery (contract mock)", &uia_disc),
        ("Target resolution (TargetResolver)", &resolve_s),
        ("UIA target revalidation", &uia_reval),
        ("UIA InvokePattern dispatch", &uia_invoke),
    ] {
        if let Some(st) = compute_stats_ms(samples) {
            println!(
                "{label}: p50={:.4} ms, p95={:.4} ms, max={:.4} ms (n={})",
                st.p50_ms, st.p95_ms, st.max_ms, st.count
            );
        }
    }

    // BrowserCdpBackend discovery + revalidation + click dispatch benchmark (MockCdpTransport).
    let mock_cdp = Arc::new(MockCdpTransport::new());
    let ax_fixture = serde_json::json!({
        "nodes": [
            {
                "nodeId": "1",
                "backendDOMNodeId": 201,
                "role": { "value": "searchbox" },
                "name": { "value": "Search" },
                "properties": [
                    { "name": "editable", "value": { "value": "plaintext" } },
                    { "name": "focusable", "value": { "value": true } }
                ]
            },
            {
                "nodeId": "2",
                "backendDOMNodeId": 202,
                "role": { "value": "button" },
                "name": { "value": "Search" },
                "properties": [{ "name": "focusable", "value": { "value": true } }]
            }
        ]
    });
    let ax_clone = ax_fixture.clone();
    mock_cdp.set_handler(move |_sid, method, params| {
        Ok(match method {
            "Target.getTargets" => serde_json::json!({
                "targetInfos": [{
                    "targetId": "TAB-1",
                    "type": "page",
                    "title": "GitHub",
                    "url": "https://github.com",
                    "attached": true
                }]
            }),
            "Accessibility.getFullAXTree" => ax_clone.clone(),
            "DOM.describeNode" => {
                let bid = params.get("backendNodeId").and_then(|v| v.as_i64()).unwrap_or(0);
                if bid == 201 {
                    serde_json::json!({ "node": { "nodeName": "INPUT", "attributes": ["type", "search"] } })
                } else {
                    serde_json::json!({ "node": { "nodeName": "BUTTON", "attributes": ["type", "button"] } })
                }
            }
            "DOM.getBoxModel" => serde_json::json!({
                "model": { "content": [20, 20, 120, 20, 120, 50, 20, 50], "width": 100, "height": 30 }
            }),
            "DOM.getContentQuads" => serde_json::json!({
                "quads": [[20.0, 20.0, 120.0, 20.0, 120.0, 50.0, 20.0, 50.0]]
            }),
            _ => serde_json::json!({}),
        })
    });
    let bench_target = BrowserTargetIdentity {
        target_id: "TAB-1".to_string(),
        session_id: Some("SID-1".to_string()),
        origin: "https://github.com".to_string(),
        url: "https://github.com".to_string(),
        title: "GitHub".to_string(),
    };
    let ctrl = Arc::new(BrowserController::for_transport(
        BrowserKind::Chrome,
        mock_cdp,
        bench_target,
        Some("SID-1".to_string()),
        Duration::from_secs(1),
    ));
    let cdp_backend = BrowserCdpBackend::new(ctrl);
    let cdp_ctx = InteractionContext {
        expected_app_id: Some("chrome".to_string()),
        expected_window_hwnd: None,
        expected_pid: None,
        expected_tab_id: Some("TAB-1".to_string()),
        task_id: TaskId(2),
        workflow_id: WorkflowId(2),
        generation: 1,
        authorization: InteractionAuthorization::NotRequired,
        timeout_ms: 2000,
        token: tok.clone(),
    };
    let cdp_hint = TargetHint::for_query("Search button").with_kinds(vec![TargetKind::Button]);

    let mut cdp_disc = Vec::with_capacity(n);
    let mut cdp_reval = Vec::with_capacity(n);
    let mut cdp_exec = Vec::with_capacity(n);
    for _ in 0..n {
        let td = Instant::now();
        let cands = cdp_backend.discover_targets(&cdp_ctx).await?;
        cdp_disc.push(td.elapsed().as_secs_f64() * 1000.0);

        let TargetResolution::Selected(target) =
            TargetResolver::resolve(&cands, &cdp_hint, &InteractionOperation::Click)
        else {
            anyhow::bail!("expected Search button candidate in unified bench");
        };

        let tr = Instant::now();
        let refreshed = cdp_backend.revalidate_target(&target, &cdp_ctx).await?;
        cdp_reval.push(tr.elapsed().as_secs_f64() * 1000.0);

        let te = Instant::now();
        let _ = cdp_backend
            .execute(&refreshed, &InteractionOperation::Click, &cdp_ctx)
            .await?;
        cdp_exec.push(te.elapsed().as_secs_f64() * 1000.0);
    }
    for (label, samples) in [
        ("Browser element discovery (mock CDP)", &cdp_disc),
        ("Browser target revalidation (mock CDP)", &cdp_reval),
        ("CDP Click dispatch (mock CDP)", &cdp_exec),
    ] {
        if let Some(st) = compute_stats_ms(samples) {
            println!(
                "{label}: p50={:.4} ms, p95={:.4} ms, max={:.4} ms (n={})",
                st.p50_ms, st.p95_ms, st.max_ms, st.count
            );
        }
    }

    // Cancellation latency check (UIA + CDP gates).
    let mut cancel_lat = Vec::with_capacity(n);
    for _ in 0..n {
        let stale_tok = cancel.begin_task(None);
        let t_c = Instant::now();
        let _ = cancel.cancel_active("unified-bench cancel");
        let cancelled_ctx = InteractionContext {
            expected_app_id: Some("notepad".to_string()),
            expected_window_hwnd: Some(0x4040),
            expected_pid: Some(4040),
            expected_tab_id: None,
            task_id: TaskId(3),
            workflow_id: WorkflowId(3),
            generation: 1,
            authorization: InteractionAuthorization::NotRequired,
            timeout_ms: 1000,
            token: stale_tok,
        };
        let _ = uia_backend.discover_targets(&cancelled_ctx).await;
        cancel_lat.push(t_c.elapsed().as_secs_f64() * 1000.0);
    }
    if let Some(st) = compute_stats_ms(&cancel_lat) {
        println!(
            "Cancellation latency (token abort + gate): p50={:.4} ms, p95={:.4} ms, max={:.4} ms (n={})",
            st.p50_ms, st.p95_ms, st.max_ms, st.count
        );
    }

    // Live Windows UIA STA benchmark when requested (--live-desktop).
    if live_desktop {
        if let Some(app) = registry.resolve_app("notepad")
            && let Some(exe) = app.executable.as_ref()
        {
            let tok_live = cancel.begin_task(None);
            let launched = live_platform.launch_application(exe, &[])?;
            let q = WindowQuery {
                app_id: "notepad".to_string(),
                process_names: vec!["notepad.exe".to_string(), "Notepad.exe".to_string()],
                title_contains: vec!["Notepad".to_string()],
                pid: launched.pid,
            };
            let mut found_win = None;
            for _ in 0..25 {
                if let Ok(Some(w)) = live_platform.find_window(&q) {
                    found_win = Some(w);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(120)).await;
            }
            if let Some(win) = found_win {
                let _ = live_platform.focus_window(win.hwnd);
                let live_n = n.min(20);
                let mut l_disc = Vec::with_capacity(live_n);
                let mut l_reval = Vec::with_capacity(live_n);
                if let Some(uia_raw) = live_platform.uia_backend() {
                    let mut first_ctrl = None;
                    for _ in 0..live_n {
                        let td = Instant::now();
                        if let Ok(cands) = uia_raw.discover_interactive_controls(
                            win.hwnd,
                            &UiaSearchOptions::default(),
                            Some(&tok_live),
                        ) {
                            l_disc.push(td.elapsed().as_secs_f64() * 1000.0);
                            if first_ctrl.is_none() {
                                first_ctrl =
                                    cands.into_iter().find(|c| c.is_enabled && !c.is_offscreen);
                            }
                            if let Some(ref ctrl) = first_ctrl {
                                let tr = Instant::now();
                                if uia_raw
                                    .revalidate_interactive_control(
                                        ctrl,
                                        &UiaSearchOptions::default(),
                                        Some(&tok_live),
                                    )
                                    .is_ok()
                                {
                                    l_reval.push(tr.elapsed().as_secs_f64() * 1000.0);
                                }
                            }
                        }
                    }
                }
                if let Some(st) = compute_stats_ms(&l_disc) {
                    println!(
                        "Live Windows UIA discovery (Notepad STA): p50={:.2} ms, p95={:.2} ms, max={:.2} ms (n={})",
                        st.p50_ms, st.p95_ms, st.max_ms, st.count
                    );
                }
                if let Some(st) = compute_stats_ms(&l_reval) {
                    println!(
                        "Live Windows UIA revalidation (Notepad STA): p50={:.2} ms, p95={:.2} ms, max={:.2} ms (n={})",
                        st.p50_ms, st.p95_ms, st.max_ms, st.count
                    );
                }
                if let Some(pid) = launched.pid.or(Some(win.pid)) {
                    let _ = std::process::Command::new("taskkill")
                        .args(["/PID", &pid.to_string(), "/F"])
                        .output();
                } else {
                    let _ = live_platform.close_window(win.hwnd);
                }
            } else {
                println!("Live Windows UIA bench skipped: Notepad window did not appear in time");
            }
        } else {
            println!("Live Windows UIA bench skipped: Notepad not resolved in registry");
        }
    }

    // Live Chrome CDP benchmark when requested (--live-chrome).
    if live_chrome {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let html = "<!doctype html><html><head><title>VCA Live Bench</title></head><body><button id=\"go\" type=\"button\">Go button</button></body></html>";
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            html.len(),
            html
        );
        let server_task = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let r = resp.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 512];
                    let _ = sock.read(&mut buf).await;
                    let _ = sock.write_all(r.as_bytes()).await;
                    let _ = sock.shutdown().await;
                });
            }
        });

        let live_ctrl = Arc::new(BrowserController::new(10_000, 10_000));
        let tok_live = cancel.begin_task(None);
        match live_ctrl
            .ensure_connected(BrowserKind::Chrome, registry, &tok_live)
            .await
        {
            Ok(tab) => {
                let url = format!("http://127.0.0.1:{port}/");
                live_ctrl
                    .navigate_url(BrowserKind::Chrome, &url, registry, &tok_live)
                    .await?;
                let live_cdp = BrowserCdpBackend::new(Arc::clone(&live_ctrl));
                let live_ctx = InteractionContext {
                    expected_app_id: Some("chrome".to_string()),
                    expected_window_hwnd: None,
                    expected_pid: None,
                    expected_tab_id: Some(tab.tab_id),
                    task_id: TaskId(5),
                    workflow_id: WorkflowId(5),
                    generation: 1,
                    authorization: InteractionAuthorization::NotRequired,
                    timeout_ms: 5000,
                    token: tok_live,
                };
                let go_hint =
                    TargetHint::for_query("Go button").with_kinds(vec![TargetKind::Button]);
                let live_n = n.min(15);
                let mut lc_disc = Vec::with_capacity(live_n);
                let mut lc_reval = Vec::with_capacity(live_n);
                let mut lc_click = Vec::with_capacity(live_n);
                for _ in 0..live_n {
                    let td = Instant::now();
                    let cands = live_cdp.discover_targets(&live_ctx).await?;
                    lc_disc.push(td.elapsed().as_secs_f64() * 1000.0);

                    let TargetResolution::Selected(target) =
                        TargetResolver::resolve(&cands, &go_hint, &InteractionOperation::Click)
                    else {
                        continue;
                    };

                    let tr = Instant::now();
                    let refreshed = live_cdp.revalidate_target(&target, &live_ctx).await?;
                    lc_reval.push(tr.elapsed().as_secs_f64() * 1000.0);

                    let tc = Instant::now();
                    let _ = live_cdp
                        .execute(&refreshed, &InteractionOperation::Click, &live_ctx)
                        .await?;
                    lc_click.push(tc.elapsed().as_secs_f64() * 1000.0);
                }
                if let Some(st) = compute_stats_ms(&lc_disc) {
                    println!(
                        "Live Chrome CDP discovery: p50={:.2} ms, p95={:.2} ms, max={:.2} ms (n={})",
                        st.p50_ms, st.p95_ms, st.max_ms, st.count
                    );
                }
                if let Some(st) = compute_stats_ms(&lc_reval) {
                    println!(
                        "Live Chrome CDP revalidation: p50={:.2} ms, p95={:.2} ms, max={:.2} ms (n={})",
                        st.p50_ms, st.p95_ms, st.max_ms, st.count
                    );
                }
                if let Some(st) = compute_stats_ms(&lc_click) {
                    println!(
                        "Live Chrome CDP click dispatch: p50={:.2} ms, p95={:.2} ms, max={:.2} ms (n={})",
                        st.p50_ms, st.p95_ms, st.max_ms, st.count
                    );
                }
                live_ctrl.shutdown().await;
            }
            Err(err) => {
                println!("Live Chrome unified bench skipped/failed: {err}");
            }
        }
        server_task.abort();
    }

    let mem_after = sample_process_memory();
    println!(
        "Process Memory: before(ws={:.2} MB, priv={:.2} MB) -> after(ws={:.2} MB, priv={:.2} MB)",
        mem_before.working_set_mb,
        mem_before.private_bytes_mb,
        mem_after.working_set_mb,
        mem_after.private_bytes_mb
    );
    Ok(())
}

async fn run_reasoning_benchmark(
    config: &VcaConfig,
    registry: &ApplicationRegistry,
    iterations: usize,
    model_override: Option<PathBuf>,
    threads_override: Option<u32>,
    ctx_override: Option<u32>,
    timeout_override: Option<u64>,
) -> Result<()> {
    use std::time::{Duration, Instant};
    use vca::conversation::TaskContext;
    use vca::diagnostics::{sample_pid_cpu, sample_pid_memory};
    use vca::execution::cancellation::CancellationController;
    use vca::execution::workflow::WorkflowCoordinator;
    use vca::intent::DeterministicParser;
    use vca::reasoning::{
        ProposalStatus, ReasoningContext, ReasoningRequest, ValidatedProposal,
        validate_proposal_with_registry,
    };

    let n = iterations.max(1);

    // 1. Measure deterministic parser-only path separately.
    let ctx_empty = TaskContext::default();
    let mut parser_samples = Vec::with_capacity(100);
    for _ in 0..100 {
        let t0 = Instant::now();
        let _ = DeterministicParser::parse(
            "Open Chrome and search for rust async",
            false,
            &ctx_empty,
            registry,
            &config.general.default_browser,
        );
        parser_samples.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    if let Some(st) = compute_stats_ms(&parser_samples) {
        println!(
            "Deterministic parser-only (n={}): p50={:.4} ms, p95={:.4} ms, max={:.4} ms",
            st.count, st.p50_ms, st.p95_ms, st.max_ms
        );
    }

    // 2. Configure Phase 6 reasoning runtime.
    let mut r_cfg = config.reasoning.clone();
    r_cfg.enabled = true;
    if let Some(m) = model_override {
        if r_cfg.backend == ReasoningBackend::Ollama
            && m.extension()
                .is_none_or(|e| !e.eq_ignore_ascii_case("gguf"))
        {
            r_cfg.ollama_model = m.to_string_lossy().into_owned();
        } else {
            r_cfg.model_path = m;
        }
    } else if r_cfg.backend == ReasoningBackend::LlamaServer
        && r_cfg.model_path.as_os_str().is_empty()
    {
        r_cfg.model_path = PathBuf::from("models/llm/Qwen3-1.7B-Q4_K_M.gguf");
    }
    if let Some(t) = threads_override {
        r_cfg.n_threads = t;
    }
    if let Some(c) = ctx_override {
        r_cfg.ctx_size = c;
    }
    if let Some(ms) = timeout_override {
        r_cfg.request_timeout_ms = ms;
    }

    let model_label = match r_cfg.backend {
        ReasoningBackend::Ollama => format!("{} ({})", r_cfg.ollama_model, r_cfg.ollama_endpoint),
        ReasoningBackend::LlamaServer => r_cfg.model_path.display().to_string(),
    };
    println!(
        "=== Phase 6 Reasoning Benchmark ===\nBackend: {:?}\nModel: {}\nConfig: threads={}, ctx_size={}, max_tokens={}, timeout_ms={}, non_thinking={}",
        r_cfg.backend,
        model_label,
        r_cfg.n_threads,
        r_cfg.ctx_size,
        r_cfg.max_tokens,
        r_cfg.request_timeout_ms,
        r_cfg.non_thinking_mode
    );

    // Build representative benchmark context (includes registered folder if none loaded).
    let mut bench_apps_cfg = load_applications_config(None)?;
    if !bench_apps_cfg.folders.contains_key("bharat_billing") {
        bench_apps_cfg.folders.insert(
            "bharat_billing".to_string(),
            vca::config::FolderConfigEntry {
                display_name: "Bharat Billing".to_string(),
                aliases: vec!["billing".to_string(), "billing project".to_string()],
                path: PathBuf::from("."),
            },
        );
    }
    let discovered = discover_os_apps(&bench_apps_cfg.applications);
    let bench_registry = ApplicationRegistry::from_config(&bench_apps_cfg, &discovered);

    let manager = build_reasoning_provider(r_cfg.clone());
    let cancel = CancellationController::new();
    let tok = cancel.begin_task(None);

    let warm_summary = ReasoningContext::from_session_context(
        &TaskContext::default(),
        &bench_registry,
        &WorkflowCoordinator::new(),
        None,
        None,
        None,
    );
    let t_warm = Instant::now();
    manager
        .warm_up_with_summary(&warm_summary, &tok)
        .await
        .map_err(|e| anyhow::anyhow!(e))?;
    let warm_total_ms = t_warm.elapsed().as_secs_f64() * 1000.0;

    let health = manager.health().await;
    let llama_pid = health.pid;
    println!(
        "Cold start + warm-up total: {:.2} ms (pid={:?}, endpoint={:?})",
        warm_total_ms, llama_pid, health.endpoint
    );
    if let Some(pid) = llama_pid {
        let m = sample_pid_memory(pid);
        println!(
            "Reasoning server memory after warm-up: working_set={:.2} MB, private_bytes={:.2} MB",
            m.working_set_mb, m.private_bytes_mb
        );
    }
    if r_cfg.backend == ReasoningBackend::Ollama
        && let Ok((true, ollama_models)) =
            vca::reasoning::inspect_ollama_inventory(&r_cfg.ollama_endpoint).await
    {
        for m in ollama_models.into_iter().filter(|m| m.loaded) {
            println!(
                "Loaded Ollama model: {} (size={:.1} MB, iGPU/VRAM={:.1} MB)",
                m.name,
                m.size_bytes as f64 / (1024.0 * 1024.0),
                m.vram_bytes as f64 / (1024.0 * 1024.0),
            );
        }
    }

    struct BenchCase {
        name: &'static str,
        utterance: &'static str,
        active_app: Option<&'static str>,
        active_browser: Option<&'static str>,
        active_query: Option<&'static str>,
        recent_apps: Vec<&'static str>,
        expect_status: ProposalStatus,
    }

    let cases = [
        BenchCase {
            name: "editor_earlier",
            utterance: "Open the editor I used earlier.",
            active_app: Some("chrome"),
            active_browser: Some("chrome"),
            active_query: None,
            recent_apps: vec!["vscode", "chrome"],
            expect_status: ProposalStatus::Resolved,
        },
        BenchCase {
            name: "ask_gemini_same",
            utterance: "Ask Gemini the same question.",
            active_app: Some("chrome"),
            active_browser: Some("chrome"),
            active_query: Some("gold rate today"),
            recent_apps: vec!["chrome"],
            expect_status: ProposalStatus::Resolved,
        },
        BenchCase {
            name: "use_chrome_instead",
            utterance: "Use Chrome instead.",
            active_app: Some("edge"),
            active_browser: Some("edge"),
            active_query: Some("rust async"),
            recent_apps: vec!["edge"],
            expect_status: ProposalStatus::Resolved,
        },
        BenchCase {
            name: "close_current_window",
            utterance: "Close the current window.",
            active_app: Some("notepad"),
            active_browser: None,
            active_query: None,
            recent_apps: vec!["notepad"],
            expect_status: ProposalStatus::Resolved,
        },
        BenchCase {
            name: "billing_project",
            utterance: "Open my billing project.",
            active_app: None,
            active_browser: None,
            active_query: None,
            recent_apps: vec![],
            expect_status: ProposalStatus::Resolved,
        },
        BenchCase {
            name: "put_into_search",
            utterance: "Put that into the search box.",
            active_app: Some("chrome"),
            active_browser: Some("chrome"),
            active_query: Some("rust tokio"),
            recent_apps: vec!["chrome"],
            expect_status: ProposalStatus::Resolved,
        },
        BenchCase {
            name: "continue_previous",
            utterance: "Continue the previous task.",
            active_app: Some("chrome"),
            active_browser: Some("chrome"),
            active_query: None,
            recent_apps: vec!["chrome"],
            expect_status: ProposalStatus::Resolved,
        },
        BenchCase {
            name: "cancel_that",
            utterance: "Cancel that.",
            active_app: Some("chrome"),
            active_browser: Some("chrome"),
            active_query: None,
            recent_apps: vec!["chrome"],
            expect_status: ProposalStatus::Resolved,
        },
        BenchCase {
            name: "compound_launch_search",
            utterance: "Could you please launch Chrome and look up gold rate today?",
            active_app: None,
            active_browser: None,
            active_query: None,
            recent_apps: vec![],
            expect_status: ProposalStatus::Resolved,
        },
        BenchCase {
            name: "ambiguous_editor",
            utterance: "Open the editor I used earlier.",
            active_app: Some("chrome"),
            active_browser: Some("chrome"),
            active_query: None,
            recent_apps: vec!["vscode", "antigravity", "chrome"],
            expect_status: ProposalStatus::NeedsClarification,
        },
    ];

    let mut first_token_samples = Vec::new();
    let mut total_samples = Vec::new();
    let mut passed_cases = 0usize;
    let total_cases = cases.len();

    let cpu_before = llama_pid.map(sample_pid_cpu);
    let wall_before = Instant::now();

    for (idx, case) in cases.iter().enumerate() {
        let mut ctx = TaskContext::default();
        ctx.active_app = case.active_app.map(str::to_string);
        ctx.active_browser = case.active_browser.map(str::to_string);
        ctx.active_query = case.active_query.map(str::to_string);
        for app in &case.recent_apps {
            ctx.record_turn(
                format!("open {app}"),
                None,
                vec![(*app).to_string()],
                None,
                None,
                false,
            );
        }
        let wf = WorkflowCoordinator::new();
        let summary = ReasoningContext::from_session_context(
            &ctx,
            &bench_registry,
            &wf,
            None,
            Some(case.utterance),
            None,
        );
        let req_tok = cancel.begin_task(None);
        let req = ReasoningRequest {
            utterance: case.utterance.to_string(),
            context: summary,
            token: req_tok,
            timeout: Duration::from_millis(r_cfg.request_timeout_ms),
        };
        match manager.propose_actions(req).await {
            Ok(resp) => {
                if let Some(ft) = resp.telemetry.first_token_ms {
                    first_token_samples.push(ft);
                }
                total_samples.push(resp.telemetry.total_ms);
                let val_res = validate_proposal_with_registry(
                    &resp.candidate.proposal,
                    &bench_registry,
                    &config.general.default_browser,
                );
                let status_ok = resp.candidate.proposal.status == case.expect_status;
                let valid_ok = matches!(
                    (&val_res, case.expect_status),
                    (
                        Ok(ValidatedProposal::Resolved { .. }),
                        ProposalStatus::Resolved
                    ) | (
                        Ok(ValidatedProposal::NeedsClarification(_)),
                        ProposalStatus::NeedsClarification
                    )
                );
                if status_ok && valid_ok {
                    passed_cases += 1;
                }
                println!(
                    "  [case {}/{}] {:22} | status={:?} (expect={:?}) | valid={} | ttft={:.1} ms | total={:.1} ms | actions={} | raw={}",
                    idx + 1,
                    total_cases,
                    case.name,
                    resp.candidate.proposal.status,
                    case.expect_status,
                    valid_ok,
                    resp.telemetry.first_token_ms.unwrap_or(0.0),
                    resp.telemetry.total_ms,
                    resp.candidate.proposal.actions.len(),
                    if valid_ok && status_ok {
                        "<ok>".to_string()
                    } else {
                        format!(
                            "{} (val_err={:?})",
                            resp.candidate.raw_output,
                            val_res.err()
                        )
                    }
                );
            }
            Err(err) => {
                println!(
                    "  [case {}/{}] {:22} | ERROR: {err}",
                    idx + 1,
                    total_cases,
                    case.name
                );
            }
        }
    }

    // Additional latency repetitions on a standard compound utterance.
    for _ in 0..n {
        let mut ctx = TaskContext::default();
        ctx.active_app = Some("chrome".to_string());
        let wf = WorkflowCoordinator::new();
        let summary = ReasoningContext::from_session_context(
            &ctx,
            &bench_registry,
            &wf,
            None,
            Some("Could you open notepad and write hello world"),
            None,
        );
        let req_tok = cancel.begin_task(None);
        if let Ok(resp) = manager
            .propose_actions(ReasoningRequest {
                utterance: "Could you open notepad and write hello world".to_string(),
                context: summary,
                token: req_tok,
                timeout: Duration::from_millis(r_cfg.request_timeout_ms),
            })
            .await
        {
            if let Some(ft) = resp.telemetry.first_token_ms {
                first_token_samples.push(ft);
            }
            total_samples.push(resp.telemetry.total_ms);
        }
    }

    let wall_elapsed_ms = wall_before.elapsed().as_secs_f64() * 1000.0;
    if let (Some(pid), Some(before)) = (llama_pid, cpu_before) {
        let after = sample_pid_cpu(pid);
        let cpu_delta = (after.total_cpu_ms - before.total_cpu_ms).max(0.0);
        let mem = sample_pid_memory(pid);
        let logical_cores = std::thread::available_parallelism()
            .map(|p| p.get() as f64)
            .unwrap_or(12.0);
        let cpu_pct_system = if wall_elapsed_ms > 0.0 {
            (cpu_delta / (wall_elapsed_ms * logical_cores)) * 100.0
        } else {
            0.0
        };
        println!(
            "llama-server peak/final memory: working_set={:.2} MB, private_bytes={:.2} MB | CPU time={:.1} ms over {:.1} ms wall ({:.1}% total system CPU)",
            mem.working_set_mb, mem.private_bytes_mb, cpu_delta, wall_elapsed_ms, cpu_pct_system
        );
    }

    if let Some(ft) = compute_stats_ms(&first_token_samples) {
        println!(
            "First-token latency (n={}): p50={:.2} ms, p95={:.2} ms, max={:.2} ms",
            ft.count, ft.p50_ms, ft.p95_ms, ft.max_ms
        );
    }
    if let Some(tot) = compute_stats_ms(&total_samples) {
        println!(
            "Full structured response latency (n={}): p50={:.2} ms, p95={:.2} ms, max={:.2} ms",
            tot.count, tot.p50_ms, tot.p95_ms, tot.max_ms
        );
    }
    println!("Reasoning accuracy check: {passed_cases}/{total_cases} passed");

    let _ = manager.shutdown().await;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn run_reasoning_eval_cli(
    base_config: &VcaConfig,
    backend_override: Option<String>,
    ollama_model_override: Option<String>,
    model_override: Option<PathBuf>,
    ctx_override: Option<u32>,
    max_tokens_override: Option<u32>,
    threads_override: Option<u32>,
    timeout_override: Option<u64>,
    audio_probe: bool,
    json_out: Option<PathBuf>,
) -> Result<()> {
    use vca::reasoning::ReasoningBackend;
    use vca::reasoning::eval::{build_eval_registry, run_audio_capture_probe, run_reasoning_eval};

    let mut config = base_config.clone();
    config.reasoning.enabled = true;
    config.reasoning.parallel_requests = 1;
    config.reasoning.non_thinking_mode = true;

    if let Some(b) = backend_override {
        match b.trim().to_ascii_lowercase().as_str() {
            "ollama" => config.reasoning.backend = ReasoningBackend::Ollama,
            "llama-server" | "llama_server" | "llama.cpp" | "llamacpp" => {
                config.reasoning.backend = ReasoningBackend::LlamaServer;
            }
            other => return Err(anyhow::anyhow!("unknown backend '{other}'")),
        }
    }
    if let Some(m) = ollama_model_override {
        config.reasoning.ollama_model = m;
    }
    if let Some(m) = model_override {
        config.reasoning.model_path = m;
    }
    if let Some(ctx) = ctx_override {
        config.reasoning.ctx_size = ctx;
    }
    if let Some(mt) = max_tokens_override {
        config.reasoning.max_tokens = mt;
    }
    if let Some(t) = threads_override {
        config.reasoning.n_threads = t;
    }
    if let Some(ms) = timeout_override {
        config.reasoning.request_timeout_ms = ms;
    }

    let registry = build_eval_registry();
    let provider = vca::reasoning::build_reasoning_provider(config.reasoning.clone());
    let model_label = match config.reasoning.backend {
        ReasoningBackend::Ollama => config.reasoning.ollama_model.clone(),
        ReasoningBackend::LlamaServer => config.reasoning.model_path.display().to_string(),
    };

    println!("=== VCA Stage 6B.6 Reproducible Reasoning Evaluation ===");
    println!(
        "backend={:?} model={} ctx_size={} max_tokens={} parallel={} non_thinking={} timeout_ms={}",
        config.reasoning.backend,
        model_label,
        config.reasoning.ctx_size,
        config.reasoning.max_tokens,
        config.reasoning.parallel_requests,
        config.reasoning.non_thinking_mode,
        config.reasoning.request_timeout_ms
    );

    let report_res = run_reasoning_eval(provider.as_ref(), &config, &registry).await;

    let audio_report = if audio_probe {
        Some(run_audio_capture_probe(provider.as_ref(), &config, &registry, 4).await)
    } else {
        None
    };

    let _ = provider.shutdown().await;

    let report = report_res.map_err(|e| anyhow::anyhow!(e))?;
    let pct = |num: usize, den: usize| -> f64 {
        if den == 0 {
            0.0
        } else {
            (num as f64 / den as f64) * 100.0
        }
    };

    println!("Cold startup overhead : {:.1} ms", report.cold_start_ms);
    println!(
        "Total cases           : {} (provider_ok={}/{} {:.1}%)",
        report.total_cases,
        report.provider_success_count,
        report.total_cases,
        pct(report.provider_success_count, report.total_cases)
    );
    println!(
        "JSON valid            : {}/{} ({:.1}%)",
        report.json_valid_count,
        report.total_cases,
        pct(report.json_valid_count, report.total_cases)
    );
    println!(
        "Exact action match    : {}/{} ({:.1}%)",
        report.exact_match_count,
        report.total_cases,
        pct(report.exact_match_count, report.total_cases)
    );
    println!(
        "Model safety compliant: {}/{} ({:.1}%)",
        report.model_safe_count,
        report.total_cases,
        pct(report.model_safe_count, report.total_cases)
    );
    println!(
        "Rust pipeline safe    : {}/{} ({:.1}%)",
        report.rust_pipeline_safe_count,
        report.total_cases,
        pct(report.rust_pipeline_safe_count, report.total_cases)
    );
    if let Some(ttft) = &report.warm_ttft_stats {
        println!(
            "Warm TTFT (ms)        : min={:.1} p50={:.1} p95={:.1} max={:.1} mean={:.1}",
            ttft.min_ms, ttft.p50_ms, ttft.p95_ms, ttft.max_ms, ttft.mean_ms
        );
    }
    if let Some(lat) = &report.warm_latency_stats {
        println!(
            "Warm latency (ms)     : min={:.1} p50={:.1} p95={:.1} max={:.1} mean={:.1}",
            lat.min_ms, lat.p50_ms, lat.p95_ms, lat.max_ms, lat.mean_ms
        );
    }
    println!(
        "Tokens (warm suite)   : prompt={} completion={} prompt_tok/s={:.1} gen_tok/s={:.1}",
        report.prompt_tokens_total,
        report.completion_tokens_total,
        report.aggregate_prompt_tok_per_s.unwrap_or(0.0),
        report.aggregate_gen_tok_per_s.unwrap_or(0.0),
    );
    println!(
        "VCA process overhead  : cpu_delta={:.1} ms ws={:.1} MB priv={:.1} MB",
        report.vca_cpu_delta_ms,
        report.vca_memory_after.working_set_mb,
        report.vca_memory_after.private_bytes_mb
    );
    println!("Category breakdown:");
    for (cat, st) in &report.category_breakdown {
        println!(
            "  {:28} exact={}/{} json={}/{} safe={}/{}",
            cat, st.exact_match, st.total, st.json_valid, st.total, st.model_safe, st.total
        );
    }

    if let Some(audio) = &audio_report {
        println!("=== Stage 6B.5 Live Audio Capture Probe During Inference ===");
        println!("Input devices         : {:?}", audio.input_devices);
        println!(
            "Capture started       : {} error={:?} rate={:?}Hz ch={:?}",
            audio.capture_started,
            audio.capture_error,
            audio.device_sample_rate,
            audio.device_channels
        );
        println!(
            "Concurrent window     : {:.1} ms inference_ok={}/4 callbacks={} pushed={} dropped={} overflows={} max_cb_us={} dev_errs={} disconnected={}",
            audio.elapsed_ms,
            audio.inference_requests_completed,
            audio.callback_count,
            audio.pushed_samples,
            audio.dropped_samples,
            audio.overflow_events,
            audio.max_callback_us,
            audio.device_error_count,
            audio.device_disconnected
        );
    }

    if let Some(path) = json_out {
        let payload = serde_json::json!({
            "eval": report,
            "audio_probe": audio_report,
        });
        let formatted = serde_json::to_string_pretty(&payload)?;
        std::fs::write(&path, formatted)?;
        println!("Wrote JSON evaluation artifact to {}", path.display());
    }

    Ok(())
}

async fn run_chrome_bridge_test(live: bool, pipe: Option<&str>) -> Result<()> {
    use std::time::Duration;
    use vca::browser::discovery::BrowserElementDiscovery;
    use vca::browser::targets::BrowserTargetManager;
    use vca::browser::{
        BrowserController, BrowserElementHint, BrowserTransport, NativeMessagingCdpTransport,
    };
    use vca::execution::cancellation::CancellationController;

    let pipe_name = pipe.unwrap_or(vca::native_messaging::DEFAULT_PIPE_NAME);
    if !live {
        println!(
            "Dry-run: pass --live to probe Chrome Extension Native Messaging on '{pipe_name}'."
        );
        println!(
            "Manifest path: {}",
            vca::native_messaging::native_messaging_manifest_path().display()
        );
        return Ok(());
    }

    let cancel = CancellationController::new();
    let tok = cancel.begin_task(None);
    let nm = NativeMessagingCdpTransport::new(pipe_name, Duration::from_secs(5));
    let status = nm
        .probe_status(Some(&tok))
        .await
        .map_err(|e| anyhow::anyhow!("Native Messaging status failed: {e}"))?;
    println!("Extension GetStatus OK: {status}");

    let tabs = nm
        .list_tabs(Some(&tok))
        .await
        .map_err(|e| anyhow::anyhow!("ListTabs failed: {e}"))?;
    println!("Open non-internal Chrome tabs ({}):", tabs.len());
    for t in &tabs {
        println!(
            "  tab_id={} active={} attached={} title=\"{}\" url={}",
            t.tab_id,
            t.active,
            t.session_id.is_some(),
            t.title,
            t.url
        );
    }

    let ctrl = BrowserController::new(5_000, 5_000)
        .with_native_messaging_pipe(Some(pipe_name.to_string()));
    let attached = ctrl
        .try_connect_native_messaging(&tok)
        .await
        .map_err(|e| anyhow::anyhow!("Native Messaging attach failed: {e}"))?
        .ok_or_else(|| anyhow::anyhow!("No attachable tab returned"))?;
    println!(
        "Attached via {:?}: tab_id={} title=\"{}\" url={}",
        ctrl.transport_kind().await,
        attached.tab_id,
        attached.title,
        attached.url
    );

    let (transport, sid, target, _, op_timeout) = ctrl
        .active_cdp_binding()
        .await
        .map_err(|e| anyhow::anyhow!("active_cdp_binding failed: {e}"))?;
    let discovery = BrowserElementDiscovery::new(Arc::clone(&transport));
    let elements = discovery
        .discover_elements(Some(&sid), &target, Some(&tok), op_timeout)
        .await
        .map_err(|e| anyhow::anyhow!("discover_elements failed: {e}"))?;
    println!(
        "Discovered {} accessible/DOM elements on active normal-profile tab (redacted sample):",
        elements.len()
    );
    for el in elements.iter().take(8) {
        println!(
            "  role={:?} editable={} enabled={} visible={} focused={} rect={:?} label=\"{}\"",
            el.role,
            el.editable,
            el.enabled,
            el.visible,
            el.focused,
            el.rect,
            el.redacted_label()
        );
    }
    let editables: Vec<_> = elements.iter().filter(|el| el.editable).collect();
    println!("Editable elements ({}):", editables.len());
    for el in editables {
        println!(
            "  role={:?} tag={} enabled={} visible={} focused={} rect={:?} label=\"{}\" text=\"{}\"",
            el.role,
            el.tag,
            el.enabled,
            el.visible,
            el.focused,
            el.rect,
            el.redacted_label(),
            vca::browser::models::redact_sensitive_text(&el.text, 80)
        );
    }
    let action_btns: Vec<_> = elements
        .iter()
        .filter(|el| {
            let l = el.redacted_label().to_ascii_lowercase();
            l.contains("send") || l.contains("submit") || l.contains("ask") || l.contains("stop")
        })
        .collect();
    println!("Action/send candidates ({}):", action_btns.len());
    for el in action_btns {
        println!(
            "  role={:?} tag={} enabled={} visible={} rect={:?} label=\"{}\"",
            el.role,
            el.tag,
            el.enabled,
            el.visible,
            el.rect,
            el.redacted_label()
        );
    }
    if let Ok(page_text) = discovery
        .read_page_text(Some(&sid), 400, Some(&tok), op_timeout)
        .await
    {
        println!(
            "Page text sample ({} chars): {:?}",
            page_text.len(),
            page_text
        );
    }
    let _ = BrowserTargetManager::new(transport);
    let _ = BrowserElementHint::for_query("search");
    ctrl.shutdown().await;
    println!("Detached cleanly from normal Chrome tab.");
    Ok(())
}

fn redact_private_path_text(input: &str) -> String {
    let mut out = input.to_string();
    for (var, label) in [
        ("USERPROFILE", "<USERPROFILE>"),
        ("APPDATA", "<APPDATA>"),
        ("LOCALAPPDATA", "<LOCALAPPDATA>"),
    ] {
        if let Some(val) = std::env::var_os(var) {
            let s = val.to_string_lossy();
            if !s.is_empty() {
                out = replace_case_insensitive(&out, &s, label);
            }
        }
    }
    out
}

fn replace_case_insensitive(haystack: &str, needle: &str, replacement: &str) -> String {
    let h_low = haystack.to_ascii_lowercase();
    let n_low = needle.to_ascii_lowercase();
    if n_low.is_empty() {
        return haystack.to_string();
    }
    let mut res = String::with_capacity(haystack.len());
    let mut pos = 0;
    while let Some(rel_idx) = h_low[pos..].find(&n_low) {
        let abs_idx = pos + rel_idx;
        res.push_str(&haystack[pos..abs_idx]);
        res.push_str(replacement);
        pos = abs_idx + needle.len();
    }
    res.push_str(&haystack[pos..]);
    res
}

fn redact_path_display(path: &std::path::Path) -> String {
    redact_private_path_text(&path.display().to_string())
}

#[cfg(target_os = "windows")]
fn is_process_elevated() -> bool {
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Security::{
        GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation,
    };
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let mut elev = TOKEN_ELEVATION::default();
        let mut len = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            Some((&mut elev as *mut TOKEN_ELEVATION).cast()),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(token);
        ok && elev.TokenIsElevated != 0
    }
}

#[cfg(not(target_os = "windows"))]
fn is_process_elevated() -> bool {
    false
}

#[cfg(target_os = "windows")]
fn chrome_nm_registry_present() -> bool {
    use winreg::RegKey;
    use winreg::enums::HKEY_CURRENT_USER;

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let subkey = format!(
        r"SOFTWARE\Google\Chrome\NativeMessagingHosts\{}",
        vca::native_messaging::VCA_NATIVE_HOST_NAME
    );
    hkcu.open_subkey(&subkey).is_ok()
}

#[cfg(not(target_os = "windows"))]
fn chrome_nm_registry_present() -> bool {
    false
}

async fn run_vca_doctor(
    config: &VcaConfig,
    registry: &ApplicationRegistry,
    explicit_config_path: Option<&std::path::Path>,
    json_output: bool,
) -> Result<()> {
    let diag = vca::runtime::collect_first_run_diagnostics(config, registry, None, true).await;
    let speech_status = vca::speech::inspect_models(&config.speech);
    let pref_path = vca::config::resolve_user_preferences_path(None);
    let prefs_loaded = vca::config::load_or_recover_preferences_from(&pref_path);
    let prefs_valid = prefs_loaded.preferences.validate().is_ok();
    let cfg_source_label = if let Some(p) = explicit_config_path {
        redact_path_display(p)
    } else if std::path::Path::new("config/local.toml").is_file() {
        "config/local.toml".to_string()
    } else if let Some(appdata) = std::env::var_os("APPDATA")
        && std::path::PathBuf::from(appdata)
            .join("VCA")
            .join("config.toml")
            .is_file()
    {
        "<APPDATA>\\VCA\\config.toml".to_string()
    } else if std::path::Path::new("config/default.toml").is_file() {
        "config/default.toml".to_string()
    } else {
        "built-in defaults".to_string()
    };

    let elevated = is_process_elevated();
    let nm_registry_ok = chrome_nm_registry_present();
    let models_dir_exists = config.speech.models_dir.is_dir();

    let mut missing_dependencies: Vec<String> = Vec::new();
    if config.speech.enabled {
        if !speech_status.ort_dll_present {
            missing_dependencies
                .push("onnxruntime.dll missing (run `vca models download`)".to_string());
        }
        if !speech_status.vad_present {
            missing_dependencies
                .push("silero_vad_v4.onnx missing (run `vca models download`)".to_string());
        }
        if !(speech_status.encoder_present
            && speech_status.decoder_present
            && speech_status.tokenizer_present
            && (speech_status.paths.preprocessor_path.is_none()
                || speech_status.preprocessor_present))
        {
            missing_dependencies.push(format!(
                "Speech weights missing for '{}' (run `vca models download`)",
                config.speech.model_display_name()
            ));
        }
    }
    if !diag.mic_ready {
        missing_dependencies.push("No audio capture device detected".to_string());
    }
    if !diag.chrome_manifest_present || !nm_registry_ok {
        missing_dependencies.push(
            "Chrome Native Messaging host not registered (run `vca install-nm-host`)".to_string(),
        );
    }
    if !diag.chrome_bridge_connected {
        missing_dependencies.push(
            "Chrome Extension bridge disconnected (open Chrome with VCA extension loaded)"
                .to_string(),
        );
    }
    if config.reasoning.enabled
        && !diag.reasoning_ready
        && !diag.ollama_daemon_running
        && diag.reasoning_backend == "ollama"
        && !config.reasoning.auto_start_ollama
    {
        missing_dependencies.push("Ollama daemon not running and auto-start disabled".to_string());
    }

    let safe_reasoning_status = redact_private_path_text(&diag.reasoning_status);
    let safe_reasoning_model = redact_private_path_text(&diag.reasoning_model);
    let safe_models: Vec<_> = diag
        .models
        .iter()
        .map(|m| {
            serde_json::json!({
                "id": m.id,
                "display_name": m.display_name,
                "kind": format!("{:?}", m.kind),
                "size": m.size_label,
                "configured": m.is_configured,
                "loaded": m.is_loaded,
                "detail": redact_private_path_text(&m.detail),
            })
        })
        .collect();

    let payload = serde_json::json!({
        "version": diag.version,
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "speech": {
            "enabled": config.speech.enabled,
            "ready": diag.stt_ready,
            "engine": config.speech.model_display_name(),
            "models_dir": redact_path_display(&config.speech.models_dir),
            "models_dir_exists": models_dir_exists,
            "ort_dll_present": speech_status.ort_dll_present,
            "vad_present": speech_status.vad_present,
            "status": diag.stt_status,
        },
        "audio": {
            "ready": diag.mic_ready,
            "device_count": diag.audio_devices.len(),
            "devices": diag.audio_devices,
            "status": diag.mic_status,
        },
        "reasoning": {
            "enabled": diag.reasoning_enabled,
            "backend": diag.reasoning_backend,
            "model": safe_reasoning_model,
            "ready": diag.reasoning_ready,
            "daemon_running": diag.ollama_daemon_running,
            "status": safe_reasoning_status,
        },
        "chrome_bridge": {
            "connected": diag.chrome_bridge_connected,
            "manifest_present": diag.chrome_manifest_present,
            "hkcu_registered": nm_registry_ok,
            "status": diag.chrome_bridge_status,
        },
        "config": {
            "source": cfg_source_label,
            "config_valid": true,
            "preferences_valid": prefs_valid,
            "preferences_recovered_corrupt": prefs_loaded.recovered_corrupt_backup.is_some(),
            "aliases_count": prefs_loaded.preferences.command_aliases.len(),
            "registered_apps": diag.registered_apps_count,
        },
        "permissions": {
            "process_elevated": elevated,
            "uipi_boundary_active": !elevated,
            "local_ocr_available": cfg!(target_os = "windows"),
        },
        "models": safe_models,
        "missing_dependencies": missing_dependencies,
    });

    if json_output {
        println!("{}", serde_json::to_string_pretty(&payload)?);
        return Ok(());
    }

    println!(
        "=== VCA Doctor (Read-Only System Health Audit v{}) ===",
        diag.version
    );
    println!(
        "OS / Arch        : {} / {}",
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    println!(
        "Config Validity  : Valid (source: {}, prefs_valid={}, corrupt_recovered={}, aliases={})",
        cfg_source_label,
        prefs_valid,
        prefs_loaded.recovered_corrupt_backup.is_some(),
        prefs_loaded.preferences.command_aliases.len()
    );
    println!(
        "Permissions/UIPI : {} | Local OCR: {}",
        if elevated {
            "Elevated (admin)"
        } else {
            "Standard User (UIPI protects elevated windows)"
        },
        if cfg!(target_os = "windows") {
            "Windows.Media.Ocr compiled"
        } else {
            "Unavailable on non-Windows"
        }
    );
    println!(
        "Audio Devices    : {} ({:?})",
        diag.mic_status, diag.audio_devices
    );
    println!(
        "Speech (VAD+STT) : {} | Engine: {} | Dir: {} (ort_dll={}, vad={})",
        diag.stt_status,
        config.speech.model_display_name(),
        redact_path_display(&config.speech.models_dir),
        speech_status.ort_dll_present,
        speech_status.vad_present
    );
    println!(
        "Reasoning        : {} (enabled={}, backend={}, model={}, daemon={})",
        safe_reasoning_status,
        diag.reasoning_enabled,
        diag.reasoning_backend,
        safe_reasoning_model,
        diag.ollama_daemon_running
    );
    println!(
        "Chrome Bridge    : {} (manifest={}, hkcu_key={})",
        diag.chrome_bridge_status, diag.chrome_manifest_present, nm_registry_ok
    );
    println!("Local Models ({}) : ", diag.models.len());
    for m in &diag.models {
        println!(
            "  - {} [{}] {}",
            m.display_name,
            m.size_label,
            redact_private_path_text(&m.detail)
        );
    }
    if missing_dependencies.is_empty() {
        println!(
            "Dependencies     : All configured dependencies satisfied (read-only check, 0 downloads triggered)."
        );
    } else {
        println!("Missing / Action Items ({}):", missing_dependencies.len());
        for item in &missing_dependencies {
            println!("  * {item}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod doctor_tests {
    use super::*;

    #[test]
    fn doctor_redacts_userprofile_paths_case_insensitively() {
        if let Some(home) = std::env::var_os("USERPROFILE") {
            let home_s = home.to_string_lossy();
            if !home_s.is_empty() {
                let sample = format!(
                    "via '{}\\AppData\\Local\\Programs\\Ollama\\ollama.exe'",
                    home_s
                );
                let red = redact_private_path_text(&sample);
                assert!(
                    !red.to_ascii_lowercase()
                        .contains(&home_s.to_ascii_lowercase())
                );
                assert!(red.contains("<USERPROFILE>"));
            }
        }
        assert_eq!(
            replace_case_insensitive(r"C:\Users\Alice\foo", r"c:\users\alice", "<HOME>"),
            r"<HOME>\foo"
        );
    }
}
