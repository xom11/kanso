use std::fmt;
use std::path::PathBuf;

use thiserror::Error;

/// Errors returned while loading, resolving, or validating Kanso configuration.
#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("{path}: I/O error: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("{path}: TOML syntax error: {message}")]
    TomlParse { path: PathBuf, message: String },

    #[error("{path}: schema validation error: {message}")]
    Schema { path: PathBuf, message: String },

    #[error("{included_from}: included file not found: {path}")]
    IncludeNotFound {
        path: PathBuf,
        included_from: PathBuf,
    },

    #[error("{path}: invalid include glob pattern `{pattern}`: {message}")]
    InvalidGlob {
        path: PathBuf,
        pattern: String,
        message: String,
    },

    #[error("include cycle detected: {}", format_cycle_chain(.chain))]
    IncludeCycle { chain: Vec<PathBuf> },

    #[error("{path}: invalid `include` directive: {message}")]
    InvalidIncludeField { path: PathBuf, message: String },

    #[error("{path}: invalid keybind `{key}`: {message}")]
    InvalidKeybind {
        path: PathBuf,
        key: String,
        message: String,
    },

    #[error("{path}: invalid action for keybind `{key}`: {message}")]
    InvalidAction {
        path: PathBuf,
        key: String,
        message: String,
    },

    #[error("{path}: invalid regex in window rule `{field}` (`{pattern}`): {message}")]
    InvalidRegex {
        path: PathBuf,
        field: &'static str,
        pattern: String,
        message: String,
    },

    #[error("{path}: invalid value for `{field}`: {message}")]
    InvalidValue {
        path: PathBuf,
        field: &'static str,
        message: String,
    },

    #[error("{path}: launcher config parse error: {message}")]
    LauncherParse { path: PathBuf, message: String },

    #[error("{path}: invalid launcher entry `{chord}`: {message}")]
    InvalidLauncherEntry {
        path: PathBuf,
        chord: String,
        message: String,
    },
}

fn format_cycle_chain(chain: &[PathBuf]) -> String {
    chain
        .iter()
        .map(|p| p.display().to_string())
        .collect::<Vec<_>>()
        .join(" -> ")
}

/// Format a slice of configuration errors into a readable multi-line diagnostic string.
pub fn format_errors(errors: &[ConfigError]) -> String {
    let mut out = String::new();
    for (idx, err) in errors.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let _ = fmt::Write::write_fmt(&mut out, format_args!("error[{}]: {err}", idx + 1));
    }
    out
}
