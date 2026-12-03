use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use kanso_config::XwaylandConfig;
use nix::sys::signal::{kill, Signal};
use nix::unistd::Pid;
use tracing::{debug, info, warn};

const STARTUP_WAIT_MAX: Duration = Duration::from_millis(500);
const STARTUP_POLL_INTERVAL: Duration = Duration::from_millis(10);
const RESPAWN_WINDOW: Duration = Duration::from_secs(60);
const MAX_RESPAWNS_IN_WINDOW: usize = 5;

/// Supervises a rootless `xwayland-satellite` child process for non-headless sessions.
#[derive(Debug)]
pub struct XwaylandSupervisor {
    child: Option<Child>,
    display: Option<String>,
    recent_respawns: Vec<Instant>,
}

impl XwaylandSupervisor {
    /// Start `xwayland-satellite` when `[xwayland].enabled && [xwayland].satellite`.
    pub fn start(cfg: &XwaylandConfig, wayland_display: &str) -> Option<Self> {
        if !cfg.enabled || !cfg.satellite {
            return None;
        }

        let (child, display) = Self::spawn_process(cfg, wayland_display)?;
        Some(Self {
            child: Some(child),
            display: Some(display),
            recent_respawns: Vec::new(),
        })
    }

    fn spawn_process(cfg: &XwaylandConfig, wayland_display: &str) -> Option<(Child, String)> {
        let display_num = find_available_x11_display()?;
        let display_str = format!(":{display_num}");
        let sock_path = format!("/tmp/.X11-unix/X{display_num}");

        let mut cmd = Command::new(&cfg.binary);
        cmd.arg(&display_str)
            .env("WAYLAND_DISPLAY", wayland_display)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        super::util::reset_child_signal_mask(&mut cmd);

        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(err) => {
                warn!(
                    binary = %cfg.binary,
                    error = %err,
                    "failed to spawn xwayland-satellite; X11 bridge disabled"
                );
                return None;
            }
        };

        if let Some(stderr) = child.stderr.take() {
            let disp_tag = display_str.clone();
            let _ = std::thread::Builder::new()
                .name("kanso-xwayland-stderr".to_string())
                .spawn(move || {
                    let reader = BufReader::new(stderr);
                    for line in reader.lines() {
                        match line {
                            Ok(text) if !text.trim().is_empty() => {
                                let lower = text.to_ascii_lowercase();
                                if lower.contains("error")
                                    || lower.contains("fatal")
                                    || lower.contains("panic")
                                    || lower.contains("failed")
                                {
                                    warn!(display = %disp_tag, line = %text, "xwayland-satellite stderr");
                                } else {
                                    debug!(display = %disp_tag, line = %text, "xwayland-satellite stderr");
                                }
                            }
                            Ok(_) => {}
                            Err(err) => {
                                debug!(display = %disp_tag, error = %err, "xwayland-satellite stderr closed");
                                break;
                            }
                        }
                    }
                });
        }

