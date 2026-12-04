use std::collections::BTreeMap;
use std::path::PathBuf;

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::keybind::{KeyCombo, TriggerPhase};
use crate::launcher::{LaunchMode, LauncherConfig, LauncherTable};

/// Window decoration preference.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecorationMode {
    #[default]
    Client,
    Server,
}

/// Scope for MRU window history (`MruPingPong`, `NextWindow`, `PreviousWindow`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MruScope {
    #[default]
    Global,
    Workspace,
}

/// Libinput touchpad scroll method.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScrollMethod {
    #[default]
    TwoFinger,
    Edge,
    None,
}

/// Multi-monitor output layout policy.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputModeConfig {
    #[default]
    Extend,
    External,
    Internal,
}

/// Snap target edge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EdgeConfig {
    Left,
    Right,
    Up,
    Down,
}

/// Root TOML configuration structure for Kanso.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub include: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub general: GeneralConfig,
    pub input: InputConfig,
    pub outputs: OutputsConfig,
    pub idle: IdleConfig,
    pub hardware: HardwareConfig,
    pub xwayland: XwaylandConfig,
    pub launcher: Option<LauncherConfig>,
    pub autostart: Vec<AutostartConfig>,
    pub keybinds: BTreeMap<String, ActionConfig>,
    pub keybind: Vec<KeybindConfig>,
    pub window_rule: Vec<WindowRuleConfig>,
}

/// `[general]` section.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GeneralConfig {
    pub decoration: DecorationMode,
    pub gap: i32,
    pub workspaces: u8,
    pub animations: bool,
    pub cursor_theme: String,
    pub cursor_size: u32,
    pub mru_scope: MruScope,
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            decoration: DecorationMode::Client,
            gap: 0,
            workspaces: 4,
            animations: false,
            cursor_theme: "Adwaita".to_string(),
            cursor_size: 24,
            mru_scope: MruScope::Global,
        }
    }
}

/// `[input]` section.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct InputConfig {
    pub touchpad: TouchpadConfig,
    pub pointer: PointerConfig,
    pub keyboard: KeyboardConfig,
}

/// `[input.touchpad]` section.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TouchpadConfig {
    pub natural_scroll: bool,
    pub tap: bool,
    pub disable_while_typing: bool,
    pub middle_emulation: bool,
    pub scroll_method: ScrollMethod,
    pub accel_speed: f64,
}

impl Default for TouchpadConfig {
    fn default() -> Self {
        Self {
            natural_scroll: true,
            tap: true,
            disable_while_typing: true,
            middle_emulation: true,
            scroll_method: ScrollMethod::TwoFinger,
            accel_speed: -0.3,
        }
    }
}

/// `[input.pointer]` section.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PointerConfig {
    pub accel_speed: f64,
}

impl Default for PointerConfig {
    fn default() -> Self {
        Self { accel_speed: -0.2 }
    }
}

/// `[input.keyboard]` section.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct KeyboardConfig {
    pub repeat_rate: i32,
    pub repeat_delay: i32,
    pub xkb_layout: String,
    pub xkb_variant: String,
}

impl Default for KeyboardConfig {
    fn default() -> Self {
        Self {
            repeat_rate: 30,
            repeat_delay: 300,
            xkb_layout: "us".to_string(),
            xkb_variant: String::new(),
        }
    }
}

/// `[outputs]` section.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OutputsConfig {
    pub mode: OutputModeConfig,
    pub lid_closed_external_only: bool,
    pub scale_rules: Vec<ScaleRuleConfig>,
    pub before_wake_hook: Option<String>,
    pub on_external_connected_cmd: Option<String>,
    pub state_file: Option<String>,
    pub launcher_file: Option<String>,
}

impl Default for OutputsConfig {
    fn default() -> Self {
        Self {
            mode: OutputModeConfig::Extend,
            lid_closed_external_only: true,
            scale_rules: vec![
                ScaleRuleConfig {
                    min_width: 3840,
                    scale: 2.0,
                },
                ScaleRuleConfig {
                    min_width: 0,
                    scale: 1.25,
                },
            ],
            before_wake_hook: None,
            on_external_connected_cmd: None,
            state_file: None,
            launcher_file: None,
        }
    }
}

/// Threshold rule assigning output scale by physical pixel width.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScaleRuleConfig {
    pub min_width: u32,
    pub scale: f64,
}

/// `[idle]` section.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct IdleConfig {
    pub blank_when_locked_secs: u64,
    pub lock_secs: u64,
    pub blank_secs: u64,
    pub suspend_secs: u64,
    pub lock_cmd: Option<String>,
    pub fade_cmd: Option<String>,
    pub suspend_cmd: Option<String>,
    pub caffeine_inhibit_logind: bool,
}

impl Default for IdleConfig {
    fn default() -> Self {
        Self {
            blank_when_locked_secs: 10,
            lock_secs: 3600,
            blank_secs: 3610,
            suspend_secs: 3620,
            lock_cmd: None,
            fade_cmd: None,
            suspend_cmd: None,
            caffeine_inhibit_logind: true,
        }
    }
}

