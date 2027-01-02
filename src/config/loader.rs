use crate::config::schema::{ApplicationsConfig, VcaConfig, built_in_app_defaults};
use anyhow::{Context, Result};
use std::fs;
use std::path::{Path, PathBuf};

/// Loads `VcaConfig` from an explicit path, `config/local.toml`, `config/default.toml`, or built-in defaults.
pub fn load_vca_config(explicit_path: Option<&Path>) -> Result<VcaConfig> {
    let mut cfg = if let Some(path) = explicit_path {
        let raw = fs::read_to_string(path)
            .with_context(|| format!("failed to read config file {}", path.display()))?;
        toml::from_str(&raw)
            .with_context(|| format!("failed to parse TOML config {}", path.display()))?
    } else {
        let mut candidates = vec![PathBuf::from("config/local.toml")];
        if let Some(appdata) = std::env::var_os("APPDATA") {
            candidates.push(PathBuf::from(appdata).join("VCA").join("config.toml"));
        }
        candidates.push(PathBuf::from("config/default.toml"));
        if let Ok(exe) = std::env::current_exe()
            && let Some(dir) = exe.parent()
        {
            candidates.push(dir.join("config").join("local.toml"));
            candidates.push(dir.join("config").join("default.toml"));
        }

        let mut loaded = None;
        for candidate in candidates {
            if candidate.exists() {
                let raw = fs::read_to_string(&candidate)
                    .with_context(|| format!("failed to read {}", candidate.display()))?;
                loaded = Some(
                    toml::from_str(&raw)
                        .with_context(|| format!("failed to parse {}", candidate.display()))?,
                );
                break;
            }
        }
        loaded.unwrap_or_default()
    };

    resolve_speech_models_dir(&mut cfg);
    Ok(cfg)
}

fn dir_contains_speech_runtime(dir: &Path) -> bool {
    dir.join("onnxruntime.dll").is_file()
        || dir.join("silero_vad_v4.onnx").is_file()
        || dir.join("silero_vad_v5.onnx").is_file()
        || dir.join("tinyasr-en").join("en.tzf").is_file()
}

/// Resolves relative `speech.models_dir` (default `"models"`) across CWD, executable directory,
/// `%LOCALAPPDATA%\VCA\models`, and Cargo workspace roots when launched from `target/{debug,release}`.
fn resolve_speech_models_dir(cfg: &mut VcaConfig) {
    if !cfg.speech.models_dir.is_relative() {
        return;
    }
    let rel = cfg.speech.models_dir.clone();
    if dir_contains_speech_runtime(&rel) {
        return;
    }

    if let Ok(exe) = std::env::current_exe()
        && let Some(exe_dir) = exe.parent()
    {
        let beside_exe = exe_dir.join(&rel);
        if dir_contains_speech_runtime(&beside_exe) {
            cfg.speech.models_dir = beside_exe;
            return;
        }
        // When invoked directly from Cargo output (`target\{debug,release}\vca.exe`)
        // from another working directory, probe the workspace root (`..\..\`).
        if let Some(target_dir) = exe_dir.parent()
            && target_dir
                .file_name()
                .is_some_and(|n| n.eq_ignore_ascii_case("target"))
            && let Some(repo_root) = target_dir.parent()
        {
            let in_repo = repo_root.join(&rel);
            if repo_root.join("Cargo.toml").is_file() && dir_contains_speech_runtime(&in_repo) {
                cfg.speech.models_dir = in_repo;
                return;
            }
        }
    }

    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        let in_local_vca = PathBuf::from(local).join("VCA").join(&rel);
        if dir_contains_speech_runtime(&in_local_vca) {
            cfg.speech.models_dir = in_local_vca;
            return;
        }
    }

    // If launched outside a configured repo directory with no models downloaded yet,
    // prefer `<exe_dir>\models` (when installed) or `%LOCALAPPDATA%\VCA\models`.
    if !Path::new("config/default.toml").exists() {
        if let Ok(exe) = std::env::current_exe()
            && let Some(exe_dir) = exe.parent()
            && exe_dir.join("config").join("default.toml").is_file()
        {
            cfg.speech.models_dir = exe_dir.join(&rel);
            return;
        }
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            cfg.speech.models_dir = PathBuf::from(local).join("VCA").join(&rel);
        }
    }
}

/// Resolves the active writable user configuration file (`explicit`, workspace `config/local.toml`, or `%APPDATA%\VCA\config.toml`).
pub fn resolve_user_config_save_path(explicit_path: Option<&Path>) -> PathBuf {
    if let Some(p) = explicit_path {
        return p.to_path_buf();
    }
    if Path::new("Cargo.toml").exists()
        && (Path::new("config/default.toml").exists() || Path::new("config/local.toml").exists())
    {
        return PathBuf::from("config/local.toml");
    }
    if let Some(appdata) = std::env::var_os("APPDATA") {
        return PathBuf::from(appdata).join("VCA").join("config.toml");
    }
    if Path::new("config/default.toml").exists() || Path::new("config/local.toml").exists() {
        return PathBuf::from("config/local.toml");
    }
    PathBuf::from("config/local.toml")
}

