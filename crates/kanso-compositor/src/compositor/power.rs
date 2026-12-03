use std::time::Duration;

use kanso_config::IdleConfig;
use kanso_core::{PowerAction, PowerEvent, PowerState, PowerStateMachine};
use kanso_ipc::Event;
use smithay::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay::reexports::calloop::{LoopHandle, RegistrationToken};
use tracing::{debug, info};

use super::backend::BackendOps;
use super::state::KansoState;
use super::util::spawn_shell;

/// Coordinates [`PowerStateMachine`], `calloop` idle timers, DPMS blanking, and locker/suspend hooks.
#[derive(Debug)]
pub struct PowerManager {
    machine: PowerStateMachine,
    lock_timer: Option<RegistrationToken>,
    blank_timer: Option<RegistrationToken>,
    suspend_timer: Option<RegistrationToken>,
}

impl PowerManager {
    pub fn new() -> Self {
        Self {
            machine: PowerStateMachine::new(),
            lock_timer: None,
            blank_timer: None,
            suspend_timer: None,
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

        match self.machine.state() {
            PowerState::Active => {
                if cfg.lock_secs > 0 {
                    if let Ok(tok) = loop_handle.insert_source(
                        Timer::from_duration(Duration::from_secs(cfg.lock_secs)),
                        |_, _, state| {
                            state.handle_power_event(PowerEvent::IdleLockTimeout);
                            TimeoutAction::Drop
                        },
                    ) {
                        self.lock_timer = Some(tok);
                    }
                }
                if cfg.blank_secs > 0 {
                    if let Ok(tok) = loop_handle.insert_source(
                        Timer::from_duration(Duration::from_secs(cfg.blank_secs)),
                        |_, _, state| {
                            state.handle_power_event(PowerEvent::IdleBlankTimeout);
                            TimeoutAction::Drop
                        },
                    ) {
                        self.blank_timer = Some(tok);
                    }
                }
                if cfg.suspend_secs > 0 {
                    if let Ok(tok) = loop_handle.insert_source(
                        Timer::from_duration(Duration::from_secs(cfg.suspend_secs)),
                        |_, _, state| {
                            state.handle_power_event(PowerEvent::IdleSuspendTimeout);
                            TimeoutAction::Drop
                        },
                    ) {
                        self.suspend_timer = Some(tok);
                    }
                }
            }
            PowerState::Locked => {
                if cfg.blank_when_locked_secs > 0 {
                    if let Ok(tok) = loop_handle.insert_source(
                        Timer::from_duration(Duration::from_secs(cfg.blank_when_locked_secs)),
                        |_, _, state| {
                            state.handle_power_event(PowerEvent::IdleLockedBlankTimeout);
                            TimeoutAction::Drop
                        },
                    ) {
                        self.blank_timer = Some(tok);
                    }
                }
                if cfg.suspend_secs > 0 {
                    if let Ok(tok) = loop_handle.insert_source(
                        Timer::from_duration(Duration::from_secs(cfg.suspend_secs)),
                        |_, _, state| {
                            state.handle_power_event(PowerEvent::IdleSuspendTimeout);
                            TimeoutAction::Drop
                        },
                    ) {
                        self.suspend_timer = Some(tok);
                    }
                }
            }
            PowerState::Blanked | PowerState::LockedAndBlanked => {
                if cfg.suspend_secs > 0 {
                    if let Ok(tok) = loop_handle.insert_source(
                        Timer::from_duration(Duration::from_secs(cfg.suspend_secs)),
                        |_, _, state| {
                            state.handle_power_event(PowerEvent::IdleSuspendTimeout);
                            TimeoutAction::Drop
                        },
                    ) {
                        self.suspend_timer = Some(tok);
                    }
                }
            }
        }
    }
}

impl<B: BackendOps + 'static> KansoState<B> {
    /// Feed a [`PowerEvent`] into [`PowerStateMachine`], execute actions, and re-arm idle timers.
    pub fn handle_power_event(&mut self, event: PowerEvent) {
        let was_locked = self.power.is_locked();
        let was_caffeine = self.power.caffeine();
        let actions = self.power.machine.handle(event);

        self.execute_power_actions(&actions);

        let now_locked = self.power.is_locked();
        if was_locked != now_locked {
            self.ipc
                .broadcast_event(&Event::LockStateChanged { locked: now_locked });
        }

        let now_caffeine = self.power.caffeine();
        if was_caffeine != now_caffeine {
            self.ipc.broadcast_event(&Event::CaffeineChanged {
                enabled: now_caffeine,
            });
        }

        let idle_cfg = self.config.config.idle.clone();
        let loop_handle = self.handle.clone();
        self.power.arm_timers(&loop_handle, &idle_cfg);
    }

    /// Record user activity: notifies `ext_idle_notifier_v1`, resets idle timers, and wakes DPMS if needed.
    pub fn notify_user_activity(&mut self) {
        let seat = self.seat.clone();
        self.idle_notifier_state.notify_activity(&seat);
        self.handle_power_event(PowerEvent::UserActivity);
    }

    /// Re-evaluate external idle inhibition from `zwp_idle_inhibit_manager_v1` and window rules.
    pub fn reconcile_idle_inhibition(&mut self) {
        let surface_inhibited = self.has_active_surface_idle_inhibitor();
        let rule_inhibited = self.wm.any_idle_inhibited();
        let actions = self
            .power
            .machine
            .set_external_idle_inhibited(surface_inhibited || rule_inhibited);
        self.execute_power_actions(&actions);
        let idle_cfg = self.config.config.idle.clone();
        let loop_handle = self.handle.clone();
        self.power.arm_timers(&loop_handle, &idle_cfg);
    }

    fn execute_power_actions(&mut self, actions: &[PowerAction]) {
        for &action in actions {
            match action {
                PowerAction::StartLock { skip_fade } => {
                    if let Some(ref lock_cmd) = self.config.config.idle.lock_cmd {
                        info!(skip_fade, "starting session locker");
                        let env = self.spawn_env();
                        spawn_shell(lock_cmd, &env);
                    } else {
                        debug!("StartLock requested but idle.lock_cmd is unset");
                    }
                }
                PowerAction::SetDpms(enabled) => {
                    if enabled {
                        if let Some(ref hook) = self.config.config.outputs.before_wake_hook {
                            let expanded = kanso_config::expand_tilde(hook);
                            let cmd_str = expanded.to_string_lossy().to_string();
                            let env = self.spawn_env();
                            spawn_shell(&cmd_str, &env);
                        }
                    }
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
