#![forbid(unsafe_code)]

//! Strictly-validated TOML configuration loader, include resolver, and validator for Kanso.

pub mod error;
pub mod keybind;
pub mod launcher;
pub mod loader;
pub mod schema;

pub use error::{format_errors, ConfigError};
pub use keybind::{KeyCombo, Modifiers, TriggerPhase};
pub use launcher::{
    load_launcher_toml, parse_candidate_chain, parse_launcher_toml, LaunchMode, LauncherAppDetails,
    LauncherAppSpec, LauncherConfig, LauncherEntry, LauncherTable,
};
pub use loader::{expand_tilde, expand_tilde_with_home, load_and_validate, load_from_str};
pub use schema::{
    ActionConfig, AutostartCommand, AutostartConfig, Config, DecorationMode, EdgeConfig,
    GeneralConfig, HardwareConfig, IdleConfig, InputConfig, KeybindConfig, KeyboardConfig,
    MruScope, OutputModeConfig, OutputsConfig, PointerConfig, ScaleRuleConfig, ScrollMethod,
    TouchpadConfig, ValidatedConfig, ValidatedKeybind, ValidatedWindowRule, WindowRuleConfig,
    XwaylandConfig,
};

pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}
