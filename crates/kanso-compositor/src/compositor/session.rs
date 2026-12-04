use std::collections::BTreeMap;
use std::process::{Command, Stdio};

use sd_notify::NotifyState;
use tracing::{debug, warn};

const CORE_SESSION_VARS: &[&str] = &[
    "WAYLAND_DISPLAY",
    "KANSO_SOCKET",
    "DISPLAY",
    "XDG_CURRENT_DESKTOP",
    "XDG_SESSION_TYPE",
];

/// Manages systemd user environment export and `kanso-session.target` lifetime
/// for standalone `drm` sessions. Never used in nested `--winit` or `--headless`.
#[derive(Debug)]
pub struct SessionGuard {
    active: bool,
}

impl SessionGuard {
    /// Export session environment variables and start `kanso-session.target` (best effort).
    pub fn start(
        wayland_display: &str,
        kanso_socket: &str,
        x11_display: Option<&str>,
        extra_env: &BTreeMap<String, String>,
    ) -> Self {
        let mut systemctl_args = vec![
            "--user".to_string(),
            "import-environment".to_string(),
            "WAYLAND_DISPLAY".to_string(),
            "KANSO_SOCKET".to_string(),
            "XDG_CURRENT_DESKTOP".to_string(),
            "XDG_SESSION_TYPE".to_string(),
        ];
        if x11_display.is_some() {
            systemctl_args.push("DISPLAY".to_string());
        }

        let mut import_vars = vec![
            format!("WAYLAND_DISPLAY={wayland_display}"),
            format!("KANSO_SOCKET={kanso_socket}"),
            "XDG_CURRENT_DESKTOP=kanso".to_string(),
            "XDG_SESSION_TYPE=wayland".to_string(),
        ];
        if let Some(disp) = x11_display {
            import_vars.push(format!("DISPLAY={disp}"));
        }

        for (key, value) in extra_env {
            if CORE_SESSION_VARS.contains(&key.as_str()) {
                continue;
            }
            systemctl_args.push(key.clone());
            import_vars.push(format!("{key}={value}"));
        }

        let systemctl_refs: Vec<&str> = systemctl_args.iter().map(String::as_str).collect();
        // Best-effort systemd user environment update
        run_best_effort(
            "systemctl",
            &systemctl_refs,
            wayland_display,
            kanso_socket,
            x11_display,
            extra_env,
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
            extra_env,
        );

        // Clear stale state from any crashed previous Wayland session synchronously before starting.
        run_best_effort_simple("systemctl", &["--user", "stop", "graphical-session.target"]);

        run_best_effort(
            "systemctl",
            &["--user", "start", "--no-block", "kanso-session.target"],
            wayland_display,
            kanso_socket,
            x11_display,
            extra_env,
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
    extra_env: &BTreeMap<String, String>,
) {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for (key, value) in extra_env {
        cmd.env(key, value);
    }
    cmd.env("WAYLAND_DISPLAY", wayland_display)
        .env("KANSO_SOCKET", kanso_socket)
        .env("XDG_CURRENT_DESKTOP", "kanso")
        .env("XDG_SESSION_TYPE", "wayland");
    if let Some(disp) = x11_display {
        cmd.env("DISPLAY", disp);
    }
    super::util::reset_child_signal_mask(&mut cmd);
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
    super::util::reset_child_signal_mask(&mut cmd);
    match cmd.status() {
        Ok(status) if !status.success() => {
            debug!(%program, ?args, code = ?status.code(), "session helper exited non-zero");
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            debug!(%program, error = %err, "session helper unavailable");
        }
        Err(err) => {
            warn!(%program, ?args, error = %err, "failed stopping session target");
        }
        Ok(_) => {}
    }
}
