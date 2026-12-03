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

/// Optional `[launcher]` section inside `config.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LauncherConfig {
    pub file: Option<String>,
    pub command_template: Option<String>,
    pub default_launch: LaunchMode,
}

/// A single chord binding parsed from `launch-app.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LauncherEntry {
    pub chord: String,
    pub candidates: Vec<String>,
    pub launch: LaunchMode,
}

/// Parsed contents of an external `launch-app.toml` file.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct LauncherTable {
    pub default_launch: LaunchMode,
    pub entries: BTreeMap<String, LauncherEntry>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawLauncherTableEntry {
    app: String,
    #[serde(default)]
    launch: Option<LaunchMode>,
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
        if chord == "launch" {
            continue;
        }
        if chord.trim().is_empty() {
            return Err(ConfigError::InvalidLauncherEntry {
                path: path.to_path_buf(),
                chord,
                message: "chord key must not be empty".to_string(),
            });
        }

        let entry = match value {
            toml::Value::String(raw_chain) => {
                let candidates = parse_candidate_chain(&raw_chain).map_err(|message| {
                    ConfigError::InvalidLauncherEntry {
                        path: path.to_path_buf(),
                        chord: chord.clone(),
                        message,
                    }
                })?;
                LauncherEntry {
                    chord: chord.clone(),
                    candidates,
                    launch: default_launch,
                }
            }
            toml::Value::Table(_) => {
                let raw_entry = value.try_into::<RawLauncherTableEntry>().map_err(|err| {
                    ConfigError::InvalidLauncherEntry {
                        path: path.to_path_buf(),
                        chord: chord.clone(),
                        message: err.to_string(),
                    }
                })?;
                let candidates = parse_candidate_chain(&raw_entry.app).map_err(|message| {
                    ConfigError::InvalidLauncherEntry {
                        path: path.to_path_buf(),
                        chord: chord.clone(),
                        message,
                    }
                })?;
                LauncherEntry {
                    chord: chord.clone(),
                    candidates,
                    launch: raw_entry.launch.unwrap_or(default_launch),
                }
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
