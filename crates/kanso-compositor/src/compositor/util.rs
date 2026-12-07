use std::collections::BTreeMap;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, MutexGuard};

use kanso_config::{
    DecorationMode as CfgDecorationMode, EdgeConfig, LaunchMode, OutputModeConfig, ScaleRuleConfig,
    WindowRuleConfig,
};
use kanso_core::{DecorationMode, Edge, OutputMode, ScaleRule, WindowRuleSpec, WorkspaceId};
use nix::sys::signal::{sigprocmask, SigSet, SigmaskHow};
use tracing::warn;

static DETACHED_CHILDREN: Mutex<Vec<Child>> = Mutex::new(Vec::new());

/// Block compositor-managed signals (`SIGINT`, `SIGTERM`, `SIGHUP`, `SIGCHLD`) on the current thread.
///
/// Must be invoked while the compositor process is still single-threaded so every spawned
/// helper thread inherits the blocked mask and `calloop::signals::Signals` receives signals
/// deterministically via `signalfd`.
pub fn block_compositor_signals() {
    let mut mask = SigSet::empty();
    mask.add(nix::sys::signal::Signal::SIGINT);
    mask.add(nix::sys::signal::Signal::SIGTERM);
    mask.add(nix::sys::signal::Signal::SIGHUP);
    mask.add(nix::sys::signal::Signal::SIGCHLD);
    if let Err(err) = sigprocmask(SigmaskHow::SIG_BLOCK, Some(&mask), None) {
        warn!(error = %err, "failed blocking compositor signals");
    }
}

/// Restore an empty blocked-signal mask and set `CLOSE_RANGE_CLOEXEC` on FDs `>= 3`
/// in spawned child processes before `exec`.
///
/// `calloop::signals::Signals` blocks `SIGINT`/`SIGTERM`/`SIGHUP`/`SIGCHLD` on the compositor
/// thread, which children would otherwise inherit across `fork`/`exec`.
pub fn reset_child_signal_mask(cmd: &mut Command) {
    // Safety: `SigSet::empty()`, `sigprocmask(SIG_SETMASK, ...)`, and `SYS_close_range`
    // (`CLOSE_RANGE_CLOEXEC`) are async-signal-safe and allocate-free.
    unsafe {
        cmd.pre_exec(|| {
            let empty = SigSet::empty();
            let _ = sigprocmask(SigmaskHow::SIG_SETMASK, Some(&empty), None);
            #[cfg(target_os = "linux")]
            {
                // Best-effort sanitization of unexpected inherited FDs >= 3; ignores ENOSYS on older kernels.
                let _ = libc::syscall(
                    libc::SYS_close_range,
                    3usize,
                    usize::MAX,
                    libc::CLOSE_RANGE_CLOEXEC as usize,
                );
            }
            Ok(())
        });
    }
}

/// Set `PR_SET_PDEATHSIG` on the child before `exec` and exit immediately if the parent died
/// in the fork window before `prctl` completed.
#[cfg(target_os = "linux")]
pub fn set_child_pdeathsig(cmd: &mut Command, signal: i32) {
    let parent_pid = unsafe { libc::getpid() };
    // Safety: `prctl(PR_SET_PDEATHSIG, ...)`, `getppid()`, and `_exit()` are
    // async-signal-safe and allocate-free.
    unsafe {
        cmd.pre_exec(move || {
            let zero: libc::c_ulong = 0;
            let _ = libc::prctl(
                libc::PR_SET_PDEATHSIG,
                signal as libc::c_ulong,
                zero,
                zero,
                zero,
            );
            if libc::getppid() != parent_pid {
                libc::_exit(1);
            }
            Ok(())
        });
    }
}

/// Register a detached background child and reap any previously exited detached children.
pub fn track_detached_child(child: Child) {
    let mut children = lock_or_recover(&DETACHED_CHILDREN);
    children.retain_mut(|c| matches!(c.try_wait(), Ok(None)));
    children.push(child);
}

/// Non-blockingly reap any detached background children that have terminated.
pub fn reap_detached_children() {
    let mut children = lock_or_recover(&DETACHED_CHILDREN);
    children.retain_mut(|c| matches!(c.try_wait(), Ok(None)));
}

