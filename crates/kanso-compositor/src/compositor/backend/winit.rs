use std::path::PathBuf;
use std::time::Duration;

use anyhow::{anyhow, Result};
use kanso_config::{InputConfig, ValidatedConfig};
use kanso_core::{ConnectorSnapshot, OutputLayoutDecision, OutputPolicyEngine};
use smithay::backend::allocator::dmabuf::Dmabuf;
use smithay::backend::allocator::Fourcc;
use smithay::backend::egl::EGLDevice;
use smithay::backend::renderer::damage::{Error as OutputDamageTrackerError, OutputDamageTracker};
use smithay::backend::renderer::gles::{GlesRenderer, GlesTexture};
use smithay::backend::renderer::{ImportDma, ImportEgl, ImportMemWl};
use smithay::backend::winit::{self, WinitEvent, WinitGraphicsBackend};
use smithay::backend::SwapBuffersError;
use smithay::desktop::{layer_map_for_output, Space, Window};
use smithay::input::keyboard::LedState;
use smithay::input::pointer::CursorImageStatus;
use smithay::output::{Mode, Output, Subpixel};
use smithay::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay::reexports::calloop::EventLoop;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::Display;
use smithay::reexports::winit::event_loop::pump_events::PumpStatus;
use smithay::utils::{IsAlive, Scale, Transform};
use smithay::wayland::dmabuf::{
    DmabufFeedback, DmabufFeedbackBuilder, DmabufGlobal, DmabufHandler, DmabufState, ImportNotifier,
};
use tracing::{error, info, warn};

use super::BackendOps;
use crate::compositor::render::{
    collect_output_elements, collect_pointer_and_dnd_elements_with_cache, post_repaint_output,
    CursorCache, LOCK_CLEAR_COLOR,
};
use crate::compositor::screencopy::{fulfill_screencopy_frames_with_cache, CachedScreencopyTarget};
use crate::compositor::state::{build_output_from_snapshot, KansoState, ManagedOutput};
use crate::compositor::util::{convert_output_mode, convert_scale_rules};

pub struct WinitBackend {
    backend: WinitGraphicsBackend<GlesRenderer>,
    damage_tracker: OutputDamageTracker,
    dmabuf_state: (DmabufState, DmabufGlobal, Option<DmabufFeedback>),
    cursor_cache: CursorCache,
    screencopy_target: Option<CachedScreencopyTarget<GlesTexture>>,
    full_redraw: u8,
    needs_redraw: bool,
}

impl BackendOps for WinitBackend {
    const HAS_RELATIVE_MOTION: bool = false;
    const HAS_GESTURES: bool = true;

    fn seat_name(&self) -> String {
        "winit".to_string()
    }

    fn set_dpms(&mut self, outputs: &mut [ManagedOutput], enabled: bool) {
        for mo in outputs {
            mo.dpms_on = enabled;
        }
        self.full_redraw = 2;
        self.needs_redraw = true;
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
                space.unmap_output(&mo.output);
            }
        }
        self.full_redraw = 2;
        self.needs_redraw = true;
    }

    fn reset_buffers(&mut self, _output: &Output) {
        self.full_redraw = 4;
        self.needs_redraw = true;
    }

    fn early_import(&mut self, _surface: &WlSurface) {}
    fn update_led_state(&mut self, _led_state: LedState) {}

    fn request_redraw(&mut self) {
        self.needs_redraw = true;
    }

    fn change_vt(&mut self, _vt: i32) {}
    fn reapply_libinput_config(&mut self, _input_cfg: &InputConfig) {}
}

impl DmabufHandler for KansoState<WinitBackend> {
    fn dmabuf_state(&mut self) -> &mut DmabufState {
        &mut self.backend.dmabuf_state.0
    }

    fn dmabuf_imported(
        &mut self,
        _global: &DmabufGlobal,
        dmabuf: Dmabuf,
        notifier: ImportNotifier,
    ) {
        if self
            .backend
            .backend
            .renderer()
            .import_dmabuf(&dmabuf, None)
            .is_ok()
        {
            let _ = notifier.successful::<KansoState<WinitBackend>>();
        } else {
            notifier.failed();
        }
    }
}