/// `[hardware]` section.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HardwareConfig {
    pub drm_devices: Vec<String>,
    pub explicit_sync: bool,
    pub hardware_cursors: bool,
    pub direct_scanout: bool,
}

impl Default for HardwareConfig {
    fn default() -> Self {
        Self {
            drm_devices: Vec::new(),
            explicit_sync: true,
            hardware_cursors: true,
            direct_scanout: true,
        }
    }
}

/// `[xwayland]` section.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct XwaylandConfig {
    pub enabled: bool,
    pub satellite: bool,
    pub binary: String,
}

impl Default for XwaylandConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            satellite: true,
            binary: "xwayland-satellite".to_string(),
        }
    }
}

/// `[[autostart]]` entry executed once when Kanso starts.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AutostartConfig {
    pub exec: Vec<String>,
    pub exec_shell: Option<String>,
}

/// `[[keybind]]` entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KeybindConfig {
    pub key: String,
    #[serde(default)]
    pub on: TriggerPhase,
    pub action: ActionConfig,
}

/// Action executed by a keybind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionConfig {
    Exec(Vec<String>),
    ExecShell(String),
    Close,
    ToggleMaximize,
    ToggleFullscreen,
    Minimize,
    UnminimizeLast,
    ToggleAlwaysOnTop,
    Snap {
        edge: EdgeConfig,
    },
    MruPingPong,
    NextWindow,
    PreviousWindow,
    GoToWorkspace(u8),
    NextWorkspace,
    PreviousWorkspace,
    SendToWorkspace {
        workspace: u8,
        #[serde(default)]
        follow: bool,
    },
    SetOutputMode(OutputModeConfig),
    Lock {
        #[serde(default)]
        skip_fade: bool,
    },
    ReloadConfig,
    Quit,
    ToggleCaffeine,
    LaunchApp {
        candidates: Vec<String>,
        #[serde(default)]
        launch_mode: LaunchMode,
    },
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum RawActionConfig {
    Exec(Vec<String>),
    ExecShell(String),
    Close,
    ToggleMaximize,
    ToggleFullscreen,
    Minimize,
    UnminimizeLast,
    ToggleAlwaysOnTop,
    Snap {
        edge: EdgeConfig,
    },
    MruPingPong,
    NextWindow,
    PreviousWindow,
    GoToWorkspace(u8),
    NextWorkspace,
    PreviousWorkspace,
    SendToWorkspace {
        workspace: u8,
        #[serde(default)]
        follow: bool,
    },
    SetOutputMode(OutputModeConfig),
    Lock {
        #[serde(default)]
        skip_fade: bool,
    },
    ReloadConfig,
    Quit,
    ToggleCaffeine,
    LaunchApp {
        candidates: Vec<String>,
        #[serde(default)]
        launch_mode: LaunchMode,
    },
}

impl From<RawActionConfig> for ActionConfig {
    fn from(raw: RawActionConfig) -> Self {
        match raw {
            RawActionConfig::Exec(argv) => Self::Exec(argv),
            RawActionConfig::ExecShell(cmd) => Self::ExecShell(cmd),
            RawActionConfig::Close => Self::Close,
            RawActionConfig::ToggleMaximize => Self::ToggleMaximize,
            RawActionConfig::ToggleFullscreen => Self::ToggleFullscreen,
            RawActionConfig::Minimize => Self::Minimize,
            RawActionConfig::UnminimizeLast => Self::UnminimizeLast,
            RawActionConfig::ToggleAlwaysOnTop => Self::ToggleAlwaysOnTop,
            RawActionConfig::Snap { edge } => Self::Snap { edge },
            RawActionConfig::MruPingPong => Self::MruPingPong,
            RawActionConfig::NextWindow => Self::NextWindow,
            RawActionConfig::PreviousWindow => Self::PreviousWindow,
            RawActionConfig::GoToWorkspace(ws) => Self::GoToWorkspace(ws),
            RawActionConfig::NextWorkspace => Self::NextWorkspace,
            RawActionConfig::PreviousWorkspace => Self::PreviousWorkspace,
            RawActionConfig::SendToWorkspace { workspace, follow } => {
                Self::SendToWorkspace { workspace, follow }
            }
            RawActionConfig::SetOutputMode(mode) => Self::SetOutputMode(mode),
            RawActionConfig::Lock { skip_fade } => Self::Lock { skip_fade },
            RawActionConfig::ReloadConfig => Self::ReloadConfig,
            RawActionConfig::Quit => Self::Quit,
            RawActionConfig::ToggleCaffeine => Self::ToggleCaffeine,
            RawActionConfig::LaunchApp {
                candidates,
                launch_mode,
            } => Self::LaunchApp {
                candidates,
                launch_mode,
            },
        }
    }
}

