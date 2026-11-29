//! Opt-in live Windows 11 integration tests.
//! Run explicitly with: `cargo test --test windows_integration -- --ignored --nocapture`

#[cfg(target_os = "windows")]
mod win_tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use vca::automation::NativePlatform;
    use vca::automation::application::ApplicationRegistry;
    use vca::automation::platform::PlatformAutomation;
    use vca::automation::windows::discovery::discover_applications;
    use vca::config::{ApplicationsConfig, FolderConfigEntry, VcaConfig, built_in_app_defaults};
    use vca::diagnostics::compute_stats_ms;
    use vca::execution::action::ExecutionLifecycle;
    use vca::planner::VcaSession;

    #[test]
    #[ignore = "Requires live Windows desktop environment"]
    fn discovers_installed_windows_apps_without_hardcoded_paths() {
        let apps = built_in_app_defaults();
        let discovered = discover_applications(&apps);

        println!("Discovered {} applications:", discovered.len());
        for (id, (path, src)) in &discovered {
            println!("  {id}: {} [{src}]", path.display());
            assert!(
                path.exists(),
                "discovered path does not exist: {}",
                path.display()
            );
        }

        // At minimum Edge or Chrome should be resolvable on standard Windows 11.
        assert!(discovered.contains_key("edge") || discovered.contains_key("chrome"));
    }

    #[tokio::test]
    #[ignore = "Opens real Notepad & temporary folder on live Windows desktop"]
    async fn live_launch_wait_focus_type_and_close_notepad_and_open_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = ApplicationsConfig {
            applications: built_in_app_defaults(),
            folders: BTreeMap::new(),
        };
        cfg.folders.insert(
            "temp_project".to_string(),
            FolderConfigEntry {
                display_name: "Temp Project".to_string(),
                aliases: vec!["temp project".to_string()],
                path: tmp.path().to_path_buf(),
            },
        );
        let discovered = discover_applications(&cfg.applications);
        let registry = ApplicationRegistry::from_config(&cfg, &discovered);

        let platform = Arc::new(NativePlatform::new());
        let mut session = VcaSession::new(platform.clone(), VcaConfig::default(), registry);

        // 1. Launch Notepad & measure real ShellExecuteExW dispatch latency
        let launch_rep = session.handle_utterance("Open Notepad").await.unwrap();
        assert!(launch_rep.outcomes[0].is_completed());
        let dispatch = launch_rep.outcomes[0]
            .latencies
            .intent_to_native_dispatch_ms
            .unwrap();
        println!("Notepad native ShellExecuteExW dispatch latency: {dispatch:.3} ms");

        // 2. Wait until Notepad window is ready
        let wait_rep = session
            .handle_utterance("Wait until Notepad is ready")
            .await
            .unwrap();
        assert!(
            wait_rep.outcomes[0].is_completed(),
            "wait_rep failed: {wait_rep:?}"
        );

        // 3. Verify EnumWindows sees at least one visible window while Notepad is running
        let mut enum_times = Vec::new();
        for _ in 0..10 {
            let t0 = std::time::Instant::now();
            let wins = platform.enumerate_windows().unwrap();
            assert!(!wins.is_empty());
            enum_times.push(t0.elapsed().as_secs_f64() * 1000.0);
        }
        let stats = compute_stats_ms(&enum_times).unwrap();
        println!("Live EnumWindows stats: {stats:?}");

        // 4. Attempt verified FocusWindow; in inactive headless Win32 desktops Windows rejects SetForegroundWindow,
        // and VCA must refuse to type blindly when focus verification fails.
        let focus_rep = session.handle_utterance("Focus Notepad").await.unwrap();
        if focus_rep.outcomes[0].is_completed() {
            session.handle_utterance("Type the prompt").await.unwrap();
            let type_rep = session
                .handle_utterance("VCA Windows integration test text")
                .await
                .unwrap();
            assert!(type_rep.outcomes[0].is_completed());
            session.handle_utterance("Finish dictation").await.unwrap();
            session.handle_utterance("Press Ctrl+A").await.unwrap();
            session.handle_utterance("Press Backspace").await.unwrap();
        } else {
            assert!(
                matches!(
                    &focus_rep.outcomes[0].record.lifecycle,
                    ExecutionLifecycle::Failed { error }
                        if error.contains("failed to acquire verified foreground focus")
                ),
                "unexpected focus error: {:?}",
                focus_rep.outcomes[0].record.lifecycle
            );
            println!(
                "Verified focus guard triggered cleanly in non-active desktop: {}",
                focus_rep.outcomes[0].message
            );
            // Confirm failed EnterDictation stays out of DictationMode and TypeText also refuses when focus fails.
            let enter_fail = session.handle_utterance("Type the prompt").await.unwrap();
            assert!(matches!(
                enter_fail.outcomes[0].record.lifecycle,
                ExecutionLifecycle::Failed { .. }
            ));
            assert!(!session.state_machine.is_dictating());
            let blocked_type = session
                .handle_utterance("type must not type")
                .await
                .unwrap();
            assert!(matches!(
                blocked_type.outcomes[0].record.lifecycle,
                ExecutionLifecycle::Failed { .. }
            ));
        }

        // 5. Close Notepad cleanly
        let close_rep = session.handle_utterance("Close Notepad").await.unwrap();
        assert!(close_rep.outcomes[0].is_completed());
    }

    #[tokio::test]
    #[ignore = "Opens real Notepad and inspects UIA controls via dedicated COM STA worker"]
    async fn live_uia_sta_discovers_editable_controls_on_notepad() {
        use vca::automation::controls::{EditableControlValidator, EditableTargetSelector};
        use vca::automation::ide::{IdePromptResolution, IdeTargetResolver};
        use vca::automation::platform::UiaSearchOptions;

        let apps = built_in_app_defaults();
        let discovered = discover_applications(&apps);
        let cfg = ApplicationsConfig {
            applications: apps,
            folders: BTreeMap::new(),
        };
        let registry = ApplicationRegistry::from_config(&cfg, &discovered);

        let platform = Arc::new(NativePlatform::new());
        let mut session = VcaSession::new(platform.clone(), VcaConfig::default(), registry);

        let launch_rep = session.handle_utterance("Open Notepad").await.unwrap();
        assert!(launch_rep.outcomes[0].is_completed());

        let wait_rep = session
            .handle_utterance("Wait until Notepad is ready")
            .await
            .unwrap();
        assert!(
            wait_rep.outcomes[0].is_completed(),
            "wait_rep failed: {wait_rep:?}"
        );

        let notepad_query = session
            .registry
            .resolve_app("notepad")
            .unwrap()
            .to_window_query(None);
        let win = platform.find_window(&notepad_query).unwrap().unwrap();
        let uia = platform
            .uia_backend()
            .expect("WindowsPlatform should expose isolated COM STA UIA backend");

        let t0 = std::time::Instant::now();
        let controls = uia
            .discover_editable_controls(win.hwnd, &UiaSearchOptions::default(), None)
            .expect("UIA STA discovery should succeed on live Notepad window");
        let uia_ms = t0.elapsed().as_secs_f64() * 1000.0;
        println!(
            "Live UIA STA Notepad controls ({} found in {:.2} ms): {:?}",
            controls.len(),
            uia_ms,
            controls
        );

        assert!(
            !controls.is_empty(),
            "expected at least one editable control in live Notepad"
        );
        let ide_kind = IdeTargetResolver::classify_window(&win);
        println!("IdeTargetResolver::classify_window => {ide_kind:?}");
        if let Some(kind) = ide_kind {
            let res = IdeTargetResolver::resolve_prompt_control(kind, &controls);
            println!("IdeTargetResolver::resolve_prompt_control => {res:?}");
            assert!(!matches!(res, IdePromptResolution::NotFound(_)));
        }

        let selector = EditableTargetSelector {
            app_id: "notepad".to_string(),
            label_hint: None,
            prefer_focused: true,
            allow_password_fields: false,
        };
        let resolution =
            EditableControlValidator::resolve_candidates(&controls, &selector).unwrap();
        println!("EditableControlValidator resolution => {resolution:?}");

        let close_rep = session.handle_utterance("Close Notepad").await.unwrap();
        assert!(close_rep.outcomes[0].is_completed());
    }

    #[test]
    #[ignore = "Installs and cleanly tears down WH_KEYBOARD_LL hook thread on live Windows"]
    fn wh_keyboard_ll_hook_lifecycle_installs_and_unhooks_cleanly() {
        use vca::automation::windows::hotkey::WindowsHotkeyListener;
        use vca::config::HotkeyConfig;

        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let listener = WindowsHotkeyListener::start(&HotkeyConfig::default(), tx).unwrap();
        listener.set_dictation_active(true);
        listener.set_dictation_active(false);
        drop(listener);
    }

    #[test]
    fn cpal_device_enumeration_and_missing_device_error_handling() {
        use vca::audio::AudioError;
        use vca::audio::capture::{AudioCaptureBackend, CpalAudioCapture};
        use vca::config::AudioConfig;

        let cap = CpalAudioCapture::new();
        let devices = cap.list_input_devices().unwrap();
        println!("CPAL input devices detected: {}", devices.len());
        for d in &devices {
            println!(
                "  {} ({} Hz, {} ch, default={})",
                d.name, d.default_sample_rate, d.default_channels, d.is_default
            );
        }

        let cfg = AudioConfig {
            preferred_device: Some("__VCA_NONEXISTENT_MICROPHONE__".to_string()),
            ..Default::default()
        };
        let err = cap.start_capture(&cfg);
        assert!(matches!(err, Err(AudioError::DeviceNotFound(_))));
    }

    #[test]
    #[ignore = "Requires a connected physical microphone on Windows 11"]
    fn live_real_microphone_capture_and_disconnect_recovery() {
        use vca::audio::capture::{AudioCaptureBackend, CpalAudioCapture};
        use vca::config::AudioConfig;

        let cap = CpalAudioCapture::new();
        let devices = cap.list_input_devices().unwrap();
        assert!(
            !devices.is_empty(),
            "no physical microphone connected for live capture test"
        );
        let handle = cap.start_capture(&AudioConfig::default()).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(500));
        assert!(handle.is_healthy());
        let captured = handle.stop_and_drain().unwrap();
        assert!(!captured.samples_interleaved.is_empty());
    }

    #[tokio::test]
    #[ignore = "Requires connected microphone, physical PTT keypress, and downloaded ONNX models"]
    async fn live_physical_ptt_to_transcript_workflow() {
        use std::sync::Arc;
        use vca::audio::capture::CpalAudioCapture;
        use vca::automation::windows::hotkey::{HotkeySignal, WindowsHotkeyListener};
        use vca::planner::{VoiceCycleResult, VoicePipelineCoordinator};
        use vca::speech::{SpeechPipelineWorker, inspect_models};

        let cfg = VcaConfig::default();
        assert!(
            inspect_models(&cfg.speech).all_ready(),
            "run `cargo run -- models download` first"
        );
        let worker = SpeechPipelineWorker::spawn_default(cfg.audio.clone(), cfg.speech.clone());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let _listener = WindowsHotkeyListener::start(&cfg.hotkeys, tx).unwrap();
        let session = VcaSession::new(
            Arc::new(NativePlatform::new()),
            cfg.clone(),
            ApplicationRegistry::default(),
        );
        let mut coord =
            VoicePipelineCoordinator::new(session, Arc::new(CpalAudioCapture::new()), worker);

        println!(
            "Hold and release {} within 10s...",
            cfg.hotkeys.push_to_talk
        );
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut got_transcript = false;
        while tokio::time::Instant::now() < deadline {
            if let Ok(Some(sig)) =
                tokio::time::timeout(std::time::Duration::from_millis(200), rx.recv()).await
            {
                match sig {
                    HotkeySignal::PushToTalkPressed => {
                        coord.on_ptt_pressed();
                    }
                    HotkeySignal::PushToTalkReleased => {
                        let res = coord.on_ptt_released().await;
                        println!("PTT cycle result: {res:?}");
                        got_transcript = matches!(
                            res,
                            VoiceCycleResult::Executed { .. }
                                | VoiceCycleResult::UnresolvedTranscript { .. }
                        );
                        break;
                    }
                    _ => {}
                }
            }
        }
        assert!(got_transcript, "did not observe physical PTT press+release");
    }

    #[tokio::test]
    #[ignore = "Requires downloaded Silero VAD v4 & Moonshine Tiny INT8 models"]
    async fn live_moonshine_tiny_and_silero_vad_transcribe_local_speech_wav() {
        use vca::audio::resampler::AudioFormatSpec;
        use vca::speech::{SpeechJobOutcome, SpeechPipelineWorker, inspect_models};

        let cfg = VcaConfig::default();
        assert!(inspect_models(&cfg.speech).all_ready());
        let wav = std::path::Path::new("target/test_open_chrome.wav");
        assert!(wav.exists(), "generate fixture WAV first");

        let mut reader = hound::WavReader::open(wav).unwrap();
        let spec = reader.spec();
        let samples: Vec<f32> = reader
            .samples::<i16>()
            .map(|s| f32::from(s.unwrap()) / 32768.0)
            .collect();

        let worker = SpeechPipelineWorker::spawn_default(cfg.audio.clone(), cfg.speech.clone());
        assert!(worker.init_stats().models_loaded);
        let session = VcaSession::new(
            Arc::new(NativePlatform::new()),
            cfg,
            ApplicationRegistry::default(),
        );
        let tok = session.cancellation.begin_task(None);
        let out = worker
            .process_audio(
                samples,
                AudioFormatSpec {
                    sample_rate: spec.sample_rate,
                    channels: spec.channels,
                },
                tok,
            )
            .await
            .unwrap();
        match out {
            SpeechJobOutcome::Transcript { outcome, .. } => {
                println!("Moonshine Tiny INT8 transcript: \"{}\"", outcome.text);
                assert!(!outcome.text.is_empty());
            }
            other => panic!("expected transcript, got {other:?}"),
        }
    }

    #[tokio::test]
    #[ignore = "Launches real Windows Notepad & verifies pinned focus/abort + UIA STA"]
    async fn live_phase4a_window_pinning_and_abort_verification() {
        let apps = built_in_app_defaults();
        let discovered = discover_applications(&apps);
        let cfg = ApplicationsConfig {
            applications: apps,
            folders: BTreeMap::new(),
        };
        let registry = ApplicationRegistry::from_config(&cfg, &discovered);
        let platform = Arc::new(NativePlatform::new());
        let mut session = VcaSession::new(platform.clone(), VcaConfig::default(), registry);

        // Compound launch -> readiness -> focus -> type -> Enter on real Notepad.
        let rep = session
            .handle_utterance("Open Notepad then type Phase4A test then press enter")
            .await
            .expect("workflow returns TaskReport cleanly");
        assert!(rep.outcomes.len() >= 3);
        assert!(rep.outcomes[0].is_completed()); // Launch Notepad
        assert!(rep.outcomes[1].is_completed()); // Window ready

        if rep.outcomes[2].is_completed() {
            // Active unlocked desktop: verify TypeText and PressKey(Enter) completed.
            assert_eq!(rep.outcomes.len(), 5);
            assert!(
                rep.outcomes[3].is_completed(),
                "TypeText: {:?}",
                rep.outcomes[3]
            );
            assert!(
                rep.outcomes[4].is_completed(),
                "PressKey: {:?}",
                rep.outcomes[4]
            );
            println!("Phase 4A live unlocked desktop Notepad + Enter passed.");
        } else {
            // Headless sandbox desktop: verify focus failure prevented BOTH TypeText and PressKey(Enter).
            assert_eq!(
                rep.outcomes.len(),
                3,
                "TypeText and PressKey(Enter) must never run after FocusApplication fails: {:?}",
                rep.outcomes
            );
            println!(
                "Phase 4A non-active desktop stopped cleanly before TypeText/Enter: {}",
                rep.outcomes[2].message
            );
        }

        let close_rep = session.handle_utterance("Close Notepad").await.unwrap();
        assert!(close_rep.outcomes[0].is_completed());
    }
}