/// Persists `VcaConfig` atomically to `path` after clamping safety-neutral bounds.
pub fn save_vca_config_to(path: &Path, config: &VcaConfig) -> Result<()> {
    let mut sanitized = config.clone();
    sanitized.reasoning.ctx_size = sanitized.reasoning.ctx_size.clamp(512, 8192);
    sanitized.reasoning.max_tokens = sanitized.reasoning.max_tokens.clamp(64, 1024);
    sanitized.reasoning.parallel_requests = sanitized.reasoning.parallel_requests.clamp(1, 4);
    sanitized.reasoning.request_timeout_ms =
        sanitized.reasoning.request_timeout_ms.clamp(500, 120_000);
    sanitized.reasoning.startup_timeout_ms =
        sanitized.reasoning.startup_timeout_ms.clamp(1_000, 180_000);
    sanitized.audio.target_sample_rate = sanitized.audio.target_sample_rate.clamp(8_000, 48_000);
    sanitized.speech.vad_threshold = sanitized.speech.vad_threshold.clamp(0.05, 0.95);

    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create config parent dir {}", parent.display()))?;
    }

    let rendered =
        toml::to_string_pretty(&sanitized).context("failed to serialize VcaConfig to TOML")?;
    let tmp = path.with_extension("toml.tmp");
    fs::write(&tmp, rendered)
        .with_context(|| format!("failed to write temporary config {}", tmp.display()))?;
    fs::rename(&tmp, path)
        .with_context(|| format!("failed to finalize config save to {}", path.display()))?;
    Ok(())
}

/// Resolves the active writable applications/folders configuration path.
pub fn resolve_user_applications_save_path(explicit_path: Option<&Path>) -> PathBuf {
    if let Some(p) = explicit_path {
        return p.to_path_buf();
    }
    if Path::new("config/applications.toml").exists() || Path::new("config/default.toml").exists() {
        return PathBuf::from("config/applications.toml");
    }
    if let Some(appdata) = std::env::var_os("APPDATA") {
        return PathBuf::from(appdata).join("VCA").join("applications.toml");
    }
    PathBuf::from("config/applications.toml")
}

/// Persists `ApplicationsConfig` cleanly to `path`.
pub fn save_applications_config_to(path: &Path, config: &ApplicationsConfig) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).with_context(|| {
            format!(
                "failed to create applications config dir {}",
                parent.display()
            )
        })?;
    }
    let rendered =
        toml::to_string_pretty(config).context("failed to serialize ApplicationsConfig to TOML")?;
    let tmp = path.with_extension("toml.tmp");
    fs::write(&tmp, rendered)
        .with_context(|| format!("failed to write temporary config {}", tmp.display()))?;
    fs::rename(&tmp, path)
        .with_context(|| format!("failed to finalize applications save to {}", path.display()))?;
    Ok(())
}

/// Loads `ApplicationsConfig`, merging built-in metadata with `config/applications.example.toml`,
/// `config/applications.toml`, `%APPDATA%\VCA\applications.toml`, and an optional explicit path.
pub fn load_applications_config(explicit_path: Option<&Path>) -> Result<ApplicationsConfig> {
    let mut merged = ApplicationsConfig {
        applications: built_in_app_defaults(),
        folders: Default::default(),
    };

    for candidate in candidate_app_config_paths(explicit_path) {
        if !candidate.exists() {
            continue;
        }
        let raw = fs::read_to_string(&candidate)
            .with_context(|| format!("failed to read {}", candidate.display()))?;
        let parsed: ApplicationsConfig = toml::from_str(&raw)
            .with_context(|| format!("failed to parse {}", candidate.display()))?;

        for (id, entry) in parsed.applications {
            let key = id.to_ascii_lowercase();
            merged
                .applications
                .entry(key)
                .and_modify(|existing| merge_app_entry(existing, &entry))
                .or_insert(entry);
        }
        for (id, folder) in parsed.folders {
            merged.folders.insert(id.to_ascii_lowercase(), folder);
        }
    }

    Ok(merged)
}

fn candidate_app_config_paths(explicit_path: Option<&Path>) -> Vec<PathBuf> {
    if let Some(path) = explicit_path {
        return vec![path.to_path_buf()];
    }

    let mut paths = vec![
        PathBuf::from("config/applications.example.toml"),
        PathBuf::from("config/applications.toml"),
    ];
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        paths.push(dir.join("config").join("applications.example.toml"));
        paths.push(dir.join("config").join("applications.toml"));
    }
    if let Some(appdata) = std::env::var_os("APPDATA") {
        paths.push(PathBuf::from(appdata).join("VCA").join("applications.toml"));
    }
    paths
}

fn merge_app_entry(
    existing: &mut crate::config::schema::AppConfigEntry,
    incoming: &crate::config::schema::AppConfigEntry,
) {
    if !incoming.display_name.is_empty() {
        existing.display_name = incoming.display_name.clone();
    }
    if !incoming.aliases.is_empty() {
        existing.aliases = incoming.aliases.clone();
    }
    if incoming.executable.is_some() {
        existing.executable = incoming.executable.clone();
    }
    if !incoming.process_names.is_empty() {
        existing.process_names = incoming.process_names.clone();
    }
    if !incoming.window_title_contains.is_empty() {
        existing.window_title_contains = incoming.window_title_contains.clone();
    }
    if !incoming.default_args.is_empty() {
        existing.default_args = incoming.default_args.clone();
    }
}
