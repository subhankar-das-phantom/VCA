use crate::config::schema::{ApplicationsConfig, VcaConfig, built_in_app_defaults};
use anyhow::{Context, Result};
use std::fs;
use std::path::{Path, PathBuf};

/// Loads `VcaConfig` from an explicit path, `config/local.toml`, `config/default.toml`, or built-in defaults.
pub fn load_vca_config(explicit_path: Option<&Path>) -> Result<VcaConfig> {
    if let Some(path) = explicit_path {
        let raw = fs::read_to_string(path)
            .with_context(|| format!("failed to read config file {}", path.display()))?;
        return toml::from_str(&raw)
            .with_context(|| format!("failed to parse TOML config {}", path.display()));
    }

    for candidate in [
        Path::new("config/local.toml"),
        Path::new("config/default.toml"),
    ] {
        if candidate.exists() {
            let raw = fs::read_to_string(candidate)
                .with_context(|| format!("failed to read {}", candidate.display()))?;
            return toml::from_str(&raw)
                .with_context(|| format!("failed to parse {}", candidate.display()));
        }
    }

    Ok(VcaConfig::default())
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
