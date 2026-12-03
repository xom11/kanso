use std::io::{BufRead, BufReader};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use nix::sys::signal::{killpg, Signal};
use nix::unistd::Pid;
use smithay::reexports::calloop::channel::{self, Event as ChannelEvent};
use smithay::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay::reexports::calloop::{LoopHandle, RegistrationToken};
use tracing::{debug, info, warn};

use super::backend::BackendOps;
use super::state::KansoState;
use super::util::SpawnEnv;

/// Notifications received from `systemd-logind` over the system D-Bus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogindEvent {
    PrepareForSleep(bool),
}

/// Bridges `systemd-logind` sleep/wake signals and inhibitors without adding D-Bus crate dependencies.
#[derive(Debug)]
pub struct LogindBridge {
    busctl_child: Option<Child>,
    busctl_thread: Option<JoinHandle<()>>,
    delay_child: Option<Child>,
    caffeine_child: Option<Child>,
    sleep_fallback_token: Option<RegistrationToken>,
}

impl LogindBridge {
    /// Start `busctl` monitoring for `PrepareForSleep` and acquire initial sleep delay/caffeine locks.
    pub fn start<B: BackendOps + 'static>(
        loop_handle: &LoopHandle<'static, KansoState<B>>,
        caffeine_inhibit: bool,
    ) -> Self {
        let mut bridge = Self {
            busctl_child: None,
            busctl_thread: None,
            delay_child: None,
            caffeine_child: None,
            sleep_fallback_token: None,
        };

        let mut cmd = Command::new("busctl");
        cmd.args([
            "--system",
            "monitor",
            "--json=short",
            "--match",
            "type='signal',sender='org.freedesktop.login1',interface='org.freedesktop.login1.Manager',member='PrepareForSleep'",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0);

        match cmd.spawn() {
            Ok(mut child) => {
                let stdout = child.stdout.take();
                bridge.busctl_child = Some(child);

                if let Some(out) = stdout {
                    let (tx, rx) = channel::channel::<LogindEvent>();
                    if let Err(err) = loop_handle.insert_source(rx, |evt, _, state| {
                        if let ChannelEvent::Msg(logind_evt) = evt {
                            state.handle_logind_event(logind_evt);
                        }
                    }) {
                        warn!(error = %err, "failed registering logind event channel");
                    } else {
                        match thread::Builder::new()
                            .name("kanso-logind-monitor".to_string())
                            .spawn(move || {
                                let reader = BufReader::new(out);
                                for line in reader.lines() {
                                    match line {
                                        Ok(raw) => {
                                            if let Some(entering) =
                                                parse_prepare_for_sleep_json(&raw)
                                            {
                                                if tx
                                                    .send(LogindEvent::PrepareForSleep(entering))
                                                    .is_err()
                                                {
                                                    break;
                                                }
                                            }
                                        }
                                        Err(err) => {
                                            debug!(error = %err, "busctl monitor stream ended");
                                            break;
                                        }
                                    }
                                }
                                debug!("logind PrepareForSleep monitor thread exiting");
                            }) {
                            Ok(handle) => bridge.busctl_thread = Some(handle),
                            Err(err) => {
                                warn!(error = %err, "failed spawning logind monitor thread");
                            }
                        }
                    }
                }
            }
            Err(err) => {
                warn!(
                    error = %err,
                    "failed starting busctl logind monitor; sleep/wake hooks inactive"
                );
            }
        }

        bridge.acquire_delay_lock();
        bridge.sync_caffeine_inhibitor(caffeine_inhibit);
        bridge
    }

    /// Acquire a `sleep` delay inhibitor so `logind` waits for session locking before suspend.
    pub fn acquire_delay_lock(&mut self) {
        if is_child_running(&mut self.delay_child) {
            return;
        }

        let mut cmd = Command::new("systemd-inhibit");
        cmd.args([
            "--what=sleep",
            "--mode=delay",
            "--who=kanso",
            "--why=Lock session before sleep",
            "sleep",
            "infinity",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);

        match cmd.spawn() {
            Ok(child) => {
                debug!(pid = child.id(), "acquired logind sleep delay inhibitor");
                self.delay_child = Some(child);
            }
            Err(err) => {
                debug!(error = %err, "failed spawning systemd-inhibit delay lock");
            }
        }
    }

    /// Release any held sleep delay inhibitor and cancel the fallback timer.
    pub fn release_delay_lock<B: BackendOps + 'static>(
        &mut self,
        loop_handle: &LoopHandle<'static, KansoState<B>>,
    ) {
        self.cancel_sleep_fallback_timer(loop_handle);
        if kill_and_wait(&mut self.delay_child) {
            debug!("released logind sleep delay inhibitor");
        }
    }

    /// Cancel any pending sleep delay fallback timer.
    pub fn cancel_sleep_fallback_timer<B: BackendOps + 'static>(
        &mut self,
        loop_handle: &LoopHandle<'static, KansoState<B>>,
    ) {
        if let Some(tok) = self.sleep_fallback_token.take() {
            loop_handle.remove(tok);
        }
    }

    /// Arm a 2-second safety fallback timer to release the sleep delay inhibitor if locking hangs.
    pub fn arm_sleep_fallback_timer<B: BackendOps + 'static>(
        &mut self,
        loop_handle: &LoopHandle<'static, KansoState<B>>,
    ) {
        self.cancel_sleep_fallback_timer(loop_handle);
        if !is_child_running(&mut self.delay_child) {
            return;
        }
        if let Ok(tok) = loop_handle.insert_source(
            Timer::from_duration(Duration::from_secs(2)),
            |_, _, state| {
                let loop_h = state.handle.clone();
                if let Some(ref mut logind) = state.logind {
                    logind.sleep_fallback_token = None;
                    warn!("logind sleep delay lock 2s fallback expired; releasing delay inhibitor");
                    logind.release_delay_lock(&loop_h);
                }
                TimeoutAction::Drop
            },
        ) {
            self.sleep_fallback_token = Some(tok);
        }
    }

    /// Acquire or release a blocking `systemd-inhibit` lock corresponding to Kanso caffeine mode.
    pub fn sync_caffeine_inhibitor(&mut self, enable: bool) {
        if !enable {
            if kill_and_wait(&mut self.caffeine_child) {
                debug!("released logind caffeine inhibitor");
            }
            return;
        }

        if is_child_running(&mut self.caffeine_child) {
            return;
        }

        match spawn_inhibit_block("idle:sleep:handle-lid-switch") {
            Ok(mut child) => {
                // Poll briefly (~50ms) in case polkit policy denies sleep/handle-lid-switch block.
                let mut exited_early = false;
                for _ in 0..5 {
                    thread::sleep(Duration::from_millis(10));
                    match child.try_wait() {
                        Ok(Some(_)) | Err(_) => {
                            exited_early = true;
                            break;
                        }
                        Ok(None) => {}
                    }
                }
                if !exited_early {
                    info!(
                        pid = child.id(),
                        what = "idle:sleep:handle-lid-switch",
                        "acquired logind caffeine inhibitor"
                    );
                    self.caffeine_child = Some(child);
                    return;
                }
                let _ = child.wait();
                debug!(
                    "systemd-inhibit --what=idle:sleep:handle-lid-switch exited early; falling back to --what=idle"
                );
            }
            Err(err) => {
                debug!(error = %err, "failed spawning full logind caffeine inhibitor");
            }
        }

        match spawn_inhibit_block("idle") {
            Ok(child) => {
                info!(
                    pid = child.id(),
                    what = "idle",
                    "acquired logind caffeine idle inhibitor"
                );
                self.caffeine_child = Some(child);
            }
            Err(err) => {
                warn!(error = %err, "failed spawning logind caffeine idle inhibitor");
            }
        }
    }

    /// Cleanly cancel calloop sources and terminate all managed helper child processes.
    pub fn shutdown<B: BackendOps + 'static>(
        &mut self,
        loop_handle: &LoopHandle<'static, KansoState<B>>,
    ) {
        self.cancel_sleep_fallback_timer(loop_handle);
        self.cleanup_children();
    }

    fn cleanup_children(&mut self) {
        kill_and_wait(&mut self.busctl_child);
        if let Some(handle) = self.busctl_thread.take() {
            let _ = handle.join();
        }
        kill_and_wait(&mut self.delay_child);
        kill_and_wait(&mut self.caffeine_child);
    }
}

