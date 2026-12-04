use std::collections::HashMap;

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::error::CoreError;
use crate::geometry::{
    compute_snap_rect, sanitize_rect, snap_logical_to_pixel_grid, DecorationMode, Edge,
    LogicalRect, OutputId, SnapTarget, WindowId, WorkspaceId,
};

/// Default number of workspaces created by [`StackingManager::default`].
pub const DEFAULT_WORKSPACE_COUNT: u8 = 4;

/// Default gap between snapped windows in logical pixels.
pub const DEFAULT_GAP: i32 = 0;

/// Tracked state of a single managed window inside [`StackingManager`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WindowState {
    /// Unique compositor-assigned window identifier.
    pub id: WindowId,
    /// Wayland `app_id` (or XWayland class).
    pub app_id: String,
    /// Window title.
    pub title: String,
    /// Workspace currently containing the window.
    pub workspace: WorkspaceId,
    /// Output on which the window currently resides.
    pub output: OutputId,
    /// Current logical geometry of the window.
    pub rect: LogicalRect,
    /// Saved floating rectangle and output before maximizing.
    pub pre_max: Option<(LogicalRect, OutputId)>,
    /// Saved rectangle before entering fullscreen mode.
    pub pre_fullscreen: Option<LogicalRect>,
    /// Whether the window is currently maximized.
    pub maximized: bool,
    /// Whether the window is currently fullscreen.
    pub fullscreen: bool,
    /// Whether the window is currently minimized / hidden.
    pub minimized: bool,
    /// Whether the window floats in the `always_on_top` Z-order tier.
    pub always_on_top: bool,
    /// Whether this window currently inhibits compositor idle timers.
    pub inhibit_idle: bool,
    /// Negotiated decoration mode (`Client` or `Server`).
    pub decoration: DecorationMode,
    /// Active snap target if the window is currently snapped.
    #[serde(default)]
    pub snapped: Option<SnapTarget>,
    /// Whether the window geometry currently reflects a WM-imposed size.
    #[serde(default)]
    pub has_wm_size: bool,
}

/// Declarative rule matched against newly mapped windows.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct WindowRuleSpec {
    /// Optional regex matched against `WindowState::app_id`.
    pub app_id_regex: Option<String>,
    /// Optional regex matched against `WindowState::title`.
    pub title_regex: Option<String>,
    /// Optional workspace override applied when the window opens.
    pub workspace: Option<WorkspaceId>,
    /// Optional `always_on_top` flag applied on match.
    pub always_on_top: Option<bool>,
    /// Optional decoration preference applied on match.
    pub decoration: Option<DecorationMode>,
    /// Optional idle-inhibition override applied on match.
    pub inhibit_idle: Option<bool>,
    /// Optional initial geometry override (clamped to the output workarea).
    pub initial_rect: Option<LogicalRect>,
}

/// Scope used by MRU ping-pong and MRU cycle operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MruScope {
    /// Restrict MRU candidates to non-minimized windows on the active workspace.
    #[default]
    ActiveWorkspace,
    /// Consider all non-minimized windows across every workspace.
    Global,
}

#[derive(Debug, Clone, Default)]
struct RuleMatchState {
    workspace: Option<WorkspaceId>,
    always_on_top: Option<bool>,
    decoration: Option<DecorationMode>,
    inhibit_idle: Option<bool>,
    initial_rect: Option<LogicalRect>,
}

#[derive(Debug, Clone)]
struct CompiledWindowRule {
    spec: WindowRuleSpec,
    app_id_re: Option<Regex>,
    title_re: Option<Regex>,
}

impl CompiledWindowRule {
    fn compile(spec: WindowRuleSpec, max_workspaces: u8) -> Result<Self, CoreError> {
        if let Some(ws) = spec.workspace {
            validate_workspace(ws, max_workspaces)?;
        }
        let app_id_re = match spec.app_id_regex.as_deref() {
            Some(pattern) => {
                Some(
                    Regex::new(pattern).map_err(|err| CoreError::InvalidRuleRegex {
                        pattern: pattern.to_owned(),
                        message: err.to_string(),
                    })?,
                )
            }
            None => None,
        };
        let title_re = match spec.title_regex.as_deref() {
            Some(pattern) => {
                Some(
                    Regex::new(pattern).map_err(|err| CoreError::InvalidRuleRegex {
                        pattern: pattern.to_owned(),
                        message: err.to_string(),
                    })?,
                )
            }
            None => None,
        };
        Ok(Self {
            spec,
            app_id_re,
            title_re,
        })
    }

    fn matches(&self, app_id: &str, title: &str) -> bool {
        let app_ok = self.app_id_re.as_ref().is_none_or(|re| re.is_match(app_id));
        let title_ok = self.title_re.as_ref().is_none_or(|re| re.is_match(title));
        app_ok && title_ok
    }
}

#[derive(Debug, Clone)]
struct MruCycleSession {
    snapshot: Vec<WindowId>,
    index: usize,
    original_focused: Option<WindowId>,
    original_workspace: WorkspaceId,
}

/// Pure Rust stacking window manager with true MRU focus history,
/// strict 3-tier Z-ordering, window rules, and instant 0 ms snapping.
#[derive(Debug, Clone)]
pub struct StackingManager {
    windows: HashMap<WindowId, WindowState>,
    /// Front (`mru[0]`) is the most recently focused window.
    mru: Vec<WindowId>,
    /// Bottom (`stack_order[0]`) to top (`last`), ordered within each Z-tier.
    stack_order: Vec<WindowId>,
    focused: Option<WindowId>,
    active_workspace: WorkspaceId,
    workspace_count: u8,
    gap: i32,
    default_decoration: DecorationMode,
    mru_scope: MruScope,
    rules: Vec<CompiledWindowRule>,
    cycle_session: Option<MruCycleSession>,
    next_id: u64,
}

impl Default for StackingManager {
    fn default() -> Self {
        Self::new(DEFAULT_WORKSPACE_COUNT, DEFAULT_GAP)
    }
}

impl StackingManager {
    /// Creates a new [`StackingManager`] with `workspace_count` (`>= 1`) and `gap` (`>= 0`).
    pub fn new(workspace_count: u8, gap: i32) -> Self {
        Self {
            windows: HashMap::new(),
            mru: Vec::new(),
            stack_order: Vec::new(),
            focused: None,
            active_workspace: WorkspaceId(1),
            workspace_count: workspace_count.max(1),
            gap: gap.max(0),
            default_decoration: DecorationMode::default(),
            mru_scope: MruScope::default(),
            rules: Vec::new(),
            cycle_session: None,
            next_id: 1,
        }
    }

    /// Returns the configured number of workspaces.
    pub const fn workspace_count(&self) -> u8 {
        self.workspace_count
    }

    /// Returns the currently active workspace.
    pub const fn active_workspace(&self) -> WorkspaceId {
        self.active_workspace
    }

    /// Returns the configured logical gap between snapped windows.
    pub const fn gap(&self) -> i32 {
        self.gap
    }

    /// Updates the logical gap between snapped windows (clamped to `>= 0`).
    pub fn set_gap(&mut self, gap: i32) {
        self.gap = gap.max(0);
    }

    /// Returns the default decoration mode applied to windows without rule overrides.
    pub const fn default_decoration(&self) -> DecorationMode {
        self.default_decoration
    }

    /// Sets the default decoration mode applied to newly mapped windows.
    pub fn set_default_decoration(&mut self, mode: DecorationMode) {
        self.default_decoration = mode;
    }

    /// Returns the default scope used by [`Self::mru_ping_pong`] and [`Self::mru_cycle`].
    pub const fn mru_scope(&self) -> MruScope {
        self.mru_scope
    }

    /// Sets the default MRU scope for ping-pong and cycling operations.
    pub fn set_mru_scope(&mut self, scope: MruScope) {
        self.mru_scope = scope;
    }

    /// Validates and appends a [`WindowRuleSpec`].
    pub fn add_rule(&mut self, rule: WindowRuleSpec) -> Result<(), CoreError> {
        let compiled = CompiledWindowRule::compile(rule, self.workspace_count)?;
        self.rules.push(compiled);
        Ok(())
    }

    /// Atomically compiles all `rules` and replaces the existing rule set on success.
    pub fn set_rules(&mut self, rules: Vec<WindowRuleSpec>) -> Result<(), CoreError> {
        self.rules = compile_rules(rules, self.workspace_count)?;
        Ok(())
    }

    /// Atomically validates `rules` against `workspace_count` (clamped to `>= 1`),
    /// updates workspace count and rules, migrates windows on removed workspaces
    /// to `WorkspaceId(new_count)`, and clamps `active_workspace`.
    pub fn set_workspaces_and_rules(
        &mut self,
        workspace_count: u8,
        rules: Vec<WindowRuleSpec>,
    ) -> Result<(), CoreError> {
        let new_count = workspace_count.max(1);
        let compiled = compile_rules(rules, new_count)?;

        self.workspace_count = new_count;
        self.rules = compiled;

        let migrated_any = self.windows.values().any(|w| w.workspace.get() > new_count);
        if new_count < self.active_workspace.get() || migrated_any {
            self.cycle_session = None;
        }

        let target_ws = WorkspaceId(new_count);
        for w in self.windows.values_mut() {
            if w.workspace.get() > new_count {
                w.workspace = target_ws;
            }
        }

        if self.active_workspace.get() > new_count {
            self.active_workspace = target_ws;
            self.focus_top_mru_on_active_workspace();
        } else {
            let focus_valid = self.focused.is_some_and(|fid| {
                self.windows
                    .get(&fid)
                    .is_some_and(|w| !w.minimized && w.workspace == self.active_workspace)
            });
            if !focus_valid {
                self.focus_top_mru_on_active_workspace();
            }
        }
        Ok(())
    }

