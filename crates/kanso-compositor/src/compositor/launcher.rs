use std::ffi::OsString;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use kanso_config::{expand_tilde, LaunchMode, LauncherConfig};
use kanso_core::{StackingManager, WindowId};
use tracing::{debug, info, warn};

use super::util::{
    executable_exists, reset_child_signal_mask, spawn_command, spawn_shell, track_detached_child,
    SpawnEnv,
};
use crate::desktop::{DesktopCatalog, ResolvedApp};

/// Result of evaluating a candidate launcher chain against running windows and config.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchOutcome {
    FocusWindow(WindowId),
    Spawned { app_name: String },
    ConfirmPending { app_name: String, timeout_ms: u64 },
    NoOp,
}

#[derive(Debug, Clone)]
struct PendingLaunchConfirm {
    app_id: String,
    at: Instant,
}

#[derive(Debug, Clone)]
struct AppCycleState {
    key: String,
    snapshot: Vec<WindowId>,
    index: usize,
    last_focused: WindowId,
}

/// Native built-in application launcher with desktop catalog resolution,
/// PWA-safe window focusing/cycling/toggling, and two-press cold-launch confirmation.
#[derive(Debug)]
pub struct AppLauncher {
    catalog: DesktopCatalog,
    pending_confirm: Option<PendingLaunchConfirm>,
    cycle_state: Option<AppCycleState>,
}

impl Default for AppLauncher {
    fn default() -> Self {
        Self::new()
    }
}

impl AppLauncher {
    /// Create a launcher backed by the default freedesktop/NixOS `.desktop` catalog.
    pub fn new() -> Self {
        Self::with_catalog(DesktopCatalog::discover())
    }

    /// Create a launcher backed by an explicit [`DesktopCatalog`].
    pub fn with_catalog(catalog: DesktopCatalog) -> Self {
        Self {
            catalog,
            pending_confirm: None,
            cycle_state: None,
        }
    }

    /// Mark the underlying desktop catalog dirty so the next launch refreshes entries.
    pub fn invalidate_catalog(&mut self) {
        self.catalog.invalidate();
    }

