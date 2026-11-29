use crate::automation::platform::WindowQuery;
use crate::config::{AppConfigEntry, ApplicationsConfig, FolderConfigEntry};
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::PathBuf;

/// Normalized application entry combining built-in metadata, TOML overrides, and OS discovery.
#[derive(Debug, Clone, Serialize)]
pub struct RegisteredApp {
    pub id: String,
    pub display_name: String,
    pub aliases: Vec<String>,
    pub executable: Option<PathBuf>,
    pub discovery_source: Option<String>,
    pub process_names: Vec<String>,
    pub window_title_contains: Vec<String>,
    pub default_args: Vec<String>,
}

impl RegisteredApp {
    pub fn to_window_query(&self, pid: Option<u32>) -> WindowQuery {
        WindowQuery {
            app_id: self.id.clone(),
            process_names: self.process_names.clone(),
            title_contains: self.window_title_contains.clone(),
            pid,
        }
    }
}

/// Normalized project or workspace folder entry.
#[derive(Debug, Clone, Serialize)]
pub struct RegisteredFolder {
    pub id: String,
    pub display_name: String,
    pub aliases: Vec<String>,
    pub path: PathBuf,
}

/// Local registry for application aliases, discovered paths, and project folders.
#[derive(Debug, Clone, Default)]
pub struct ApplicationRegistry {
    apps: BTreeMap<String, RegisteredApp>,
    folders: BTreeMap<String, RegisteredFolder>,
}

impl ApplicationRegistry {
    /// Builds a registry from merged TOML config and optional OS-discovered executables.
    pub fn from_config(
        config: &ApplicationsConfig,
        discovered: &BTreeMap<String, (PathBuf, String)>,
    ) -> Self {
        let mut apps = BTreeMap::new();
        for (raw_id, entry) in &config.applications {
            let id = normalize_key(raw_id);
            let reg = build_registered_app(&id, entry, discovered.get(&id));
            apps.insert(id, reg);
        }

        let mut folders = BTreeMap::new();
        for (raw_id, entry) in &config.folders {
            let id = normalize_key(raw_id);
            folders.insert(id.clone(), build_registered_folder(&id, entry));
        }

        Self { apps, folders }
    }

    pub fn apps(&self) -> impl Iterator<Item = &RegisteredApp> {
        self.apps.values()
    }

    pub fn folders(&self) -> impl Iterator<Item = &RegisteredFolder> {
        self.folders.values()
    }

    pub fn get_app(&self, id: &str) -> Option<&RegisteredApp> {
        self.apps.get(&normalize_key(id))
    }

    /// Resolves spoken or typed application aliases (e.g., `"VS Code"`, `"edge"`, `"code"`).
    pub fn resolve_app(&self, query: &str) -> Option<&RegisteredApp> {
        let norm = normalize_phrase(query);
        if norm.is_empty() {
            return None;
        }
        if let Some(exact) = self.apps.get(&norm) {
            return Some(exact);
        }

        // Exact alias or display_name match first.
        for app in self.apps.values() {
            if normalize_phrase(&app.display_name) == norm {
                return Some(app);
            }
            if app.aliases.iter().any(|a| normalize_phrase(a) == norm) {
                return Some(app);
            }
        }

        // Fallback: phrase contains a known alias word boundary (e.g. "google chrome browser").
        self.apps
            .values()
            .filter(|app| {
                app.aliases.iter().any(|a| {
                    let na = normalize_phrase(a);
                    !na.is_empty() && norm.contains(&na)
                })
            })
            .max_by_key(|app| {
                app.aliases
                    .iter()
                    .map(|a| normalize_phrase(a).len())
                    .max()
                    .unwrap_or(0)
            })
    }

    /// Resolves spoken project folder phrases (e.g., `"my Bharat Billing project"` -> `"bharat_billing"`).
    pub fn resolve_folder(&self, query: &str) -> Option<&RegisteredFolder> {
        let norm = strip_folder_noise(&normalize_phrase(query));
        if norm.is_empty() {
            return None;
        }
        if let Some(exact) = self.folders.get(&norm.replace(' ', "_")) {
            return Some(exact);
        }

        for folder in self.folders.values() {
            if strip_folder_noise(&normalize_phrase(&folder.display_name)) == norm {
                return Some(folder);
            }
            if folder
                .aliases
                .iter()
                .any(|a| strip_folder_noise(&normalize_phrase(a)) == norm)
            {
                return Some(folder);
            }
        }

        self.folders.values().find(|folder| {
            let disp = strip_folder_noise(&normalize_phrase(&folder.display_name));
            (!disp.is_empty() && norm.contains(&disp))
                || folder.aliases.iter().any(|a| {
                    let na = strip_folder_noise(&normalize_phrase(a));
                    !na.is_empty() && norm.contains(&na)
                })
        })
    }

    pub fn register_folder(&mut self, id: &str, folder: RegisteredFolder) {
        self.folders.insert(normalize_key(id), folder);
    }

    pub fn register_app(&mut self, id: &str, app: RegisteredApp) {
        self.apps.insert(normalize_key(id), app);
    }
}

fn build_registered_app(
    id: &str,
    entry: &AppConfigEntry,
    discovered: Option<&(PathBuf, String)>,
) -> RegisteredApp {
    let (executable, discovery_source) = match &entry.executable {
        Some(path) => (Some(path.clone()), Some("config".to_string())),
        None => match discovered {
            Some((path, source)) => (Some(path.clone()), Some(source.clone())),
            None => (None, None),
        },
    };

    RegisteredApp {
        id: id.to_string(),
        display_name: if entry.display_name.is_empty() {
            id.to_string()
        } else {
            entry.display_name.clone()
        },
        aliases: entry.aliases.clone(),
        executable,
        discovery_source,
        process_names: entry.process_names.clone(),
        window_title_contains: entry.window_title_contains.clone(),
        default_args: entry.default_args.clone(),
    }
}

fn build_registered_folder(id: &str, entry: &FolderConfigEntry) -> RegisteredFolder {
    RegisteredFolder {
        id: id.to_string(),
        display_name: if entry.display_name.is_empty() {
            id.to_string()
        } else {
            entry.display_name.clone()
        },
        aliases: entry.aliases.clone(),
        path: entry.path.clone(),
    }
}

fn normalize_key(raw: &str) -> String {
    raw.trim().to_ascii_lowercase().replace([' ', '-'], "_")
}

fn normalize_phrase(raw: &str) -> String {
    raw.trim()
        .to_ascii_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c.is_whitespace() {
                c
            } else {
                ' '
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn strip_folder_noise(norm: &str) -> String {
    let words: Vec<&str> = norm
        .split_whitespace()
        .filter(|w| !matches!(*w, "my" | "the" | "project" | "folder" | "directory"))
        .collect();
    words.join(" ")
}
