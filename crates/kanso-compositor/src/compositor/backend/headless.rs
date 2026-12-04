use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use kanso_config::{InputConfig, ValidatedConfig};
use kanso_core::{ConnectorSnapshot, OutputLayoutDecision, OutputPolicyEngine, ScaleRule};
use smithay::backend::allocator::Fourcc;
use smithay::backend::renderer::pixman::PixmanRenderer;
use smithay::backend::renderer::ImportMemWl;
use smithay::desktop::{Space, Window};
use smithay::input::keyboard::LedState;
use smithay::input::pointer::CursorImageStatus;
use smithay::output::{Output, Subpixel};
use smithay::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay::reexports::calloop::EventLoop;
use smithay::reexports::pixman;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::Display;
use smithay::utils::{IsAlive, Transform};
use tracing::{info, warn};

use super::BackendOps;
use crate::compositor::render::{
    has_eligible_frame_callbacks, send_headless_frame_callbacks_output, CursorCache,
};
use crate::compositor::screencopy::fulfill_screencopy_frames_with_cache;
use crate::compositor::state::{build_output_from_snapshot, KansoState, ManagedOutput};
use crate::compositor::util::{convert_output_mode, convert_scale_rules};

/// Virtual headless backend (`HEADLESS-1`, 1920x1080, atomic scale via `OutputPolicyEngine`).
pub struct HeadlessBackend {
    pub renderer: PixmanRenderer,
    pub cursor_cache: CursorCache,
}

impl BackendOps for HeadlessBackend {
    const HAS_RELATIVE_MOTION: bool = true;
    const HAS_GESTURES: bool = false;

    fn seat_name(&self) -> String {
        "headless".to_string()
    }

    fn set_dpms(&mut self, outputs: &mut [ManagedOutput], enabled: bool) {
        for mo in outputs {
            mo.dpms_on = enabled;
        }
    }

    fn apply_output_layout(
        &mut self,
        outputs: &mut [ManagedOutput],
        decisions: &[OutputLayoutDecision],
        space: &mut Space<Window>,
    ) {
        for (mo, decision) in outputs.iter_mut().zip(decisions.iter()) {
            mo.enabled = decision.enabled;
            let pos = (decision.logical_x, decision.logical_y).into();
            mo.output.change_current_state(
                None,
                None,
                Some(smithay::output::Scale::Fractional(decision.scale)),
                Some(pos),
            );
            if decision.enabled {
                space.map_output(&mo.output, pos);
            } else {
                space.unmap_elem_for_headless_noop(&mo.output);
                space.unmap_output(&mo.output);
            }
        }
    }

    fn reset_buffers(&mut self, _output: &Output) {}
    fn early_import(&mut self, _surface: &WlSurface) {}
    fn update_led_state(&mut self, _led_state: LedState) {}
    fn request_redraw(&mut self) {}
    fn change_vt(&mut self, _vt: i32) {}
    fn reapply_libinput_config(&mut self, _input_cfg: &InputConfig) {}
}

trait SpaceExt {
    fn unmap_elem_for_headless_noop(&mut self, _output: &Output) {}
}
impl SpaceExt for Space<Window> {}