    /// Resolve `candidates` and either focus/cycle/toggle an existing window or
    /// confirm/spawn a new process according to `launch_mode` and `[launcher]`.
    pub fn resolve_and_launch(
        &mut self,
        candidates: &[String],
        launch_mode: LaunchMode,
        launcher_cfg: Option<&LauncherConfig>,
        wm: &mut StackingManager,
        env: &SpawnEnv,
    ) -> LaunchOutcome {
        let first_candidate = candidates.iter().map(|c| c.trim()).find(|c| !c.is_empty());
        let Some(first_candidate) = first_candidate else {
            return LaunchOutcome::NoOp;
        };

        self.catalog.refresh_if_stale();

        let template = launcher_cfg
            .and_then(|c| c.command_template.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty());

        // Legacy `{chain}` template delegates the full focus/launch workflow externally.
        if let Some(tmpl) = template {
            if tmpl.contains("{chain}") {
                let Some(expanded) = format_chain_command_template(tmpl, candidates, launch_mode)
                else {
                    return LaunchOutcome::NoOp;
                };
                info!(
                    mode = launch_mode.as_str(),
                    "launching candidate chain via command_template"
                );
                spawn_shell(&expanded, env);
                return LaunchOutcome::Spawned {
                    app_name: first_candidate.to_string(),
                };
            }
        }

        // Pass 1 — Running window focus / cycle / toggle (skipped when `launch_mode == Always`).
        if launch_mode != LaunchMode::Always {
            for cand in candidates {
                let trimmed = cand.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let opt_app = self.catalog.resolve_candidate(trimmed);
                let matches = find_matching_windows(trimmed, opt_app.as_ref(), wm);
                if matches.is_empty() {
                    continue;
                }

                self.pending_confirm = None;
                let cand_key = opt_app
                    .as_ref()
                    .map(|a| a.id.to_ascii_lowercase())
                    .unwrap_or_else(|| trimmed.to_ascii_lowercase());
                let focused = wm.focused_window();

                // Case A: Focused window is not one of the matching app windows -> focus MRU[0].
                if !focused.is_some_and(|f| matches.contains(&f)) {
                    let target = matches[0];
                    let _ = wm.focus_window(target);
                    self.cycle_state = Some(AppCycleState {
                        key: cand_key,
                        snapshot: matches,
                        index: 0,
                        last_focused: target,
                    });
                    debug!(?target, "launcher focusing existing app window");
                    return LaunchOutcome::FocusWindow(target);
                }

                // Case B: Multiple windows of this app exist and one is focused -> stable cycle.
                if matches.len() >= 2 {
                    if let Some(ref mut cs) = self.cycle_state {
                        if cs.key == cand_key && Some(cs.last_focused) == focused {
                            cs.snapshot.retain(|id| matches.contains(id));
                            for &id in &matches {
                                if !cs.snapshot.contains(&id) {
                                    cs.snapshot.push(id);
                                }
                            }
                            if let Some(pos) =
                                cs.snapshot.iter().position(|&id| id == cs.last_focused)
                            {
                                if cs.snapshot.len() >= 2 {
                                    let next_idx = (pos + 1) % cs.snapshot.len();
                                    let next = cs.snapshot[next_idx];
                                    let _ = wm.focus_window(next);
                                    cs.index = next_idx;
                                    cs.last_focused = next;
                                    debug!(?next, "launcher cycling to next app window");
                                    return LaunchOutcome::FocusWindow(next);
                                }
                            }
                        }
                    }

                    let focused_pos = matches
                        .iter()
                        .position(|&id| Some(id) == focused)
                        .unwrap_or(0);
                    let next_idx = (focused_pos + 1) % matches.len();
                    let next = matches[next_idx];
                    let _ = wm.focus_window(next);
                    self.cycle_state = Some(AppCycleState {
                        key: cand_key,
                        snapshot: matches,
                        index: next_idx,
                        last_focused: next,
                    });
                    debug!(?next, "launcher starting cycle over app windows");
                    return LaunchOutcome::FocusWindow(next);
                }

                // Case C: Single matching window is already focused -> optional ping-pong toggle.
                self.cycle_state = None;
                let single = matches[0];
                if wm.window(single).is_some_and(|w| w.minimized) {
                    let _ = wm.focus_window(single);
                    return LaunchOutcome::FocusWindow(single);
                }

                let toggle = launcher_cfg.is_none_or(|c| c.toggle_to_previous);
                if toggle {
                    if let Some(prev) = wm.mru_ping_pong() {
                        if prev != single {
                            debug!(?prev, "launcher toggling back to previous MRU window");
                            return LaunchOutcome::FocusWindow(prev);
                        }
                    }
                }
                return LaunchOutcome::NoOp;
            }
        }

        // Pass 2 — Cold-launch / 2s two-press Confirm.
        self.cycle_state = None;
        if launch_mode == LaunchMode::Never {
            debug!("launch mode is `never` and no existing window matched");
            return LaunchOutcome::NoOp;
        }

        if let Some(tmpl) = template {
            let expanded = format_app_command_template(tmpl, first_candidate);
            info!(app = %first_candidate, "launching candidate via command_template");
            spawn_shell(&expanded, env);
            self.pending_confirm = None;
            return LaunchOutcome::Spawned {
                app_name: first_candidate.to_string(),
            };
        }

        let Some(resolved) = self.catalog.resolve_chain(candidates) else {
            warn!(
                ?candidates,
                "no desktop entry or executable candidate found"
            );
            return LaunchOutcome::NoOp;
        };

        if launch_mode == LaunchMode::Always {
            self.pending_confirm = None;
            info!(app = %resolved.name, id = %resolved.id, "spawning application");
            spawn_resolved_app(&resolved, env);
            return LaunchOutcome::Spawned {
                app_name: resolved.name,
            };
        }

        // `LaunchMode::Confirm`: require second press within `confirm_timeout_ms`.
        let timeout_ms = launcher_cfg.map_or(2000, |c| c.confirm_timeout_ms);
        let confirmed = self.pending_confirm.as_ref().is_some_and(|pending| {
            pending.app_id == resolved.id
                && pending.at.elapsed() <= Duration::from_millis(timeout_ms)
        });

        if confirmed {
            self.pending_confirm = None;
            info!(app = %resolved.name, id = %resolved.id, "confirmed cold launch");
            spawn_resolved_app(&resolved, env);
            return LaunchOutcome::Spawned {
                app_name: resolved.name,
            };
        }

        self.pending_confirm = Some(PendingLaunchConfirm {
            app_id: resolved.id.clone(),
            at: Instant::now(),
        });

        if launcher_cfg.is_none_or(|c| c.confirm_notify) {
            send_confirm_notification(&resolved.name, timeout_ms, launcher_cfg, env);
        }

        LaunchOutcome::ConfirmPending {
            app_name: resolved.name,
            timeout_ms,
        }
    }
}

