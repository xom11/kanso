use std::path::Path;
use std::process::{Child, Command, Stdio};

use kanso_config::XwaylandConfig;
use nix::sys::signal::{kill, Signal};
use nix::unistd::Pid;
use tracing::{info, warn};

/// Supervises a rootless `xwayland-satellite` child process for non-headless sessions.
#[derive(Debug)]
pub struct XwaylandSupervisor {
    child: Option<Child>,
    display: Option<String>,
}

impl XwaylandSupervisor {
    /// Start `xwayland-satellite` when `[xwayland].enabled && [xwayland].satellite`.
    pub fn start(cfg: &XwaylandConfig, wayland_display: &str) -> Option<Self> {
        if !cfg.enabled || !cfg.satellite {
            return None;
        }

        let display_num = find_available_x11_display()?;
        let display_str = format!(":{display_num}");

        let mut cmd = Command::new(&cfg.binary);
        cmd.arg(&display_str)
            .env("WAYLAND_DISPLAY", wayland_display)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        match cmd.spawn() {
            Ok(child) => {
                info!(
                    pid = child.id(),
                    display = %display_str,
                    binary = %cfg.binary,
                    "started xwayland-satellite supervisor"
                );
                Some(Self {
                    child: Some(child),
                    display: Some(display_str),
                })
            }
            Err(err) => {
                warn!(
                    binary = %cfg.binary,
                    error = %err,
                    "failed to spawn xwayland-satellite; X11 bridge disabled"
                );
                None
            }
        }
    }

    /// Returns the X11 `DISPLAY` string (e.g. `":0"`), if running.
    pub fn display_name(&self) -> Option<&str> {
        self.display.as_deref()
    }

    /// Gracefully terminate `xwayland-satellite` and reap the child process.
    pub fn shutdown(&mut self) {
        let Some(mut child) = self.child.take() else {
            return;
        };

        let pid_raw = i32::try_from(child.id()).ok();
        if let Some(raw) = pid_raw {
            let _ = kill(Pid::from_raw(raw), Signal::SIGTERM);
        }

        match child.try_wait() {
            Ok(Some(_)) => {}
            _ => {
                std::thread::sleep(std::time::Duration::from_millis(50));
                match child.try_wait() {
                    Ok(Some(_)) => {}
                    _ => {
                        let _ = child.kill();
                        let _ = child.wait();
                    }
                }
            }
        }
        self.display = None;
    }
}

impl Drop for XwaylandSupervisor {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn find_available_x11_display() -> Option<u32> {
    for n in 0..=32u32 {
        let sock_path = format!("/tmp/.X11-unix/X{n}");
        let lock_path = format!("/tmp/.X{n}-lock");
        if !Path::new(&sock_path).exists() && !Path::new(&lock_path).exists() {
            return Some(n);
        }
    }
    warn!("no free X11 display numbers in :0..=:32 for xwayland-satellite");
    None
}