pub fn run(
    config: ValidatedConfig,
    config_path: Option<PathBuf>,
    exit_after_ms: Option<u64>,
) -> Result<()> {
    let mut event_loop: EventLoop<'static, KansoState<WinitBackend>> =
        EventLoop::try_new().map_err(|err| anyhow!("failed creating calloop event loop: {err}"))?;
    let display: Display<KansoState<WinitBackend>> =
        Display::new().map_err(|err| anyhow!("failed creating Wayland display: {err}"))?;
    let mut display_handle = display.handle();

    let (mut winit_backend, mut winit_loop) = winit::init::<GlesRenderer>()
        .map_err(|err| anyhow!("failed initializing winit backend: {err}"))?;

    let win_size = winit_backend.window_size();
    let snapshot = ConnectorSnapshot {
        name: "WINIT-1".to_string(),
        is_internal: false,
        preferred_width: win_size.w.max(1) as u32,
        preferred_height: win_size.h.max(1) as u32,
        preferred_refresh_mhz: 60_000,
    };

    let scale_rules = convert_scale_rules(&config.config.outputs.scale_rules);
    let output_mode = convert_output_mode(config.config.outputs.mode);
    let decisions = OutputPolicyEngine::compute_layout(
        output_mode,
        false,
        std::slice::from_ref(&snapshot),
        &scale_rules,
    );
    let decision = decisions.first().cloned().unwrap_or(OutputLayoutDecision {
        name: snapshot.name.clone(),
        enabled: true,
        scale: 1.0,
        logical_x: 0,
        logical_y: 0,
        logical_width: snapshot.preferred_width,
        logical_height: snapshot.preferred_height,
    });

    // Compute scale & logical placement before advertising `wl_output`.
    let output = build_output_from_snapshot(
        &snapshot,
        decision.scale,
        (decision.logical_x, decision.logical_y).into(),
        (0, 0),
        Subpixel::Unknown,
        Transform::Flipped180,
    );
    let global = output.create_global::<KansoState<WinitBackend>>(&display_handle);

    let dmabuf_default_feedback =
        match EGLDevice::device_for_display(winit_backend.renderer().egl_context().display())
            .and_then(|device| device.try_get_render_node())
        {
            Ok(Some(node)) => {
                let dmabuf_formats = winit_backend.renderer().dmabuf_formats();
                DmabufFeedbackBuilder::new(node.dev_id(), dmabuf_formats)
                    .build()
                    .ok()
            }
            _ => None,
        };

    let dmabuf_state = if let Some(default_feedback) = dmabuf_default_feedback {
        let mut dmabuf_state = DmabufState::new();
        let dmabuf_global = dmabuf_state
            .create_global_with_default_feedback::<KansoState<WinitBackend>>(
                &display_handle,
                &default_feedback,
            );
        (dmabuf_state, dmabuf_global, Some(default_feedback))
    } else {
        let dmabuf_formats = winit_backend.renderer().dmabuf_formats();
        let mut dmabuf_state = DmabufState::new();
        let dmabuf_global =
            dmabuf_state.create_global::<KansoState<WinitBackend>>(&display_handle, dmabuf_formats);
        (dmabuf_state, dmabuf_global, None)
    };

    if let Err(err) = winit_backend.renderer().bind_wl_display(&display_handle) {
        warn!(error = %err, "EGL wl_display bind skipped in winit backend");
    }

    let shm_formats = winit_backend.renderer().shm_formats().collect::<Vec<_>>();
    let damage_tracker = OutputDamageTracker::from_output(&output);
    let cursor_cache = CursorCache::new(
        &config.config.general.cursor_theme,
        config.config.general.cursor_size,
    );
    let backend_data = WinitBackend {
        backend: winit_backend,
        damage_tracker,
        dmabuf_state,
        cursor_cache,
        screencopy_target: None,
        full_redraw: 2,
        needs_redraw: true,
    };

    let mut state = KansoState::init(
        display,
        event_loop.handle(),
        backend_data,
        config,
        config_path,
        // Nested --winit must never touch systemd --user environment or kanso-session.target.
        false,
        true,
    )
    .map_err(|msg| anyhow!("{msg}"))?;

    state.shm_state.update_formats(shm_formats);
    state
        .space
        .map_output(&output, (decision.logical_x, decision.logical_y));
    state.outputs.push(ManagedOutput {
        output: output.clone(),
        global: Some(global),
        enabled: decision.enabled,
        dpms_on: true,
        is_internal: false,
        snapshot,
        lock_surface: None,
    });

    super::register_signal_handlers(&event_loop.handle(), false);

    if let Some(ms) = exit_after_ms {
        let _ = event_loop.handle().insert_source(
            Timer::from_duration(Duration::from_millis(ms)),
            |_, _, state| {
                state.request_quit();
                TimeoutAction::Drop
            },
        );
    }

    info!(
        wayland_display = %state.socket_name,
        ipc_socket = %state.ipc.socket_path().display(),
        "winit nested backend ready"
    );

    while state.running {
        let status = winit_loop.dispatch_new_events(|event| match event {
            WinitEvent::Resized { size, .. } => {
                if let Some(mo) = state.outputs.first_mut() {
                    mo.snapshot.preferred_width = size.w.max(1) as u32;
                    mo.snapshot.preferred_height = size.h.max(1) as u32;
                    let new_mode = Mode {
                        size,
                        refresh: 60_000,
                    };
                    mo.output
                        .change_current_state(Some(new_mode), None, None, None);
                    mo.output.set_preferred(new_mode);
                    let mut map = layer_map_for_output(&mo.output);
                    map.arrange();
                }
                state.recompute_output_layout();
                state.backend.needs_redraw = true;
            }
            WinitEvent::Input(evt) => {
                state.process_input_event(evt);
            }
            WinitEvent::Redraw => {
                state.backend.needs_redraw = true;
            }
            _ => {}
        });

        if let PumpStatus::Exit(_) = status {
            state.request_quit();
            break;
        }

        if state.backend.needs_redraw {
            render_winit_frame(&mut state);
        }

        if let Err(err) = event_loop.dispatch(Some(Duration::from_millis(16)), &mut state) {
            warn!(error = %err, "calloop dispatch error");
            break;
        }
        if state.screencopy_state.has_ready_pending() {
            process_winit_screencopy(&mut state);
        }
        state.space.refresh();
        state.popups.cleanup();
        if let Err(err) = display_handle.flush_clients() {
            warn!(error = %err, "failed flushing Wayland clients");
        }
    }

    state.shutdown_services();
    Ok(())
}