    /// Returns all registered window rules in evaluation order.
    pub fn rules(&self) -> Vec<&WindowRuleSpec> {
        self.rules.iter().map(|r| &r.spec).collect()
    }

    /// Returns the currently focused window ID, if any.
    pub const fn focused_window(&self) -> Option<WindowId> {
        self.focused
    }

    /// Returns the raw global MRU list from most recent (`[0]`) to least recent.
    pub fn mru_order(&self) -> &[WindowId] {
        &self.mru
    }

    /// Returns non-minimized MRU candidates filtered by `scope`, most recent first.
    pub fn mru_candidates(&self, scope: MruScope) -> Vec<WindowId> {
        self.mru
            .iter()
            .copied()
            .filter(|id| {
                self.windows.get(id).is_some_and(|w| {
                    !w.minimized
                        && match scope {
                            MruScope::ActiveWorkspace => w.workspace == self.active_workspace,
                            MruScope::Global => true,
                        }
                })
            })
            .collect()
    }

    /// Returns the number of tracked windows across all workspaces.
    pub fn window_count(&self) -> usize {
        self.windows.len()
    }

    /// Looks up immutable state for `id`.
    pub fn window(&self, id: WindowId) -> Option<&WindowState> {
        self.windows.get(&id)
    }

    /// Iterates over all tracked windows (unordered).
    pub fn windows(&self) -> impl Iterator<Item = &WindowState> {
        self.windows.values()
    }

    /// Returns `true` if any visible (non-minimized) window on the active workspace
    /// currently requests idle inhibition.
    pub fn any_idle_inhibited(&self) -> bool {
        self.windows
            .values()
            .any(|w| !w.minimized && w.workspace == self.active_workspace && w.inhibit_idle)
    }

    /// Returns the strict bottom-to-top rendering order for the active workspace:
    /// normal windows first, then `always_on_top`, then `fullscreen`.
    pub fn render_order(&self) -> Vec<WindowId> {
        self.render_order_for_workspace(self.active_workspace)
    }

    /// Returns the strict bottom-to-top rendering order for `ws`.
    pub fn render_order_for_workspace(&self, ws: WorkspaceId) -> Vec<WindowId> {
        self.collect_render_order(|w| !w.minimized && w.workspace == ws)
    }

    /// Returns the strict bottom-to-top rendering order for `output` on the active workspace.
    pub fn render_order_for_output(&self, output: &OutputId) -> Vec<WindowId> {
        self.collect_render_order(|w| {
            !w.minimized && w.workspace == self.active_workspace && &w.output == output
        })
    }

    fn collect_render_order<F>(&self, predicate: F) -> Vec<WindowId>
    where
        F: Fn(&WindowState) -> bool,
    {
        let mut normal = Vec::new();
        let mut on_top = Vec::new();
        let mut fullscreen = Vec::new();

        for &id in &self.stack_order {
            let Some(w) = self.windows.get(&id) else {
                continue;
            };
            if !predicate(w) {
                continue;
            }
            if w.fullscreen {
                fullscreen.push(id);
            } else if w.always_on_top {
                on_top.push(id);
            } else {
                normal.push(id);
            }
        }

        normal.extend(on_top);
        normal.extend(fullscreen);
        normal
    }

    /// Adds a new window, applies matching rules, clamps its geometry into `workarea`,
    /// and focuses it if mapped onto the active workspace.
    pub fn add_window(
        &mut self,
        app_id: impl Into<String>,
        title: impl Into<String>,
        initial_rect: LogicalRect,
        output: OutputId,
        workarea: LogicalRect,
    ) -> WindowId {
        let app_id = app_id.into();
        let title = title.into();

        let matched = self.evaluate_rules(&app_id, &title);
        let workspace = matched.workspace.unwrap_or(self.active_workspace);
        let always_on_top = matched.always_on_top.unwrap_or(false);
        let decoration = matched.decoration.unwrap_or(self.default_decoration);
        let inhibit_idle = matched.inhibit_idle.unwrap_or(false);
        let has_wm_size = matched.initial_rect.is_some();
        let rect = matched.initial_rect.unwrap_or(initial_rect);

        let clamped_rect = rect.clamp_into(workarea);
        let id = WindowId(self.next_id);
        self.next_id = self.next_id.saturating_add(1);

        let state = WindowState {
            id,
            app_id,
            title,
            workspace,
            output,
            rect: clamped_rect,
            pre_max: None,
            pre_fullscreen: None,
            maximized: false,
            fullscreen: false,
            minimized: false,
            always_on_top,
            inhibit_idle,
            decoration,
            snapped: None,
            has_wm_size,
        };

        self.windows.insert(id, state);
        self.stack_order.push(id);

        if workspace == self.active_workspace {
            self.cycle_session = None;
            self.mru.insert(0, id);
            self.focused = Some(id);
        } else {
            self.mru.push(id);
        }

        id
    }

    /// Removes `id` from the manager and promotes the next MRU window if `id` was focused.
    pub fn remove_window(&mut self, id: WindowId) -> Result<WindowState, CoreError> {
        let Some(removed) = self.windows.remove(&id) else {
            return Err(CoreError::WindowNotFound(id));
        };
        self.cycle_session = None;
        self.mru.retain(|&w| w != id);
        self.stack_order.retain(|&w| w != id);

        if self.focused == Some(id) {
            self.focus_top_mru_on_active_workspace();
        }
        Ok(removed)
    }

    /// Focuses `id`, moving it to the front of MRU, raising it within its Z-tier,
    /// un-minimizing it if minimized, and switching to its workspace if needed.
    pub fn focus_window(&mut self, id: WindowId) -> Result<(), CoreError> {
        let ws = {
            let Some(w) = self.windows.get_mut(&id) else {
                return Err(CoreError::WindowNotFound(id));
            };
            w.minimized = false;
            w.workspace
        };

        self.cycle_session = None;
        self.active_workspace = ws;
        promote_to_front(&mut self.mru, id);
        raise_to_top(&mut self.stack_order, id);
        self.focused = Some(id);
        Ok(())
    }

    /// True MRU ping-pong toggle between the two most recently focused windows
    /// in [`Self::mru_scope`].
    ///
    /// Repeated calls cleanly alternate `A <-> B` even when `C`, `D`, `E` exist.
    pub fn mru_ping_pong(&mut self) -> Option<WindowId> {
        self.mru_ping_pong_in_scope(self.mru_scope)
    }

    /// True MRU ping-pong toggle evaluated within `scope`.
    pub fn mru_ping_pong_in_scope(&mut self, scope: MruScope) -> Option<WindowId> {
        self.cycle_session = None;
        let candidates = self.mru_candidates(scope);
        let first = *candidates.first()?;
        let target = if Some(first) == self.focused {
            candidates.get(1).copied().unwrap_or(first)
        } else {
            first
        };
        if self.focus_window(target).is_ok() {
            Some(target)
        } else {
            None
        }
    }

    /// Cycles focus by `step` (positive forward, negative backward) through MRU candidates
    /// in [`Self::mru_scope`], immediately committing the newly focused window to MRU front.
    pub fn mru_cycle(&mut self, step: isize) -> Option<WindowId> {
        self.mru_cycle_in_scope(step, self.mru_scope)
    }

    /// Cycles focus by `step` through MRU candidates evaluated within `scope`.
    pub fn mru_cycle_in_scope(&mut self, step: isize, scope: MruScope) -> Option<WindowId> {
        self.cycle_session = None;
        let candidates = self.mru_candidates(scope);
        if candidates.is_empty() {
            return None;
        }
        let len = candidates.len() as isize;
        let idx = match candidates.iter().position(|&id| Some(id) == self.focused) {
            Some(cur) => ((cur as isize) + step).rem_euclid(len) as usize,
            None => {
                if step > 0 {
                    (step - 1).rem_euclid(len) as usize
                } else {
                    step.rem_euclid(len) as usize
                }
            }
        };
        let prev = self.focused;
        let target = candidates[idx];
        if self.focus_window(target).is_ok() {
            if step > 0 {
                if let Some(prev_id) = prev {
                    if prev_id != target && candidates.contains(&prev_id) {
                        self.mru.retain(|&w| w != prev_id);
                        self.mru.push(prev_id);
                    }
                }
            }
            Some(target)
        } else {
            None
        }
    }

    /// Starts (or advances) a hold-and-step MRU cycling session in `scope` without
    /// reordering the underlying MRU history until [`Self::commit_mru_cycle`] is called.
    pub fn begin_mru_cycle(&mut self, scope: MruScope) -> Option<WindowId> {
        if self.cycle_session.is_some() {
            return self.step_mru_cycle(1);
        }
        let snapshot = self.mru_candidates(scope);
        if snapshot.is_empty() {
            return None;
        }
        let index = if snapshot.len() >= 2 && Some(snapshot[0]) == self.focused {
            1
        } else {
            0
        };
        let target = snapshot[index];
        self.cycle_session = Some(MruCycleSession {
            snapshot,
            index,
            original_focused: self.focused,
            original_workspace: self.active_workspace,
        });
        self.preview_window(target)
    }

    /// Steps within an active MRU cycle session (or starts one in [`Self::mru_scope`]).
    pub fn step_mru_cycle(&mut self, step: isize) -> Option<WindowId> {
        let Some(session) = self.cycle_session.as_mut() else {
            return self.begin_mru_cycle(self.mru_scope);
        };
        session
            .snapshot
            .retain(|id| self.windows.get(id).is_some_and(|w| !w.minimized));
        if session.snapshot.is_empty() {
            self.cycle_session = None;
            return None;
        }
        let len = session.snapshot.len() as isize;
        let cur = session.index.min(session.snapshot.len() - 1) as isize;
        session.index = (cur + step).rem_euclid(len) as usize;
        let target = session.snapshot[session.index];
        self.preview_window(target)
    }

