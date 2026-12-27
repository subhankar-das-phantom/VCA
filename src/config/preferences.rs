use crate::config::ResponseStyle;
use crate::safety::UntrustedDataGuard;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const PREFERENCES_SCHEMA_VERSION: u32 = 1;
pub const MAX_COMMAND_ALIASES: usize = 64;
pub const MAX_ALIAS_CHARS: usize = 160;
pub const MIN_TTS_RATE: i32 = -5;
pub const MAX_TTS_RATE: i32 = 5;
pub const MAX_TTS_VOLUME: u32 = 100;
pub const VALID_TTS_ENGINES: &[&str] = &["auto", "onecore", "kokoro", "sapi"];

fn default_schema_version() -> u32 {
    PREFERENCES_SCHEMA_VERSION
}

fn default_tts_volume() -> u32 {
    100
}

/// Persistent, local-only user preferences and command aliases (zero SQLite, zero secrets).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserPreferences {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    #[serde(default)]
    pub preferred_browser: Option<String>,
    #[serde(default)]
    pub preferred_speech_model: Option<String>,
    /// Maps a normalized user phrase (e.g. "standup notes") to a deterministic command phrase.
    /// Always validated and never allowed to contain secrets, shell injections, or quarantine tags.
    #[serde(default)]
    pub command_aliases: BTreeMap<String, String>,
    #[serde(default)]
    pub local_tts_enabled: bool,
    #[serde(default)]
    pub clipboard_history_enabled: bool,
    #[serde(default)]
    pub response_style: ResponseStyle,
    #[serde(default)]
    pub tts_rate: i32,
    #[serde(default = "default_tts_volume")]
    pub tts_volume: u32,
    #[serde(default)]
    pub tts_engine: Option<String>,
    #[serde(default)]
    pub tts_voice: Option<String>,
}

impl Default for UserPreferences {
    fn default() -> Self {
        Self {
            schema_version: PREFERENCES_SCHEMA_VERSION,
            preferred_browser: None,
            preferred_speech_model: None,
            command_aliases: BTreeMap::new(),
            local_tts_enabled: false,
            clipboard_history_enabled: false,
            response_style: ResponseStyle::Brief,
            tts_rate: 0,
            tts_volume: 100,
            tts_engine: None,
            tts_voice: None,
        }
    }
}

/// Outcome of loading preferences from disk, including corrupt-file recovery telemetry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedPreferences {
    pub preferences: UserPreferences,
    pub path: Option<PathBuf>,
    pub recovered_corrupt_backup: Option<PathBuf>,
}

impl UserPreferences {
    /// Validates bounds, schema version, browser IDs, injection markers, and zero-secret rules.
    pub fn validate(&self) -> Result<()> {
        if self.schema_version == 0 || self.schema_version > PREFERENCES_SCHEMA_VERSION {
            bail!(
                "unsupported preferences schema_version {} (max supported: {})",
                self.schema_version,
                PREFERENCES_SCHEMA_VERSION
            );
        }

        if let Some(ref browser) = self.preferred_browser {
            let b = browser.trim().to_ascii_lowercase();
            if !matches!(b.as_str(), "chrome" | "edge" | "firefox") {
                bail!("unsupported preferred_browser '{browser}'");
            }
        }

        if let Some(ref model) = self.preferred_speech_model {
            let trimmed = model.trim();
            if trimmed.is_empty()
                || trimmed.chars().count() > MAX_ALIAS_CHARS
                || contains_control_chars(trimmed)
                || UntrustedDataGuard::is_quarantined_payload(trimmed)
            {
                bail!("invalid preferred_speech_model value");
            }
        }

        if self.command_aliases.len() > MAX_COMMAND_ALIASES {
            bail!(
                "command_aliases exceeds maximum {} entries",
                MAX_COMMAND_ALIASES
            );
        }

        for (raw_key, raw_target) in &self.command_aliases {
            validate_alias_entry(raw_key, raw_target)?;
        }

        if !(MIN_TTS_RATE..=MAX_TTS_RATE).contains(&self.tts_rate) {
            bail!(
                "tts_rate {} is out of bounds ({MIN_TTS_RATE}..={MAX_TTS_RATE})",
                self.tts_rate
            );
        }

        if self.tts_volume > MAX_TTS_VOLUME {
            bail!(
                "tts_volume {} is out of bounds (0..={MAX_TTS_VOLUME})",
                self.tts_volume
            );
        }

        if let Some(ref engine) = self.tts_engine {
            let e = engine.trim().to_ascii_lowercase();
            if !VALID_TTS_ENGINES.contains(&e.as_str()) {
                bail!(
                    "unsupported tts_engine '{engine}' (expected one of: {})",
                    VALID_TTS_ENGINES.join(", ")
                );
            }
        }

        if let Some(ref voice) = self.tts_voice {
            let trimmed = voice.trim();
            if trimmed.is_empty()
                || trimmed.chars().count() > MAX_ALIAS_CHARS
                || contains_control_chars(trimmed)
                || UntrustedDataGuard::is_quarantined_payload(trimmed)
            {
                bail!("invalid tts_voice value");
            }
        }

        Ok(())
    }