pub fn run(
    config: ValidatedConfig,
    config_path: Option<PathBuf>,
    exit_after_ms: Option<u64>,
) -> Result<()> {
    let mut event_loop: EventLoop<'static, KansoState<HeadlessBackend>> =
        EventLoop::try_new().map_err(|err| anyhow!("failed creating calloop event loop: {err}"))?;
    let display: Display<KansoState<HeadlessBackend>> =
        Display::new().map_err(|err| anyhow!("failed creating Wayland display: {err}"))?;
    let mut display_handle = display.handle();

    let scale_rules: Vec<ScaleRule> = convert_scale_rules(&config.config.outputs.scale_rules);
    let output_mode = convert_output_mode(config.config.outputs.mode);

    let snapshot = ConnectorSnapshot {
        name: "HEADLESS-1".to_string(),
        is_internal: false,
        preferred_width: 1920,
        preferred_height: 1080,
        preferred_refresh_mhz: 60_000,
    };

    let decisions = OutputPolicyEngine::compute_layout(
        output_mode,
        false,
        std::slice::from_ref(&snapshot),
        &scale_rules,
    );
    let decision = decisions.first().cloned().unwrap_or(OutputLayoutDecision {
        name: snapshot.name.clone(),
        enabled: true,
        scale: 1.25,
        logical_x: 0,
        logical_y: 0,
        logical_width: 1536,
        logical_height: 864,
    });

    let renderer = PixmanRenderer::new()
        .map_err(|err| anyhow!("failed initializing PixmanRenderer: {err}"))?;
    let shm_formats: Vec<_> = renderer.shm_formats().collect();
    let cursor_cache = CursorCache::new(
        &config.config.general.cursor_theme,
        config.config.general.cursor_size,
    );

    let mut state = KansoState::init(
        display,
        event_loop.handle(),
        HeadlessBackend {
            renderer,
            cursor_cache,
        },
        config,
        config_path,
        // Never touch systemd/dbus session helpers or xwayland in --headless mode.
        false,
        false,
    )
    .map_err(|msg| anyhow!("{msg}"))?;

    state.shm_state.update_formats(shm_formats);

    // Compute scale & logical placement BEFORE advertising `wl_output` global.
    let output = build_output_from_snapshot(
        &snapshot,
        decision.scale,
        (decision.logical_x, decision.logical_y).into(),
        (0, 0),
        Subpixel::Unknown,
        Transform::Normal,
    );
    let global = output.create_global::<KansoState<HeadlessBackend>>(&display_handle);
    state
        .space
        .map_output(&output, (decision.logical_x, decision.logical_y));

    state.outputs.push(ManagedOutput {
        output,
        global: Some(global),
        enabled: decision.enabled,
        dpms_on: true,
        is_internal: snapshot.is_internal,
        snapshot,
        lock_surface: None,
    });

    super::register_signal_handlers(&event_loop.handle(), true);

    if let Some(ms) = exit_after_ms {
        let _ = event_loop.handle().insert_source(
            Timer::from_duration(Duration::from_millis(ms)),
            move |_, _, state| {
                info!(ms, "headless exit-after-ms elapsed; exiting cleanly");
                state.request_quit();
                TimeoutAction::Drop
            },
        );
    }

    info!(
        wayland_display = %state.socket_name,
        ipc_socket = %state.ipc.socket_path().display(),
        scale = decision.scale,
        "headless backend ready"
    );

    const FRAME_INTERVAL: Duration = Duration::from_millis(16);
    let mut last_frame_tick = Instant::now()
        .checked_sub(FRAME_INTERVAL)
        .unwrap_or_else(Instant::now);

    while state.running {
        let locked = state.is_session_locked();
        let has_pending_frames = state.outputs.iter().any(|mo| {
            mo.enabled
                && mo.dpms_on
                && has_eligible_frame_callbacks(locked, &state.outputs, &state.space, &mo.output)
        });
        let dispatch_timeout = if has_pending_frames {
            FRAME_INTERVAL.saturating_sub(last_frame_tick.elapsed())
        } else {
            Duration::from_millis(50)
        };

        if let Err(err) = event_loop.dispatch(Some(dispatch_timeout), &mut state) {
            warn!(error = %err, "calloop dispatch error");
            break;
        }
        if state.screencopy_state.has_ready_pending() {
            process_headless_screencopy(&mut state);
        }

        if last_frame_tick.elapsed() >= FRAME_INTERVAL {
            let locked = state.is_session_locked();
            let now: Duration = state.clock.now().into();
            let mut sent_any = false;
            for mo in &state.outputs {
                if mo.enabled
                    && mo.dpms_on
                    && has_eligible_frame_callbacks(
                        locked,
                        &state.outputs,
                        &state.space,
                        &mo.output,
                    )
                {
                    send_headless_frame_callbacks_output(
                        locked,
                        &state.outputs,
                        &state.space,
                        &mo.output,
                        now,
                    );
                    sent_any = true;
                }
            }
            if sent_any {
                last_frame_tick = Instant::now();
            }
        }

        state.space.refresh();
        state.popups.cleanup();
        if let Err(err) = display_handle.flush_clients() {
            warn!(error = %err, "failed flushing Wayland clients");
        }
    }

    state.shutdown_services();
    info!("headless backend exiting cleanly");
    Ok(())
}

fn process_headless_screencopy(state: &mut KansoState<HeadlessBackend>) {
    if !state.screencopy_state.has_ready_pending() {
        return;
    }
    if let CursorImageStatus::Surface(ref surf) = state.cursor_status {
        if !surf.alive() {
            state.cursor_status = CursorImageStatus::default_named();
        }
    }

    let locked = state.is_session_locked();
    let dnd_icon = if locked {
        None
    } else {
        state.dnd_icon.as_ref()
    };
    let pointer_loc = state.pointer.current_location();
    let now: Duration = state.clock.now().into();

    for output in state.screencopy_state.ready_outputs() {
        let frames = state.screencopy_state.take_ready_for_output(&output);
        if frames.is_empty() {
            continue;
        }
        let output_active = !locked
            && state
                .outputs
                .iter()
                .any(|mo| mo.output == output && mo.enabled && mo.dpms_on);
        fulfill_screencopy_frames_with_cache::<PixmanRenderer, pixman::Image<'static, 'static>>(
            &mut state.backend.renderer,
            Fourcc::Argb8888,
            None,
            None,
            &output,
            output_active,
            locked,
            &state.outputs,
            &state.space,
            &state.wm,
            &state.windows,
            pointer_loc,
            &state.cursor_status,
            &mut state.backend.cursor_cache,
            &state.config.config.general.cursor_theme,
            state.config.config.general.cursor_size,
            dnd_icon,
            now,
            frames,
        );
    }
}
