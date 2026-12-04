use serde::{Deserialize, Serialize};

/// Session and display DPMS power state tracked by [`PowerStateMachine`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PowerState {
    /// Session unlocked and displays powered on.
    #[default]
    Active,
    /// Session locked (`ext_session_lock_v1`), displays still powered on.
    Locked,
    /// Session unlocked, displays blanked (`DPMS off`).
    Blanked,
    /// Session locked AND displays blanked (`DPMS off`).
    LockedAndBlanked,
}

/// Input events fed into [`PowerStateMachine::handle`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PowerEvent {
    /// Short blank timeout while on the lock screen (e.g., 10s when `Locked`).
    IdleLockedBlankTimeout,
    /// Idle timeout configured to lock the session.
    IdleLockTimeout,
    /// Idle timeout configured to turn displays off via DPMS.
    IdleBlankTimeout,
    /// Idle timeout configured to suspend the system.
    IdleSuspendTimeout,
    /// Keyboard, pointer, or touch activity from the user.
    UserActivity,
    /// Lock client (`hyprlock`) confirmed the session lock surface is active.
    SessionLocked,
    /// User authenticated and the session unlocked.
    SessionUnlocked,
    /// A DRM connector was plugged or unplugged.
    OutputHotplug,
    /// `logind` `PrepareForSleep(true)` notification before suspend/hibernate.
    BeforeSleep,
    /// `logind` `PrepareForSleep(false)` resume notification.
    Resume {
        /// Whether platform wake heuristics flagged this wake as spurious (e.g., lid closed
        /// or unintended RTC/USB wake).
        spurious_wake: bool,
    },
    /// User toggled manual caffeine (idle inhibitor) mode.
    ToggleCaffeine,
    /// Explicit DPMS power state override (for example via IPC), bypassing idle inhibition.
    ForceDpms(bool),
}

/// Side-effect actions emitted by [`PowerStateMachine::handle`] for the compositor backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PowerAction {
    /// Spawn or activate the session locker (`skip_fade` avoids animation when already dark).
    StartLock {
        /// Skip lock-screen fade-in animations (used when already blanked or entering sleep).
        skip_fade: bool,
    },
    /// Drive DRM DPMS power state (`true` = On, `false` = Off).
    SetDpms(bool),
    /// Request system suspend.
    Suspend,
    /// Notify listeners (IPC / status bars) that effective idle inhibition changed.
    NotifyIdleInhibited(bool),
}

/// Pure state machine coordinating session locking, sticky DPMS blanking, idle inhibitors,
/// hotplug preservation, and spurious-wake suppression.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PowerStateMachine {
    state: PowerState,
    caffeine: bool,
    external_idle_inhibited: bool,
}

impl PowerStateMachine {
    /// Creates a new [`PowerStateMachine`] in [`PowerState::Active`] with caffeine disabled.
    pub const fn new() -> Self {
        Self {
            state: PowerState::Active,
            caffeine: false,
            external_idle_inhibited: false,
        }
    }

    /// Returns the current [`PowerState`].
    pub const fn state(&self) -> PowerState {
        self.state
    }

    /// Returns whether manual caffeine mode is currently enabled.
    pub const fn caffeine(&self) -> bool {
        self.caffeine
    }

    /// Returns whether an external inhibitor (e.g., Wayland `idle-inhibit-v1` or fullscreen video)
    /// is currently active.
    pub const fn external_idle_inhibited(&self) -> bool {
        self.external_idle_inhibited
    }

    /// Returns `true` if either caffeine or an external idle inhibitor suppresses idle timers.
    pub const fn is_idle_inhibited(&self) -> bool {
        self.caffeine || self.external_idle_inhibited
    }

    /// Returns `true` if displays should currently be powered on (`Active` or `Locked`).
    pub const fn is_dpms_on(&self) -> bool {
        matches!(self.state, PowerState::Active | PowerState::Locked)
    }

    /// Returns `true` if the session is currently locked (`Locked` or `LockedAndBlanked`).
    pub const fn is_locked(&self) -> bool {
        matches!(
            self.state,
            PowerState::Locked | PowerState::LockedAndBlanked
        )
    }