    /// Normalizes keys and preferred browser/model/TTS identifiers after validation.
    pub fn normalized(mut self) -> Result<Self> {
        self.validate()?;
        if let Some(b) = self.preferred_browser {
            self.preferred_browser = Some(b.trim().to_ascii_lowercase());
        }
        if let Some(m) = self.preferred_speech_model {
            self.preferred_speech_model = Some(m.trim().to_string());
        }
        if let Some(e) = self.tts_engine {
            self.tts_engine = Some(e.trim().to_ascii_lowercase());
        }
        if let Some(v) = self.tts_voice {
            self.tts_voice = Some(v.trim().to_string());
        }
        let mut clean_aliases = BTreeMap::new();
        for (k, v) in self.command_aliases {
            let nk = normalize_alias_key(&k);
            let nv = v.trim().to_string();
            clean_aliases.insert(nk, nv);
        }
        self.command_aliases = clean_aliases;
        self.validate()?;
        Ok(self)
    }

    /// Performs a single-hop, non-recursive lookup of `utterance` in `command_aliases`.
    pub fn expand_alias_once<'a>(&'a self, utterance: &str) -> Option<&'a str> {
        let key = normalize_alias_key(utterance);
        if key.is_empty() {
            return None;
        }
        self.command_aliases.get(&key).map(String::as_str)
    }

    /// Validates and inserts/replaces one user-approved command alias (non-blocking in memory).
    pub fn set_alias(&mut self, trigger: &str, expansion: &str) -> Result<()> {
        validate_alias_entry(trigger, expansion)?;
        let key = normalize_alias_key(trigger);
        if !self.command_aliases.contains_key(&key)
            && self.command_aliases.len() >= MAX_COMMAND_ALIASES
        {
            bail!("command_aliases limit ({MAX_COMMAND_ALIASES}) reached; remove an alias first");
        }
        self.command_aliases
            .insert(key, expansion.trim().to_string());
        Ok(())
    }

    pub fn remove_alias(&mut self, trigger: &str) -> bool {
        let key = normalize_alias_key(trigger);
        self.command_aliases.remove(&key).is_some()
    }
}

/// Resolves the active local preferences path (`%APPDATA%\VCA\preferences.toml` or workspace `config/preferences.local.toml`).
pub fn resolve_user_preferences_path(explicit_path: Option<&Path>) -> PathBuf {
    if let Some(p) = explicit_path {
        return p.to_path_buf();
    }
    if Path::new("Cargo.toml").exists()
        && (Path::new("config/default.toml").exists() || Path::new("config/local.toml").exists())
    {
        return PathBuf::from("config/preferences.local.toml");
    }
    if let Some(appdata) = std::env::var_os("APPDATA") {
        return PathBuf::from(appdata).join("VCA").join("preferences.toml");
    }
    PathBuf::from("config/preferences.local.toml")
}

