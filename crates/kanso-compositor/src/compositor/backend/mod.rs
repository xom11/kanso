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
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;

use super::state::ManagedOutput;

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
    fn change_vt(&mut self, vt: i32);
    fn reapply_libinput_config(&mut self, input_cfg: &InputConfig);
}

/// Compute DRM `FrameFlags` from `[hardware]` safety toggles.
pub fn compute_frame_flags(hw: &HardwareConfig) -> FrameFlags {
    let mut flags = FrameFlags::empty();
    if hw.direct_scanout {
        flags |= FrameFlags::ALLOW_PRIMARY_PLANE_SCANOUT | FrameFlags::ALLOW_OVERLAY_PLANE_SCANOUT;
    }
    if hw.hardware_cursors {
        flags |= FrameFlags::ALLOW_CURSOR_PLANE_SCANOUT;
    }
    flags
}