fn render_winit_frame(state: &mut KansoState<WinitBackend>) {
    let Some(output) = state.outputs.first().map(|mo| mo.output.clone()) else {
        return;
    };
    let dpms_on = state.outputs.first().is_none_or(|mo| mo.dpms_on);

    if let CursorImageStatus::Surface(ref surf) = state.cursor_status {
        if !surf.alive() {
            state.cursor_status = CursorImageStatus::default_named();
        }
    }

    let cursor_visible = !matches!(
        state.cursor_status,
        CursorImageStatus::Surface(_) | CursorImageStatus::Hidden
    );
    state
        .backend
        .backend
        .window()
        .set_cursor_visible(cursor_visible);

    let age = if state.backend.full_redraw > 0 {
        state.backend.full_redraw -= 1;
        0
    } else {
        state.backend.backend.buffer_age().unwrap_or(0)
    };

    let locked = state.is_session_locked();
    let pointer_loc = state.pointer.current_location();
    let out_geo = state
        .space
        .output_geometry(&output)
        .unwrap_or_else(|| smithay::utils::Rectangle::from_size((1920, 1080).into()));
    let scale = Scale::from(output.current_scale().fractional_scale());

    // Disjoint field borrows allow binding `state.backend.backend` while reading WM/space state.
    let outputs = &state.outputs;
    let space = &state.space;
    let wm = &state.wm;
    let windows = &state.windows;
    let cursor_status = &state.cursor_status;
    let dnd_icon = if locked {
        None
    } else {
        state.dnd_icon.as_ref()
    };
    let screencopy_state = &mut state.screencopy_state;
    let backend_wrap = &mut state.backend;
    let winit_gfx = &mut backend_wrap.backend;
    let damage_tracker = &mut backend_wrap.damage_tracker;

    let render_res = winit_gfx.bind().and_then(|(renderer, mut fb)| {
        let (elements, clear_color) = if !dpms_on {
            (Vec::new(), LOCK_CLEAR_COLOR)
        } else {
            let integer_scale = output.current_scale().integer_scale().max(1);
            let top = collect_pointer_and_dnd_elements_with_cache(
                out_geo,
                scale,
                integer_scale,
                pointer_loc,
                cursor_status,
                None,
                "",
                0,
                dnd_icon,
                renderer,
            );
            collect_output_elements(locked, outputs, space, wm, windows, &output, renderer, top)
        };

        damage_tracker
            .render_output(renderer, &mut fb, age, &elements, clear_color)
            .map_err(|err| match err {
                OutputDamageTrackerError::Rendering(r_err) => SwapBuffersError::from(r_err),
                OutputDamageTrackerError::OutputNoMode(_) => SwapBuffersError::TemporaryFailure(
                    Box::new(std::io::Error::other("output has no mode")),
                ),
            })
    });

    match render_res {
        Ok(res) => {
            if let Some(damage) = res.damage {
                screencopy_state.mark_output_damaged(&output);
                if let Err(err) = winit_gfx.submit(Some(damage)) {
                    warn!(error = %err, "winit submit error");
                }
            }
            backend_wrap.needs_redraw = false;
            let now: Duration = state.clock.now().into();
            post_repaint_output(
                locked,
                &state.outputs,
                &state.space,
                &output,
                now,
                &res.states,
            );
        }
        Err(SwapBuffersError::ContextLost(err)) => {
            error!(error = %err, "winit GL context lost; shutting down");
            state.request_quit();
        }
        Err(err) => {
            warn!(error = %err, "winit render skipped");
        }
    }

    if state.running && state.screencopy_state.has_ready_pending() {
        process_winit_screencopy(state);
    }
}