/// Acquire a mutex guard cleanly without panicking if a previous holder panicked.
pub fn lock_or_recover<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// Environment variables propagated to child applications spawned by Kanso.
#[derive(Debug, Clone, Default)]
pub struct SpawnEnv {
    pub wayland_display: Option<String>,
    pub kanso_socket: Option<String>,
    pub x11_display: Option<String>,
    pub extra: BTreeMap<String, String>,
}

impl SpawnEnv {
    /// Spawn a child command with custom `[env]` entries and core Wayland/Kanso session variables.
    /// Custom `[env]` entries are applied first so core compositor session variables cannot be clobbered.
    pub fn apply(&self, cmd: &mut Command) {
        for (key, value) in &self.extra {
            cmd.env(key, value);
        }
        if let Some(ref wd) = self.wayland_display {
            cmd.env("WAYLAND_DISPLAY", wd);
        }
        if let Some(ref sock) = self.kanso_socket {
            cmd.env("KANSO_SOCKET", sock);
        }
        if let Some(ref disp) = self.x11_display {
            cmd.env("DISPLAY", disp);
        }
        cmd.env("XDG_CURRENT_DESKTOP", "kanso");
        cmd.env("XDG_SESSION_TYPE", "wayland");
    }
}

/// Spawn an argv slice in the background with detached stdio.
pub fn spawn_command(argv: &[String], env: &SpawnEnv) {
    let Some((prog, args)) = argv.split_first() else {
        warn!("ignoring empty exec command");
        return;
    };
    let expanded = kanso_config::expand_tilde(prog);
    let program = if prog.starts_with("~/") || prog == "~" {
        expanded.as_os_str().to_os_string()
    } else {
        std::ffi::OsString::from(prog)
    };

    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    env.apply(&mut cmd);
    reset_child_signal_mask(&mut cmd);

    match cmd.spawn() {
        Ok(child) => track_detached_child(child),
        Err(err) => warn!(program = %prog, error = %err, "failed to spawn command"),
    }
}

/// Spawn a shell command via `sh -lc` in the background with detached stdio.
pub fn spawn_shell(command: &str, env: &SpawnEnv) {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return;
    }

    let mut cmd = Command::new("sh");
    cmd.arg("-lc")
        .arg(trimmed)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    env.apply(&mut cmd);
    reset_child_signal_mask(&mut cmd);

    match cmd.spawn() {
        Ok(child) => track_detached_child(child),
        Err(err) => warn!(command = %trimmed, error = %err, "failed to spawn shell command"),
    }
}

/// Expand `~` if present and return a [`PathBuf`].
pub fn expand_path(raw: &str) -> PathBuf {
    kanso_config::expand_tilde(raw)
}

/// Convert config [`EdgeConfig`] to core [`Edge`].
pub fn convert_edge(edge: EdgeConfig) -> Edge {
    match edge {
        EdgeConfig::Left => Edge::Left,
        EdgeConfig::Right => Edge::Right,
        EdgeConfig::Up => Edge::Up,
        EdgeConfig::Down => Edge::Down,
    }
}

/// Parse an IPC edge string (`left` | `right` | `up` | `down`).
pub fn parse_edge_str(edge: &str) -> Option<Edge> {
    match edge.trim().to_ascii_lowercase().as_str() {
        "left" => Some(Edge::Left),
        "right" => Some(Edge::Right),
        "up" => Some(Edge::Up),
        "down" => Some(Edge::Down),
        _ => None,
    }
}

/// Convert config [`OutputModeConfig`] to core [`OutputMode`].
pub fn convert_output_mode(mode: OutputModeConfig) -> OutputMode {
    match mode {
        OutputModeConfig::Extend => OutputMode::Extend,
        OutputModeConfig::External => OutputMode::ExternalOnly,
        OutputModeConfig::Internal => OutputMode::InternalOnly,
    }
}

/// Parse an IPC output mode string (`extend` | `external` | `internal`).
pub fn parse_output_mode_str(mode: &str) -> Option<OutputMode> {
    match mode.trim().to_ascii_lowercase().as_str() {
        "extend" => Some(OutputMode::Extend),
        "external" | "external_only" => Some(OutputMode::ExternalOnly),
        "internal" | "internal_only" => Some(OutputMode::InternalOnly),
        _ => None,
    }
}

/// Format core [`OutputMode`] for logging.
pub fn output_mode_name(mode: OutputMode) -> &'static str {
    match mode {
        OutputMode::Extend => "extend",
        OutputMode::ExternalOnly => "external",
        OutputMode::InternalOnly => "internal",
    }
}

