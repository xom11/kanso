use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use kanso_config::IdleConfig;
use kanso_core::{PowerAction, PowerEvent, PowerState, PowerStateMachine};
use kanso_ipc::Event;
use nix::sys::signal::{killpg, Signal};
use nix::unistd::Pid;
use smithay::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay::reexports::calloop::{LoopHandle, RegistrationToken};
use smithay::utils::IsAlive;
use tracing::{debug, info, warn};

use super::backend::BackendOps;
use super::state::KansoState;
use super::util::{reset_child_signal_mask, spawn_shell};

/// Coordinates [`PowerStateMachine`], `calloop` idle timers, DPMS blanking, and locker/suspend hooks.
#[derive(Debug)]
pub struct PowerManager {
    machine: PowerStateMachine,
    lock_timer: Option<RegistrationToken>,
    blank_timer: Option<RegistrationToken>,
    suspend_timer: Option<RegistrationToken>,
    idle_since: Instant,
    locked_activity_since: Instant,
    last_inhibited: bool,
    last_activity_rearm: Instant,
    lock_timeout_fired: bool,
    blank_timeout_fired: bool,
    suspend_timeout_fired: bool,
    pending_lock_child: Option<Child>,
    pending_lock_with_fade: bool,
}

impl PowerManager {
    pub fn new() -> Self {
        let now = Instant::now();
        Self {
            machine: PowerStateMachine::new(),
            lock_timer: None,
            blank_timer: None,
            suspend_timer: None,
            idle_since: now,
            locked_activity_since: now,
            last_inhibited: false,
            last_activity_rearm: now.checked_sub(Duration::from_secs(1)).unwrap_or(now),
            lock_timeout_fired: false,
            blank_timeout_fired: false,
            suspend_timeout_fired: false,
            pending_lock_child: None,
            pending_lock_with_fade: false,
        }
    }

    pub fn state(&self) -> PowerState {
        self.machine.state()
    }

    pub fn is_locked(&self) -> bool {
        self.machine.is_locked()
    }

    pub fn is_dpms_on(&self) -> bool {
        self.machine.is_dpms_on()
    }

    pub fn caffeine(&self) -> bool {
        self.machine.caffeine()
    }

    pub fn is_idle_inhibited(&self) -> bool {
        self.machine.is_idle_inhibited()
    }

    /// Check non-blockingly whether a spawned session locker child is still running.
    pub fn is_lock_child_running(&mut self) -> bool {
        let Some(ref mut child) = self.pending_lock_child else {
            self.pending_lock_with_fade = false;
            return false;
        };
        match child.try_wait() {
            Ok(None) => true,
            Ok(Some(_)) | Err(_) => {
                self.pending_lock_child = None;
                self.pending_lock_with_fade = false;
                false
            }
        }
    }

    /// Reap the tracked session locker child if it has already exited.
    pub fn reap_lock_child(&mut self) {
        let _ = self.is_lock_child_running();
    }

    /// Kill any in-flight fade+lock child process group so an immediate lock can proceed.
    pub(crate) fn kill_pending_lock_child(&mut self) {
        self.pending_lock_with_fade = false;
        let Some(mut child) = self.pending_lock_child.take() else {
            return;
        };
        if matches!(child.try_wait(), Ok(Some(_))) {
            return;
        }
        if let Ok(pgid) = i32::try_from(child.id()) {
            let _ = killpg(Pid::from_raw(pgid), Signal::SIGKILL);
        }
        let _ = child.kill();
        let _ = child.wait();
    }

    fn reset_idle_timers(&mut self, now: Instant) {
        self.idle_since = now;
        self.locked_activity_since = now;
        self.lock_timeout_fired = false;
        self.blank_timeout_fired = false;
        self.suspend_timeout_fired = false;
    }

