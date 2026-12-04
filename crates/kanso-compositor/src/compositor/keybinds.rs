use std::collections::{HashMap, HashSet};

use kanso_config::{ActionConfig, KeyCombo, Modifiers, TriggerPhase, ValidatedKeybind};
use kanso_core::{PowerEvent, SnapTarget, WindowId, WorkspaceId};
use kanso_ipc::Event;
use smithay::backend::input::{KeyState, Keycode};
use smithay::input::keyboard::{keysyms, Keysym, KeysymHandle, ModifiersState};
use tracing::{debug, info, warn};

use super::backend::BackendOps;
use super::state::KansoState;
use super::util::{convert_edge, convert_output_mode, spawn_command, spawn_shell};

/// Convert Smithay XKB [`ModifiersState`] to Kanso config [`Modifiers`].
pub fn modifiers_from_smithay(mods: &ModifiersState) -> Modifiers {
    Modifiers {
        ctrl: mods.ctrl,
        super_key: mods.logo,
        alt: mods.alt,
        shift: mods.shift,
    }
}

/// Generate candidate XKB keysym names for a keystroke so layout-shifted bindings
/// like `W-S-1`, `W-S-Tab`, or `W-S-r` match cleanly alongside unshifted keysyms.
pub fn candidate_keysym_names(handle: &KeysymHandle<'_>) -> Vec<String> {
    let mut names = Vec::with_capacity(4);
    push_keysym_variants(handle.modified_sym(), &mut names);
    if let Some(raw) = handle.raw_latin_sym_or_raw_current_sym() {
        push_keysym_variants(raw, &mut names);
    }
    names
}

fn push_keysym_variants(sym: Keysym, out: &mut Vec<String>) {
    if sym == keysyms::KEY_NoSymbol.into() {
        return;
    }
    let name = xkbcommon::xkb::keysym_get_name(sym);
    if name.is_empty() || name == "NoSymbol" {
        return;
    }
    if name == "ISO_Left_Tab" {
        push_unique(out, "Tab".to_string());
    }
    push_unique(out, name.clone());
    if name.len() == 1 {
        let ch = name.as_bytes()[0];
        if ch.is_ascii_uppercase() {
            push_unique(out, (ch as char).to_ascii_lowercase().to_string());
        } else if ch.is_ascii_lowercase() {
            push_unique(out, (ch as char).to_ascii_uppercase().to_string());
        }
    }
}

fn push_unique(out: &mut Vec<String>, val: String) {
    if !out.contains(&val) {
        out.push(val);
    }
}

/// Action decision returned by the keybind filter for a single key event.
#[derive(Debug, Clone)]
pub enum KeyFilterDecision {
    Forward,
    Intercept(Vec<ActionConfig>),
}

/// Stateful tracker keeping `Press` and `Release` bindings independent on the same key combo.
#[derive(Debug, Default)]
pub struct KeybindTracker {
    suppressed_press_keys: HashSet<Keycode>,
    armed_release_combos: HashMap<Keycode, KeyCombo>,
}

impl KeybindTracker {
    pub fn reset(&mut self) {
        self.suppressed_press_keys.clear();
        self.armed_release_combos.clear();
    }

    pub fn evaluate<B: BackendOps + 'static>(
        &mut self,
        state: &KansoState<B>,
        keycode: Keycode,
        key_state: KeyState,
        mods: &ModifiersState,
        handle: &KeysymHandle<'_>,
        shortcuts_inhibited: bool,
    ) -> KeyFilterDecision {
        let cfg_mods = modifiers_from_smithay(mods);
        let sym_names = candidate_keysym_names(handle);

        match key_state {
            KeyState::Pressed => {
                if shortcuts_inhibited {
                    return KeyFilterDecision::Forward;
                }

                let mut matched_press: Option<(KeyCombo, &ValidatedKeybind)> = None;
                let mut matched_release_combo: Option<KeyCombo> = None;

                for sym_name in &sym_names {
                    let combo = KeyCombo {
                        modifiers: cfg_mods,
                        keysym: sym_name.clone(),
                    };
                    let (press_kb, release_kb) = state.config.keybinds_for_combo(&combo);
                    if matched_press.is_none() {
                        if let Some(kb) = press_kb {
                            matched_press = Some((combo.clone(), kb));
                        }
                    }
                    if matched_release_combo.is_none() && release_kb.is_some() {
                        matched_release_combo = Some(combo);
                    }
                    if matched_press.is_some() && matched_release_combo.is_some() {
                        break;
                    }
                }

                if let Some(rel_combo) = matched_release_combo {
                    self.armed_release_combos.insert(keycode, rel_combo);
                }

                if let Some((_, press_kb)) = matched_press {
                    self.suppressed_press_keys.insert(keycode);
                    return KeyFilterDecision::Intercept(vec![press_kb.action.clone()]);
                }

                KeyFilterDecision::Forward
            }
            KeyState::Released => {
                let mut actions = Vec::new();
                let was_suppressed = self.suppressed_press_keys.remove(&keycode);

                if let Some(armed_combo) = self.armed_release_combos.remove(&keycode) {
                    if !shortcuts_inhibited {
                        if let Some(kb) = state
                            .config
                            .lookup_keybind(&armed_combo, TriggerPhase::Release)
                        {
                            actions.push(kb.action.clone());
                        }
                    }
                } else if !shortcuts_inhibited {
                    for sym_name in &sym_names {
                        let combo = KeyCombo {
                            modifiers: cfg_mods,
                            keysym: sym_name.clone(),
                        };
                        if let Some(kb) = state.config.lookup_keybind(&combo, TriggerPhase::Release)
                        {
                            actions.push(kb.action.clone());
                            break;
                        }
                    }
                }

                if was_suppressed || !actions.is_empty() {
                    KeyFilterDecision::Intercept(actions)
                } else {
                    KeyFilterDecision::Forward
                }
            }
        }
    }
}