    /// Commits the active MRU cycle session, promoting the selected window to MRU front.
    pub fn commit_mru_cycle(&mut self) -> Option<WindowId> {
        let session = self.cycle_session.take()?;
        let target = session.snapshot.get(session.index).copied()?;
        if self.focus_window(target).is_ok() {
            Some(target)
        } else {
            self.focus_top_mru_on_active_workspace();
            self.focused
        }
    }

    /// Cancels the active MRU cycle session and restores the pre-cycle focus without
    /// altering MRU history.
    pub fn cancel_mru_cycle(&mut self) -> Option<WindowId> {
        let session = self.cycle_session.take()?;
        self.active_workspace = session.original_workspace;
        if let Some(orig) = session.original_focused {
            let valid = self
                .windows
                .get(&orig)
                .is_some_and(|w| !w.minimized && w.workspace == self.active_workspace);
            if valid {
                raise_to_top(&mut self.stack_order, orig);
                self.focused = Some(orig);
                return Some(orig);
            }
        }
        self.focus_top_mru_on_active_workspace();
        self.focused
    }

    /// Snaps `id` to a screen half along `edge` within `workarea`.
    pub fn snap_to_edge(
        &mut self,
        id: WindowId,
        edge: Edge,
        workarea: LogicalRect,
    ) -> Result<LogicalRect, CoreError> {
        self.snap_to_target(id, SnapTarget::Half(edge), workarea)
    }

    /// Snaps `id` to `target` within `workarea`, clearing any saved maximize state.
    pub fn snap_to_target(
        &mut self,
        id: WindowId,
        target: SnapTarget,
        workarea: LogicalRect,
    ) -> Result<LogicalRect, CoreError> {
        let rect = compute_snap_rect(target, workarea, self.gap);
        self.apply_snap_rect(id, target, rect)
    }

    /// Snaps `id` to `target` within `workarea` aligned to `scale`'s physical pixel grid.
    pub fn snap_to_target_scaled(
        &mut self,
        id: WindowId,
        target: SnapTarget,
        workarea: LogicalRect,
        scale: f64,
    ) -> Result<LogicalRect, CoreError> {
        let rect = snap_logical_to_pixel_grid(compute_snap_rect(target, workarea, self.gap), scale);
        self.apply_snap_rect(id, target, rect)
    }

    fn apply_snap_rect(
        &mut self,
        id: WindowId,
        target: SnapTarget,
        rect: LogicalRect,
    ) -> Result<LogicalRect, CoreError> {
        let Some(w) = self.windows.get_mut(&id) else {
            return Err(CoreError::WindowNotFound(id));
        };
        if w.fullscreen {
            return Ok(w.rect);
        }
        w.maximized = false;
        w.pre_max = None;
        w.snapped = Some(target);
        w.has_wm_size = true;
        w.rect = rect;
        Ok(rect)
    }

    /// Toggles maximize state for `id` on `output_id` with `workarea`.
    ///
    /// Restores the exact saved `pre_max` rectangle only if `output_id` matches the output
    /// where the window was maximized; otherwise preserves the saved window dimensions
    /// clamped into and centered within the new output's `workarea`.
    pub fn toggle_maximize(
        &mut self,
        id: WindowId,
        workarea: LogicalRect,
        output_id: OutputId,
    ) -> Result<bool, CoreError> {
        let Some(w) = self.windows.get_mut(&id) else {
            return Err(CoreError::WindowNotFound(id));
        };
        if w.fullscreen {
            return Ok(w.maximized);
        }

        if !w.maximized {
            w.pre_max = Some((w.rect, output_id.clone()));
            w.output = output_id;
            w.rect = sanitize_rect(workarea);
            w.maximized = true;
            w.snapped = None;
            w.has_wm_size = true;
            return Ok(true);
        }

        w.maximized = false;
        w.snapped = None;
        w.has_wm_size = true;
        w.output = output_id.clone();
        if let Some((saved_rect, saved_output)) = w.pre_max.take() {
            if saved_output == output_id {
                w.rect = saved_rect;
            } else {
                let bounds = sanitize_rect(workarea);
                let saved = sanitize_rect(saved_rect);
                if bounds.is_empty() {
                    w.rect = saved;
                } else {
                    let rw = saved.width.clamp(0.0, bounds.width);
                    let rh = saved.height.clamp(0.0, bounds.height);
                    let x = bounds.x + (bounds.width - rw) * 0.5;
                    let y = bounds.y + (bounds.height - rh) * 0.5;
                    w.rect = LogicalRect::new(x, y, rw, rh);
                }
            }
        }
        Ok(false)
    }

    /// Toggles fullscreen mode for `id`, saving and restoring `pre_fullscreen`.
    pub fn toggle_fullscreen(
        &mut self,
        id: WindowId,
        output_rect: LogicalRect,
    ) -> Result<bool, CoreError> {
        let entered = {
            let Some(w) = self.windows.get_mut(&id) else {
                return Err(CoreError::WindowNotFound(id));
            };
            if !w.fullscreen {
                w.pre_fullscreen = Some(w.rect);
                w.rect = sanitize_rect(output_rect);
                w.fullscreen = true;
                w.has_wm_size = true;
                true
            } else {
                w.fullscreen = false;
                w.has_wm_size = true;
                if let Some(prev) = w.pre_fullscreen.take() {
                    w.rect = prev;
                }
                false
            }
        };
        if entered {
            raise_to_top(&mut self.stack_order, id);
        }
        Ok(entered)
    }

    /// Sets the minimized state of `id`, transferring focus to the next MRU window if needed.
    pub fn set_minimized(&mut self, id: WindowId, minimized: bool) -> Result<bool, CoreError> {
        let ws = {
            let Some(w) = self.windows.get_mut(&id) else {
                return Err(CoreError::WindowNotFound(id));
            };
            w.minimized = minimized;
            w.workspace
        };

        self.cycle_session = None;
        if minimized {
            if self.focused == Some(id) {
                self.focus_top_mru_on_active_workspace();
            }
        } else if ws == self.active_workspace {
            let _ = self.focus_window(id);
        }
        Ok(minimized)
    }

    /// Toggles the minimized state of `id`.
    pub fn toggle_minimized(&mut self, id: WindowId) -> Result<bool, CoreError> {
        let currently_minimized = self
            .windows
            .get(&id)
            .ok_or(CoreError::WindowNotFound(id))?
            .minimized;
        self.set_minimized(id, !currently_minimized)
    }

    /// Toggles whether `id` resides in the `always_on_top` Z-order tier.
    pub fn toggle_always_on_top(&mut self, id: WindowId) -> Result<bool, CoreError> {
        let enabled = {
            let Some(w) = self.windows.get_mut(&id) else {
                return Err(CoreError::WindowNotFound(id));
            };
            w.always_on_top = !w.always_on_top;
            w.always_on_top
        };
        if enabled {
            raise_to_top(&mut self.stack_order, id);
        }
        Ok(enabled)
    }

    /// Updates window geometry after an interactive move (no-op if fullscreen).
    pub fn move_window(&mut self, id: WindowId, new_rect: LogicalRect) -> Result<(), CoreError> {
        self.set_interactive_rect(id, new_rect, false)
    }

    /// Shifts a floating window by `(dx, dy)` without altering maximized, fullscreen, or snapped state.
    pub fn shift_floating_window(
        &mut self,
        id: WindowId,
        dx: f64,
        dy: f64,
    ) -> Result<bool, CoreError> {
        let Some(w) = self.windows.get_mut(&id) else {
            return Err(CoreError::WindowNotFound(id));
        };
        if w.maximized || w.fullscreen || w.snapped.is_some() {
            return Ok(false);
        }
        let next_x = if dx.is_finite() {
            w.rect.x + dx
        } else {
            w.rect.x
        };
        let next_y = if dy.is_finite() {
            w.rect.y + dy
        } else {
            w.rect.y
        };
        if (next_x - w.rect.x).abs() <= f64::EPSILON && (next_y - w.rect.y).abs() <= f64::EPSILON {
            return Ok(false);
        }
        w.rect.x = next_x;
        w.rect.y = next_y;
        Ok(true)
    }

    /// Syncs a client-initiated size change onto a floating window without marking it WM-sized.
    pub fn sync_client_size(
        &mut self,
        id: WindowId,
        width: f64,
        height: f64,
    ) -> Result<bool, CoreError> {
        let Some(w) = self.windows.get_mut(&id) else {
            return Err(CoreError::WindowNotFound(id));
        };
        if w.has_wm_size
            || w.maximized
            || w.fullscreen
            || w.snapped.is_some()
            || !width.is_finite()
            || !height.is_finite()
            || width < 1.0
            || height < 1.0
        {
            return Ok(false);
        }
        if (w.rect.width - width).abs() <= 0.5 && (w.rect.height - height).abs() <= 0.5 {
            return Ok(false);
        }
        w.rect.width = width;
        w.rect.height = height;
        Ok(true)
    }

    /// Updates window geometry after an interactive resize (no-op if fullscreen).
    pub fn resize_window(&mut self, id: WindowId, new_rect: LogicalRect) -> Result<(), CoreError> {
        self.set_interactive_rect(id, new_rect, true)
    }

    fn set_interactive_rect(
        &mut self,
        id: WindowId,
        new_rect: LogicalRect,
        set_wm_size: bool,
    ) -> Result<(), CoreError> {
        let Some(w) = self.windows.get_mut(&id) else {
            return Err(CoreError::WindowNotFound(id));
        };
        if w.fullscreen {
            return Ok(());
        }
        w.maximized = false;
        w.pre_max = None;
        w.snapped = None;
        if set_wm_size {
            w.has_wm_size = true;
        }
        w.rect = sanitize_rect(new_rect);
        Ok(())
    }