    /// Updates external idle inhibition (for example from Wayland `zwp_idle_inhibitor_v1`
    /// or a window rule) and emits [`PowerAction::NotifyIdleInhibited`] if effective
    /// inhibition changes.
    pub fn set_external_idle_inhibited(&mut self, inhibited: bool) -> Vec<PowerAction> {
        let prev = self.is_idle_inhibited();
        self.external_idle_inhibited = inhibited;
        let now = self.is_idle_inhibited();
        if prev != now {
            vec![PowerAction::NotifyIdleInhibited(now)]
        } else {
            Vec::new()
        }
    }

    /// Processes `event`, transitions internal state, and returns ordered backend actions.
    pub fn handle(&mut self, event: PowerEvent) -> Vec<PowerAction> {
        match event {
            PowerEvent::IdleLockTimeout => {
                if self.is_idle_inhibited() {
                    return Vec::new();
                }
                match self.state {
                    PowerState::Active => vec![PowerAction::StartLock { skip_fade: false }],
                    PowerState::Blanked => vec![PowerAction::StartLock { skip_fade: true }],
                    PowerState::Locked | PowerState::LockedAndBlanked => Vec::new(),
                }
            }
            PowerEvent::IdleBlankTimeout => {
                if self.is_idle_inhibited() {
                    return Vec::new();
                }
                match self.state {
                    PowerState::Active => {
                        self.state = PowerState::Blanked;
                        vec![PowerAction::SetDpms(false)]
                    }
                    PowerState::Locked => {
                        self.state = PowerState::LockedAndBlanked;
                        vec![PowerAction::SetDpms(false)]
                    }
                    PowerState::Blanked | PowerState::LockedAndBlanked => Vec::new(),
                }
            }
            PowerEvent::IdleLockedBlankTimeout => {
                if self.state == PowerState::Locked {
                    self.state = PowerState::LockedAndBlanked;
                    vec![PowerAction::SetDpms(false)]
                } else {
                    Vec::new()
                }
            }
            PowerEvent::IdleSuspendTimeout => {
                if self.is_idle_inhibited() {
                    Vec::new()
                } else {
                    vec![PowerAction::Suspend]
                }
            }
            PowerEvent::UserActivity => match self.state {
                PowerState::Blanked => {
                    self.state = PowerState::Active;
                    vec![PowerAction::SetDpms(true)]
                }
                PowerState::LockedAndBlanked => {
                    self.state = PowerState::Locked;
                    vec![PowerAction::SetDpms(true)]
                }
                PowerState::Active | PowerState::Locked => Vec::new(),
            },
            PowerEvent::SessionLocked => {
                match self.state {
                    PowerState::Active => self.state = PowerState::Locked,
                    PowerState::Blanked => self.state = PowerState::LockedAndBlanked,
                    PowerState::Locked | PowerState::LockedAndBlanked => {}
                }
                Vec::new()
            }
            PowerEvent::SessionUnlocked => match self.state {
                PowerState::Locked => {
                    self.state = PowerState::Active;
                    Vec::new()
                }
                PowerState::LockedAndBlanked => {
                    self.state = PowerState::Active;
                    vec![PowerAction::SetDpms(true)]
                }
                PowerState::Active | PowerState::Blanked => Vec::new(),
            },
            PowerEvent::OutputHotplug => match self.state {
                // Sticky blank: newly hotplugged monitors must stay powered off while blanked.
                PowerState::Blanked | PowerState::LockedAndBlanked => {
                    vec![PowerAction::SetDpms(false)]
                }
                PowerState::Active | PowerState::Locked => Vec::new(),
            },
            PowerEvent::BeforeSleep => match self.state {
                PowerState::Active => {
                    self.state = PowerState::Blanked;
                    vec![
                        PowerAction::StartLock { skip_fade: true },
                        PowerAction::SetDpms(false),
                    ]
                }
                PowerState::Blanked => vec![PowerAction::StartLock { skip_fade: true }],
                PowerState::Locked => {
                    self.state = PowerState::LockedAndBlanked;
                    vec![PowerAction::SetDpms(false)]
                }
                PowerState::LockedAndBlanked => Vec::new(),
            },
            PowerEvent::Resume {
                spurious_wake: true,
            } => match self.state {
                PowerState::Active => Vec::new(),
                PowerState::Locked => {
                    self.state = PowerState::LockedAndBlanked;
                    vec![PowerAction::SetDpms(false)]
                }
                PowerState::Blanked | PowerState::LockedAndBlanked => {
                    vec![PowerAction::SetDpms(false)]
                }
            },
            PowerEvent::Resume {
                spurious_wake: false,
            } => match self.state {
                PowerState::Active => Vec::new(),
                PowerState::Locked => vec![PowerAction::SetDpms(true)],
                PowerState::Blanked => {
                    self.state = PowerState::Active;
                    vec![PowerAction::SetDpms(true)]
                }
                PowerState::LockedAndBlanked => {
                    self.state = PowerState::Locked;
                    vec![PowerAction::SetDpms(true)]
                }
            },
            PowerEvent::ToggleCaffeine => {
                self.caffeine = !self.caffeine;
                vec![PowerAction::NotifyIdleInhibited(self.is_idle_inhibited())]
            }
            PowerEvent::ForceDpms(enabled) => match (self.state, enabled) {
                (PowerState::Active, false) => {
                    self.state = PowerState::Blanked;
                    vec![PowerAction::SetDpms(false)]
                }
                (PowerState::Locked, false) => {
                    self.state = PowerState::LockedAndBlanked;
                    vec![PowerAction::SetDpms(false)]
                }
                (PowerState::Blanked, true) => {
                    self.state = PowerState::Active;
                    vec![PowerAction::SetDpms(true)]
                }
                (PowerState::LockedAndBlanked, true) => {
                    self.state = PowerState::Locked;
                    vec![PowerAction::SetDpms(true)]
                }
                _ => Vec::new(),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normal_idle_lock_blank_and_unlock_flow() {
        let mut pm = PowerStateMachine::new();
        assert_eq!(pm.state(), PowerState::Active);
        assert!(pm.is_dpms_on());
        assert!(!pm.is_locked());

        assert_eq!(
            pm.handle(PowerEvent::IdleLockTimeout),
            vec![PowerAction::StartLock { skip_fade: false }]
        );
        // Locking does not occur until SessionLocked arrives.
        assert_eq!(pm.state(), PowerState::Active);

        assert!(pm.handle(PowerEvent::SessionLocked).is_empty());
        assert_eq!(pm.state(), PowerState::Locked);
        assert!(pm.is_locked());
        assert!(pm.is_dpms_on());

        assert_eq!(
            pm.handle(PowerEvent::IdleLockedBlankTimeout),
            vec![PowerAction::SetDpms(false)]
        );
        assert_eq!(pm.state(), PowerState::LockedAndBlanked);
        assert!(!pm.is_dpms_on());

        // UserActivity wakes display to Locked without unlocking.
        assert_eq!(
            pm.handle(PowerEvent::UserActivity),
            vec![PowerAction::SetDpms(true)]
        );
        assert_eq!(pm.state(), PowerState::Locked);

        assert!(pm.handle(PowerEvent::SessionUnlocked).is_empty());
        assert_eq!(pm.state(), PowerState::Active);
    }

    #[test]
    fn idle_locked_blank_timeout_only_blanks_when_locked() {
        let mut pm = PowerStateMachine::new();
        assert!(pm.handle(PowerEvent::IdleLockedBlankTimeout).is_empty());
        assert_eq!(pm.state(), PowerState::Active);

        assert_eq!(
            pm.handle(PowerEvent::IdleBlankTimeout),
            vec![PowerAction::SetDpms(false)]
        );
        assert_eq!(pm.state(), PowerState::Blanked);
        assert!(pm.handle(PowerEvent::IdleLockedBlankTimeout).is_empty());
        assert_eq!(pm.state(), PowerState::Blanked);
    }

    #[test]
    fn sticky_dpms_blank_reemits_dpms_off_on_output_hotplug() {
        let mut pm = PowerStateMachine::new();

        // Active / Locked do not suppress displays on hotplug.
        assert!(pm.handle(PowerEvent::OutputHotplug).is_empty());

        pm.handle(PowerEvent::IdleBlankTimeout);
        assert_eq!(pm.state(), PowerState::Blanked);
        assert_eq!(
            pm.handle(PowerEvent::OutputHotplug),
            vec![PowerAction::SetDpms(false)]
        );
        assert_eq!(pm.state(), PowerState::Blanked);

        // Locking while blanked transitions to LockedAndBlanked and keeps sticky blank.
        pm.handle(PowerEvent::SessionLocked);
        assert_eq!(pm.state(), PowerState::LockedAndBlanked);
        assert_eq!(
            pm.handle(PowerEvent::OutputHotplug),
            vec![PowerAction::SetDpms(false)]
        );
        assert_eq!(pm.state(), PowerState::LockedAndBlanked);
    }

    #[test]
    fn spurious_wake_keeps_displays_dark_while_normal_resume_wakes_display() {
        let mut pm = PowerStateMachine::new();
        assert_eq!(
            pm.handle(PowerEvent::BeforeSleep),
            vec![
                PowerAction::StartLock { skip_fade: true },
                PowerAction::SetDpms(false),
            ]
        );
        assert_eq!(pm.state(), PowerState::Blanked);

        pm.handle(PowerEvent::SessionLocked);
        assert_eq!(pm.state(), PowerState::LockedAndBlanked);

        // Spurious wake keeps LockedAndBlanked and drives SetDpms(false).
        assert_eq!(
            pm.handle(PowerEvent::Resume {
                spurious_wake: true
            }),
            vec![PowerAction::SetDpms(false)]
        );
        assert_eq!(pm.state(), PowerState::LockedAndBlanked);

        // Genuine wake turns DPMS back on while keeping the session locked.
        assert_eq!(
            pm.handle(PowerEvent::Resume {
                spurious_wake: false
            }),
            vec![PowerAction::SetDpms(true)]
        );
        assert_eq!(pm.state(), PowerState::Locked);

        // Spurious wake from Locked blanks back down to LockedAndBlanked.
        assert_eq!(
            pm.handle(PowerEvent::Resume {
                spurious_wake: true
            }),
            vec![PowerAction::SetDpms(false)]
        );
        assert_eq!(pm.state(), PowerState::LockedAndBlanked);

        // Unlocking directly from LockedAndBlanked powers DPMS back on.
        assert_eq!(
            pm.handle(PowerEvent::SessionUnlocked),
            vec![PowerAction::SetDpms(true)]
        );
        assert_eq!(pm.state(), PowerState::Active);
    }

    #[test]
    fn caffeine_and_external_idle_inhibitors_suppress_idle_timers() {
        let mut pm = PowerStateMachine::new();
        assert_eq!(
            pm.handle(PowerEvent::ToggleCaffeine),
            vec![PowerAction::NotifyIdleInhibited(true)]
        );
        assert!(pm.is_idle_inhibited());

        assert!(pm.handle(PowerEvent::IdleLockTimeout).is_empty());
        assert!(pm.handle(PowerEvent::IdleBlankTimeout).is_empty());
        assert!(pm.handle(PowerEvent::IdleSuspendTimeout).is_empty());
        assert_eq!(pm.state(), PowerState::Active);

        // Enabling external inhibition while caffeine is already true stays inhibited (no duplicate notify).
        assert!(pm.set_external_idle_inhibited(true).is_empty());
        // Turning caffeine off keeps inhibition true because external inhibitor is still active.
        assert_eq!(
            pm.handle(PowerEvent::ToggleCaffeine),
            vec![PowerAction::NotifyIdleInhibited(true)]
        );
        assert!(pm.is_idle_inhibited());
        assert!(pm.handle(PowerEvent::IdleSuspendTimeout).is_empty());

        // Clearing external inhibition now drops inhibition to false and notifies.
        assert_eq!(
            pm.set_external_idle_inhibited(false),
            vec![PowerAction::NotifyIdleInhibited(false)]
        );
        assert!(!pm.is_idle_inhibited());
        assert_eq!(
            pm.handle(PowerEvent::IdleSuspendTimeout),
            vec![PowerAction::Suspend]
        );
    }

    #[test]
    fn before_sleep_and_blanked_idle_lock_skip_fade() {
        let mut pm = PowerStateMachine::new();
        pm.handle(PowerEvent::IdleBlankTimeout);
        assert_eq!(
            pm.handle(PowerEvent::IdleLockTimeout),
            vec![PowerAction::StartLock { skip_fade: true }]
        );

        // UserActivity from Blanked wakes display back to Active.
        assert_eq!(
            pm.handle(PowerEvent::UserActivity),
            vec![PowerAction::SetDpms(true)]
        );
        assert_eq!(pm.state(), PowerState::Active);
    }

    #[test]
    fn before_sleep_from_locked_and_blanked_handles_all_states_cleanly() {
        let mut pm = PowerStateMachine::new();
        pm.handle(PowerEvent::SessionLocked);
        assert_eq!(
            pm.handle(PowerEvent::BeforeSleep),
            vec![PowerAction::SetDpms(false)]
        );
        assert_eq!(pm.state(), PowerState::LockedAndBlanked);
        assert!(pm.handle(PowerEvent::BeforeSleep).is_empty());

        let mut pm2 = PowerStateMachine::new();
        pm2.handle(PowerEvent::IdleBlankTimeout);
        assert_eq!(
            pm2.handle(PowerEvent::BeforeSleep),
            vec![PowerAction::StartLock { skip_fade: true }]
        );
        assert_eq!(pm2.state(), PowerState::Blanked);
    }

    #[test]
    fn spurious_wake_when_active_is_noop_and_when_blanked_stays_dark() {
        let mut pm = PowerStateMachine::new();
        assert!(pm
            .handle(PowerEvent::Resume {
                spurious_wake: true
            })
            .is_empty());
        assert_eq!(pm.state(), PowerState::Active);

        pm.handle(PowerEvent::IdleBlankTimeout);
        assert_eq!(
            pm.handle(PowerEvent::Resume {
                spurious_wake: true
            }),
            vec![PowerAction::SetDpms(false)]
        );
        assert_eq!(pm.state(), PowerState::Blanked);

        assert_eq!(
            pm.handle(PowerEvent::Resume {
                spurious_wake: false
            }),
            vec![PowerAction::SetDpms(true)]
        );
        assert_eq!(pm.state(), PowerState::Active);
    }

    #[test]
    fn force_dpms_overrides_caffeine_and_external_inhibit_and_is_idempotent() {
        let mut pm = PowerStateMachine::new();
        pm.handle(PowerEvent::ToggleCaffeine);
        pm.set_external_idle_inhibited(true);
        assert!(pm.is_idle_inhibited());

        // IdleBlankTimeout is suppressed, but ForceDpms(false) blanks Active -> Blanked.
        assert!(pm.handle(PowerEvent::IdleBlankTimeout).is_empty());
        assert_eq!(
            pm.handle(PowerEvent::ForceDpms(false)),
            vec![PowerAction::SetDpms(false)]
        );
        assert_eq!(pm.state(), PowerState::Blanked);
        assert!(!pm.is_dpms_on());
        assert!(pm.handle(PowerEvent::ForceDpms(false)).is_empty());

        // ForceDpms(true) wakes Blanked -> Active regardless of inhibition.
        assert_eq!(
            pm.handle(PowerEvent::ForceDpms(true)),
            vec![PowerAction::SetDpms(true)]
        );
        assert_eq!(pm.state(), PowerState::Active);
        assert!(pm.is_dpms_on());
        assert!(pm.handle(PowerEvent::ForceDpms(true)).is_empty());

        // Locked <-> LockedAndBlanked transitions under inhibition.
        pm.handle(PowerEvent::SessionLocked);
        assert_eq!(pm.state(), PowerState::Locked);
        assert_eq!(
            pm.handle(PowerEvent::ForceDpms(false)),
            vec![PowerAction::SetDpms(false)]
        );
        assert_eq!(pm.state(), PowerState::LockedAndBlanked);
        assert!(pm.handle(PowerEvent::ForceDpms(false)).is_empty());

        assert_eq!(
            pm.handle(PowerEvent::ForceDpms(true)),
            vec![PowerAction::SetDpms(true)]
        );
        assert_eq!(pm.state(), PowerState::Locked);
        assert!(pm.handle(PowerEvent::ForceDpms(true)).is_empty());
    }
}