fn find_matching_windows(
    candidate: &str,
    resolved: Option<&ResolvedApp>,
    wm: &StackingManager,
) -> Vec<WindowId> {
    let mut visible = Vec::new();
    let mut minimized = Vec::new();

    for &id in wm.mru_order() {
        let Some(win) = wm.window(id) else {
            continue;
        };
        if !window_matches_candidate(&win.app_id, candidate, resolved) {
            continue;
        }
        if win.minimized {
            minimized.push(id);
        } else {
            visible.push(id);
        }
    }

    visible.extend(minimized);
    visible
}

fn window_matches_candidate(
    win_app_id: &str,
    candidate: &str,
    resolved: Option<&ResolvedApp>,
) -> bool {
    let win_trimmed = win_app_id.trim();
    if win_trimmed.is_empty() {
        return false;
    }
    let win_lower = win_trimmed.to_ascii_lowercase();
    let win_stem = win_lower.strip_suffix(".desktop").unwrap_or(&win_lower);

    let cand_lower = candidate.trim().to_ascii_lowercase();
    let cand_stem = cand_lower.strip_suffix(".desktop").unwrap_or(&cand_lower);
    if !cand_stem.is_empty() && (win_lower == cand_lower || win_stem == cand_stem) {
        return true;
    }
    if let Some(crx_id) = extract_crx_id(&cand_lower) {
        if extract_browser_pwa_id(&win_lower) == Some(crx_id) {
            return true;
        }
    }

    let Some(app) = resolved else {
        return false;
    };

    let app_id_lower = app.id.to_ascii_lowercase();
    let app_stem = app_id_lower
        .strip_suffix(".desktop")
        .unwrap_or(&app_id_lower);
    if win_lower == app_id_lower || win_stem == app_stem {
        return true;
    }

    if let Some(ref wm_class) = app.startup_wm_class {
        let wm_lower = wm_class.to_ascii_lowercase();
        let wm_stem = wm_lower.strip_suffix(".desktop").unwrap_or(&wm_lower);
        if win_lower == wm_lower || win_stem == wm_stem {
            return true;
        }
        if let Some(crx_id) = extract_crx_id(&wm_lower) {
            if extract_browser_pwa_id(&win_lower) == Some(crx_id) {
                return true;
            }
        }
    }

    if !app.is_browser_app_mode {
        if let Some(ref eb) = app.exec_basename {
            if win_lower == *eb || win_stem == *eb {
                return true;
            }
        }
    }

    false
}

fn extract_crx_id(value_lower: &str) -> Option<&str> {
    value_lower
        .strip_prefix("crx_")
        .filter(|id| id.len() >= 16 && id.bytes().all(|b| b.is_ascii_alphanumeric()))
}

fn extract_browser_pwa_id(app_id_lower: &str) -> Option<&str> {
    const PREFIXES: &[&str] = &["brave-", "chrome-", "chromium-", "msedge-", "vivaldi-"];
    for prefix in PREFIXES {
        if let Some(rest) = app_id_lower.strip_prefix(prefix) {
            let (id, profile) = rest.split_once('-')?;
            if !profile.is_empty()
                && id.len() >= 16
                && id.bytes().all(|b| b.is_ascii_alphanumeric())
            {
                return Some(id);
            }
        }
    }
    None
}

