pub mod backend;
pub mod focus;
pub mod foreign_toplevel;
pub mod input;
pub mod ipc_server;
pub mod keybinds;
pub mod launcher;
pub mod logind;
pub mod power;
pub mod render;
pub mod screencopy;
pub mod session;
pub mod state;
pub mod util;
pub mod virtual_pointer;
pub mod watcher;
pub mod xwayland;

use std::env;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, Result};
use kanso_config::{format_errors, load_and_validate, load_from_str, ValidatedConfig};
use tracing::info;

use crate::cli::Cli;
use crate::config_path::default_config_path;

/// Selected Wayland compositor backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendKind {
    Headless,
    Winit,
    Drm,
}

impl BackendKind {
    pub fn resolve(cli: &Cli) -> Self {
        if cli.headless {
            Self::Headless
        } else if cli.winit {
            Self::Winit
        } else if cli.drm {
            Self::Drm
        } else if env::var_os("WAYLAND_DISPLAY").is_some() || env::var_os("DISPLAY").is_some() {
            Self::Winit
        } else {
            Self::Drm
        }
    }
}

/// Entrypoint for running the Linux Wayland compositor.
pub fn run(cli: Cli) -> Result<()> {
    util::block_compositor_signals();
    let backend_kind = BackendKind::resolve(&cli);
    let (config, config_path) = load_initial_config(cli.config.as_deref())?;

    info!(
        backend = ?backend_kind,
        config = config_path
            .as_ref()
            .map(|p| p.display().to_string())
            .as_deref()
            .unwrap_or("<default>"),
        "starting Kanso compositor"
    );

    match backend_kind {
        BackendKind::Headless => backend::headless::run(config, config_path, cli.exit_after_ms),
        BackendKind::Winit => backend::winit::run(config, config_path, cli.exit_after_ms),
        BackendKind::Drm => backend::drm::run(config, config_path, cli.exit_after_ms),
    }
}

fn load_initial_config(explicit: Option<&Path>) -> Result<(ValidatedConfig, Option<PathBuf>)> {
    if let Some(path) = explicit {
        let cfg = load_and_validate(path).map_err(|errs| anyhow!("{}", format_errors(&errs)))?;
        return Ok((cfg, Some(path.to_path_buf())));
    }

    let default_path = default_config_path();
    if default_path.exists() {
        let cfg =
            load_and_validate(&default_path).map_err(|errs| anyhow!("{}", format_errors(&errs)))?;
        return Ok((cfg, Some(default_path)));
    }

    let cfg = load_from_str("", Path::new("<default>"))
        .map_err(|errs| anyhow!("{}", format_errors(&errs)))?;
    Ok((cfg, None))
}