    /// Updates the tracked output for `id` (preserving `pre_max` for cross-output restore).
    pub fn set_window_output(&mut self, id: WindowId, output: OutputId) -> Result<(), CoreError> {
        let Some(w) = self.windows.get_mut(&id) else {
            return Err(CoreError::WindowNotFound(id));
        };
        w.output = output;
        Ok(())
    }

    /// Updates the tracked `app_id` for `id`, re-evaluating matching window rules.
    ///
    /// When `app_id` was previously empty (e.g. a Wayland client setting `app_id` after initial
    /// map) and a newly matching rule specifies `workspace`, the window is moved to that workspace.
    pub fn update_window_app_id(
        &mut self,
        id: WindowId,
        app_id: impl Into<String>,
    ) -> Result<(), CoreError> {
        let new_app_id = app_id.into();
        let (old_app_id, title) = {
            let Some(w) = self.windows.get(&id) else {
                return Err(CoreError::WindowNotFound(id));
            };
            (w.app_id.clone(), w.title.clone())
        };
        let was_empty = old_app_id.is_empty();
        let prev = self.evaluate_rules(&old_app_id, &title);
        let next = self.evaluate_rules(&new_app_id, &title);
        let is_non_empty = !new_app_id.is_empty();
        if let Some(w) = self.windows.get_mut(&id) {
            w.app_id = new_app_id;
        }
        self.apply_rule_transition(id, &prev, &next, was_empty && is_non_empty);
        Ok(())
    }

    /// Updates the tracked title for `id`, re-evaluating matching window rules.
    pub fn update_window_title(
        &mut self,
        id: WindowId,
        title: impl Into<String>,
    ) -> Result<(), CoreError> {
        let new_title = title.into();
        let (app_id, old_title) = {
            let Some(w) = self.windows.get(&id) else {
                return Err(CoreError::WindowNotFound(id));
            };
            (w.app_id.clone(), w.title.clone())
        };
        let prev = self.evaluate_rules(&app_id, &old_title);
        let next = self.evaluate_rules(&app_id, &new_title);
        if let Some(w) = self.windows.get_mut(&id) {
            w.title = new_title;
        }
        self.apply_rule_transition(id, &prev, &next, false);
        Ok(())
    }

    /// Migrates all windows currently assigned to `removed_output` onto `fallback_output`.
    ///
    /// Maximized windows expand to `fallback_workarea`, non-fullscreen windows clamp into
    /// `fallback_workarea`, and fullscreen windows only reassign their output.
    pub fn migrate_windows_from_output(
        &mut self,
        removed_output: &OutputId,
        fallback_output: &OutputId,
        fallback_workarea: LogicalRect,
    ) -> Vec<WindowId> {
        let mut migrated = Vec::new();
        for (&id, w) in &mut self.windows {
            if &w.output == removed_output {
                w.output = fallback_output.clone();
                if w.maximized {
                    w.rect = sanitize_rect(fallback_workarea);
                    w.has_wm_size = true;
                } else if !w.fullscreen {
                    let old = w.rect;
                    let clamped = old.clamp_into(fallback_workarea);
                    if (clamped.width - old.width).abs() > f64::EPSILON
                        || (clamped.height - old.height).abs() > f64::EPSILON
                    {
                        w.has_wm_size = true;
                    }
                    w.rect = clamped;
                }
                migrated.push(id);
            }
        }
        migrated.sort_by_key(|id| id.0);
        migrated
    }

    /// Restores the most recently minimized window within [`Self::mru_scope`].
    pub fn unminimize_last(&mut self) -> Option<WindowId> {
        let target = self.mru.iter().copied().find(|id| {
            self.windows.get(id).is_some_and(|w| {
                w.minimized
                    && match self.mru_scope {
                        MruScope::ActiveWorkspace => w.workspace == self.active_workspace,
                        MruScope::Global => true,
                    }
            })
        })?;
        let _ = self.set_minimized(target, false);
        Some(target)
    }

    /// Updates the per-window idle inhibition flag for `id`.
    pub fn set_inhibit_idle(&mut self, id: WindowId, inhibit: bool) -> Result<(), CoreError> {
        let Some(w) = self.windows.get_mut(&id) else {
            return Err(CoreError::WindowNotFound(id));
        };
        w.inhibit_idle = inhibit;
        Ok(())
    }

    /// Switches to `ws` and focuses the most recently used visible window on `ws`.
    pub fn switch_workspace(&mut self, ws: WorkspaceId) -> Result<Option<WindowId>, CoreError> {
        validate_workspace(ws, self.workspace_count)?;
        self.cycle_session = None;
        self.active_workspace = ws;
        self.focus_top_mru_on_active_workspace();
        Ok(self.focused)
    }

    /// Switches the active workspace by `delta`, wrapping across `1..=workspace_count`.
    pub fn switch_workspace_relative(&mut self, delta: isize) -> WorkspaceId {
        let count = self.workspace_count.max(1) as isize;
        let next_raw = (self.active_workspace.get() as isize - 1 + delta).rem_euclid(count) + 1;
        let _ = self.switch_workspace(WorkspaceId(next_raw as u8));
        self.active_workspace
    }

    /// Moves `id` to workspace `ws`.
    ///
    /// When `follow` is `true`, activates `ws` and keeps focus on `id` (if visible).
    /// When `follow` is `false` and `id` was focused on the current workspace, focus moves
    /// to the next MRU window on the active workspace.
    pub fn send_to_workspace(
        &mut self,
        id: WindowId,
        ws: WorkspaceId,
        follow: bool,
    ) -> Result<Option<WindowId>, CoreError> {
        validate_workspace(ws, self.workspace_count)?;
        let (is_minimized, was_focused) = {
            let Some(w) = self.windows.get_mut(&id) else {
                return Err(CoreError::WindowNotFound(id));
            };
            w.workspace = ws;
            (w.minimized, self.focused == Some(id))
        };

        self.cycle_session = None;
        if follow {
            self.active_workspace = ws;
            if !is_minimized {
                let _ = self.focus_window(id);
            } else {
                self.focus_top_mru_on_active_workspace();
            }
        } else if ws == self.active_workspace {
            if self.focused.is_none() && !is_minimized {
                let _ = self.focus_window(id);
            }
        } else if was_focused {
            self.focus_top_mru_on_active_workspace();
        }

        Ok(self.focused)
    }

    fn evaluate_rules(&self, app_id: &str, title: &str) -> RuleMatchState {
        let mut matched = RuleMatchState::default();
        for rule in &self.rules {
            if rule.matches(app_id, title) {
                if let Some(ws) = rule.spec.workspace {
                    if ws.get() >= 1 && ws.get() <= self.workspace_count {
                        matched.workspace = Some(ws);
                    }
                }
                if let Some(aot) = rule.spec.always_on_top {
                    matched.always_on_top = Some(aot);
                }
                if let Some(dec) = rule.spec.decoration {
                    matched.decoration = Some(dec);
                }
                if let Some(inh) = rule.spec.inhibit_idle {
                    matched.inhibit_idle = Some(inh);
                }
                if let Some(r) = rule.spec.initial_rect {
                    matched.initial_rect = Some(r);
                }
            }
        }
        matched
    }

    fn apply_rule_transition(
        &mut self,
        id: WindowId,
        prev: &RuleMatchState,
        next: &RuleMatchState,
        allow_workspace_override: bool,
    ) {
        let mut raised_aot = false;
        let mut moved_from_active_ws = false;

        if let Some(w) = self.windows.get_mut(&id) {
            if let Some(aot) = next.always_on_top {
                if !w.always_on_top && aot {
                    raised_aot = true;
                }
                w.always_on_top = aot;
            } else if prev.always_on_top.is_some() {
                w.always_on_top = false;
            }

            if let Some(dec) = next.decoration {
                w.decoration = dec;
            } else if prev.decoration.is_some() {
                w.decoration = self.default_decoration;
            }

            if let Some(inh) = next.inhibit_idle {
                w.inhibit_idle = inh;
            } else if prev.inhibit_idle.is_some() {
                w.inhibit_idle = false;
            }

            if allow_workspace_override && prev.workspace.is_none() {
                if let Some(ws) = next.workspace {
                    if w.workspace != ws {
                        if self.focused == Some(id) && ws != self.active_workspace {
                            moved_from_active_ws = true;
                        }
                        w.workspace = ws;
                    }
                }
            }
        }

        if raised_aot {
            raise_to_top(&mut self.stack_order, id);
        }
        if moved_from_active_ws {
            self.focus_top_mru_on_active_workspace();
        }
    }

    fn preview_window(&mut self, id: WindowId) -> Option<WindowId> {
        let ws = self.windows.get(&id).filter(|w| !w.minimized)?.workspace;
        self.active_workspace = ws;
        raise_to_top(&mut self.stack_order, id);
        self.focused = Some(id);
        Some(id)
    }

    fn focus_top_mru_on_active_workspace(&mut self) {
        let next = self.mru.iter().copied().find(|id| {
            self.windows
                .get(id)
                .is_some_and(|w| !w.minimized && w.workspace == self.active_workspace)
        });
        if let Some(next_id) = next {
            promote_to_front(&mut self.mru, next_id);
            raise_to_top(&mut self.stack_order, next_id);
            self.focused = Some(next_id);
        } else {
            self.focused = None;
        }
    }
}

fn compile_rules(
    rules: Vec<WindowRuleSpec>,
    max_workspaces: u8,
) -> Result<Vec<CompiledWindowRule>, CoreError> {
    let mut compiled = Vec::with_capacity(rules.len());
    for rule in rules {
        compiled.push(CompiledWindowRule::compile(rule, max_workspaces)?);
    }
    Ok(compiled)
}

