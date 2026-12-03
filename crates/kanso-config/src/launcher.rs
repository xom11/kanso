use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::error::ConfigError;

/// Confirmation behavior when launching apps from `launch-app.toml` or `launch_app` actions.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LaunchMode {
    #[default]
    Confirm,
    Always,
    Never,
}

impl LaunchMode {
    /// Returns the canonical snake_case string form.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Confirm => "confirm",
            Self::Always => "always",
            Self::Never => "never",
        }
    }
}

/// Entry value for a chord in `[launcher.apps]` (candidate chain string or detailed table).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum LauncherAppSpec {
    Chain(String),
    Detailed(LauncherAppDetails),
}

impl LauncherAppSpec {
    /// Resolve this spec into a [`LauncherEntry`] using `default_launch` when unspecified.
    pub fn into_entry(
        &self,
        chord: &str,
        default_launch: LaunchMode,
    ) -> Result<LauncherEntry, String> {
        let (raw_app, launch) = match self {
            Self::Chain(chain) => (chain.as_str(), default_launch),
            Self::Detailed(details) => (
                details.app.as_str(),
                details.launch.unwrap_or(default_launch),
            ),
        };
        let candidates = parse_candidate_chain(raw_app)?;
        Ok(LauncherEntry {
            chord: chord.to_string(),
            candidates,
            launch,
        })
    }
}

/// Detailed table specification for a `[launcher.apps]` or `launch-app.toml` entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LauncherAppDetails {
    pub app: String,
    #[serde(default)]
    pub launch: Option<LaunchMode>,
}

/// Optional `[launcher]` section inside `config.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LauncherConfig {
    pub file: Option<String>,
    pub apps: BTreeMap<String, LauncherAppSpec>,
    pub command_template: Option<String>,
    pub default_launch: LaunchMode,
    pub confirm_timeout_ms: u64,
    pub toggle_to_previous: bool,
    pub confirm_notify: bool,
    pub confirm_notify_cmd: Option<String>,
}

impl Default for LauncherConfig {
    fn default() -> Self {
        Self {
            file: None,
            apps: BTreeMap::new(),
            command_template: None,
            default_launch: LaunchMode::Confirm,
            confirm_timeout_ms: 2000,
            toggle_to_previous: true,
            confirm_notify: true,
            confirm_notify_cmd: None,
        }
    }
}

/// A single chord binding parsed from `[launcher.apps]` or `launch-app.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LauncherEntry {
    pub chord: String,
    pub candidates: Vec<String>,
    pub launch: LaunchMode,
}

/// Parsed launcher bindings from an external `launch-app.toml` and/or inline `[launcher.apps]`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct LauncherTable {
    pub default_launch: LaunchMode,
    pub entries: BTreeMap<String, LauncherEntry>,
}

/// Parse an `"AppA || AppB || AppC"` candidate chain into non-empty trimmed candidate names.
pub fn parse_candidate_chain(raw: &str) -> Result<Vec<String>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("candidate chain must not be empty".to_string());
    }

    let mut candidates = Vec::new();
    for part in trimmed.split("||") {
        let candidate = part.trim();
        if candidate.is_empty() {
            return Err(format!("empty candidate segment in `{trimmed}`"));
        }
        candidates.push(candidate.to_string());
    }
    Ok(candidates)
}

/// Parse `launch-app.toml` content directly from a string.
pub fn parse_launcher_toml(content: &str, path: &Path) -> Result<LauncherTable, ConfigError> {
    let table: toml::Table = toml::from_str(content).map_err(|err| ConfigError::LauncherParse {
        path: path.to_path_buf(),
        message: err.to_string(),
    })?;

    let default_launch =
        match table.get("launch") {
            Some(value) => value.clone().try_into::<LaunchMode>().map_err(|err| {
                ConfigError::LauncherParse {
                    path: path.to_path_buf(),
                    message: format!("invalid top-level `launch` value: {err}"),
                }
            })?,
            None => LaunchMode::default(),
        };

    let mut entries = BTreeMap::new();
    for (chord, value) in table {
        // Shared `launch-app.toml` files may include top-level metadata or UI sections
        // alongside chord entries.
        if matches!(chord.as_str(), "launch" | "keyboard" | "tray") {
            continue;
        }
        if chord.trim().is_empty() {
            return Err(ConfigError::InvalidLauncherEntry {
                path: path.to_path_buf(),
                chord,
                message: "chord key must not be empty".to_string(),
            });
        }

        let spec = match value {
            toml::Value::String(raw_chain) => LauncherAppSpec::Chain(raw_chain),
            toml::Value::Table(_) => {
                let details = value.try_into::<LauncherAppDetails>().map_err(|err| {
                    ConfigError::InvalidLauncherEntry {
                        path: path.to_path_buf(),
                        chord: chord.clone(),
                        message: err.to_string(),
                    }
                })?;
                LauncherAppSpec::Detailed(details)
            }
            other => {
                return Err(ConfigError::LauncherParse {
                    path: path.to_path_buf(),
                    message: format!(
                        "entry `{chord}` must be a string or table, found {}",
                        other.type_str()
                    ),
                });
            }
        };
        let entry = spec.into_entry(&chord, default_launch).map_err(|message| {
            ConfigError::InvalidLauncherEntry {
                path: path.to_path_buf(),
                chord: chord.clone(),
                message,
            }
        })?;

        entries.insert(chord, entry);
    }

    Ok(LauncherTable {
        default_launch,
        entries,
    })
}

/// Read and parse an external `launch-app.toml` file (read-only).
pub fn load_launcher_toml(path: &Path) -> Result<LauncherTable, ConfigError> {
    let content = fs::read_to_string(path).map_err(|source| ConfigError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    parse_launcher_toml(&content, path)
}