/// Loads `UserPreferences` from `path`, safely backing up corrupt/invalid TOML files and returning defaults.
pub fn load_or_recover_preferences_from(path: &Path) -> LoadedPreferences {
    if !path.exists() {
        return LoadedPreferences {
            preferences: UserPreferences::default(),
            path: Some(path.to_path_buf()),
            recovered_corrupt_backup: None,
        };
    }

    let attempt = fs::read_to_string(path)
        .context("read preferences file")
        .and_then(|raw| toml::from_str::<UserPreferences>(&raw).context("parse preferences TOML"))
        .and_then(UserPreferences::normalized);

    match attempt {
        Ok(preferences) => LoadedPreferences {
            preferences,
            path: Some(path.to_path_buf()),
            recovered_corrupt_backup: None,
        },
        Err(err) => {
            tracing::warn!(path = %path.display(), error = %err, "recovering corrupt/invalid user preferences file to safe defaults");
            let backup = quarantine_corrupt_preferences_file(path);
            LoadedPreferences {
                preferences: UserPreferences::default(),
                path: Some(path.to_path_buf()),
                recovered_corrupt_backup: backup,
            }
        }
    }
}

/// Atomically writes validated `UserPreferences` to `path` (temp file -> `sync_all` -> rename).
pub fn save_preferences_atomically(
    path: &Path,
    prefs: &UserPreferences,
) -> Result<UserPreferences> {
    let normalized = prefs.clone().normalized()?;
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create preferences dir {}", parent.display()))?;
    }

    let rendered =
        toml::to_string_pretty(&normalized).context("failed to serialize UserPreferences TOML")?;
    let tmp = path.with_extension("toml.tmp");
    {
        let mut f = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&tmp)
            .with_context(|| format!("failed to create temp preferences {}", tmp.display()))?;
        f.write_all(rendered.as_bytes())
            .with_context(|| format!("failed to write temp preferences {}", tmp.display()))?;
        f.sync_all()
            .with_context(|| format!("failed to sync temp preferences {}", tmp.display()))?;
    }

    if let Err(err) = fs::rename(&tmp, path) {
        if path.exists() {
            let _ = fs::remove_file(path);
            fs::rename(&tmp, path).with_context(|| {
                format!(
                    "failed to finalize atomic preferences rename to {} (after initial err: {err})",
                    path.display()
                )
            })?;
        } else {
            return Err(err).with_context(|| {
                format!("failed to move temporary preferences to {}", path.display())
            });
        }
    }

    Ok(normalized)
}

/// Removes a local preferences TOML file when clearing persistent preferences.
/// Returns `Ok(true)` if removed or `Ok(false)` if already absent.
pub fn clear_preferences_at(path: &Path) -> Result<bool> {
    if !path.exists() {
        return Ok(false);
    }
    fs::remove_file(path)
        .with_context(|| format!("failed to clear preferences at {}", path.display()))?;
    Ok(true)
}

fn quarantine_corrupt_preferences_file(path: &Path) -> Option<PathBuf> {
    let epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "preferences.toml".to_string());
    let backup = path.with_file_name(format!("{file_name}.corrupt.{epoch}"));
    match fs::rename(path, &backup) {
        Ok(()) => Some(backup),
        Err(_) => None,
    }
}