fn validate_spawn_target(
    prog: &str,
    working_dir: Option<&std::path::Path>,
) -> Result<OsString, &'static str> {
    if let Some(wd) = working_dir {
        if !wd.is_absolute() {
            return Err("refusing relative desktop entry Path=");
        }
    }

    let trimmed = prog.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('-')
        || trimmed == "."
        || trimmed == ".."
        || trimmed.chars().any(char::is_control)
    {
        return Err("refusing unsafe desktop entry executable name");
    }

    if trimmed.starts_with("~/") {
        let expanded = expand_tilde(trimmed);
        if !expanded.is_absolute() {
            return Err("refusing non-absolute expanded home executable path");
        }
        return Ok(expanded.into_os_string());
    }

    if trimmed.contains('/') || trimmed.contains('\\') {
        let path = std::path::Path::new(trimmed);
        if !path.is_absolute() {
            return Err("refusing relative executable path in desktop entry");
        }
        return Ok(OsString::from(trimmed));
    }

    Ok(OsString::from(trimmed))
}

fn spawn_resolved_app(resolved: &ResolvedApp, env: &SpawnEnv) {
    let Some((prog, args)) = resolved.argv.split_first() else {
        warn!(app = %resolved.name, "ignoring desktop entry with empty argv");
        return;
    };

    let program = match validate_spawn_target(prog, resolved.working_dir.as_deref()) {
        Ok(program) => program,
        Err(reason) => {
            warn!(app = %resolved.name, program = %prog, %reason, "rejected unsafe launch target");
            return;
        }
    };

    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(ref wd) = resolved.working_dir {
        if wd.is_dir() {
            cmd.current_dir(wd);
        } else {
            warn!(
                app = %resolved.name,
                working_dir = %wd.display(),
                "ignoring non-existent desktop entry working directory"
            );
        }
    }
    env.apply(&mut cmd);
    reset_child_signal_mask(&mut cmd);

    match cmd.spawn() {
        Ok(child) => track_detached_child(child),
        Err(err) => {
            warn!(app = %resolved.name, program = %prog, error = %err, "failed to spawn app");
        }
    }
}