impl Drop for LogindBridge {
    fn drop(&mut self) {
        self.cleanup_children();
    }
}

/// Run `outputs.before_wake_hook` synchronously with a 500ms timeout.
///
/// Returns `true` (`spurious_wake = true`) only when the hook exits cleanly with a non-zero
/// status code. Spawn failures and 500ms timeouts return `false` so displays never remain stuck off.
pub fn run_before_wake_hook(hook: &str, env: &SpawnEnv) -> bool {
    let trimmed = hook.trim();
    if trimmed.is_empty() {
        return false;
    }
    let expanded = kanso_config::expand_tilde(trimmed);
    let cmd_str = expanded.to_string_lossy().to_string();

    let mut cmd = Command::new("sh");
    cmd.arg("-lc")
        .arg(&cmd_str)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    env.apply(&mut cmd);

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) => {
            warn!(
                command = %cmd_str,
                error = %err,
                "failed spawning before_wake_hook; allowing wake"
            );
            return false;
        }
    };

    let deadline = Instant::now() + Duration::from_millis(500);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if status.success() {
                    return false;
                }
                info!(
                    code = ?status.code(),
                    "before_wake_hook returned non-zero; suppressing display wake"
                );
                return true;
            }
            Ok(None) => {
                let now = Instant::now();
                if now >= deadline {
                    warn!(
                        command = %cmd_str,
                        "before_wake_hook timed out after 500ms; allowing display wake"
                    );
                    if let Ok(pgid) = i32::try_from(child.id()) {
                        let _ = killpg(Pid::from_raw(pgid), Signal::SIGKILL);
                    }
                    let _ = child.kill();
                    let _ = child.wait();
                    return false;
                }
                let step = Duration::from_millis(10).min(deadline.saturating_duration_since(now));
                thread::sleep(step);
            }
            Err(err) => {
                warn!(
                    command = %cmd_str,
                    error = %err,
                    "error polling before_wake_hook; allowing display wake"
                );
                if let Ok(pgid) = i32::try_from(child.id()) {
                    let _ = killpg(Pid::from_raw(pgid), Signal::SIGKILL);
                }
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

pub(crate) fn parse_prepare_for_sleep_json(line: &str) -> Option<bool> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let val: serde_json::Value = serde_json::from_str(trimmed).ok()?;
    if let Some(member) = val.get("member").and_then(|m| m.as_str()) {
        if member != "PrepareForSleep" {
            return None;
        }
    }
    val.get("payload")
        .and_then(|p| p.get("data"))
        .and_then(|d| d.get(0))
        .and_then(|b| b.as_bool())
}