impl<'de> Deserialize<'de> for ActionConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct ActionVisitor;

        impl<'de> serde::de::Visitor<'de> for ActionVisitor {
            type Value = ActionConfig;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("an action name string, exec command array, or action table")
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                if value == "lock" {
                    return Ok(ActionConfig::Lock { skip_fade: false });
                }
                RawActionConfig::deserialize(serde::de::value::StrDeserializer::new(value))
                    .map(ActionConfig::from)
            }

            fn visit_seq<A>(self, seq: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::SeqAccess<'de>,
            {
                let argv =
                    Vec::<String>::deserialize(serde::de::value::SeqAccessDeserializer::new(seq))?;
                Ok(ActionConfig::Exec(argv))
            }

            fn visit_map<M>(self, map: M) -> Result<Self::Value, M::Error>
            where
                M: serde::de::MapAccess<'de>,
            {
                RawActionConfig::deserialize(serde::de::value::MapAccessDeserializer::new(map))
                    .map(ActionConfig::from)
            }
        }

        deserializer.deserialize_any(ActionVisitor)
    }
}

/// `[[window_rule]]` entry.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WindowRuleConfig {
    pub app_id: Option<String>,
    pub title: Option<String>,
    pub workspace: Option<u8>,
    pub always_on_top: Option<bool>,
    pub decoration: Option<DecorationMode>,
    pub inhibit_idle: Option<bool>,
}

/// Validated startup command derived from an `[[autostart]]` entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutostartCommand {
    Exec(Vec<String>),
    ExecShell(String),
}

/// Parsed and validated keybind with its source config file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedKeybind {
    pub combo: KeyCombo,
    pub on: TriggerPhase,
    pub action: ActionConfig,
    pub source_file: PathBuf,
}

/// Window rule with pre-compiled regular expressions.
#[derive(Debug, Clone)]
pub struct ValidatedWindowRule {
    pub app_id: Option<Regex>,
    pub title: Option<Regex>,
    pub workspace: Option<u8>,
    pub always_on_top: Option<bool>,
    pub decoration: Option<DecorationMode>,
    pub inhibit_idle: Option<bool>,
    pub source_file: PathBuf,
}

impl ValidatedWindowRule {
    /// Returns `true` if all configured matchers match the window's `app_id` and `title`.
    pub fn matches(&self, app_id: Option<&str>, title: Option<&str>) -> bool {
        if let Some(ref re) = self.app_id {
            match app_id {
                Some(val) if re.is_match(val) => {}
                _ => return false,
            }
        }
        if let Some(ref re) = self.title {
            match title {
                Some(val) if re.is_match(val) => {}
                _ => return false,
            }
        }
        true
    }
}

/// Fully validated, ready-to-apply configuration bundle.
#[derive(Debug, Clone)]
pub struct ValidatedConfig {
    pub config: Config,
    pub autostart: Vec<AutostartCommand>,
    pub keybinds: Vec<ValidatedKeybind>,
    pub(crate) keybind_index: BTreeMap<(KeyCombo, TriggerPhase), usize>,
    pub window_rules: Vec<ValidatedWindowRule>,
    pub launcher_table: Option<LauncherTable>,
    pub launcher_file: Option<PathBuf>,
    pub loaded_files: Vec<PathBuf>,
    pub watch_aliases: Vec<PathBuf>,
}

impl ValidatedConfig {
    /// Look up the effective keybind for `(combo, phase)`.
    /// `Press` and `Release` bindings on the same key are indexed independently.
    pub fn lookup_keybind(
        &self,
        combo: &KeyCombo,
        phase: TriggerPhase,
    ) -> Option<&ValidatedKeybind> {
        self.keybind_index
            .get(&(combo.clone(), phase))
            .and_then(|&idx| self.keybinds.get(idx))
    }

    /// Look up both `Press` and `Release` bindings configured for `combo`.
    pub fn keybinds_for_combo(
        &self,
        combo: &KeyCombo,
    ) -> (Option<&ValidatedKeybind>, Option<&ValidatedKeybind>) {
        (
            self.lookup_keybind(combo, TriggerPhase::Press),
            self.lookup_keybind(combo, TriggerPhase::Release),
        )
    }

    /// Resolve the default scale factor for an output width from `outputs.scale_rules`.
    pub fn scale_for_width(&self, width: u32) -> f64 {
        for rule in &self.config.outputs.scale_rules {
            if width >= rule.min_width {
                return rule.scale;
            }
        }
        1.0
    }

    /// Return all validated window rules matching `(app_id, title)` in config order.
    pub fn matching_window_rules(
        &self,
        app_id: Option<&str>,
        title: Option<&str>,
    ) -> Vec<&ValidatedWindowRule> {
        self.window_rules
            .iter()
            .filter(|rule| rule.matches(app_id, title))
            .collect()
    }

    /// Return deduplicated paths of all loaded config files, optional external launcher file,
    /// and pre-canonical symlink aliases.
    pub fn watched_files(&self) -> Vec<PathBuf> {
        let mut out = Vec::with_capacity(self.loaded_files.len() + self.watch_aliases.len() + 1);
        for file in self
            .loaded_files
            .iter()
            .chain(self.launcher_file.iter())
            .chain(self.watch_aliases.iter())
        {
            if !out.contains(file) {
                out.push(file.clone());
            }
        }
        out
    }
}