/// Parse an IPC launch mode string (`confirm` | `always` | `never`).
pub fn parse_launch_mode_str(mode: &str) -> Option<LaunchMode> {
    match mode.trim().to_ascii_lowercase().as_str() {
        "confirm" => Some(LaunchMode::Confirm),
        "always" => Some(LaunchMode::Always),
        "never" => Some(LaunchMode::Never),
        _ => None,
    }
}

/// Convert config [`DecorationMode`] to core [`DecorationMode`].
pub fn convert_decoration_mode(mode: CfgDecorationMode) -> DecorationMode {
    match mode {
        CfgDecorationMode::Client => DecorationMode::Client,
        CfgDecorationMode::Server => DecorationMode::Server,
    }
}

/// Convert config [`MruScope`] to core [`kanso_core::MruScope`].
pub fn convert_mru_scope(scope: kanso_config::MruScope) -> kanso_core::MruScope {
    match scope {
        kanso_config::MruScope::Global => kanso_core::MruScope::Global,
        kanso_config::MruScope::Workspace => kanso_core::MruScope::ActiveWorkspace,
    }
}

/// Convert config scale rules to core [`ScaleRule`] list.
pub fn convert_scale_rules(rules: &[ScaleRuleConfig]) -> Vec<ScaleRule> {
    rules
        .iter()
        .map(|r| ScaleRule {
            min_width: r.min_width,
            scale: r.scale,
        })
        .collect()
}

/// Convert config window rules into core [`WindowRuleSpec`] values.
pub fn convert_window_rules(rules: &[WindowRuleConfig]) -> Vec<WindowRuleSpec> {
    rules
        .iter()
        .map(|rule| WindowRuleSpec {
            app_id_regex: rule.app_id.clone(),
            title_regex: rule.title.clone(),
            workspace: rule.workspace.and_then(WorkspaceId::new),
            always_on_top: rule.always_on_top,
            decoration: rule.decoration.map(convert_decoration_mode),
            inhibit_idle: rule.inhibit_idle,
            initial_rect: None,
        })
        .collect()
}

/// Check if an executable exists in `PATH` or at an explicit path.
pub fn executable_exists(program: &str) -> bool {
    let trimmed = program.trim();
    if trimmed.is_empty() {
        return false;
    }

    let p = Path::new(trimmed);
    if p.components().count() > 1 || trimmed.starts_with("~/") {
        let resolved = expand_path(trimmed);
        return is_executable_file(&resolved);
    }

    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(trimmed);
        if is_executable_file(&candidate) {
            return true;
        }
    }
    false
}

fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    match std::fs::metadata(path) {
        Ok(meta) => meta.is_file() && (meta.permissions().mode() & 0o111 != 0),
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use super::*;

    #[test]
    fn spawn_env_applies_extra_without_clobbering_core_vars() {
        let mut extra = BTreeMap::new();
        extra.insert("XCURSOR_THEME".to_string(), "Adwaita".to_string());
        extra.insert("GLFW_IM_MODULE".to_string(), "ibus".to_string());
        extra.insert("WAYLAND_DISPLAY".to_string(), "overridden".to_string());
        extra.insert("KANSO_SOCKET".to_string(), "/tmp/bad.sock".to_string());
        extra.insert("DISPLAY".to_string(), ":99".to_string());
        extra.insert("XDG_CURRENT_DESKTOP".to_string(), "other".to_string());
        extra.insert("XDG_SESSION_TYPE".to_string(), "x11".to_string());

        let env = SpawnEnv {
            wayland_display: Some("wayland-7".to_string()),
            kanso_socket: Some("/tmp/kanso-7.sock".to_string()),
            x11_display: Some(":1".to_string()),
            extra,
        };

        let mut cmd = Command::new("true");
        env.apply(&mut cmd);

        let resolved: BTreeMap<&OsStr, Option<&OsStr>> = cmd.get_envs().collect();
        assert_eq!(
            resolved.get(OsStr::new("XCURSOR_THEME")),
            Some(&Some(OsStr::new("Adwaita")))
        );
        assert_eq!(
            resolved.get(OsStr::new("GLFW_IM_MODULE")),
            Some(&Some(OsStr::new("ibus")))
        );
        assert_eq!(
            resolved.get(OsStr::new("WAYLAND_DISPLAY")),
            Some(&Some(OsStr::new("wayland-7")))
        );
        assert_eq!(
            resolved.get(OsStr::new("KANSO_SOCKET")),
            Some(&Some(OsStr::new("/tmp/kanso-7.sock")))
        );
        assert_eq!(
            resolved.get(OsStr::new("DISPLAY")),
            Some(&Some(OsStr::new(":1")))
        );
        assert_eq!(
            resolved.get(OsStr::new("XDG_CURRENT_DESKTOP")),
            Some(&Some(OsStr::new("kanso")))
        );
        assert_eq!(
            resolved.get(OsStr::new("XDG_SESSION_TYPE")),
            Some(&Some(OsStr::new("wayland")))
        );
    }

    #[test]
    fn detached_child_reaper_reaps_finished_processes() {
        let env = SpawnEnv::default();
        spawn_command(&["true".to_string()], &env);

        for _ in 0..50 {
            reap_detached_children();
            if lock_or_recover(&DETACHED_CHILDREN).is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        assert!(
            lock_or_recover(&DETACHED_CHILDREN).is_empty(),
            "expected exited detached children to be reaped"
        );
    }

    #[test]
    fn reset_child_signal_mask_clears_inherited_blocked_signals() {
        use nix::sys::signal::Signal;

        let mut old_mask = SigSet::empty();
        let mut blocked = SigSet::empty();
        blocked.add(Signal::SIGINT);
        blocked.add(Signal::SIGTERM);
        blocked.add(Signal::SIGHUP);
        blocked.add(Signal::SIGCHLD);
        sigprocmask(SigmaskHow::SIG_BLOCK, Some(&blocked), Some(&mut old_mask))
            .expect("block signals");

        let mut cmd = Command::new("grep");
        cmd.args(["^SigBlk:", "/proc/self/status"]);
        reset_child_signal_mask(&mut cmd);
        let output = cmd.output();

        let _ = sigprocmask(SigmaskHow::SIG_SETMASK, Some(&old_mask), None);

        let output = output.expect("run child grep");
        assert!(output.status.success());
        let text = String::from_utf8_lossy(&output.stdout);
        let hex = text
            .split_whitespace()
            .nth(1)
            .expect("SigBlk value in /proc/self/status");
        assert_eq!(hex, "0000000000000000");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn reset_child_signal_mask_marks_extra_fds_cloexec() {
        use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd};

        // Duplicate stdout without FD_CLOEXEC so it would leak into child unless close_range runs.
        let leaked_raw = unsafe { libc::dup(1) };
        assert!(leaked_raw >= 3, "expected dup fd >= 3, got {leaked_raw}");
        let leaked = unsafe { OwnedFd::from_raw_fd(leaked_raw) };
        let fd_num = leaked.as_raw_fd();

        let mut cmd = Command::new("sh");
        cmd.args(["-c", &format!("test ! -e /proc/self/fd/{fd_num}")]);
        reset_child_signal_mask(&mut cmd);
        let status = cmd.status().expect("spawn sh checking /proc/self/fd");
        drop(leaked);
        assert!(
            status.success(),
            "expected extra fd {fd_num} to be closed on exec via CLOSE_RANGE_CLOEXEC"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn set_child_pdeathsig_terminates_child_when_parent_thread_exits() {
        use std::os::unix::process::ExitStatusExt;

        let mut child = std::thread::spawn(|| {
            let mut cmd = Command::new("sleep");
            cmd.arg("30")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            reset_child_signal_mask(&mut cmd);
            set_child_pdeathsig(&mut cmd, libc::SIGKILL);
            cmd.spawn().expect("spawn sleep child")
        })
        .join()
        .expect("join spawner thread");

        let status = child.wait().expect("wait for pdeathsig child");
        assert_eq!(status.signal(), Some(libc::SIGKILL));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn set_child_pdeathsig_preserves_piped_stdin_with_reset_child_signal_mask() {
        use std::io::Write;

        let mut cmd = Command::new("cat");
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        reset_child_signal_mask(&mut cmd);
        set_child_pdeathsig(&mut cmd, libc::SIGTERM);

        let mut child = cmd.spawn().expect("spawn cat child");
        {
            let mut stdin = child.stdin.take().expect("piped stdin");
            stdin.write_all(b"piped-ok").expect("write to piped stdin");
        }
        let output = child.wait_with_output().expect("wait for cat output");
        assert!(output.status.success());
        assert_eq!(output.stdout, b"piped-ok");
    }
}