impl<B: BackendOps + 'static> KansoState<B> {
    /// Execute a list of intercepted keybind actions.
    pub fn execute_keybind_actions(&mut self, actions: Vec<ActionConfig>) {
        for action in actions {
            self.execute_action(action);
        }
    }

    /// Execute a single configured [`ActionConfig`] against compositor state.
    pub fn execute_action(&mut self, action: ActionConfig) {
        if self.power.is_locked() {
            debug!(
                ?action,
                "ignoring compositor keybind while session is locked"
            );
            return;
        }

        match action {
            ActionConfig::Exec(argv) => {
                let env = self.spawn_env();
                spawn_command(&argv, &env);
            }
            ActionConfig::ExecShell(cmd) => {
                let env = self.spawn_env();
                spawn_shell(&cmd, &env);
            }
            ActionConfig::Close => {
                self.on_demand_layer_focus = None;
                if let Some(id) = self.wm.focused_window() {
                    self.close_window(id);
                }
            }
            ActionConfig::ToggleMaximize => {
                if let Some(id) = self.wm.focused_window() {
                    self.toggle_maximize_window(id);
                }
            }
            ActionConfig::ToggleFullscreen => {
                if let Some(id) = self.wm.focused_window() {
                    self.toggle_fullscreen_window(id, None);
                }
            }
            ActionConfig::Minimize => {
                self.on_demand_layer_focus = None;
                if let Some(id) = self.wm.focused_window() {
                    self.set_window_minimized(id, true);
                }
            }
            ActionConfig::UnminimizeLast => {
                self.on_demand_layer_focus = None;
                let prev_ws = self.wm.active_workspace().get();
                if self.wm.unminimize_last().is_some() {
                    self.sync_wm_to_wayland();
                    self.broadcast_workspace_change_if_needed(prev_ws);
                }
            }
            ActionConfig::ToggleAlwaysOnTop => {
                if let Some(id) = self.wm.focused_window() {
                    if let Err(err) = self.wm.toggle_always_on_top(id) {
                        warn!(?err, "failed toggling always_on_top");
                    } else {
                        self.sync_wm_to_wayland();
                    }
                }
            }
            ActionConfig::Snap { edge } => {
                if let Some(id) = self.wm.focused_window() {
                    self.snap_window(id, SnapTarget::Half(convert_edge(edge)));
                }
            }
            ActionConfig::MruPingPong => {
                self.on_demand_layer_focus = None;
                let prev_ws = self.wm.active_workspace().get();
                if self.wm.mru_ping_pong().is_some() {
                    self.sync_wm_to_wayland();
                    self.broadcast_workspace_change_if_needed(prev_ws);
                }
            }
            ActionConfig::NextWindow => {
                self.on_demand_layer_focus = None;
                let prev_ws = self.wm.active_workspace().get();
                if self.wm.mru_cycle(1).is_some() {
                    self.sync_wm_to_wayland();
                    self.broadcast_workspace_change_if_needed(prev_ws);
                }
            }
            ActionConfig::PreviousWindow => {
                self.on_demand_layer_focus = None;
                let prev_ws = self.wm.active_workspace().get();
                if self.wm.mru_cycle(-1).is_some() {
                    self.sync_wm_to_wayland();
                    self.broadcast_workspace_change_if_needed(prev_ws);
                }
            }
            ActionConfig::GoToWorkspace(raw_ws) => {
                if let Err(err) = self.go_to_workspace(raw_ws) {
                    warn!(error = %err, workspace = raw_ws, "go_to_workspace failed");
                }
            }
            ActionConfig::NextWorkspace => {
                self.switch_workspace_relative(1);
            }
            ActionConfig::PreviousWorkspace => {
                self.switch_workspace_relative(-1);
            }
            ActionConfig::SendToWorkspace { workspace, follow } => {
                if let Some(id) = self.wm.focused_window() {
                    if let Err(err) = self.send_window_to_workspace(id, workspace, follow) {
                        warn!(error = %err, workspace, "send_to_workspace failed");
                    }
                }
            }
            ActionConfig::SetOutputMode(mode_cfg) => {
                let mode = convert_output_mode(mode_cfg);
                self.set_output_mode(mode);
            }
            ActionConfig::Lock { skip_fade } => {
                self.lock_session(skip_fade);
            }
            ActionConfig::ReloadConfig => {
                if let Err(err) = self.reload_config() {
                    warn!(error = %err, "config hot-reload failed; keeping active config");
                }
            }
            ActionConfig::Quit => {
                info!("compositor quit requested");
                self.request_quit();
            }
            ActionConfig::ToggleCaffeine => {
                self.handle_power_event(PowerEvent::ToggleCaffeine);
            }
            ActionConfig::LaunchApp {
                candidates,
                launch_mode,
            } => {
                self.launch_app_candidates(&candidates, launch_mode);
            }
        }
    }

    pub fn close_window(&mut self, id: WindowId) {
        if let Some(managed) = self.windows.get(&id) {
            managed.toplevel.send_close();
        }
    }

    pub fn toggle_maximize_window(&mut self, id: WindowId) {
        let Some(output) = self.output_for_window(id) else {
            return;
        };
        let workarea = self.workarea_for_output(&output);
        let out_id = kanso_core::OutputId::new(output.name());
        if let Err(err) = self.wm.toggle_maximize(id, workarea, out_id) {
            warn!(?err, "failed toggling maximize");
            return;
        }
        self.sync_wm_to_wayland();
    }

    pub fn toggle_fullscreen_window(
        &mut self,
        id: WindowId,
        preferred_output: Option<smithay::output::Output>,
    ) {
        let output = preferred_output.or_else(|| self.output_for_window(id));
        let Some(output) = output else {
            return;
        };
        let out_rect = self.output_logical_rect(&output);
        let out_id = kanso_core::OutputId::new(output.name());
        let _ = self.wm.set_window_output(id, out_id);
        if let Err(err) = self.wm.toggle_fullscreen(id, out_rect) {
            warn!(?err, "failed toggling fullscreen");
            return;
        }
        self.sync_wm_to_wayland();
    }

    pub fn set_window_minimized(&mut self, id: WindowId, minimized: bool) {
        if let Err(err) = self.wm.set_minimized(id, minimized) {
            warn!(?err, "failed setting minimized state");
            return;
        }
        self.sync_wm_to_wayland();
    }

    pub fn snap_window(&mut self, id: WindowId, target: SnapTarget) {
        let Some(output) = self.output_for_window(id) else {
            return;
        };
        let workarea = self.workarea_for_output(&output);
        let scale = output.current_scale().fractional_scale();
        if let Err(err) = self.wm.snap_to_target_scaled(id, target, workarea, scale) {
            warn!(?err, "failed snapping window");
            return;
        }
        self.sync_wm_to_wayland();
    }

    pub fn go_to_workspace(&mut self, raw_ws: u8) -> Result<(), String> {
        let Some(ws) = WorkspaceId::new(raw_ws) else {
            return Err(format!("invalid workspace `{raw_ws}` (must be >= 1)"));
        };
        self.on_demand_layer_focus = None;
        let prev = self.wm.active_workspace().get();
        if let Err(err) = self.wm.switch_workspace(ws) {
            return Err(err.to_string());
        }
        self.sync_wm_to_wayland();
        self.broadcast_workspace_change_if_needed(prev);
        Ok(())
    }

    pub fn switch_workspace_relative(&mut self, delta: isize) {
        self.on_demand_layer_focus = None;
        let prev = self.wm.active_workspace().get();
        let _ = self.wm.switch_workspace_relative(delta);
        self.sync_wm_to_wayland();
        self.broadcast_workspace_change_if_needed(prev);
    }

    pub fn send_window_to_workspace(
        &mut self,
        id: WindowId,
        raw_ws: u8,
        follow: bool,
    ) -> Result<(), String> {
        let Some(ws) = WorkspaceId::new(raw_ws) else {
            return Err(format!("invalid workspace `{raw_ws}` (must be >= 1)"));
        };
        self.on_demand_layer_focus = None;
        let prev = self.wm.active_workspace().get();
        if let Err(err) = self.wm.send_to_workspace(id, ws, follow) {
            return Err(err.to_string());
        }
        self.sync_wm_to_wayland();
        self.broadcast_workspace_change_if_needed(prev);
        Ok(())
    }

    pub fn broadcast_workspace_change_if_needed(&mut self, previous: u8) {
        let current = self.wm.active_workspace().get();
        if previous != current {
            let output_name = self.primary_enabled_output().map(|o| o.name());
            self.ipc.broadcast_event(&Event::WorkspaceChanged {
                workspace: current,
                previous: Some(previous),
                output: output_name,
            });
        }
    }

    pub fn output_for_window(&self, id: WindowId) -> Option<smithay::output::Output> {
        if let Some(win_state) = self.wm.window(id) {
            if let Some(found) = self.output_by_name(win_state.output.as_str()) {
                return Some(found);
            }
        }
        self.primary_enabled_output()
    }
}
