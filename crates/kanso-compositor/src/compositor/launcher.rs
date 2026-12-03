use kanso_config::{LaunchMode, LauncherConfig, LauncherTable};
use kanso_core::{StackingManager, WindowId};
use tracing::{debug, info, warn};

use super::util::{executable_exists, spawn_command, spawn_shell, SpawnEnv};

/// Result of evaluating a candidate launcher chain against running windows and config.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchOutcome {
    FocusWindow(WindowId),
    Spawned,
    NoOp,
}

/// Resolve and launch (or focus) an app candidate list using `[launcher]` policy.
pub fn resolve_and_launch_candidates(
    candidates: &[String],
    launch_mode: LaunchMode,
    launcher_cfg: Option<&LauncherConfig>,
    wm: &StackingManager,
    env: &SpawnEnv,
) -> LaunchOutcome {
    if candidates.is_empty() {
        return LaunchOutcome::NoOp;
    }

    if launch_mode != LaunchMode::Always {
        if let Some(existing) = find_matching_window(candidates, wm) {
            debug!(?existing, "candidate launcher focusing existing window");
            return LaunchOutcome::FocusWindow(existing);
        }
    }

    if launch_mode == LaunchMode::Never {
        debug!("launch mode is `never` and no existing window matched");
        return LaunchOutcome::NoOp;
    }

    let template = launcher_cfg.and_then(|c| c.command_template.as_deref());

    for candidate in candidates {
        let trimmed = candidate.trim();
        if trimmed.is_empty() {
            continue;
        }

        if let Some(tmpl) = template {
            if !tmpl.trim().is_empty() {
                let expanded = tmpl.replace("{app}", trimmed);
                info!(app = %trimmed, "launching candidate via command_template");
                spawn_shell(&expanded, env);
                return LaunchOutcome::Spawned;
            }
        }

        let parts: Vec<String> = trimmed.split_whitespace().map(str::to_owned).collect();
        let Some(prog) = parts.first() else {
            continue;
        };

        if executable_exists(prog) {
            info!(program = %prog, "launching candidate binary");
            spawn_command(&parts, env);
            return LaunchOutcome::Spawned;
        }
    }

    warn!(?candidates, "no executable candidate found in PATH");
    LaunchOutcome::NoOp
}

/// Look up an optional launcher entry by chord string from a loaded `launch-app.toml` table.
#[allow(dead_code)]
pub fn launch_from_table(
    chord: &str,
    table: &LauncherTable,
    launcher_cfg: Option<&LauncherConfig>,
    wm: &StackingManager,
    env: &SpawnEnv,
) -> LaunchOutcome {
    let Some(entry) = table.entries.get(chord) else {
        return LaunchOutcome::NoOp;
    };
    resolve_and_launch_candidates(&entry.candidates, entry.launch, launcher_cfg, wm, env)
}

fn find_matching_window(candidates: &[String], wm: &StackingManager) -> Option<WindowId> {
    for &id in wm.mru_order() {
        let Some(win) = wm.window(id) else {
            continue;
        };
        let app_lower = win.app_id.to_ascii_lowercase();
        let title_lower = win.title.to_ascii_lowercase();
        for cand in candidates {
            let needle = cand.trim().to_ascii_lowercase();
            if needle.is_empty() {
                continue;
            }
            if app_lower == needle || app_lower.contains(&needle) || title_lower.contains(&needle) {
                return Some(id);
            }
        }
    }
    None
}