fn validate_workspace(ws: WorkspaceId, max: u8) -> Result<(), CoreError> {
    let raw = ws.get();
    if raw >= 1 && raw <= max {
        Ok(())
    } else {
        Err(CoreError::InvalidWorkspace { id: ws, max })
    }
}

fn promote_to_front(list: &mut Vec<WindowId>, id: WindowId) {
    list.retain(|&item| item != id);
    list.insert(0, id);
}

fn raise_to_top(stack: &mut Vec<WindowId>, id: WindowId) {
    stack.retain(|&item| item != id);
    stack.push(id);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wa() -> LogicalRect {
        LogicalRect::new(0.0, 0.0, 1920.0, 1080.0)
    }

    fn rect_100(x: f64, y: f64) -> LogicalRect {
        LogicalRect::new(x, y, 400.0, 300.0)
    }

    fn out(name: &str) -> OutputId {
        OutputId::new(name)
    }

    #[test]
    fn true_mru_ping_pong_with_five_windows_strictly_alternates_a_and_b() {
        let mut wm = StackingManager::default();
        let e = wm.add_window("term", "E", rect_100(0.0, 0.0), out("eDP-1"), wa());
        let d = wm.add_window("term", "D", rect_100(10.0, 10.0), out("eDP-1"), wa());
        let c = wm.add_window("term", "C", rect_100(20.0, 20.0), out("eDP-1"), wa());
        let b = wm.add_window("term", "B", rect_100(30.0, 30.0), out("eDP-1"), wa());
        let a = wm.add_window("term", "A", rect_100(40.0, 40.0), out("eDP-1"), wa());

        assert_eq!(wm.focused_window(), Some(a));
        assert_eq!(wm.mru_order(), &[a, b, c, d, e]);

        // Repeatedly ping-ponging must toggle A <-> B without touching C, D, or E.
        assert_eq!(wm.mru_ping_pong(), Some(b));
        assert_eq!(wm.focused_window(), Some(b));
        assert_eq!(wm.mru_ping_pong(), Some(a));
        assert_eq!(wm.focused_window(), Some(a));
        assert_eq!(wm.mru_ping_pong(), Some(b));
        assert_eq!(wm.mru_ping_pong(), Some(a));
        assert_eq!(wm.mru_order(), &[a, b, c, d, e]);

        // Focusing C puts C at head, making A second so ping-pong toggles C <-> A.
        wm.focus_window(c).unwrap();
        assert_eq!(wm.mru_ping_pong(), Some(a));
        assert_eq!(wm.mru_ping_pong(), Some(c));
    }

    #[test]
    fn mru_cycle_steps_forward_backward_and_wraps() {
        let mut wm = StackingManager::default();
        let c = wm.add_window("app", "C", rect_100(0.0, 0.0), out("DP-1"), wa());
        let b = wm.add_window("app", "B", rect_100(0.0, 0.0), out("DP-1"), wa());
        let a = wm.add_window("app", "A", rect_100(0.0, 0.0), out("DP-1"), wa());
        assert_eq!(wm.mru_order(), &[a, b, c]);

        // Repeated single-step forward cycling rotates cleanly through [a -> b -> c -> a].
        assert_eq!(wm.mru_cycle(1), Some(b));
        assert_eq!(wm.mru_order(), &[b, c, a]);
        assert_eq!(wm.mru_cycle(1), Some(c));
        assert_eq!(wm.mru_order(), &[c, a, b]);
        assert_eq!(wm.mru_cycle(1), Some(a));
        assert_eq!(wm.mru_order(), &[a, b, c]);

        // Repeated single-step backward cycling walks in reverse [a -> c -> b -> a].
        assert_eq!(wm.mru_cycle(-1), Some(c));
        assert_eq!(wm.mru_order(), &[c, a, b]);
        assert_eq!(wm.mru_cycle(-1), Some(b));
        assert_eq!(wm.mru_order(), &[b, c, a]);
        assert_eq!(wm.mru_cycle(-1), Some(a));
        assert_eq!(wm.mru_order(), &[a, b, c]);

        // Explicit multi-step forward jump (+2) picks C from [a, b, c].
        assert_eq!(wm.mru_cycle_in_scope(2, MruScope::ActiveWorkspace), Some(c));
        assert_eq!(wm.focused_window(), Some(c));
        assert_eq!(wm.mru_order(), &[c, b, a]);
    }

    #[test]
    fn mru_cycle_session_preserves_mru_until_commit_and_restores_on_cancel() {
        let mut wm = StackingManager::default();
        let c = wm.add_window("app", "C", rect_100(0.0, 0.0), out("DP-1"), wa());
        let b = wm.add_window("app", "B", rect_100(0.0, 0.0), out("DP-1"), wa());
        let a = wm.add_window("app", "A", rect_100(0.0, 0.0), out("DP-1"), wa());

        assert_eq!(wm.begin_mru_cycle(MruScope::ActiveWorkspace), Some(b));
        assert_eq!(wm.focused_window(), Some(b));
        assert_eq!(wm.mru_order(), &[a, b, c]);

        assert_eq!(wm.step_mru_cycle(1), Some(c));
        assert_eq!(wm.focused_window(), Some(c));
        assert_eq!(wm.mru_order(), &[a, b, c]);

        assert_eq!(wm.cancel_mru_cycle(), Some(a));
        assert_eq!(wm.focused_window(), Some(a));
        assert_eq!(wm.mru_order(), &[a, b, c]);

        assert_eq!(wm.begin_mru_cycle(MruScope::ActiveWorkspace), Some(b));
        assert_eq!(wm.step_mru_cycle(1), Some(c));
        assert_eq!(wm.commit_mru_cycle(), Some(c));
        assert_eq!(wm.mru_order(), &[c, a, b]);
    }

    #[test]
    fn mru_global_scope_switches_across_workspaces_while_active_scope_stays_local() {
        let mut wm = StackingManager::default();
        let w1 = wm.add_window("app", "W1", rect_100(0.0, 0.0), out("DP-1"), wa());
        wm.switch_workspace(WorkspaceId(2)).unwrap();
        let w2 = wm.add_window("app", "W2", rect_100(0.0, 0.0), out("DP-1"), wa());

        // ActiveWorkspace scope has only w2.
        assert_eq!(wm.mru_ping_pong(), Some(w2));
        assert_eq!(wm.active_workspace(), WorkspaceId(2));

        // Global scope alternates w2 <-> w1 across workspaces.
        assert_eq!(wm.mru_ping_pong_in_scope(MruScope::Global), Some(w1));
        assert_eq!(wm.active_workspace(), WorkspaceId(1));
        assert_eq!(wm.mru_ping_pong_in_scope(MruScope::Global), Some(w2));
        assert_eq!(wm.active_workspace(), WorkspaceId(2));
    }

    #[test]
    fn strict_z_order_keeps_normal_below_always_on_top_below_fullscreen() {
        let mut wm = StackingManager::default();
        let n1 = wm.add_window("app", "N1", rect_100(0.0, 0.0), out("DP-1"), wa());
        let top = wm.add_window("app", "Top", rect_100(10.0, 10.0), out("DP-1"), wa());
        let fs = wm.add_window("app", "FS", rect_100(20.0, 20.0), out("DP-1"), wa());
        let n2 = wm.add_window("app", "N2", rect_100(30.0, 30.0), out("DP-1"), wa());

        wm.toggle_always_on_top(top).unwrap();
        wm.toggle_fullscreen(fs, wa()).unwrap();

        // Focusing normal windows must raise n1 above n2, NEVER above `top` or `fs`.
        wm.focus_window(n1).unwrap();
        assert_eq!(wm.render_order(), vec![n2, n1, top, fs]);

        // Un-fullscreening returns `fs` to the normal tier at its stack position.
        wm.toggle_fullscreen(fs, wa()).unwrap();
        assert_eq!(wm.render_order(), vec![n2, fs, n1, top]);
    }

    #[test]
    fn maximize_restores_same_output_exactly_and_clamps_cross_output() {
        let mut wm = StackingManager::default();
        let out_a = out("DP-1");
        let out_b = out("eDP-1");
        let wa_a = LogicalRect::new(0.0, 0.0, 2560.0, 1440.0);
        let wa_b = LogicalRect::new(2560.0, 0.0, 1280.0, 720.0);
        let orig = LogicalRect::new(200.0, 150.0, 1600.0, 900.0);

        let w = wm.add_window("editor", "main.rs", orig, out_a.clone(), wa_a);

        // Same-output maximize + unmaximize restores exact origin and size.
        assert!(wm.toggle_maximize(w, wa_a, out_a.clone()).unwrap());
        assert_eq!(wm.window(w).unwrap().rect, wa_a);
        assert!(!wm.toggle_maximize(w, wa_a, out_a.clone()).unwrap());
        assert_eq!(wm.window(w).unwrap().rect, orig);
        assert_eq!(wm.window(w).unwrap().pre_max, None);

        // Cross-output unmaximize clamps 1600x900 into 1280x720 and centers inside wa_b.
        assert!(wm.toggle_maximize(w, wa_a, out_a).unwrap());
        assert!(!wm.toggle_maximize(w, wa_b, out_b.clone()).unwrap());
        let restored = wm.window(w).unwrap();
        assert_eq!(restored.output, out_b);
        assert_eq!(restored.rect, wa_b);
        assert_eq!(restored.pre_max, None);

        // Smaller floating size moved to another output keeps size and centers inside wa_b.
        let small = LogicalRect::new(100.0, 100.0, 600.0, 400.0);
        wm.resize_window(w, small).unwrap();
        let out_c = out("HDMI-A-1");
        assert!(wm.toggle_maximize(w, wa_b, out_b).unwrap());
        assert!(!wm.toggle_maximize(w, wa_b, out_c).unwrap());
        assert_eq!(
            wm.window(w).unwrap().rect,
            LogicalRect::new(2560.0 + 340.0, 160.0, 600.0, 400.0)
        );
    }

    #[test]
    fn maximize_is_noop_when_fullscreen_and_snap_clears_maximize() {
        let mut wm = StackingManager::default();
        let o = out("DP-1");
        let orig = LogicalRect::new(50.0, 60.0, 700.0, 500.0);
        let w = wm.add_window("app", "App", orig, o.clone(), wa());

        wm.toggle_fullscreen(w, wa()).unwrap();
        assert!(!wm.toggle_maximize(w, wa(), o.clone()).unwrap());
        assert!(wm.window(w).unwrap().fullscreen);
        assert_eq!(wm.window(w).unwrap().rect, wa());

        wm.toggle_fullscreen(w, wa()).unwrap();
        assert_eq!(wm.window(w).unwrap().rect, orig);

        wm.toggle_maximize(w, wa(), o).unwrap();
        assert!(wm.window(w).unwrap().maximized);
        let snapped = wm.snap_to_edge(w, Edge::Left, wa()).unwrap();
        assert_eq!(snapped, LogicalRect::new(0.0, 0.0, 960.0, 1080.0));
        let st = wm.window(w).unwrap();
        assert!(!st.maximized);
        assert_eq!(st.pre_max, None);
    }

    #[test]
    fn minimize_and_remove_transfer_focus_to_next_mru() {
        let mut wm = StackingManager::default();
        let w1 = wm.add_window("app", "1", rect_100(0.0, 0.0), out("DP-1"), wa());
        let w2 = wm.add_window("app", "2", rect_100(10.0, 10.0), out("DP-1"), wa());
        let w3 = wm.add_window("app", "3", rect_100(20.0, 20.0), out("DP-1"), wa());

        assert_eq!(wm.focused_window(), Some(w3));
        wm.set_minimized(w3, true).unwrap();
        assert_eq!(wm.focused_window(), Some(w2));
        assert_eq!(wm.render_order(), vec![w1, w2]);

        // Unminimizing w3 on active workspace restores its focus and render visibility.
        wm.toggle_minimized(w3).unwrap();
        assert_eq!(wm.focused_window(), Some(w3));
        assert_eq!(wm.render_order(), vec![w1, w2, w3]);

        // Removing focused window falls back to w2, then w1, then None.
        wm.remove_window(w3).unwrap();
        assert_eq!(wm.focused_window(), Some(w2));
        wm.remove_window(w2).unwrap();
        assert_eq!(wm.focused_window(), Some(w1));
        wm.remove_window(w1).unwrap();
        assert_eq!(wm.focused_window(), None);
    }

    #[test]
    fn window_rules_apply_matching_overrides_and_reject_invalid_specs() {
        let mut wm = StackingManager::default();
        let bad_regex = WindowRuleSpec {
            app_id_regex: Some("[unclosed".to_owned()),
            ..Default::default()
        };
        assert!(matches!(
            wm.add_rule(bad_regex),
            Err(CoreError::InvalidRuleRegex { .. })
        ));

        let bad_ws = WindowRuleSpec {
            workspace: Some(WorkspaceId(9)),
            ..Default::default()
        };
        assert!(matches!(
            wm.add_rule(bad_ws),
            Err(CoreError::InvalidWorkspace {
                id: WorkspaceId(9),
                max: 4
            })
        ));

        // Atomic set_rules keeps existing rules intact when a subsequent rule fails.
        wm.add_rule(WindowRuleSpec {
            app_id_regex: Some("^foot$".to_owned()),
            decoration: Some(DecorationMode::Server),
            ..Default::default()
        })
        .unwrap();
        let failed = wm.set_rules(vec![
            WindowRuleSpec {
                app_id_regex: Some("^mpv$".to_owned()),
                ..Default::default()
            },
            WindowRuleSpec {
                title_regex: Some("(".to_owned()),
                ..Default::default()
            },
        ]);
        assert!(failed.is_err());
        assert_eq!(wm.rules().len(), 1);

        wm.add_rule(WindowRuleSpec {
            app_id_regex: Some("^mpv$".to_owned()),
            title_regex: Some("Picture-in-Picture".to_owned()),
            workspace: Some(WorkspaceId(2)),
            always_on_top: Some(true),
            inhibit_idle: Some(true),
            initial_rect: Some(LogicalRect::new(3000.0, 3000.0, 320.0, 180.0)),
            ..Default::default()
        })
        .unwrap();

        let term = wm.add_window("foot", "shell", rect_100(0.0, 0.0), out("DP-1"), wa());
        assert_eq!(wm.focused_window(), Some(term));

        let pip = wm.add_window(
            "mpv",
            "Picture-in-Picture",
            rect_100(0.0, 0.0),
            out("DP-1"),
            wa(),
        );
        // Rule placed PiP onto workspace 2, so workspace 1 keeps focus on `term`.
        assert_eq!(wm.active_workspace(), WorkspaceId(1));
        assert_eq!(wm.focused_window(), Some(term));
        let pip_state = wm.window(pip).unwrap();
        assert_eq!(pip_state.workspace, WorkspaceId(2));
        assert!(pip_state.always_on_top);
        assert!(pip_state.inhibit_idle);
        assert_eq!(
            pip_state.rect,
            LogicalRect::new(1920.0 - 320.0, 1080.0 - 180.0, 320.0, 180.0)
        );
    }

    #[test]
    fn workspace_switch_and_send_to_workspace_with_and_without_follow() {
        let mut wm = StackingManager::default();
        let a = wm.add_window("app", "A", rect_100(0.0, 0.0), out("DP-1"), wa());
        let b = wm.add_window("app", "B", rect_100(10.0, 10.0), out("DP-1"), wa());

        // Send B to workspace 2 without following -> focus falls back to A on ws 1.
        let focus = wm.send_to_workspace(b, WorkspaceId(2), false).unwrap();
        assert_eq!(focus, Some(a));
        assert_eq!(wm.active_workspace(), WorkspaceId(1));

        // Send A to workspace 3 with follow -> active workspace becomes 3 and A keeps focus.
        let focus = wm.send_to_workspace(a, WorkspaceId(3), true).unwrap();
        assert_eq!(focus, Some(a));
        assert_eq!(wm.active_workspace(), WorkspaceId(3));

        // Switch to workspace 2 -> focuses B.
        assert_eq!(wm.switch_workspace(WorkspaceId(2)).unwrap(), Some(b));
        // Switch to empty workspace 4 -> focused_window becomes None.
        assert_eq!(wm.switch_workspace(WorkspaceId(4)).unwrap(), None);
        // Invalid workspace returns InvalidWorkspace error.
        assert!(matches!(
            wm.switch_workspace(WorkspaceId(5)),
            Err(CoreError::InvalidWorkspace {
                id: WorkspaceId(5),
                max: 4
            })
        ));
    }

    #[test]
    fn move_resize_title_output_and_idle_inhibit_queries_work() {
        let mut wm = StackingManager::default();
        let o1 = out("DP-1");
        let o2 = out("DP-2");
        let id = wm.add_window("video", "Clip", rect_100(0.0, 0.0), o1.clone(), wa());

        wm.toggle_maximize(id, wa(), o1).unwrap();
        wm.move_window(id, LogicalRect::new(50.0, 50.0, 800.0, 600.0))
            .unwrap();
        assert!(!wm.window(id).unwrap().maximized);
        assert_eq!(wm.window(id).unwrap().pre_max, None);

        wm.update_window_title(id, "Renamed").unwrap();
        wm.set_window_output(id, o2.clone()).unwrap();
        wm.set_inhibit_idle(id, true).unwrap();
        assert_eq!(wm.window(id).unwrap().title, "Renamed");
        assert_eq!(wm.window(id).unwrap().output, o2);
        assert!(wm.any_idle_inhibited());

        // Minimizing the inhibiting window stops idle inhibition on the active workspace.
        wm.set_minimized(id, true).unwrap();
        assert!(!wm.any_idle_inhibited());
    }

    #[test]
    fn mru_ping_pong_skips_minimized_and_other_workspace_windows() {
        let mut wm = StackingManager::default();
        let d = wm.add_window("app", "D", rect_100(0.0, 0.0), out("DP-1"), wa());
        let c = wm.add_window("app", "C", rect_100(10.0, 10.0), out("DP-1"), wa());
        let b = wm.add_window("app", "B", rect_100(20.0, 20.0), out("DP-1"), wa());
        let a = wm.add_window("app", "A", rect_100(30.0, 30.0), out("DP-1"), wa());

        wm.send_to_workspace(c, WorkspaceId(2), false).unwrap();
        wm.set_minimized(b, true).unwrap();

        // Active workspace candidates are [A, D], so ping-pong toggles strictly A <-> D.
        assert_eq!(wm.mru_ping_pong(), Some(d));
        assert_eq!(wm.mru_ping_pong(), Some(a));
    }

    #[test]
    fn quarter_and_scaled_snapping_produce_seamless_tiles() {
        use crate::geometry::round_rect_to_physical;

        let mut wm = StackingManager::default();
        let workarea = LogicalRect::new(0.0, 0.0, 1537.0, 865.0);
        let w1 = wm.add_window("app", "1", rect_100(0.0, 0.0), out("eDP-1"), workarea);
        let w2 = wm.add_window("app", "2", rect_100(0.0, 0.0), out("eDP-1"), workarea);

        let r1 = wm
            .snap_to_target_scaled(w1, SnapTarget::QuarterTopLeft, workarea, 1.25)
            .unwrap();
        let r2 = wm
            .snap_to_target_scaled(w2, SnapTarget::QuarterTopRight, workarea, 1.25)
            .unwrap();
        assert_eq!(
            round_rect_to_physical(r1, 1.25).right(),
            round_rect_to_physical(r2, 1.25).x
        );
    }

    #[test]
    fn unknown_window_id_returns_window_not_found_error() {
        let mut wm = StackingManager::default();
        let missing = WindowId(999);
        assert_eq!(
            wm.focus_window(missing),
            Err(CoreError::WindowNotFound(missing))
        );
        assert_eq!(
            wm.remove_window(missing),
            Err(CoreError::WindowNotFound(missing))
        );
        assert_eq!(
            wm.snap_to_edge(missing, Edge::Left, wa()),
            Err(CoreError::WindowNotFound(missing))
        );
        assert_eq!(
            wm.toggle_maximize(missing, wa(), out("DP-1")),
            Err(CoreError::WindowNotFound(missing))
        );
        assert_eq!(
            wm.toggle_fullscreen(missing, wa()),
            Err(CoreError::WindowNotFound(missing))
        );
        assert_eq!(
            wm.toggle_minimized(missing),
            Err(CoreError::WindowNotFound(missing))
        );
        assert_eq!(
            wm.toggle_always_on_top(missing),
            Err(CoreError::WindowNotFound(missing))
        );
        assert_eq!(
            wm.send_to_workspace(missing, WorkspaceId(1), false),
            Err(CoreError::WindowNotFound(missing))
        );
    }

    #[test]
    fn fullscreen_preserves_underlying_maximized_rect_and_output_filter_works() {
        let mut wm = StackingManager::default();
        let dp1 = out("DP-1");
        let dp2 = out("DP-2");
        let orig = LogicalRect::new(40.0, 40.0, 500.0, 400.0);
        let w1 = wm.add_window("app", "1", orig, dp1.clone(), wa());
        let w2 = wm.add_window("app", "2", orig, dp2.clone(), wa());

        wm.toggle_maximize(w1, LogicalRect::new(0.0, 32.0, 1920.0, 1048.0), dp1.clone())
            .unwrap();
        wm.toggle_fullscreen(w1, wa()).unwrap();
        assert_eq!(wm.window(w1).unwrap().rect, wa());

        wm.toggle_fullscreen(w1, wa()).unwrap();
        assert!(wm.window(w1).unwrap().maximized);
        assert_eq!(
            wm.window(w1).unwrap().rect,
            LogicalRect::new(0.0, 32.0, 1920.0, 1048.0)
        );

        assert_eq!(wm.render_order_for_output(&dp1), vec![w1]);
        assert_eq!(wm.render_order_for_output(&dp2), vec![w2]);
        assert_eq!(wm.window_count(), 2);
    }

    #[test]
    fn mru_cycle_global_walks_all_windows_across_workspaces_without_ping_pong() {
        let mut wm = StackingManager::default();
        let w1 = wm.add_window("app", "1", rect_100(0.0, 0.0), out("DP-1"), wa());
        wm.switch_workspace(WorkspaceId(2)).unwrap();
        let w2 = wm.add_window("app", "2", rect_100(0.0, 0.0), out("DP-1"), wa());
        wm.switch_workspace(WorkspaceId(3)).unwrap();
        let w3 = wm.add_window("app", "3", rect_100(0.0, 0.0), out("DP-1"), wa());

        // MRU starts at [w3, w2, w1]; global step +1 walks w3 -> w2 -> w1 -> w3.
        assert_eq!(wm.mru_order(), &[w3, w2, w1]);
        assert_eq!(wm.mru_cycle_in_scope(1, MruScope::Global), Some(w2));
        assert_eq!(wm.active_workspace(), WorkspaceId(2));
        assert_eq!(wm.mru_cycle_in_scope(1, MruScope::Global), Some(w1));
        assert_eq!(wm.active_workspace(), WorkspaceId(1));
        assert_eq!(wm.mru_cycle_in_scope(1, MruScope::Global), Some(w3));
        assert_eq!(wm.active_workspace(), WorkspaceId(3));
        assert_eq!(wm.mru_order(), &[w3, w2, w1]);
    }

    #[test]
    fn update_window_app_id_and_title_reevaluate_rules_cleanly() {
        let mut wm = StackingManager::default();
        wm.add_rule(WindowRuleSpec {
            app_id_regex: Some("^browser$".to_owned()),
            workspace: Some(WorkspaceId(2)),
            always_on_top: Some(false),
            decoration: Some(DecorationMode::Server),
            inhibit_idle: Some(true),
            ..Default::default()
        })
        .unwrap();
        wm.add_rule(WindowRuleSpec {
            title_regex: Some("^Picture-in-Picture$".to_owned()),
            always_on_top: Some(true),
            inhibit_idle: Some(true),
            ..Default::default()
        })
        .unwrap();

        let base = wm.add_window("foot", "shell", rect_100(0.0, 0.0), out("DP-1"), wa());
        // Window maps initially with empty app_id onto active workspace 1.
        let late = wm.add_window("", "Loading...", rect_100(10.0, 10.0), out("DP-1"), wa());
        assert_eq!(wm.focused_window(), Some(late));
        assert_eq!(wm.window(late).unwrap().workspace, WorkspaceId(1));

        // Client sets app_id after map -> moves to workspace 2 and transfers focus back to `base`.
        wm.update_window_app_id(late, "browser").unwrap();
        let st = wm.window(late).unwrap();
        assert_eq!(st.app_id, "browser");
        assert_eq!(st.workspace, WorkspaceId(2));
        assert_eq!(st.decoration, DecorationMode::Server);
        assert!(st.inhibit_idle);
        assert!(!st.always_on_top);
        assert_eq!(wm.focused_window(), Some(base));

        // Dynamic title matching PiP rule turns on always_on_top + inhibit_idle; changing away resets.
        let player = wm.add_window("mpv", "Clip", rect_100(20.0, 20.0), out("DP-1"), wa());
        assert!(!wm.window(player).unwrap().always_on_top);
        assert!(!wm.window(player).unwrap().inhibit_idle);

        wm.update_window_title(player, "Picture-in-Picture")
            .unwrap();
        assert!(wm.window(player).unwrap().always_on_top);
        assert!(wm.window(player).unwrap().inhibit_idle);
        assert_eq!(wm.render_order().last(), Some(&player));

        wm.update_window_title(player, "Clip 2").unwrap();
        assert!(!wm.window(player).unwrap().always_on_top);
        assert!(!wm.window(player).unwrap().inhibit_idle);

        // Manual toggles on unmatched windows survive title updates.
        wm.toggle_always_on_top(base).unwrap();
        wm.set_inhibit_idle(base, true).unwrap();
        wm.update_window_title(base, "htop").unwrap();
        assert!(wm.window(base).unwrap().always_on_top);
        assert!(wm.window(base).unwrap().inhibit_idle);

        assert_eq!(
            wm.update_window_app_id(WindowId(999), "x"),
            Err(CoreError::WindowNotFound(WindowId(999)))
        );
    }

    #[test]
    fn migrate_windows_from_output_handles_floating_maximized_and_fullscreen() {
        let mut wm = StackingManager::default();
        let dp1 = out("DP-1");
        let edp = out("eDP-1");
        let dp_wa = LogicalRect::new(1536.0, 0.0, 1920.0, 1080.0);
        let edp_wa = LogicalRect::new(0.0, 0.0, 1280.0, 720.0);

        let floating = wm.add_window(
            "app",
            "Float",
            LogicalRect::new(1600.0, 100.0, 1600.0, 900.0),
            dp1.clone(),
            dp_wa,
        );
        let maxed = wm.add_window(
            "app",
            "Max",
            LogicalRect::new(1600.0, 100.0, 600.0, 400.0),
            dp1.clone(),
            dp_wa,
        );
        wm.toggle_maximize(maxed, dp_wa, dp1.clone()).unwrap();

        let fs = wm.add_window(
            "app",
            "FS",
            LogicalRect::new(1600.0, 100.0, 800.0, 600.0),
            dp1.clone(),
            dp_wa,
        );
        wm.toggle_fullscreen(fs, dp_wa).unwrap();

        let stay = wm.add_window(
            "app",
            "Stay",
            LogicalRect::new(50.0, 50.0, 400.0, 300.0),
            edp.clone(),
            edp_wa,
        );

        let migrated = wm.migrate_windows_from_output(&dp1, &edp, edp_wa);
        assert_eq!(migrated, vec![floating, maxed, fs]);

        let float_st = wm.window(floating).unwrap();
        assert_eq!(float_st.output, edp);
        assert_eq!(float_st.rect, edp_wa);
        assert!(float_st.has_wm_size);

        let max_st = wm.window(maxed).unwrap();
        assert_eq!(max_st.output, edp);
        assert_eq!(max_st.rect, edp_wa);
        assert!(max_st.maximized);

        let fs_st = wm.window(fs).unwrap();
        assert_eq!(fs_st.output, edp);
        assert_eq!(fs_st.rect, dp_wa);
        assert!(fs_st.fullscreen);

        assert_eq!(wm.window(stay).unwrap().output, edp);
        assert_eq!(
            wm.window(stay).unwrap().rect,
            LogicalRect::new(50.0, 50.0, 400.0, 300.0)
        );
    }

    #[test]
    fn unminimize_last_and_switch_workspace_relative_work_across_scopes() {
        let mut wm = StackingManager::default();
        assert_eq!(wm.unminimize_last(), None);

        let w1 = wm.add_window("app", "1", rect_100(0.0, 0.0), out("eDP-1"), wa());
        let w2 = wm.add_window("app", "2", rect_100(10.0, 10.0), out("eDP-1"), wa());
        let w3 = wm.add_window("app", "3", rect_100(20.0, 20.0), out("eDP-1"), wa());

        // Move w1 to workspace 2.
        wm.send_to_workspace(w1, WorkspaceId(2), true).unwrap();
        wm.set_minimized(w1, true).unwrap();

        // Switch back to ws 1 and minimize w3, then w2.
        assert_eq!(wm.switch_workspace_relative(-1), WorkspaceId(1));
        assert_eq!(wm.switch_workspace_relative(-1), WorkspaceId(4));
        assert_eq!(wm.switch_workspace_relative(1), WorkspaceId(1));
        wm.set_minimized(w3, true).unwrap();
        wm.set_minimized(w2, true).unwrap();

        // ActiveWorkspace scope restores w2 then w3, ignoring minimized w1 on ws 2.
        assert_eq!(wm.unminimize_last(), Some(w2));
        assert!(!wm.window(w2).unwrap().minimized);
        assert_eq!(wm.focused_window(), Some(w2));
        assert_eq!(wm.unminimize_last(), Some(w3));
        assert_eq!(wm.unminimize_last(), None);

        // Global scope finds minimized w1 on ws 2.
        wm.set_mru_scope(MruScope::Global);
        assert_eq!(wm.unminimize_last(), Some(w1));
        assert!(!wm.window(w1).unwrap().minimized);
        assert_eq!(wm.unminimize_last(), None);
    }

    #[test]
    fn snapped_and_has_wm_size_track_explicit_wm_geometry_transitions() {
        let mut wm = StackingManager::default();
        wm.add_rule(WindowRuleSpec {
            app_id_regex: Some("^sized-rule$".to_owned()),
            initial_rect: Some(LogicalRect::new(20.0, 20.0, 500.0, 400.0)),
            ..Default::default()
        })
        .unwrap();

        // Natural-size floating window starts with has_wm_size = false and snapped = None.
        let win = wm.add_window("float", "Nat", rect_100(0.0, 0.0), out("eDP-1"), wa());
        assert!(!wm.window(win).unwrap().has_wm_size);
        assert_eq!(wm.window(win).unwrap().snapped, None);

        // Moving without resizing preserves has_wm_size = false.
        wm.move_window(win, rect_100(50.0, 50.0)).unwrap();
        assert!(!wm.window(win).unwrap().has_wm_size);

        // Snapping sets snapped = Some(...) and has_wm_size = true.
        wm.snap_to_target(win, SnapTarget::QuarterTopLeft, wa())
            .unwrap();
        assert_eq!(
            wm.window(win).unwrap().snapped,
            Some(SnapTarget::QuarterTopLeft)
        );
        assert!(wm.window(win).unwrap().has_wm_size);

        // Move clears snapped while keeping has_wm_size = true.
        wm.move_window(win, rect_100(10.0, 10.0)).unwrap();
        assert_eq!(wm.window(win).unwrap().snapped, None);
        assert!(wm.window(win).unwrap().has_wm_size);

        // Scaled snap sets snapped and has_wm_size; maximize clears snapped and preserves has_wm_size on restore.
        wm.snap_to_target_scaled(win, SnapTarget::Half(Edge::Right), wa(), 1.25)
            .unwrap();
        assert_eq!(
            wm.window(win).unwrap().snapped,
            Some(SnapTarget::Half(Edge::Right))
        );
        wm.toggle_maximize(win, wa(), out("eDP-1")).unwrap();
        assert_eq!(wm.window(win).unwrap().snapped, None);
        assert!(wm.window(win).unwrap().has_wm_size);
        wm.toggle_maximize(win, wa(), out("eDP-1")).unwrap();
        assert!(wm.window(win).unwrap().has_wm_size);

        // Fullscreen enter & exit keeps has_wm_size = true; rule initial_rect starts with has_wm_size = true.
        wm.toggle_fullscreen(win, wa()).unwrap();
        assert!(wm.window(win).unwrap().has_wm_size);
        wm.toggle_fullscreen(win, wa()).unwrap();
        assert!(wm.window(win).unwrap().has_wm_size);

        let ruled = wm.add_window("sized-rule", "R", rect_100(0.0, 0.0), out("eDP-1"), wa());
        assert!(wm.window(ruled).unwrap().has_wm_size);

        let resized = wm.add_window("float", "R2", rect_100(0.0, 0.0), out("eDP-1"), wa());
        assert!(!wm.window(resized).unwrap().has_wm_size);
        wm.resize_window(resized, LogicalRect::new(0.0, 0.0, 700.0, 500.0))
            .unwrap();
        assert!(wm.window(resized).unwrap().has_wm_size);
    }

    #[test]
    fn shift_floating_window_and_sync_client_size_preserve_wm_managed_states() {
        let mut wm = StackingManager::default();
        let float_id = wm.add_window(
            "float",
            "Floating",
            LogicalRect::new(100.0, 100.0, 600.0, 400.0),
            out("eDP-1"),
            wa(),
        );
        let maxed_id = wm.add_window(
            "max",
            "Maximized",
            LogicalRect::new(50.0, 50.0, 500.0, 300.0),
            out("eDP-1"),
            wa(),
        );
        wm.toggle_maximize(maxed_id, wa(), out("eDP-1")).unwrap();

        assert_eq!(wm.shift_floating_window(float_id, 0.0, 0.0), Ok(false));
        assert_eq!(wm.shift_floating_window(float_id, -15.0, 20.0), Ok(true));
        let f_st = wm.window(float_id).unwrap();
        assert_eq!(f_st.rect.x, 85.0);
        assert_eq!(f_st.rect.y, 120.0);
        assert!(!f_st.has_wm_size);

        assert_eq!(wm.shift_floating_window(maxed_id, 30.0, 30.0), Ok(false));
        assert!(wm.window(maxed_id).unwrap().maximized);
        assert_eq!(wm.window(maxed_id).unwrap().rect, wa());

        assert_eq!(wm.sync_client_size(float_id, 600.2, 400.3), Ok(false));
        assert_eq!(wm.sync_client_size(float_id, 720.0, 480.0), Ok(true));
        let f_st = wm.window(float_id).unwrap();
        assert_eq!(f_st.rect.width, 720.0);
        assert_eq!(f_st.rect.height, 480.0);
        assert!(!f_st.has_wm_size);

        assert_eq!(wm.sync_client_size(maxed_id, 500.0, 300.0), Ok(false));
        wm.resize_window(float_id, LogicalRect::new(85.0, 120.0, 720.0, 480.0))
            .unwrap();
        assert_eq!(wm.sync_client_size(float_id, 800.0, 600.0), Ok(false));
    }

    #[test]
    fn set_workspaces_and_rules_grows_shrinks_migrates_and_is_atomic() {
        let mut wm = StackingManager::new(4, 0);
        let w1 = wm.add_window("term", "W1", rect_100(0.0, 0.0), out("eDP-1"), wa());
        let w4 = wm.add_window("term", "W4", rect_100(10.0, 10.0), out("eDP-1"), wa());
        wm.send_to_workspace(w4, WorkspaceId(4), true).unwrap();
        assert_eq!(wm.active_workspace(), WorkspaceId(4));
        assert_eq!(wm.focused_window(), Some(w4));

        // Grow 4 -> 6 with a rule targeting workspace 6.
        let rule_ws6 = WindowRuleSpec {
            app_id_regex: Some("^browser$".to_string()),
            workspace: Some(WorkspaceId(6)),
            ..Default::default()
        };
        wm.set_workspaces_and_rules(6, vec![rule_ws6.clone()])
            .unwrap();
        assert_eq!(wm.workspace_count(), 6);
        assert_eq!(wm.rules().len(), 1);
        let browser = wm.add_window("browser", "Web", rect_100(0.0, 0.0), out("eDP-1"), wa());
        assert_eq!(wm.window(browser).unwrap().workspace, WorkspaceId(6));
        wm.switch_workspace(WorkspaceId(6)).unwrap();
        assert_eq!(wm.active_workspace(), WorkspaceId(6));
        assert_eq!(wm.focused_window(), Some(browser));

        // Invalid rule (workspace 5 when shrinking to 3) must reject atomically without mutating state.
        let invalid_rule = WindowRuleSpec {
            app_id_regex: Some("^chat$".to_string()),
            workspace: Some(WorkspaceId(5)),
            ..Default::default()
        };
        let err = wm
            .set_workspaces_and_rules(3, vec![invalid_rule])
            .unwrap_err();
        assert!(matches!(
            err,
            CoreError::InvalidWorkspace {
                id: WorkspaceId(5),
                max: 3
            }
        ));
        assert_eq!(wm.workspace_count(), 6);
        assert_eq!(wm.active_workspace(), WorkspaceId(6));
        assert_eq!(wm.window(w4).unwrap().workspace, WorkspaceId(4));
        assert_eq!(wm.window(browser).unwrap().workspace, WorkspaceId(6));
        assert_eq!(wm.rules().len(), 1);

        // Shrink 6 -> 2: migrates w4 and browser onto WorkspaceId(2) and clamps active_workspace.
        let rule_ws2 = WindowRuleSpec {
            app_id_regex: Some("^notes$".to_string()),
            workspace: Some(WorkspaceId(2)),
            ..Default::default()
        };
        wm.set_workspaces_and_rules(2, vec![rule_ws2]).unwrap();
        assert_eq!(wm.workspace_count(), 2);
        assert_eq!(wm.active_workspace(), WorkspaceId(2));
        assert_eq!(wm.window(w1).unwrap().workspace, WorkspaceId(1));
        assert_eq!(wm.window(w4).unwrap().workspace, WorkspaceId(2));
        assert_eq!(wm.window(browser).unwrap().workspace, WorkspaceId(2));
        assert_eq!(wm.focused_window(), Some(browser));
        assert_eq!(wm.rules().len(), 1);
    }
}
