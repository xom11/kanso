use std::env;
use std::path::{Path, PathBuf};

/// Resolve the default configuration path (`$XDG_CONFIG_HOME/kanso/config.toml`
/// or `$HOME/.config/kanso/config.toml`).
pub fn default_config_path() -> PathBuf {
    if let Some(xdg) = env::var_os("XDG_CONFIG_HOME") {
        let xdg_path = PathBuf::from(xdg);
        if !xdg_path.as_os_str().is_empty() {
            return xdg_path.join("kanso").join("config.toml");
        }
    }

    if let Some(home) = env::var_os("HOME") {
        let home_path = PathBuf::from(home);
        if !home_path.as_os_str().is_empty() {
            return home_path.join(".config").join("kanso").join("config.toml");
        }
    }

    PathBuf::from("kanso.toml")
}

/// Choose the explicit `--config` path if supplied, otherwise [`default_config_path`].
pub fn resolve_config_path(explicit: Option<&Path>) -> PathBuf {
    match explicit {
        Some(path) => path.to_path_buf(),
        None => default_config_path(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_prefers_explicit_path() {
        let p = Path::new("/tmp/custom-kanso.toml");
        assert_eq!(resolve_config_path(Some(p)), p);
    }

    #[test]
    fn default_config_path_ends_with_kanso_config_toml() {
        let p = default_config_path();
        let file_name = p.file_name().and_then(|s| s.to_str());
        assert!(matches!(file_name, Some("config.toml" | "kanso.toml")));
    }
}