        let deadline = Instant::now() + STARTUP_WAIT_MAX;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    warn!(
                        display = %display_str,
                        %status,
                        binary = %cfg.binary,
                        "xwayland-satellite exited prematurely during startup"
                    );
                    return None;
                }
                Ok(None) => {}
                Err(err) => {
                    warn!(
                        display = %display_str,
                        error = %err,
                        "failed polling xwayland-satellite startup status"
                    );
                    return None;
                }
            }

            if Path::new(&sock_path).exists() {
                info!(
                    pid = child.id(),
                    display = %display_str,
                    binary = %cfg.binary,
                    "started xwayland-satellite supervisor"
                );
                return Some((child, display_str));
            }

            let now = Instant::now();
            if now >= deadline {
                break;
            }
            std::thread::sleep((deadline - now).min(STARTUP_POLL_INTERVAL));
        }

        match child.try_wait() {
            Ok(Some(status)) => {
                warn!(
                    display = %display_str,
                    %status,
                    binary = %cfg.binary,
                    "xwayland-satellite exited during startup wait"
                );
                return None;
            }
            Ok(None) => {}
            Err(err) => {
                warn!(
                    display = %display_str,
                    error = %err,
                    "failed polling xwayland-satellite status after timeout"
                );
                return None;
            }
        }

        if !Path::new(&sock_path).exists() {
            debug!(
                pid = child.id(),
                display = %display_str,
                sock = %sock_path,
                "xwayland-satellite X11 socket not yet present after 500ms; proceeding"
            );
        }
        info!(
            pid = child.id(),
            display = %display_str,
            binary = %cfg.binary,
            "started xwayland-satellite supervisor"
        );
        Some((child, display_str))
    }

    /// Returns the X11 `DISPLAY` string (e.g. `":0"`), if running.
    pub fn display_name(&self) -> Option<&str> {
        self.display.as_deref()
    }

    /// Returns the OS process ID of the supervised `xwayland-satellite` child, if running.
    pub fn pid(&self) -> Option<u32> {
        self.child.as_ref().map(Child::id)
    }

    /// Check whether the supervised `xwayland-satellite` child process is still alive.
    pub fn is_alive(&mut self) -> bool {
        let Some(child) = self.child.as_mut() else {
            return false;
        };
        match child.try_wait() {
            Ok(None) => true,
            Ok(Some(status)) => {
                warn!(?status, display = ?self.display, "xwayland-satellite exited");
                self.child = None;
                self.display = None;
                false
            }
            Err(err) => {
                warn!(error = %err, display = ?self.display, "failed polling xwayland-satellite status");
                self.child = None;
                self.display = None;
                false
            }
        }
    }

    /// Ensure `xwayland-satellite` is running, respawning with a 5-per-60s rate limit if needed.
    pub fn ensure_alive(&mut self, cfg: &XwaylandConfig, wayland_display: &str) -> Option<String> {
        if !cfg.enabled || !cfg.satellite {
            self.shutdown();
            return None;
        }
        if self.is_alive() {
            return self.display.clone();
        }

        let now = Instant::now();
        self.recent_respawns
            .retain(|ts| now.duration_since(*ts) < RESPAWN_WINDOW);
        if self.recent_respawns.len() >= MAX_RESPAWNS_IN_WINDOW {
            warn!(
                limit = MAX_RESPAWNS_IN_WINDOW,
                window_secs = RESPAWN_WINDOW.as_secs(),
                "xwayland-satellite respawn rate limit reached; backing off"
            );
            return None;
        }
        self.recent_respawns.push(now);

        let (child, display) = Self::spawn_process(cfg, wayland_display)?;
        self.child = Some(child);
        self.display = Some(display.clone());
        Some(display)
    }

    /// Gracefully terminate `xwayland-satellite` and reap the child process.
    pub fn shutdown(&mut self) {
        let Some(mut child) = self.child.take() else {
            self.display = None;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_config_returns_none() {
        let cfg = XwaylandConfig {
            enabled: false,
            satellite: true,
            binary: "xwayland-satellite".to_string(),
        };
        assert!(XwaylandSupervisor::start(&cfg, "wayland-0").is_none());
    }

    #[test]
    fn ensure_alive_respects_respawn_backoff() {
        let cfg = XwaylandConfig {
            enabled: true,
            satellite: true,
            binary: "kanso-nonexistent-xwayland-binary-for-test".to_string(),
        };
        let mut sup = XwaylandSupervisor {
            child: None,
            display: None,
            recent_respawns: Vec::new(),
        };
        for _ in 0..MAX_RESPAWNS_IN_WINDOW {
            assert!(sup.ensure_alive(&cfg, "wayland-0").is_none());
        }
        assert_eq!(sup.recent_respawns.len(), MAX_RESPAWNS_IN_WINDOW);
        assert!(sup.ensure_alive(&cfg, "wayland-0").is_none());
        assert_eq!(sup.recent_respawns.len(), MAX_RESPAWNS_IN_WINDOW);
    }
}
