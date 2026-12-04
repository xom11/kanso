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
use super::util::{reset_child_signal_mask, SpawnEnv};

/// Notifications received from `systemd-logind` over the system D-Bus and async hook workers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogindEvent {
    PrepareForSleep(bool),
    WakeHookCompleted { gen: u64, spurious_wake: bool },
    MonitorExited,
}

/// Bridges `systemd-logind` sleep/wake signals and inhibitors without adding D-Bus crate dependencies.
#[derive(Debug)]
pub struct LogindBridge {
    event_tx: Option<channel::Sender<LogindEvent>>,
    channel_token: Option<RegistrationToken>,
    monitor_child: Option<Child>,
    monitor_thread: Option<JoinHandle<()>>,
    monitor_restart_token: Option<RegistrationToken>,
    monitor_backoff_secs: u64,
    delay_child: Option<Child>,
    caffeine_child: Option<Child>,
    sleep_fallback_token: Option<RegistrationToken>,
    caffeine_fallback_token: Option<RegistrationToken>,
    wake_hook_gen: u64,
    shutting_down: bool,
}

impl LogindBridge {
    /// Start `dbus-monitor` watching `PrepareForSleep` and acquire initial sleep delay/caffeine locks.
    pub fn start<B: BackendOps + 'static>(
        loop_handle: &LoopHandle<'static, KansoState<B>>,
        caffeine_inhibit: bool,
    ) -> Self {
        let (tx, rx) = channel::channel::<LogindEvent>();
        let channel_token = match loop_handle.insert_source(rx, |evt, _, state| {
            if let ChannelEvent::Msg(logind_evt) = evt {
                state.handle_logind_event(logind_evt);
            }
        }) {
            Ok(tok) => Some(tok),
            Err(err) => {
                warn!(error = %err, "failed registering logind event channel");
                None
            }
        };

        let mut bridge = Self {
            event_tx: channel_token.as_ref().map(|_| tx),
            channel_token,
            monitor_child: None,
            monitor_thread: None,
            monitor_restart_token: None,
            monitor_backoff_secs: 1,
            delay_child: None,
            caffeine_child: None,
            sleep_fallback_token: None,
            caffeine_fallback_token: None,
            wake_hook_gen: 0,
            shutting_down: false,
        };

        bridge.spawn_monitor(loop_handle);
        bridge.acquire_delay_lock();
        bridge.sync_caffeine_inhibitor(loop_handle, caffeine_inhibit);
        bridge
    }

    pub(crate) fn bump_wake_hook_gen(&mut self) -> u64 {
        self.wake_hook_gen = self.wake_hook_gen.wrapping_add(1);
        self.wake_hook_gen
    }

    pub(crate) fn wake_hook_gen(&self) -> u64 {
        self.wake_hook_gen
    }

    pub(crate) fn event_sender(&self) -> Option<channel::Sender<LogindEvent>> {
        self.event_tx.clone()
    }

    pub(crate) fn reset_monitor_backoff(&mut self) {
        self.monitor_backoff_secs = 1;
    }

    pub(crate) fn on_monitor_exited<B: BackendOps + 'static>(
        &mut self,
        loop_handle: &LoopHandle<'static, KansoState<B>>,
    ) {
        if self.shutting_down {
            return;
        }
        kill_and_wait(&mut self.monitor_child);
        if let Some(handle) = self.monitor_thread.take() {
            let _ = handle.join();
        }
        warn!("dbus-monitor exited unexpectedly; scheduling backoff restart");
        self.schedule_monitor_restart(loop_handle);
    }

    fn spawn_monitor<B: BackendOps + 'static>(
        &mut self,
        loop_handle: &LoopHandle<'static, KansoState<B>>,
    ) {
        if self.shutting_down {
            return;
        }
        if let Some(tok) = self.monitor_restart_token.take() {
            loop_handle.remove(tok);
        }
        kill_and_wait(&mut self.monitor_child);
        if let Some(handle) = self.monitor_thread.take() {
            let _ = handle.join();
        }

        let Some(tx) = self.event_tx.clone() else {
            return;
        };

        let mut cmd = Command::new("dbus-monitor");
        cmd.args([
            "--system",
            "type='signal',sender='org.freedesktop.login1',interface='org.freedesktop.login1.Manager',member='PrepareForSleep'",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0);
        reset_child_signal_mask(&mut cmd);

        match cmd.spawn() {
            Ok(mut child) => {
                let stdout = child.stdout.take();
                self.monitor_child = Some(child);

                if let Some(out) = stdout {
                    match thread::Builder::new()
                        .name("kanso-logind-monitor".to_string())
                        .spawn(move || {
                            let mut parser = DbusMonitorParser::default();
                            let reader = BufReader::new(out);
                            for line in reader.lines() {
                                match line {
                                    Ok(raw) => {
                                        if let Some(entering) = parser.feed_line(&raw) {
                                            if tx
                                                .send(LogindEvent::PrepareForSleep(entering))
                                                .is_err()
                                            {
                                                return;
                                            }
                                        }
                                    }
                                    Err(err) => {
                                        debug!(error = %err, "dbus-monitor stream ended");
                                        break;
                                    }
                                }
                            }
                            debug!("logind PrepareForSleep monitor thread exiting");
                            let _ = tx.send(LogindEvent::MonitorExited);
                        }) {
                        Ok(handle) => self.monitor_thread = Some(handle),
                        Err(err) => {
                            warn!(error = %err, "failed spawning logind monitor thread");
                            kill_and_wait(&mut self.monitor_child);
                            self.schedule_monitor_restart(loop_handle);
                        }
                    }
                } else {
                    kill_and_wait(&mut self.monitor_child);
                    self.schedule_monitor_restart(loop_handle);
                }
            }
            Err(err) => {
                warn!(
                    error = %err,
                    "failed starting dbus-monitor for logind; scheduling restart backoff"
                );
                self.schedule_monitor_restart(loop_handle);
            }
        }
    }

    fn schedule_monitor_restart<B: BackendOps + 'static>(
        &mut self,
        loop_handle: &LoopHandle<'static, KansoState<B>>,
    ) {
        if self.shutting_down {
            return;
        }
        if let Some(tok) = self.monitor_restart_token.take() {
            loop_handle.remove(tok);
        }
        let delay_secs = self.monitor_backoff_secs.clamp(1, 30);
        self.monitor_backoff_secs = delay_secs.saturating_mul(2).min(30);
        if let Ok(tok) = loop_handle.insert_source(
            Timer::from_duration(Duration::from_secs(delay_secs)),
            |_, _, state| {
                let loop_h = state.handle.clone();
                if let Some(ref mut logind) = state.logind {
                    logind.monitor_restart_token = None;
                    logind.spawn_monitor(&loop_h);
                }
                TimeoutAction::Drop
            },
        ) {
            self.monitor_restart_token = Some(tok);
        }
    }

    /// Reap any exited managed child processes (`dbus-monitor` / `systemd-inhibit`) non-blockingly.
    pub fn reap_exited(&mut self) {
        let _ = is_child_running(&mut self.monitor_child);
        let _ = is_child_running(&mut self.delay_child);
        let _ = is_child_running(&mut self.caffeine_child);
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
        reset_child_signal_mask(&mut cmd);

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

    fn cancel_caffeine_fallback_timer<B: BackendOps + 'static>(
        &mut self,
        loop_handle: &LoopHandle<'static, KansoState<B>>,
    ) {
        if let Some(tok) = self.caffeine_fallback_token.take() {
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

    /// Acquire or release a blocking `systemd-inhibit` lock corresponding to Kanso caffeine mode,
    /// falling back asynchronously after 60ms if polkit rejects `sleep:handle-lid-switch`.
    pub fn sync_caffeine_inhibitor<B: BackendOps + 'static>(
        &mut self,
        loop_handle: &LoopHandle<'static, KansoState<B>>,
        enable: bool,
    ) {
        self.cancel_caffeine_fallback_timer(loop_handle);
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
            Ok(child) => {
                info!(
                    pid = child.id(),
                    what = "idle:sleep:handle-lid-switch",
                    "acquired logind caffeine inhibitor"
                );
                self.caffeine_child = Some(child);
                if let Ok(tok) = loop_handle.insert_source(
                    Timer::from_duration(Duration::from_millis(60)),
                    |_, _, state| {
                        let still_wanted =
                            state.power.caffeine() && state.config.config.idle.caffeine_inhibit_logind;
                        if let Some(ref mut logind) = state.logind {
                            logind.caffeine_fallback_token = None;
                            if still_wanted && !is_child_running(&mut logind.caffeine_child) {
                                debug!(
                                    "systemd-inhibit --what=idle:sleep:handle-lid-switch exited early; falling back to --what=idle"
                                );
                                match spawn_inhibit_block("idle") {
                                    Ok(fallback_child) => {
                                        info!(
                                            pid = fallback_child.id(),
                                            what = "idle",
                                            "acquired logind caffeine idle inhibitor"
                                        );
                                        logind.caffeine_child = Some(fallback_child);
                                    }
                                    Err(err) => {
                                        warn!(error = %err, "failed spawning logind caffeine idle inhibitor");
                                    }
                                }
                            }
                        }
                        TimeoutAction::Drop
                    },
                ) {
                    self.caffeine_fallback_token = Some(tok);
                }
                return;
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
        self.shutting_down = true;
        self.cancel_sleep_fallback_timer(loop_handle);
        self.cancel_caffeine_fallback_timer(loop_handle);
        if let Some(tok) = self.monitor_restart_token.take() {
            loop_handle.remove(tok);
        }
        if let Some(tok) = self.channel_token.take() {
            loop_handle.remove(tok);
        }
        self.cleanup_children();
    }

    fn cleanup_children(&mut self) {
        self.shutting_down = true;
        kill_and_wait(&mut self.monitor_child);
        if let Some(handle) = self.monitor_thread.take() {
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
    reset_child_signal_mask(&mut cmd);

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

/// Stateful line parser for `dbus-monitor --system` output watching `PrepareForSleep`.
#[derive(Debug, Default)]
pub(crate) struct DbusMonitorParser {
    in_prepare_for_sleep: bool,
}

impl DbusMonitorParser {
    pub(crate) fn feed_line(&mut self, line: &str) -> Option<bool> {
        let is_header = !line.is_empty() && !line.starts_with(char::is_whitespace);
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return None;
        }
        if is_header {
            self.in_prepare_for_sleep = trimmed.starts_with("signal ")
                && trimmed.contains("interface=org.freedesktop.login1.Manager")
                && trimmed.contains("member=PrepareForSleep");
            return None;
        }
        if !self.in_prepare_for_sleep {
            return None;
        }
        match trimmed {
            "boolean true" => {
                self.in_prepare_for_sleep = false;
                Some(true)
            }
            "boolean false" => {
                self.in_prepare_for_sleep = false;
                Some(false)
            }
            _ => None,
        }
    }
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
    reset_child_signal_mask(&mut cmd);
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
    fn dbus_monitor_parser_extracts_entering_and_resuming() {
        let mut parser = DbusMonitorParser::default();
        assert_eq!(
            parser.feed_line(
                "signal time=1796309165.30 sender=org.freedesktop.DBus -> destination=:1.107 path=/org/freedesktop/DBus; interface=org.freedesktop.DBus; member=NameAcquired"
            ),
            None
        );
        assert_eq!(parser.feed_line("   string \":1.107\""), None);

        assert_eq!(
            parser.feed_line(
                "signal time=1796309170.10 sender=:1.6 -> destination=(null destination) serial=401 path=/org/freedesktop/login1; interface=org.freedesktop.login1.Manager; member=PrepareForSleep"
            ),
            None
        );
        assert_eq!(parser.feed_line("   boolean true"), Some(true));
        // Consumed after matching boolean; subsequent lines don't re-trigger.
        assert_eq!(parser.feed_line("   boolean true"), None);

        assert_eq!(
            parser.feed_line(
                "signal time=1796309200.50 sender=:1.6 -> destination=(null destination) serial=402 path=/org/freedesktop/login1; interface=org.freedesktop.login1.Manager; member=PrepareForSleep"
            ),
            None
        );
        assert_eq!(parser.feed_line("   boolean false"), Some(false));

        assert_eq!(
            parser.feed_line(
                "signal time=1796309205.00 sender=:1.6 -> destination=(null destination) path=/org/freedesktop/login1; interface=org.freedesktop.login1.Manager; member=Lock"
            ),
            None
        );
        assert_eq!(parser.feed_line("   boolean true"), None);
    }
}