fn send_confirm_notification(
    app_name: &str,
    timeout_ms: u64,
    launcher_cfg: Option<&LauncherConfig>,
    env: &SpawnEnv,
) {
    let custom_cmd = launcher_cfg
        .and_then(|c| c.confirm_notify_cmd.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if let Some(tmpl) = custom_cmd {
        let expanded = tmpl
            .replace("{app}", &posix_single_quote(app_name))
            .replace("{timeout_ms}", &timeout_ms.to_string());
        spawn_shell(&expanded, env);
        return;
    }

    if executable_exists("notify-send") {
        let args = vec![
            "notify-send".to_string(),
            "-t".to_string(),
            timeout_ms.to_string(),
            "-u".to_string(),
            "low".to_string(),
            "-h".to_string(),
            "string:x-canonical-private-synchronous:kanso-launch".to_string(),
            format!("Press again to launch {app_name}"),
        ];
        spawn_command(&args, env);
    }
}

fn posix_single_quote(raw: &str) -> String {
    format!("'{}'", raw.replace('\'', "'\\''"))
}

/// Expand `{app}` using POSIX single-quoting for an external launcher command template.
pub fn format_app_command_template(template: &str, app: &str) -> String {
    template.replace("{app}", &posix_single_quote(app))
}

/// Expand `{flag}` and `{chain}` placeholders for an external launcher command template.
pub fn format_chain_command_template(
    template: &str,
    candidates: &[String],
    launch_mode: LaunchMode,
) -> Option<String> {
    let cleaned: Vec<&str> = candidates
        .iter()
        .map(|c| c.trim())
        .filter(|c| !c.is_empty())
        .collect();
    if cleaned.is_empty() {
        return None;
    }

    let chain = cleaned.join(" || ");
    let quoted_chain = posix_single_quote(&chain);
    let flag = match launch_mode {
        LaunchMode::Confirm => "--confirm-launch",
        LaunchMode::Never => "--no-launch",
        LaunchMode::Always => "",
    };

    Some(
        template
            .replace("{flag}", flag)
            .replace("{chain}", &quoted_chain),
    )
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    use kanso_core::{LogicalRect, OutputId};

    use super::*;

    static NEXT_TEST_ID: AtomicU64 = AtomicU64::new(1);

    struct TestDir {
        path: PathBuf,
    }

    impl TestDir {
        fn new(prefix: &str) -> Self {
            let id = NEXT_TEST_ID.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "kanso-launcher-test-{prefix}-{}-{id}",
                std::process::id()
            ));
            fs::create_dir_all(&path).unwrap();
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }

        fn write(&self, rel: &str, bytes: &[u8]) {
            let full = self.path.join(rel);
            fs::write(full, bytes).unwrap();
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn test_rect() -> LogicalRect {
        LogicalRect::new(0.0, 0.0, 800.0, 600.0)
    }

    fn add_win(wm: &mut StackingManager, app_id: &str, title: &str) -> WindowId {
        let r = test_rect();
        wm.add_window(app_id, title, r, OutputId::new("OUT-1"), r)
    }

    fn test_launcher_with_browser_and_pwa() -> (TestDir, AppLauncher) {
        let dir = TestDir::new("browser-pwa");
        dir.write(
            "brave-browser.desktop",
            b"[Desktop Entry]\nType=Application\nName=Brave Web Browser\nExec=true %U\nStartupWMClass=brave-browser\n",
        );
        dir.write(
            "brave-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-Default.desktop",
            b"[Desktop Entry]\nType=Application\nName=Example PWA\nExec=true --profile-directory=Default --app-id=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\nStartupWMClass=crx_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\nNoDisplay=true\n",
        );
        dir.write(
            "kitty.desktop",
            b"[Desktop Entry]\nType=Application\nName=kitty\nExec=true\n",
        );
        let cat = DesktopCatalog::from_dirs(vec![dir.path().to_path_buf()]);
        (dir, AppLauncher::with_catalog(cat))
    }

    fn quiet_cfg() -> LauncherConfig {
        LauncherConfig {
            confirm_notify: false,
            ..LauncherConfig::default()
        }
    }

    #[test]
    fn chain_template_substitutes_flags_and_single_quotes_chain() {
        let candidates = vec!["Brave".to_string(), "Brave Browser".to_string()];

        assert_eq!(
            format_chain_command_template(
                "~/.config/kanso/launch-app.sh {flag} {chain}",
                &candidates,
                LaunchMode::Confirm,
            )
            .as_deref(),
            Some("~/.config/kanso/launch-app.sh --confirm-launch 'Brave || Brave Browser'")
        );

        assert_eq!(
            format_chain_command_template(
                "~/.config/kanso/launch-app.sh {flag} {chain}",
                &candidates,
                LaunchMode::Never,
            )
            .as_deref(),
            Some("~/.config/kanso/launch-app.sh --no-launch 'Brave || Brave Browser'")
        );

        assert_eq!(
            format_chain_command_template(
                "~/.config/kanso/launch-app.sh {flag} {chain}",
                &candidates,
                LaunchMode::Always,
            )
            .as_deref(),
            Some("~/.config/kanso/launch-app.sh  'Brave || Brave Browser'")
        );
    }

    #[test]
    fn chain_template_escapes_embedded_single_quotes_and_skips_blanks() {
        let candidates = vec![
            "   ".to_string(),
            "App's Name".to_string(),
            "Fallback".to_string(),
        ];

        assert_eq!(
            format_chain_command_template(
                "launch-helper {flag} {chain}",
                &candidates,
                LaunchMode::Confirm,
            )
            .as_deref(),
            Some("launch-helper --confirm-launch 'App'\\''s Name || Fallback'")
        );

        assert_eq!(
            format_chain_command_template(
                "launch-helper {flag} {chain}",
                &["  ".to_string()],
                LaunchMode::Confirm,
            ),
            None
        );
    }

    #[test]
    fn pwa_isolation_prevents_browser_from_hijacking_pwa_and_focuses_pwa_cleanly() {
        let (_dir, mut launcher) = test_launcher_with_browser_and_pwa();
        let mut wm = StackingManager::default();
        let env = SpawnEnv::default();
        let cfg = quiet_cfg();

        // Only the PWA window is open (and NOT the main Brave browser).
        let pwa_win = add_win(
            &mut wm,
            "brave-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-Default",
            "Example PWA",
        );
        let other_win = add_win(&mut wm, "kitty", "terminal");
        assert_eq!(wm.focused_window(), Some(other_win));

        // Pressing `"Brave"` MUST NOT focus the PWA window — it starts confirm launch for Brave!
        let outcome = launcher.resolve_and_launch(
            &["Brave".to_string()],
            LaunchMode::Confirm,
            Some(&cfg),
            &mut wm,
            &env,
        );
        assert_eq!(
            outcome,
            LaunchOutcome::ConfirmPending {
                app_name: "Brave Web Browser".to_string(),
                timeout_ms: cfg.confirm_timeout_ms,
            }
        );
        assert_eq!(wm.focused_window(), Some(other_win));

        // Pressing `"Example PWA"` focuses the PWA window cleanly!
        let pwa_outcome = launcher.resolve_and_launch(
            &["Example PWA".to_string()],
            LaunchMode::Confirm,
            Some(&cfg),
            &mut wm,
            &env,
        );
        assert_eq!(pwa_outcome, LaunchOutcome::FocusWindow(pwa_win));
        assert_eq!(wm.focused_window(), Some(pwa_win));

        // Also test `crx_<id>` matching when Wayland app_id is `brave-<id>-Default`.
        let _ = wm.focus_window(other_win);
        let crx_outcome = launcher.resolve_and_launch(
            &["crx_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string()],
            LaunchMode::Confirm,
            Some(&cfg),
            &mut wm,
            &env,
        );
        assert_eq!(crx_outcome, LaunchOutcome::FocusWindow(pwa_win));
    }

    #[test]
    fn cycles_three_matching_windows_in_stable_order_without_mru_thrashing() {
        let (_dir, mut launcher) = test_launcher_with_browser_and_pwa();
        let mut wm = StackingManager::default();
        let env = SpawnEnv::default();
        let cfg = quiet_cfg();

        let w3 = add_win(&mut wm, "kitty", "k3");
        let w2 = add_win(&mut wm, "kitty", "k2");
        let w1 = add_win(&mut wm, "kitty", "k1");
        let other = add_win(&mut wm, "brave-browser", "Brave");
        assert_eq!(wm.focused_window(), Some(other));

        let cands = vec!["kitty".to_string()];

        // Press 1 (from `other`): focuses most recent kitty (`w1`).
        assert_eq!(
            launcher.resolve_and_launch(&cands, LaunchMode::Confirm, Some(&cfg), &mut wm, &env),
            LaunchOutcome::FocusWindow(w1)
        );
        // Press 2: cycles to `w2`.
        assert_eq!(
            launcher.resolve_and_launch(&cands, LaunchMode::Confirm, Some(&cfg), &mut wm, &env),
            LaunchOutcome::FocusWindow(w2)
        );
        // Press 3: cycles to `w3`.
        assert_eq!(
            launcher.resolve_and_launch(&cands, LaunchMode::Confirm, Some(&cfg), &mut wm, &env),
            LaunchOutcome::FocusWindow(w3)
        );
        // Press 4: wraps around cleanly back to `w1`!
        assert_eq!(
            launcher.resolve_and_launch(&cands, LaunchMode::Confirm, Some(&cfg), &mut wm, &env),
            LaunchOutcome::FocusWindow(w1)
        );
    }

    #[test]
    fn single_window_toggle_to_previous_respects_config_flag() {
        let (_dir, mut launcher) = test_launcher_with_browser_and_pwa();
        let mut wm = StackingManager::default();
        let env = SpawnEnv::default();

        let brave = add_win(&mut wm, "brave-browser", "Brave");
        let kitty = add_win(&mut wm, "kitty", "kitty");
        assert_eq!(wm.focused_window(), Some(kitty));

        // With `toggle_to_previous = true`, pressing `kitty` while `kitty` is focused toggles to `brave`.
        let cfg_on = LauncherConfig {
            toggle_to_previous: true,
            confirm_notify: false,
            ..LauncherConfig::default()
        };
        assert_eq!(
            launcher.resolve_and_launch(
                &["kitty".to_string()],
                LaunchMode::Confirm,
                Some(&cfg_on),
                &mut wm,
                &env
            ),
            LaunchOutcome::FocusWindow(brave)
        );
        assert_eq!(wm.focused_window(), Some(brave));

        // Press `kitty` again to return focus to `kitty`.
        assert_eq!(
            launcher.resolve_and_launch(
                &["kitty".to_string()],
                LaunchMode::Confirm,
                Some(&cfg_on),
                &mut wm,
                &env
            ),
            LaunchOutcome::FocusWindow(kitty)
        );

        // With `toggle_to_previous = false`, pressing `kitty` again is a NoOp.
        let cfg_off = LauncherConfig {
            toggle_to_previous: false,
            confirm_notify: false,
            ..LauncherConfig::default()
        };
        assert_eq!(
            launcher.resolve_and_launch(
                &["kitty".to_string()],
                LaunchMode::Confirm,
                Some(&cfg_off),
                &mut wm,
                &env
            ),
            LaunchOutcome::NoOp
        );
        assert_eq!(wm.focused_window(), Some(kitty));
    }

    #[test]
    fn confirm_two_press_flow_spawns_within_timeout_and_resets_after_expiry() {
        let (_dir, mut launcher) = test_launcher_with_browser_and_pwa();
        let mut wm = StackingManager::default();
        let env = SpawnEnv::default();

        let cfg = LauncherConfig {
            confirm_timeout_ms: 40,
            confirm_notify: false,
            ..LauncherConfig::default()
        };
        let cands = vec!["kitty".to_string()];

        // 1st press: enters ConfirmPending.
        assert_eq!(
            launcher.resolve_and_launch(&cands, LaunchMode::Confirm, Some(&cfg), &mut wm, &env),
            LaunchOutcome::ConfirmPending {
                app_name: "kitty".to_string(),
                timeout_ms: 40,
            }
        );

        // Wait until timeout expires, then press again -> still ConfirmPending!
        std::thread::sleep(Duration::from_millis(65));
        assert_eq!(
            launcher.resolve_and_launch(&cands, LaunchMode::Confirm, Some(&cfg), &mut wm, &env),
            LaunchOutcome::ConfirmPending {
                app_name: "kitty".to_string(),
                timeout_ms: 40,
            }
        );

        // 2nd press immediately within timeout -> Spawned!
        assert_eq!(
            launcher.resolve_and_launch(&cands, LaunchMode::Confirm, Some(&cfg), &mut wm, &env),
            LaunchOutcome::Spawned {
                app_name: "kitty".to_string(),
            }
        );
    }

    #[test]
    fn launch_mode_never_never_spawns_and_always_spawns_even_when_window_open() {
        let (_dir, mut launcher) = test_launcher_with_browser_and_pwa();
        let mut wm = StackingManager::default();
        let env = SpawnEnv::default();
        let cfg = quiet_cfg();

        // No kitty window open + LaunchMode::Never -> NoOp.
        assert_eq!(
            launcher.resolve_and_launch(
                &["kitty".to_string()],
                LaunchMode::Never,
                Some(&cfg),
                &mut wm,
                &env
            ),
            LaunchOutcome::NoOp
        );

        // Open a kitty window; LaunchMode::Always still spawns instead of focusing!
        let _kitty = add_win(&mut wm, "kitty", "kitty");
        assert_eq!(
            launcher.resolve_and_launch(
                &["kitty".to_string()],
                LaunchMode::Always,
                Some(&cfg),
                &mut wm,
                &env
            ),
            LaunchOutcome::Spawned {
                app_name: "kitty".to_string(),
            }
        );
    }

    #[test]
    fn app_command_template_quotes_shell_injection_and_rejects_relative_targets() {
        assert_eq!(
            format_app_command_template("launch-app {app}", "foo'; touch /tmp/pwn; #$(id)",),
            "launch-app 'foo'\\''; touch /tmp/pwn; #$(id)'"
        );

        assert!(validate_spawn_target("kitty", Some(Path::new("/tmp"))).is_ok());
        assert!(validate_spawn_target("/usr/bin/kitty", None).is_ok());
        assert!(validate_spawn_target("~/bin/tool", None).is_ok());

        assert!(validate_spawn_target("./evil", Some(Path::new("/tmp"))).is_err());
        assert!(validate_spawn_target("../evil", None).is_err());
        assert!(validate_spawn_target("sub/evil", None).is_err());
        assert!(validate_spawn_target("-evil", None).is_err());
        assert!(validate_spawn_target("kitty", Some(Path::new("relative/dir"))).is_err());
        assert!(validate_spawn_target("kitty", Some(Path::new("."))).is_err());
    }
}