fn process_winit_screencopy(state: &mut KansoState<WinitBackend>) {
    if !state.screencopy_state.has_ready_pending() {
        return;
    }
    if let CursorImageStatus::Surface(ref surf) = state.cursor_status {
        if !surf.alive() {
            state.cursor_status = CursorImageStatus::default_named();
        }
    }

    let locked = state.is_session_locked();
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

        let outputs = &state.outputs;
        let space = &state.space;
        let wm = &state.wm;
        let windows = &state.windows;
        let cursor_status = &state.cursor_status;
        let dnd_icon = if locked {
            None
        } else {
            state.dnd_icon.as_ref()
        };
        let cursor_theme = &state.config.config.general.cursor_theme;
        let cursor_size = state.config.config.general.cursor_size;
        let backend_wrap = &mut state.backend;
        let renderer = backend_wrap.backend.renderer();
        let cursor_cache = &mut backend_wrap.cursor_cache;
        let screencopy_target = &mut backend_wrap.screencopy_target;

        fulfill_screencopy_frames_with_cache::<GlesRenderer, GlesTexture>(
            renderer,
            Fourcc::Argb8888,
            Some(Fourcc::Abgr8888),
            Some(screencopy_target),
            &output,
            output_active,
            locked,
            outputs,
            space,
            wm,
            windows,
            pointer_loc,
            cursor_status,
            cursor_cache,
            cursor_theme,
            cursor_size,
            dnd_icon,
            now,
            frames,
        );
    }
}