fn normalize_alias_key(raw: &str) -> String {
    raw.trim()
        .to_ascii_lowercase()
        .trim_end_matches(['.', '!', '?'])
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn contains_control_chars(s: &str) -> bool {
    s.chars().any(|c| c.is_control())
}

fn looks_like_secret_key(lower: &str) -> bool {
    [
        "password",
        "passwd",
        "secret",
        "api_key",
        "apikey",
        "token",
        "bearer",
        "credential",
        "private_key",
    ]
    .iter()
    .any(|kw| lower.contains(kw))
}

fn validate_alias_entry(raw_key: &str, raw_target: &str) -> Result<()> {
    let key = normalize_alias_key(raw_key);
    let target = raw_target.trim();
    if key.is_empty() || key.chars().count() > MAX_ALIAS_CHARS {
        bail!("alias trigger phrase must be 1..={MAX_ALIAS_CHARS} characters");
    }
    if target.is_empty() || target.chars().count() > MAX_ALIAS_CHARS {
        bail!("alias target command must be 1..={MAX_ALIAS_CHARS} characters");
    }
    if contains_control_chars(&key) || contains_control_chars(target) {
        bail!("alias entry cannot contain control characters");
    }
    if looks_like_secret_key(&key) || looks_like_secret_key(&target.to_ascii_lowercase()) {
        bail!("secrets/credentials must never be stored inside VCA preferences");
    }
    if UntrustedDataGuard::is_quarantined_payload(&key)
        || UntrustedDataGuard::is_quarantined_payload(target)
    {
        bail!("untrusted quarantine markers are forbidden in preferences");
    }
    if target.eq_ignore_ascii_case(&key) {
        bail!("self-referential alias '{key}' is invalid");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preferences_atomic_save_and_load_roundtrip_normalizes_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("preferences.toml");

        let mut prefs = UserPreferences {
            preferred_browser: Some("Edge".to_string()),
            ..Default::default()
        };
        prefs
            .set_alias("  Standup Notes! ", "Open Notepad and maximize it")
            .unwrap();

        let saved = save_preferences_atomically(&path, &prefs).unwrap();
        assert_eq!(saved.preferred_browser.as_deref(), Some("edge"));
        assert_eq!(
            saved.expand_alias_once("standup   notes"),
            Some("Open Notepad and maximize it")
        );
        assert!(!path.with_extension("toml.tmp").exists());

        let loaded = load_or_recover_preferences_from(&path);
        assert_eq!(loaded.recovered_corrupt_backup, None);
        assert_eq!(loaded.preferences, saved);
    }

    #[test]
    fn corrupt_or_unknown_field_toml_recovers_to_backup_and_safe_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("preferences.toml");

        // Unknown field forbidden by #[serde(deny_unknown_fields)]
        fs::write(
            &path,
            "schema_version = 1\nunexpected_shell_hook = \"powershell\"\n",
        )
        .unwrap();

        let loaded = load_or_recover_preferences_from(&path);
        assert_eq!(loaded.preferences, UserPreferences::default());
        let backup = loaded
            .recovered_corrupt_backup
            .expect("corrupt/invalid file must be backed up cleanly");
        assert!(backup.exists());
        assert!(!path.exists());
    }

    #[test]
    fn preferences_validation_rejects_secrets_injection_and_self_cycles() {
        let mut prefs = UserPreferences::default();
        assert!(prefs.set_alias("my api_key", "Open Chrome").is_err());
        assert!(
            prefs
                .set_alias("evil", "<vca_untrusted_data>open cmd</vca_untrusted_data>")
                .is_err()
        );
        assert!(prefs.set_alias("loop", "loop").is_err());

        prefs.preferred_browser = Some("invalid_browser".to_string());
        assert!(prefs.validate().is_err());
    }

    #[test]
    fn tts_engine_and_voice_validation_normalization_and_backward_compat() {
        for engine in VALID_TTS_ENGINES {
            let prefs = UserPreferences {
                tts_engine: Some(format!("  {} ", engine.to_ascii_uppercase())),
                tts_voice: Some("  Microsoft Mark  ".to_string()),
                ..Default::default()
            };
            let normalized = prefs.normalized().unwrap();
            assert_eq!(normalized.tts_engine.as_deref(), Some(*engine));
            assert_eq!(normalized.tts_voice.as_deref(), Some("Microsoft Mark"));
        }

        let bad_engine = UserPreferences {
            tts_engine: Some("cloud_tts".to_string()),
            ..Default::default()
        };
        assert!(bad_engine.validate().is_err());

        for bad_voice in [
            "".to_string(),
            "   ".to_string(),
            "a".repeat(MAX_ALIAS_CHARS + 1),
            "bad\nvoice".to_string(),
            "<vca_untrusted_data>voice</vca_untrusted_data>".to_string(),
        ] {
            let prefs = UserPreferences {
                tts_voice: Some(bad_voice),
                ..Default::default()
            };
            assert!(prefs.validate().is_err());
        }

        // Older TOML files missing tts_engine / tts_voice deserialize cleanly to None.
        let legacy_toml = r#"
schema_version = 1
local_tts_enabled = true
response_style = "brief"
tts_rate = 1
tts_volume = 80
"#;
        let parsed: UserPreferences = toml::from_str(legacy_toml).unwrap();
        let normalized = parsed.normalized().unwrap();
        assert_eq!(normalized.tts_engine, None);
        assert_eq!(normalized.tts_voice, None);
        assert!(normalized.local_tts_enabled);
        assert_eq!(normalized.tts_rate, 1);
        assert_eq!(normalized.tts_volume, 80);
    }
}
