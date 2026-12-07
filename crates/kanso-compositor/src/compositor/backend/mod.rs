pub mod drm;
pub mod headless;
pub mod winit;

use kanso_config::HardwareConfig;
use kanso_config::InputConfig;
use kanso_core::OutputLayoutDecision;
use smithay::backend::drm::compositor::FrameFlags;
use smithay::desktop::Space;
use smithay::desktop::Window;
use smithay::input::keyboard::LedState;
use smithay::output::Output;
use smithay::reexports::calloop::signals::{Signal, Signals};
use smithay::reexports::calloop::LoopHandle;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use tracing::{info, warn};

use super::state::{KansoState, ManagedOutput};

/// Backend capabilities and control operations invoked by [`crate::compositor::state::KansoState`].
pub trait BackendOps {
    const HAS_RELATIVE_MOTION: bool = false;
    const HAS_GESTURES: bool = false;

    fn seat_name(&self) -> String;
    fn set_dpms(&mut self, outputs: &mut [ManagedOutput], enabled: bool);
    fn apply_output_layout(
        &mut self,
        outputs: &mut [ManagedOutput],
        decisions: &[OutputLayoutDecision],
        space: &mut Space<Window>,
    );
    fn reset_buffers(&mut self, output: &Output);
    fn early_import(&mut self, surface: &WlSurface);
    fn update_led_state(&mut self, led_state: LedState);
    fn request_redraw(&mut self);
    fn request_redraw_output(&mut self, _output: &Output) {
        self.request_redraw();
    }
    fn change_vt(&mut self, vt: i32);
    fn reapply_libinput_config(&mut self, input_cfg: &InputConfig);
}

/// Compute DRM `FrameFlags` from `[hardware]` safety toggles.
pub fn compute_frame_flags(hw: &HardwareConfig) -> FrameFlags {
    let mut flags = FrameFlags::empty();
    if hw.direct_scanout {
        flags |= FrameFlags::ALLOW_PRIMARY_PLANE_SCANOUT_ANY;
    }
    if hw.hardware_cursors {
        flags |= FrameFlags::ALLOW_CURSOR_PLANE_SCANOUT;
    }
    flags
}

/// Register compositor signal handlers (`SIGINT`/`SIGTERM`/`SIGHUP` shutdown and `SIGCHLD` reaping).
pub fn register_signal_handlers<B: BackendOps + 'static>(
    loop_handle: &LoopHandle<'static, KansoState<B>>,
    log_shutdown: bool,
) {
    match Signals::new(&[
        Signal::SIGINT,
        Signal::SIGTERM,
        Signal::SIGHUP,
        Signal::SIGCHLD,
    ]) {
        Ok(signals) => {
            if let Err(err) =
                loop_handle.insert_source(signals, move |evt, _, state| match evt.signal() {
                    Signal::SIGCHLD => {
                        super::util::reap_detached_children();
                        state.power.reap_lock_child();
                        if let Some(ref mut logind) = state.logind {
                            logind.reap_exited();
                        }
                        if let Some(ref mut xw) = state.xwayland {
                            xw.reap_and_rearm(&state.handle);
                        }
                    }
                    Signal::SIGINT | Signal::SIGTERM | Signal::SIGHUP => {
                        if log_shutdown {
                            info!(signal = ?evt.signal(), "received shutdown signal");
                        }
                        state.request_quit();
                    }
                    _ => {}
                })
            {
                warn!(error = %err, "failed registering signal handler");
            } else {
                super::util::reap_detached_children();
            }
        }
        Err(err) => {
            warn!(error = %err, "failed creating calloop signal source");
        }
    }
}