fn spawn_inhibit_block(what: &str) -> std::io::Result<Child> {
    let mut cmd = Command::new("systemd-inhibit");
    cmd.args([
        &format!("--what={what}"),
        "--mode=block",
        "--who=kanso",
        "--why=Kanso caffeine",
        "sleep",
        "infinity",
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .process_group(0);
    cmd.spawn()
}

fn is_child_running(slot: &mut Option<Child>) -> bool {
    let Some(ref mut child) = slot else {
        return false;
    };
    match child.try_wait() {
        Ok(None) => true,
        Ok(Some(_)) | Err(_) => {
            *slot = None;
            false
        }
    }
}

fn kill_and_wait(slot: &mut Option<Child>) -> bool {
    let Some(mut child) = slot.take() else {
        return false;
    };
    if let Ok(Some(_)) = child.try_wait() {
        return true;
    }
    if let Ok(pgid) = i32::try_from(child.id()) {
        let _ = killpg(Pid::from_raw(pgid), Signal::SIGKILL);
    }
    let _ = child.kill();
    let _ = child.wait();
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_prepare_for_sleep_extracts_entering_and_resuming() {
        let sleep_line = r#"{"type":"signal","interface":"org.freedesktop.login1.Manager","member":"PrepareForSleep","payload":{"type":"b","data":[true]}}"#;
        let wake_line = r#"{"type":"signal","interface":"org.freedesktop.login1.Manager","member":"PrepareForSleep","payload":{"type":"b","data":[false]}}"#;
        let other_line = r#"{"type":"signal","interface":"org.freedesktop.login1.Manager","member":"Lock","payload":{"type":"","data":[]}}"#;

        assert_eq!(parse_prepare_for_sleep_json(sleep_line), Some(true));
        assert_eq!(parse_prepare_for_sleep_json(wake_line), Some(false));
        assert_eq!(parse_prepare_for_sleep_json(other_line), None);
        assert_eq!(parse_prepare_for_sleep_json("not json"), None);
    }
}