    pub fn cancel_timers<B: BackendOps + 'static>(
        &mut self,
        loop_handle: &LoopHandle<'static, KansoState<B>>,
    ) {
        if let Some(tok) = self.lock_timer.take() {
            loop_handle.remove(tok);
        }
        if let Some(tok) = self.blank_timer.take() {
            loop_handle.remove(tok);
        }
        if let Some(tok) = self.suspend_timer.take() {
            loop_handle.remove(tok);
        }
    }

    /// Re-arm idle timers according to current [`PowerState`] and [`IdleConfig`].
    pub fn arm_timers<B: BackendOps + 'static>(
        &mut self,
        loop_handle: &LoopHandle<'static, KansoState<B>>,
        cfg: &IdleConfig,
    ) {
        self.cancel_timers(loop_handle);

        if self.machine.is_idle_inhibited() {
            return;
        }

        let elapsed = self.idle_since.elapsed();
        let locked_elapsed = self.locked_activity_since.elapsed();

        match self.machine.state() {
            PowerState::Active => {
                if cfg.lock_secs > 0 && !self.lock_timeout_fired {
                    self.lock_timer =
                        insert_idle_timer(loop_handle, cfg.lock_secs, elapsed, IdleTimerKind::Lock);
                }
                if cfg.blank_secs > 0 && !self.blank_timeout_fired {
                    self.blank_timer = insert_idle_timer(
                        loop_handle,
                        cfg.blank_secs,
                        elapsed,
                        IdleTimerKind::Blank,
                    );
                }
                if cfg.suspend_secs > 0 && !self.suspend_timeout_fired {
                    self.suspend_timer = insert_idle_timer(
                        loop_handle,
                        cfg.suspend_secs,
                        elapsed,
                        IdleTimerKind::Suspend,
                    );
                }
            }
            PowerState::Locked => {
                if cfg.blank_when_locked_secs > 0 {
                    self.blank_timer = insert_idle_timer(
                        loop_handle,
                        cfg.blank_when_locked_secs,
                        locked_elapsed,
                        IdleTimerKind::LockedBlank,
                    );
                }
                if cfg.suspend_secs > 0 && !self.suspend_timeout_fired {
                    self.suspend_timer = insert_idle_timer(
                        loop_handle,
                        cfg.suspend_secs,
                        elapsed,
                        IdleTimerKind::Suspend,
                    );
                }
            }
            PowerState::Blanked | PowerState::LockedAndBlanked => {
                if matches!(self.machine.state(), PowerState::Blanked)
                    && cfg.lock_secs > 0
                    && !self.lock_timeout_fired
                {
                    self.lock_timer =
                        insert_idle_timer(loop_handle, cfg.lock_secs, elapsed, IdleTimerKind::Lock);
                }
                if cfg.suspend_secs > 0 && !self.suspend_timeout_fired {
                    self.suspend_timer = insert_idle_timer(
                        loop_handle,
                        cfg.suspend_secs,
                        elapsed,
                        IdleTimerKind::Suspend,
                    );
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum IdleTimerKind {
    Lock,
    Blank,
    LockedBlank,
    Suspend,
}

fn insert_idle_timer<B: BackendOps + 'static>(
    loop_handle: &LoopHandle<'static, KansoState<B>>,
    secs: u64,
    elapsed: Duration,
    kind: IdleTimerKind,
) -> Option<RegistrationToken> {
    let target = Duration::from_secs(secs);
    let delay = target.saturating_sub(elapsed);
    loop_handle
        .insert_source(Timer::from_duration(delay), move |_, _, state| {
            let cur_elapsed = match kind {
                IdleTimerKind::LockedBlank => state.power.locked_activity_since.elapsed(),
                IdleTimerKind::Lock | IdleTimerKind::Blank | IdleTimerKind::Suspend => {
                    state.power.idle_since.elapsed()
                }
            };
            if let Some(remaining) = target.checked_sub(cur_elapsed) {
                if remaining > Duration::from_millis(20) {
                    return TimeoutAction::ToDuration(remaining);
                }
            }
            let event = match kind {
                IdleTimerKind::Lock => PowerEvent::IdleLockTimeout,
                IdleTimerKind::Blank => PowerEvent::IdleBlankTimeout,
                IdleTimerKind::LockedBlank => PowerEvent::IdleLockedBlankTimeout,
                IdleTimerKind::Suspend => PowerEvent::IdleSuspendTimeout,
            };
            state.handle_power_event(event);
            TimeoutAction::Drop
        })
        .ok()
}

impl<B: BackendOps + 'static> KansoState<B> {
    /// Feed a [`PowerEvent`] into [`PowerStateMachine`], execute actions, and re-arm idle timers.
    pub fn handle_power_event(&mut self, event: PowerEvent) {
        let was_locked = self.power.is_locked();
        let was_caffeine = self.power.caffeine();
        let was_inhibited = self.power.is_idle_inhibited();

        match event {
            PowerEvent::IdleLockTimeout => {
                self.power.lock_timeout_fired = true;
            }
            PowerEvent::IdleBlankTimeout | PowerEvent::IdleLockedBlankTimeout => {
                self.power.blank_timeout_fired = true;
            }
            PowerEvent::IdleSuspendTimeout => {
                self.power.suspend_timeout_fired = true;
            }
            PowerEvent::SessionLocked => {
                self.power.locked_activity_since = Instant::now();
            }
            PowerEvent::UserActivity
            | PowerEvent::SessionUnlocked
            | PowerEvent::ForceDpms(true)
            | PowerEvent::Resume {
                spurious_wake: false,
            } => {
                let now = Instant::now();
                self.power.reset_idle_timers(now);
                self.power.last_activity_rearm = now;
            }
            _ => {}
        }

        let actions = self.power.machine.handle(event);
        self.execute_power_actions(&actions);

        if matches!(event, PowerEvent::SessionLocked) {
            let loop_h = self.handle.clone();
            if let Some(ref mut logind) = self.logind {
                logind.release_delay_lock(&loop_h);
            }
        }

        let now_locked = self.power.is_locked();
        if was_locked && !now_locked && self.wants_sleep_delay_lock() {
            if let Some(ref mut logind) = self.logind {
                logind.acquire_delay_lock();
            }
        }
        if was_locked != now_locked {
            self.ipc
                .broadcast_event(&Event::LockStateChanged { locked: now_locked });
        }

        let now_caffeine = self.power.caffeine();
        if was_caffeine != now_caffeine {
            self.ipc.broadcast_event(&Event::CaffeineChanged {
                enabled: now_caffeine,
            });
            let inhibit_logind = now_caffeine && self.config.config.idle.caffeine_inhibit_logind;
            let loop_h = self.handle.clone();
            if let Some(ref mut logind) = self.logind {
                logind.sync_caffeine_inhibitor(&loop_h, inhibit_logind);
            }
        }

        let now_inhibited = self.power.is_idle_inhibited();
        self.power.last_inhibited = now_inhibited;
        if was_inhibited && !now_inhibited {
            let now = Instant::now();
            self.power.reset_idle_timers(now);
        }

        let idle_cfg = self.config.config.idle.clone();
        let loop_handle = self.handle.clone();
        self.power.arm_timers(&loop_handle, &idle_cfg);
    }

    /// Record user activity: notifies `ext_idle_notifier_v1`, resets idle timers, and wakes DPMS if needed.
    pub fn notify_user_activity(&mut self) {
        let seat = self.seat.clone();
        self.idle_notifier_state.notify_activity(&seat);

        if !self.power.is_dpms_on() {
            self.handle_power_event(PowerEvent::UserActivity);
            return;
        }

        let now = Instant::now();
        self.power.reset_idle_timers(now);
        if now.duration_since(self.power.last_activity_rearm) >= Duration::from_secs(1) {
            self.power.last_activity_rearm = now;
            let idle_cfg = self.config.config.idle.clone();
            let loop_handle = self.handle.clone();
            self.power.arm_timers(&loop_handle, &idle_cfg);
        }
    }

    /// Re-evaluate external idle inhibition from `zwp_idle_inhibit_manager_v1` and window rules.
    pub fn reconcile_idle_inhibition(&mut self) {
        self.idle_inhibit_surfaces
            .retain(|_, (surf, _)| surf.alive());
        let was_inhibited = self.power.last_inhibited;
        let surface_inhibited = self.has_active_surface_idle_inhibitor();
        let rule_inhibited = self.wm.any_idle_inhibited();
        let actions = self
            .power
            .machine
            .set_external_idle_inhibited(surface_inhibited || rule_inhibited);
        self.execute_power_actions(&actions);

        let now_inhibited = self.power.is_idle_inhibited();
        self.power.last_inhibited = now_inhibited;
        if was_inhibited != now_inhibited {
            if was_inhibited && !now_inhibited {
                let now = Instant::now();
                self.power.reset_idle_timers(now);
            }
            let idle_cfg = self.config.config.idle.clone();
            let loop_handle = self.handle.clone();
            self.power.arm_timers(&loop_handle, &idle_cfg);
        }
    }

    /// Execute compositor power actions (locker launch, DPMS, suspend, idle-notifier inhibition).
    pub fn execute_power_actions(&mut self, actions: &[PowerAction]) {
        for &action in actions {
            match action {
                PowerAction::StartLock { skip_fade } => {
                    if self.power.is_locked() {
                        debug!("skipping duplicate session locker spawn");
                        continue;
                    }
                    if self.power.is_lock_child_running() {
                        if skip_fade && self.power.pending_lock_with_fade {
                            info!("preempting fade command for immediate session lock");
                            self.power.kill_pending_lock_child();
                        } else {
                            debug!("skipping duplicate session locker spawn");
                            continue;
                        }
                    }
                    let Some(ref raw_lock_cmd) = self.config.config.idle.lock_cmd else {
                        debug!("StartLock requested but idle.lock_cmd is unset");
                        continue;
                    };
                    let lock_cmd = kanso_config::expand_tilde(raw_lock_cmd.trim())
                        .to_string_lossy()
                        .to_string();
                    if lock_cmd.trim().is_empty() {
                        continue;
                    }

                    let (shell_cmd, with_fade) = format_lock_shell_command(
                        &lock_cmd,
                        self.config.config.idle.fade_cmd.as_deref(),
                        skip_fade,
                    );

                    info!(skip_fade, with_fade, "starting session locker");
                    let mut env = self.spawn_env();
                    env.extra.insert(
                        "KANSO_LOCK_SKIP_FADE".to_string(),
                        if skip_fade { "1" } else { "0" }.to_string(),
                    );
                    let mut cmd = Command::new("sh");
                    cmd.arg("-lc")
                        .arg(&shell_cmd)
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .process_group(0);
                    env.apply(&mut cmd);
                    reset_child_signal_mask(&mut cmd);
                    match cmd.spawn() {
                        Ok(child) => {
                            self.power.pending_lock_child = Some(child);
                            self.power.pending_lock_with_fade = with_fade;
                        }
                        Err(err) => {
                            self.power.pending_lock_with_fade = false;
                            warn!(command = %shell_cmd, error = %err, "failed to spawn session locker");
                        }
                    }
                }
                PowerAction::SetDpms(enabled) => {
                    self.backend.set_dpms(&mut self.outputs, enabled);
                    if enabled {
                        self.backend.request_redraw();
                    } else {
                        self.fail_inactive_screencopy_frames();
                    }
                    self.broadcast_outputs_changed();
                }
                PowerAction::Suspend => {
                    if let Some(ref suspend_cmd) = self.config.config.idle.suspend_cmd {
                        info!("invoking configured suspend command");
                        let env = self.spawn_env();
                        spawn_shell(suspend_cmd, &env);
                    } else {
                        debug!("IdleSuspendTimeout fired but idle.suspend_cmd is unset");
                    }
                }
                PowerAction::NotifyIdleInhibited(inhibited) => {
                    self.idle_notifier_state.set_is_inhibited(inhibited);
                }
            }
        }
    }
}

pub(crate) fn format_lock_shell_command(
    lock_cmd: &str,
    fade_cmd: Option<&str>,
    skip_fade: bool,
) -> (String, bool) {
    let lock = lock_cmd.trim();
    if !skip_fade {
        if let Some(raw_fade) = fade_cmd {
            let fade = kanso_config::expand_tilde(raw_fade.trim())
                .to_string_lossy()
                .to_string();
            let fade_trimmed = fade.trim();
            if !fade_trimmed.is_empty() {
                return (format!("{{ {fade_trimmed}; }} && {{ {lock}; }}"), true);
            }
        }
    }
    (lock.to_string(), false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compound_lock_command_formats_fade_and_lock_safely() {
        assert_eq!(
            format_lock_shell_command(
                "  hyprlock --immediate  ",
                Some("  chayang -d 1 || true  "),
                false
            ),
            (
                "{ chayang -d 1 || true; } && { hyprlock --immediate; }".to_string(),
                true
            )
        );
        assert_eq!(
            format_lock_shell_command("hyprlock", Some("chayang -d 1"), true),
            ("hyprlock".to_string(), false)
        );
        assert_eq!(
            format_lock_shell_command("hyprlock", Some("   "), false),
            ("hyprlock".to_string(), false)
        );
        assert_eq!(
            format_lock_shell_command("hyprlock", None, false),
            ("hyprlock".to_string(), false)
        );
    }

    #[test]
    fn fade_preemption_kills_pending_fade_process_group_and_clears_state() {
        let mut pm = PowerManager::new();
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "sleep 30"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0);
        let child = cmd.spawn().unwrap();
        pm.pending_lock_child = Some(child);
        pm.pending_lock_with_fade = true;

        assert!(pm.is_lock_child_running());
        assert!(pm.pending_lock_with_fade);

        pm.kill_pending_lock_child();
        assert!(!pm.is_lock_child_running());
        assert!(!pm.pending_lock_with_fade);
        assert!(pm.pending_lock_child.is_none());
    }
}
