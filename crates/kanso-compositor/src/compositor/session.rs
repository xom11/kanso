use std::process::{Command, Stdio};

use sd_notify::NotifyState;
use tracing::{debug, warn};

/// Manages systemd user environment export and `kanso-session.target` lifetime
/// for real interactive sessions (`drm` and `winit`). Never used in `--headless`.
#[derive(Debug)]
pub struct SessionGuard {
    active: bool,
}

impl SessionGuard {
    /// Export session environment variables and start `kanso-session.target` (best effort).
    pub fn start(wayland_display: &str, kanso_socket: &str, x11_display: Option<&str>) -> Self {
        let mut import_vars = vec![
            format!("WAYLAND_DISPLAY={wayland_display}"),
            format!("KANSO_SOCKET={kanso_socket}"),
            "XDG_CURRENT_DESKTOP=kanso".to_string(),
            "XDG_SESSION_TYPE=wayland".to_string(),
        ];
        if let Some(disp) = x11_display {
            import_vars.push(format!("DISPLAY={disp}"));
        }

        // Best-effort systemd user environment update
        run_best_effort(
            "systemctl",
            &[
                "--user",
                "import-environment",
                "WAYLAND_DISPLAY",
                "KANSO_SOCKET",
                "DISPLAY",
                "XDG_CURRENT_DESKTOP",
                "XDG_SESSION_TYPE",
            ],
            wayland_display,
            kanso_socket,
            x11_display,
        );

        let mut dbus_args: Vec<&str> = vec!["--systemd"];
        for v in &import_vars {
            dbus_args.push(v.as_str());
        }
        run_best_effort(
            "dbus-update-activation-environment",
            &dbus_args,
            wayland_display,
            kanso_socket,
            x11_display,
        );

        run_best_effort(
            "systemctl",
            &["--user", "start", "--no-block", "kanso-session.target"],
            wayland_display,
            kanso_socket,
            x11_display,
        );

        if let Err(err) = sd_notify::notify(&[NotifyState::Ready]) {
            debug!(error = %err, "sd_notify READY skipped");
        }

        Self { active: true }
    }

    pub fn shutdown(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;

        let _ = sd_notify::notify(&[NotifyState::Stopping]);
        run_best_effort_simple(
            "systemctl",
            &["--user", "stop", "--no-block", "kanso-session.target"],
        );
        run_best_effort_simple(
            "systemctl",
            &[
                "--user",
                "unset-environment",
                "WAYLAND_DISPLAY",
                "KANSO_SOCKET",
                "DISPLAY",
            ],
        );
    }
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn run_best_effort(
    program: &str,
    args: &[&str],
    wayland_display: &str,
    kanso_socket: &str,
    x11_display: Option<&str>,
) {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .env("WAYLAND_DISPLAY", wayland_display)
        .env("KANSO_SOCKET", kanso_socket)
        .env("XDG_CURRENT_DESKTOP", "kanso")
        .env("XDG_SESSION_TYPE", "wayland")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(disp) = x11_display {
        cmd.env("DISPLAY", disp);
    }
    match cmd.status() {
        Ok(status) if !status.success() => {
            debug!(%program, code = ?status.code(), "session helper exited non-zero");
        }
        Err(err) => {
            debug!(%program, error = %err, "session helper unavailable");
        }
        Ok(_) => {}
    }
}

fn run_best_effort_simple(program: &str, args: &[&str]) {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Err(err) = cmd.status() {
        warn!(%program, error = %err, "failed stopping session target");
    }
}
